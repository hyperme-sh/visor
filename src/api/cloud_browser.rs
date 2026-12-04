//! Private, grant-checked attachment to one disposable worker browser.
use super::*;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

pub(super) const ROUTE: &str = "/cloud-browser-task";
const MAX_COMMANDS: usize = 12;
const MAX_DOCUMENT: usize = 4096;
const CHECK_INTERVAL: Duration = Duration::from_millis(100);
const AUTHORITY_REFRESH: Duration = Duration::from_secs(2);
const CALL_TIMEOUT: Duration = Duration::from_secs(9);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkerScope {
    version: u8,
    tenant_id: Uuid,
    device_id: Uuid,
    bot_id: Uuid,
    assignment_id: Uuid,
    session_id: Uuid,
    project_id: String,
    task_id: Uuid,
    delivery_id: Uuid,
    grant_id: Uuid,
    worker_generation: u16,
}

impl WorkerScope {
    fn valid(&self) -> bool {
        self.version == 1
            && (1..=256).contains(&self.worker_generation)
            && !self.project_id.is_empty()
            && self.project_id.len() <= 256
            && self.project_id.bytes().all(|b| b.is_ascii_graphic())
            && [
                self.tenant_id,
                self.device_id,
                self.bot_id,
                self.assignment_id,
                self.session_id,
                self.task_id,
                self.delivery_id,
                self.grant_id,
            ]
            .iter()
            .all(|id| !id.is_nil())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Inspect,
    Navigate,
    ReadText,
    Close,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    scope: WorkerScope,
    browser_session_id: Uuid,
    request_id: Uuid,
    action: Action,
    origin: Option<String>,
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    device_id: Uuid,
    task_id: Uuid,
    worker_generation: u16,
    browser_session_id: Uuid,
    expires_at_ms: u64,
    allowed_origins: Vec<String>,
    actions: Vec<Action>,
    refused_origin: Option<String>,
    socket: PathBuf,
}

impl Manifest {
    fn admits(&self, request: &Request) -> bool {
        request.scope.valid()
            && request.scope.device_id == self.device_id
            && request.scope.task_id == self.task_id
            && request.scope.worker_generation == self.worker_generation
            && request.browser_session_id == self.browser_session_id
            && !request.request_id.is_nil()
            && match request.action {
                Action::Inspect | Action::Close => {
                    request.origin.is_none() && request.path.is_none()
                }
                action => {
                    self.actions.contains(&action)
                        && request
                            .origin
                            .as_ref()
                            .is_some_and(|origin| self.allowed_origins.contains(origin))
                        && match action {
                            Action::Navigate => {
                                matches!(request.path.as_deref(), Some("/" | "/redirect"))
                            }
                            _ => request.path.is_none(),
                        }
                }
            }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantScope {
    browser_session_id: Uuid,
    allowed_origins: Vec<String>,
    actions: Vec<Action>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserReply {
    version: u8,
    browser_session_id: Uuid,
    request_id: Uuid,
    status: String,
    text: Option<String>,
}

fn origin_valid(value: &str) -> bool {
    value.len() <= 256
        && url::Url::parse(value)
            .is_ok_and(|u| u.scheme() == "https" && u.origin().ascii_serialization() == value)
}

fn actions_valid(actions: &[Action]) -> bool {
    !actions.is_empty()
        && actions.len() <= 2
        && actions.iter().enumerate().all(|(i, a)| {
            matches!(a, Action::Navigate | Action::ReadText) && !actions[..i].contains(a)
        })
}

fn origins_valid(origins: &[String]) -> bool {
    !origins.is_empty()
        && origins.len() <= 8
        && origins
            .iter()
            .enumerate()
            .all(|(i, origin)| origin_valid(origin) && !origins[..i].contains(origin))
}

fn now_ms() -> u64 {
    crate::companion_lease::now_ms().unwrap_or(u64::MAX)
}

fn unavailable() -> ApiError {
    ApiError::conflict("Browser task scope unavailable or changed")
}

struct Attachment {
    scope: WorkerScope,
    consent: tasks::Consent,
}

pub(super) struct Browser {
    manifest: Manifest,
    active: Mutex<Option<Attachment>>,
    calls: Mutex<HashSet<Uuid>>,
    pending_read_origin: Mutex<Option<String>>,
    stopped: AtomicBool,
    serial: tokio::sync::Semaphore,
}

impl Browser {
    pub(super) fn open(path: &std::path::Path) -> Result<Arc<Self>, ()> {
        let parent = path.parent().ok_or(())?;
        if !path.is_absolute() || parent.canonicalize().map_err(|_| ())? != parent {
            return Err(());
        }
        let dir = parent.symlink_metadata().map_err(|_| ())?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| ())?;
        let meta = file.metadata().map_err(|_| ())?;
        if !dir.is_dir()
            || dir.uid() != 0
            || dir.mode() & 0o022 != 0
            || !meta.is_file()
            || meta.uid() != 0
            || meta.nlink() != 1
            || meta.mode() & 0o022 != 0
        {
            return Err(());
        }
        let mut raw = Vec::new();
        file.take(4097).read_to_end(&mut raw).map_err(|_| ())?;
        let manifest: Manifest = serde_json::from_slice(&raw).map_err(|_| ())?;
        if raw.len() > 4096
            || manifest.version != 1
            || manifest.socket != parent.join("browser.sock")
            || manifest.device_id.is_nil()
            || manifest.task_id.is_nil()
            || manifest.browser_session_id.is_nil()
            || !(1..=256).contains(&manifest.worker_generation)
            || manifest.expires_at_ms <= now_ms()
            || !origins_valid(&manifest.allowed_origins)
            || !actions_valid(&manifest.actions)
            || manifest.refused_origin.as_ref().is_some_and(|origin| {
                !origin_valid(origin) || manifest.allowed_origins.contains(origin)
            })
        {
            return Err(());
        }
        Ok(Arc::new(Self {
            manifest,
            active: Mutex::new(None),
            calls: Mutex::new(HashSet::new()),
            pending_read_origin: Mutex::new(None),
            stopped: AtomicBool::new(false),
            serial: tokio::sync::Semaphore::new(1),
        }))
    }

    fn consent(
        &self,
        scope: &WorkerScope,
        gate: &automation::Gate,
    ) -> Result<(tasks::Consent, bool), ()> {
        match lock(&self.active).as_ref() {
            Some(attached) if &attached.scope == scope => Ok((attached.consent, true)),
            Some(_) => Err(()),
            None => Ok((tasks::Consent::capture(gate, scope.session_id), false)),
        }
    }

    fn reserve(&self, request: Uuid) -> bool {
        let mut calls = lock(&self.calls);
        calls.len() < MAX_COMMANDS && calls.insert(request)
    }

    fn active(&self) -> bool {
        !self.stopped.load(Ordering::SeqCst) && now_ms() < self.manifest.expires_at_ms
    }

    async fn grant(
        &self,
        bridge: &crate::host_bridge::Bridge,
        scope: &WorkerScope,
        action: Option<&Request>,
    ) -> Result<(GrantScope, u64), ()> {
        let mut expected = serde_json::to_value(scope).map_err(|_| ())?;
        let mut body = expected.as_object_mut().ok_or(())?.clone();
        if let Some(request) = action {
            body.insert(
                "browser_action".into(),
                json!({
                    "browser_session_id": request.browser_session_id,
                    "origin": request.origin,
                    "action": request.action,
                }),
            );
        }
        let result = bridge.browser_grant(Value::Object(body)).await?;
        if result["state"] != "active"
            || expected
                .as_object()
                .ok_or(())?
                .iter()
                .any(|(key, val)| result.get(key) != Some(val))
        {
            return Err(());
        }
        let current = now_ms();
        let expires = result["expires_at_ms"].as_u64().ok_or(())?;
        let grant_deadline = result["grant_expires_at_ms"].as_u64().ok_or(())?;
        let mut browser: GrantScope =
            serde_json::from_value(result["browser"].clone()).map_err(|_| ())?;
        if !self.active()
            || expires <= current
            || expires > current.saturating_add(11_000)
            || expires > grant_deadline
            || browser.browser_session_id != self.manifest.browser_session_id
            || !origins_valid(&browser.allowed_origins)
            || !actions_valid(&browser.actions)
            || action.is_some_and(|r| {
                !browser.actions.contains(&r.action)
                    || r.origin
                        .as_ref()
                        .is_none_or(|origin| !browser.allowed_origins.contains(origin))
            })
        {
            return Err(());
        }
        browser
            .actions
            .retain(|action| self.manifest.actions.contains(action));
        browser
            .allowed_origins
            .retain(|origin| self.manifest.allowed_origins.contains(origin));
        if browser.actions.is_empty() || browser.allowed_origins.is_empty() {
            return Err(());
        }
        Ok((browser, expires.min(self.manifest.expires_at_ms)))
    }

    async fn backend(
        &self,
        action: Action,
        request_id: Uuid,
        origin: &str,
        path: Option<&str>,
    ) -> Result<Option<String>, ()> {
        let mut request = json!({"version":1, "browser_session_id":self.manifest.browser_session_id,
                                 "request_id":request_id, "action":action, "origin":origin});
        if let Some(path) = path {
            request["path"] = json!(path);
        }
        let reply: BrowserReply = tokio::time::timeout(CALL_TIMEOUT, async {
            let meta = self.manifest.socket.symlink_metadata().map_err(|_| ())?;
            if !meta.file_type().is_socket()
                || meta.uid() != crate::current_euid()
                || meta.mode() & 0o077 != 0
            {
                return Err(());
            }
            let stream = UnixStream::connect(&self.manifest.socket)
                .await
                .map_err(|_| ())?;
            if crate::local_peer::uid(&stream).ok() != Some(0) {
                return Err(());
            }
            let mut connection = BufReader::new(stream);
            let mut payload = serde_json::to_vec(&request).map_err(|_| ())?;
            payload.push(b'\n');
            connection
                .get_mut()
                .write_all(&payload)
                .await
                .map_err(|_| ())?;
            let mut response = Vec::new();
            connection
                .take(8193)
                .read_until(b'\n', &mut response)
                .await
                .map_err(|_| ())?;
            if response.len() > 8192 || !response.ends_with(b"\n") {
                return Err(());
            }
            serde_json::from_slice(&response).map_err(|_| ())
        })
        .await
        .map_err(|_| ())??;
        if reply.version != 1
            || reply.browser_session_id != self.manifest.browser_session_id
            || reply.request_id != request_id
            || reply.status != "ok"
            || (action == Action::ReadText) != reply.text.is_some()
            || reply.text.as_ref().is_some_and(|s| s.len() > MAX_DOCUMENT)
        {
            return Err(());
        }
        Ok(reply.text)
    }

    pub(super) async fn close(&self) -> Result<(), ()> {
        self.stopped.store(true, Ordering::SeqCst);
        self.backend(
            Action::Close,
            Uuid::new_v4(),
            &self.manifest.allowed_origins[0],
            None,
        )
        .await
        .map(|_| ())
    }

    fn stop(self: &Arc<Self>) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            let browser = Arc::clone(self);
            tokio::spawn(async move {
                let _ = browser.close().await;
            });
        }
    }

    fn check_pending_read(self: &Arc<Self>, grant: &GrantScope) -> bool {
        let read_origin = lock(&self.pending_read_origin);
        let allowed = read_origin.as_ref().is_none_or(|origin| {
            grant.actions.contains(&Action::ReadText) && grant.allowed_origins.contains(origin)
        });
        if !allowed {
            self.stop();
        }
        allowed
    }

    fn monitor(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        scope: WorkerScope,
        consent: tasks::Consent,
        until: u64,
    ) {
        let browser = Arc::clone(self);
        let weak = Arc::downgrade(state);
        tokio::spawn(async move {
            let mut expires = until;
            let mut refresh = Instant::now() + AUTHORITY_REFRESH;
            loop {
                tokio::time::sleep(CHECK_INTERVAL).await;
                let Some(state) = weak.upgrade() else { break };
                if !current(&state, consent) || !browser.active() || now_ms() >= expires {
                    break;
                }
                if Instant::now() >= refresh {
                    let Some(bridge) = &state.host_bridge else {
                        break;
                    };
                    let result = while_current(browser.grant(bridge, &scope, None), || {
                        current(&state, consent) && browser.active() && now_ms() < expires
                    })
                    .await;
                    let Ok((grant, renewed)) = result else { break };
                    if !browser.check_pending_read(&grant) {
                        break;
                    }
                    expires = renewed;
                    refresh = Instant::now() + AUTHORITY_REFRESH;
                }
            }
            browser.stop();
        });
    }
}

fn current(state: &AppState, consent: tasks::Consent) -> bool {
    !state.prompts_stopped.load(Ordering::SeqCst)
        && state.managed_active()
        && state.has_session(consent.session)
        && consent.matches(&lock(&state.automation))
}

async fn while_current<T>(
    call: impl std::future::Future<Output = Result<T, ()>>,
    current: impl Fn() -> bool,
) -> Result<T, ()> {
    let mut interval = tokio::time::interval(CHECK_INTERVAL);
    tokio::pin!(call);
    loop {
        if !current() {
            return Err(());
        }
        tokio::select! {
            result = &mut call => return if current() { result } else { Err(()) },
            _ = interval.tick() => {}
        }
    }
}

struct Pending<'a> {
    browser: &'a Arc<Browser>,
    close_on_drop: bool,
}

impl<'a> Pending<'a> {
    fn new(browser: &'a Arc<Browser>, request: &Request, attached: bool) -> Self {
        if request.action == Action::ReadText {
            lock(&browser.pending_read_origin).clone_from(&request.origin);
        }
        Self {
            browser,
            close_on_drop: attached,
        }
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.close_on_drop {
            self.browser.stop();
        }
        *lock(&self.browser.pending_read_origin) = None;
    }
}

pub(super) async fn exchange(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
    Json(request): Json<Request>,
) -> Result<Json<Value>, ApiError> {
    if !link.0 {
        return Err(ApiError::forbidden("Private companion socket required"));
    }
    let browser = state.cloud_browser.as_ref().ok_or_else(unavailable)?;
    if !browser.manifest.admits(&request) {
        return Err(unavailable());
    }
    if request.action == Action::Close {
        if !lock(&browser.active)
            .as_ref()
            .is_some_and(|attached| attached.scope == request.scope)
        {
            return Err(unavailable());
        }
        browser.close().await.map_err(|_| unavailable())?;
        return Ok(Json(json!({"version":1,"state":"closed"})));
    }
    let _serial = browser.serial.try_acquire().map_err(|_| unavailable())?;
    let (consent, attached) = browser
        .consent(&request.scope, &lock(&state.automation))
        .map_err(|_| unavailable())?;
    let bridge = state.host_bridge.as_ref().ok_or_else(unavailable)?;
    let available = || browser.active() && current(&state, consent);
    let inspect = request.action == Action::Inspect;
    // Register reads before asking Host so an overlapping refresh can revoke them.
    let mut pending = Pending::new(browser, &request, attached);
    let (grant, expires) = while_current(
        browser.grant(bridge, &request.scope, (!inspect).then_some(&request)),
        available,
    )
    .await
    .map_err(|_| unavailable())?;
    pending.close_on_drop = true;
    if !attached {
        *lock(&browser.active) = Some(Attachment {
            scope: request.scope.clone(),
            consent,
        });
        browser.monitor(&state, request.scope.clone(), consent, expires);
    }
    if inspect {
        pending.close_on_drop = false;
        return Ok(Json(
            json!({"version":1,"state":"active","browser_session_id":request.browser_session_id,
                              "expires_at_ms":expires,"allowed_origins":grant.allowed_origins,"actions":grant.actions}),
        ));
    }
    if !browser.reserve(request.request_id) {
        pending.close_on_drop = false;
        return Err(unavailable());
    }
    let origin = request.origin.as_deref().ok_or_else(unavailable)?;
    let text = while_current(
        browser.backend(
            request.action,
            request.request_id,
            origin,
            request.path.as_deref(),
        ),
        || available() && now_ms() < expires,
    )
    .await
    .map_err(|_| unavailable())?;
    pending.close_on_drop = false;
    Ok(Json(
        json!({"version":1,"state":"completed","browser_session_id":request.browser_session_id,
                  "request_id":request.request_id,"text":text}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        serde_json::from_value(json!({
            "scope": {
                "version": 1, "tenant_id": Uuid::from_u128(1), "device_id": Uuid::from_u128(2),
                "bot_id": Uuid::from_u128(3), "assignment_id": Uuid::from_u128(4),
                "session_id": Uuid::from_u128(5), "project_id": "fixture-project",
                "task_id": Uuid::from_u128(6), "delivery_id": Uuid::from_u128(7),
                "grant_id": Uuid::from_u128(8), "worker_generation": 4,
            },
            "browser_session_id": Uuid::from_u128(9), "request_id": Uuid::from_u128(10),
            "action": "navigate", "origin": "https://127.0.0.1:18443", "path": "/"
        }))
        .unwrap()
    }

    fn manifest(request: &Request) -> Manifest {
        Manifest {
            version: 1,
            device_id: request.scope.device_id,
            task_id: request.scope.task_id,
            worker_generation: request.scope.worker_generation,
            browser_session_id: request.browser_session_id,
            expires_at_ms: u64::MAX,
            allowed_origins: vec!["https://127.0.0.1:18443".into()],
            actions: vec![Action::Navigate, Action::ReadText],
            refused_origin: None,
            socket: PathBuf::from("/private/browser.sock"),
        }
    }

    fn fixture_browser(request: &Request) -> Browser {
        Browser {
            manifest: manifest(request),
            active: Mutex::new(None),
            calls: Mutex::new(HashSet::new()),
            pending_read_origin: Mutex::new(None),
            stopped: AtomicBool::new(false),
            serial: tokio::sync::Semaphore::new(1),
        }
    }

    #[test]
    fn fixture_refuses_another_generation_session_origin_or_path() {
        let mut request = request();
        let selected = manifest(&request);
        assert!(selected.admits(&request));
        request.scope.worker_generation += 1;
        assert!(!selected.admits(&request));
        request.scope.worker_generation = selected.worker_generation;
        request.browser_session_id = Uuid::from_u128(20);
        assert!(!selected.admits(&request));
        request.browser_session_id = selected.browser_session_id;
        request.origin = Some("https://127.0.0.1:28443".into());
        assert!(!selected.admits(&request));
        request.origin = selected.allowed_origins.first().cloned();
        request.path = Some("//other.test/".into());
        assert!(!selected.admits(&request));
        request.path = None;
        request.action = Action::ReadText;
        assert!(selected.admits(&request));
    }

    #[test]
    fn lost_reply_cannot_reuse_the_operation() {
        let request = request();
        let browser = fixture_browser(&request);
        assert!(browser.reserve(request.request_id));
        assert!(!browser.reserve(request.request_id));
    }

    #[test]
    fn a_fast_resume_cannot_reuse_the_previous_browser_attachment() {
        let request = request();
        let session = request.scope.session_id;
        let mut gate = automation::Gate::default();
        gate.control(Some(session), automation::Control::Start)
            .unwrap();
        let consent = tasks::Consent::capture(&gate, session);
        assert!(consent.matches(&gate));
        let browser = fixture_browser(&request);
        *lock(&browser.active) = Some(Attachment {
            scope: request.scope.clone(),
            consent,
        });
        gate.pause();
        gate.control(Some(session), automation::Control::Start)
            .unwrap();
        let (old, attached) = browser.consent(&request.scope, &gate).unwrap();
        assert!(attached);
        assert!(!old.matches(&gate));
        assert!(tasks::Consent::capture(&gate, session).matches(&gate));
    }

    #[tokio::test]
    async fn pause_during_pending_dispatch_refuses_the_result() {
        let authorized = AtomicBool::new(true);
        let call = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            authorized.store(false, Ordering::SeqCst);
            Ok("late")
        };
        assert_eq!(
            while_current(call, || authorized.load(Ordering::SeqCst)).await,
            Err(())
        );
    }

    #[tokio::test]
    async fn host_revocation_during_pending_read_refuses_the_result() {
        let mut request = request();
        request.action = Action::ReadText;
        request.path = None;
        let origin = request.origin.clone().unwrap();
        let other_origin = "https://other.test".to_owned();
        for (origins, actions) in [
            (vec![origin.clone()], vec![Action::Navigate]),
            (vec![other_origin.clone()], vec![Action::ReadText]),
        ] {
            let mut browser = fixture_browser(&request);
            browser.manifest.allowed_origins.push(other_origin.clone());
            let browser = Arc::new(browser);
            let _pending = Pending::new(&browser, &request, true);
            let (started, in_flight) = tokio::sync::oneshot::channel();
            let (reply, response) = tokio::sync::oneshot::channel();
            let read = while_current(
                async {
                    started.send(()).unwrap();
                    response.await.map_err(|_| ())
                },
                || browser.active(),
            );
            let refresh = async {
                in_flight.await.unwrap();
                assert!(browser.check_pending_read(&GrantScope {
                    browser_session_id: request.browser_session_id,
                    allowed_origins: vec![origin.clone()],
                    actions: vec![Action::ReadText],
                }));
                assert!(!browser.check_pending_read(&GrantScope {
                    browser_session_id: request.browser_session_id,
                    allowed_origins: origins,
                    actions,
                }));
                let _ = reply.send("late");
            };
            let (result, ()) = tokio::join!(read, refresh);
            assert_eq!(result, Err(()));
            assert!(!browser.active());
        }
    }

    #[tokio::test]
    async fn dropping_an_uncertain_browser_call_stops_input_until_a_fresh_attachment() {
        let mut request = request();
        request.action = Action::ReadText;
        request.path = None;
        let browser = Arc::new(fixture_browser(&request));
        assert!(browser.active());
        drop(Pending::new(&browser, &request, true));
        assert!(!browser.active());
        assert!(lock(&browser.pending_read_origin).is_none());
        browser.stop();
        assert!(!browser.active());
    }

    #[test]
    fn only_canonical_exact_https_origins_and_known_actions_are_admitted() {
        assert!(origin_valid("https://127.0.0.1:8443"));
        for bad in [
            "http://fixture.test",
            "https://fixture.test/",
            "https://fixture.test:443",
            "https://fixture.test@outside.test",
            "https://fixture.test/#scope",
        ] {
            assert!(!origin_valid(bad), "{bad}");
        }
        assert!(actions_valid(&[Action::Navigate, Action::ReadText]));
        assert!(!actions_valid(&[Action::Navigate, Action::Navigate]));
        assert!(!actions_valid(&[Action::Close]));
    }
}
