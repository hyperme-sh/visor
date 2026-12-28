use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;
use zeroize::Zeroize;

use crate::automation::{self, Control, Notice, Phase};
use crate::desktop::{AudioRead, Desktop, DesktopError, KeyboardPipe, AUDIO_FORMAT};
use crate::harness::{
    Agent, Harness, HarnessError, Recipe, Skill, SESSION_LIST_MAX, SESSION_TEXT_MAX,
};
use crate::input::{
    drag_point_count, drag_steps, keys_activity, keystroke_count, mouse_activity, mouse_in_bounds,
    plan_type, take_keystrokes, Button, MouseOp, PlanError, PointerStep, Stroke, TypeBody,
    POINTER_BATCH, TYPE_CHUNK_KEYSTROKES, TYPE_MAX_KEYSTROKES,
};
use crate::mcp::{
    self, companion_mode, BindingCache, FocusedApp, MatchDecision, McpAuditRow,
    McpAuditor, McpError, ToolInfo,
};
use crate::prompt::{self, AuditRecord, PromptError};
use crate::session::{Session, Verb};
use crate::stream::{self, StreamError};
use crate::vault::{SecretRequest, Vault, VaultError};

mod tasks;
mod remote_bot;
mod mcp_resources;
mod mcp_prompts;
mod host;
mod permissions;
mod local_reads;
#[cfg(unix)]
mod terminal_tasks;
mod permission_dream;
mod access_actions;
mod acp_machine;
mod coding_tasks;
mod continue_tasks;
#[cfg(target_os = "linux")]
mod cloud_browser;
#[cfg(target_os = "linux")]
mod plugins;

pub struct AppState {
    companions: std::sync::OnceLock<Arc<crate::companion_runtime::Runtime>>,
    companion_init: Mutex<()>,
    managed_guest: Option<crate::companion_lease::Guest>,
    #[cfg(target_os = "linux")]
    cloud_workspace: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    cloud_browser: Option<Arc<cloud_browser::Browser>>,
    managed_run: Mutex<Option<Uuid>>,
    prompts_stopped: AtomicBool,
    host_bridge: Option<crate::host_bridge::Bridge>,
    tasks: tasks::Queue,
    #[cfg(unix)]
    terminal_tasks: terminal_tasks::Runs,
    #[cfg(target_os = "linux")]
    plugins: Mutex<crate::plugins::Grants>,
    #[cfg(target_os = "linux")]
    plugin_store: Mutex<Option<crate::plugins::store::Store>>,
    #[cfg(target_os = "linux")]
    github_code_audit: Mutex<std::collections::VecDeque<plugins::CodeAuditEntry>>,
    #[cfg(all(test, target_os = "linux"))]
    github_fixture: Option<std::net::SocketAddr>,
    coding_status: Mutex<serde_json::Value>,
    forum_publications: Mutex<HashMap<Uuid, remote_bot::Publication>>,
    forum_reporter_exchange: tokio::sync::Mutex<()>,
    sessions: Mutex<HashMap<Uuid, Session>>,
    desktop: Arc<dyn Desktop>,
    watch_poll: Duration,
    prompts: prompt::PromptPass,
    /// Directory for mcp.json / mcp-profiles.json. Defaults to the Hypermesh config dir.
    mcp_dir: PathBuf,
    mcp_audit: Mutex<McpAuditor>,
    mcp_trust: Mutex<mcp::trust::TrustStore>,
    /// Latest view/watch frame per session. The feed serves this cache.
    /// It does not call `Desktop::view` again.
    frames: Mutex<HashMap<Uuid, CachedFrame>>,
    /// Driving phase for the desktop companion. Mouse and type enter it.
    automation: Mutex<automation::Gate>,
    /// Held across a desktop injection. Pause, stop, and the gate snapshot
    /// do not take this lock, and the gate lock is never held across a
    /// desktop call.
    injection: Mutex<()>,
    /// Lock-free copy of the gate's epoch and phase. Only [`automation::Gate`]
    /// methods store it. Injection threads load it between chunks.
    published: Arc<AtomicU64>,
    /// Last focused app. `GET /companion` must not probe the compositor on
    /// every poll; a Wayland probe spawns a helper process.
    focus_cache: Arc<Mutex<FocusCache>>,
    focus_refreshing: Arc<AtomicBool>,
    /// Chosen once per process. A restart is a new value, published on
    /// `GET /companion` so sequence numbers from the previous process are
    /// not compared with this one.
    instance: u64,
    selected_session: Mutex<Option<Uuid>>,
    selected_approved: AtomicBool,
    /// `mcp-bindings.json`, refreshed outside the sessions lock.
    bindings: Mutex<BindingCache>,
    /// How long `running` may continue without a companion-socket poll.
    companion_poll_timeout: Duration,
}

/// A running automation pauses when the companion socket has not polled
/// within this long. The daemon applies `HYPERMESH_COMPANION_POLL_MS`
/// (200–60000) at startup. Tests use this constant or an explicit duration.
pub const COMPANION_POLL_TIMEOUT: Duration = Duration::from_secs(2);

pub fn companion_poll_timeout_from(value: Option<&str>) -> Duration {
    let Some(text) = value.map(str::trim).filter(|text| !text.is_empty()) else {
        return COMPANION_POLL_TIMEOUT;
    };
    match text.parse::<u64>() {
        Ok(ms) if (200..=60_000).contains(&ms) => Duration::from_millis(ms),
        _ => COMPANION_POLL_TIMEOUT,
    }
}

struct FocusCache {
    fetched_at: Option<Instant>,
    value: Option<FocusedApp>,
}

/// A focused-app sample younger than this is reused. The companion polls much
/// faster than a compositor probe needs to run.
const FOCUS_TTL: Duration = Duration::from_millis(750);

pub(crate) fn focus_fresh(age: Duration, ttl: Duration) -> bool {
    age < ttl
}

struct CachedFrame {
    mime: String,
    bytes: Vec<u8>,
    handle: String,
    seq: u64,
}

impl AppState {
    pub fn new(desktop: Arc<dyn Desktop>, watch_poll: Duration) -> Self {
        Self::assemble(
            desktop,
            watch_poll,
            prompt::PromptPass::unconfigured(),
            mcp::config_dir(),
        )
    }

    pub fn with_orchestrator(
        desktop: Arc<dyn Desktop>,
        watch_poll: Duration,
        config: prompt::DoorConfig,
    ) -> Result<Self, String> {
        Ok(Self::assemble(
            desktop,
            watch_poll,
            prompt::PromptPass::open(&config)?,
            mcp::config_dir(),
        ))
    }

    /// `door` is one cloud-agent pass-through. The desktop daemon uses
    /// [`prompt::PromptPass::unconfigured`] unless a supervisor URL is set.
    pub fn with_prompt_door(
        desktop: Arc<dyn Desktop>,
        watch_poll: Duration,
        door: Arc<dyn prompt::PromptDoor>,
    ) -> Self {
        Self::assemble(
            desktop,
            watch_poll,
            prompt::PromptPass::new(door),
            mcp::config_dir(),
        )
    }

    fn assemble(
        desktop: Arc<dyn Desktop>,
        watch_poll: Duration,
        prompts: prompt::PromptPass,
        mcp_dir: PathBuf,
    ) -> Self {
        let gate = automation::Gate::default();
        let published = gate.snapshot_handle();
        Self {
            companions: std::sync::OnceLock::new(),
            companion_init: Mutex::new(()),
            managed_guest: None,
            #[cfg(target_os = "linux")]
            cloud_workspace: None,
            #[cfg(target_os = "linux")]
            cloud_browser: None,
            managed_run: Mutex::new(None),
            prompts_stopped: AtomicBool::new(false),
            host_bridge: None,
            tasks: tasks::Queue::new(),
            #[cfg(unix)]
            terminal_tasks: terminal_tasks::Runs::new(),
            #[cfg(target_os = "linux")]
            plugins: Mutex::default(),
            #[cfg(target_os = "linux")]
            plugin_store: Mutex::default(),
            #[cfg(target_os = "linux")]
            github_code_audit: Mutex::default(),
            #[cfg(all(test, target_os = "linux"))]
            github_fixture: None,
            coding_status: Mutex::new(serde_json::json!({})),
            forum_publications: Mutex::new(HashMap::new()),
            forum_reporter_exchange: tokio::sync::Mutex::new(()),
            sessions: Mutex::new(HashMap::new()),
            selected_session: Mutex::new(None),
            selected_approved: AtomicBool::new(false),
            desktop,
            watch_poll,
            prompts,
            mcp_dir,
            mcp_audit: Mutex::new(McpAuditor::default()),
            mcp_trust: Mutex::new(mcp::trust::TrustStore::default()),
            frames: Mutex::new(HashMap::new()),
            automation: Mutex::new(gate),
            injection: Mutex::new(()),
            published,
            focus_cache: Arc::new(Mutex::new(FocusCache {
                fetched_at: None,
                value: None,
            })),
            focus_refreshing: Arc::new(AtomicBool::new(false)),
            instance: automation::fresh_instance(),
            bindings: Mutex::new(BindingCache::default()),
            companion_poll_timeout: COMPANION_POLL_TIMEOUT,
        }
    }

    /// Process boundary for `HYPERMESH_COMPANION_POLL_MS`. Library tests do
    /// not call this, so a harness value cannot shorten their watchdog window.
    pub fn apply_companion_poll_env(&mut self) {
        self.companion_poll_timeout = companion_poll_timeout_from(
            std::env::var("HYPERMESH_COMPANION_POLL_MS").ok().as_deref(),
        );
    }

    #[cfg(target_os = "linux")]
    pub fn enable_cloud_workspace(&mut self, socket: PathBuf) {
        self.cloud_workspace = Some(socket);
    }

    pub fn apply_host_bridge_env(&mut self) {
        self.host_bridge = std::env::var_os("HYPERMESH_HOST_BRIDGE_SOCKET")
            .and_then(|path| crate::host_bridge::Bridge::new(path.into()).ok());
        #[cfg(target_os = "linux")]
        {
            self.cloud_browser = std::env::var_os("HYPERMESH_BROWSER_SESSION_FILE")
                .and_then(|path| cloud_browser::Browser::open(std::path::Path::new(&path)).ok());
        }
    }

    fn initialize_companions(&self) -> Result<(), ApiError> {
        if self.companions.get().is_none() {
            let _init = lock(&self.companion_init);
            if self.companions.get().is_none() {
                // The fixed owner state root is independent of daemon config
                // and socket overrides. No image is pulled or backend installed.
                let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| ApiError::unavailable("Home directory unavailable"))?;
                let directory = std::env::var_os("HYPERMESH_COMPANION_STATE_DIR").map(PathBuf::from).unwrap_or_else(|| home.join(".hypermesh-companions"));
                if !directory.is_absolute() { return Err(ApiError::bad("Companion state path must be absolute")); }
                hypermesh_local_storage::create_dir(&directory).map_err(|_| ApiError::unavailable("Private companion storage unavailable"))?;
                let image = std::env::var("HYPERMESH_COMPANION_IMAGE").unwrap_or_else(|_| "ghcr.io/hyperme-sh/hypermesh-visor:latest".to_string());
                lock(&self.automation).pause();
                let native = lock(&self.selected_session).unwrap_or_else(Uuid::new_v4);
                let runtime = crate::companion_runtime::Runtime::open(&directory, image, native)
                    .map_err(|_| ApiError::unavailable("Local Docker backend unavailable or recovery incomplete; install the TEST desktop image through the normal setup"))?;
                let _ = self.companions.set(runtime);
            }
        }
        Ok(())
    }
    pub fn recover_companions_at_startup(&self) {
        if self.managed_guest.is_some() || self.desktop.backend_name() != "x11" { return; }
        if std::env::var_os("HOME").is_some_and(|home| std::env::var_os("HYPERMESH_COMPANION_STATE_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(home).join(".hypermesh-companions")).join("allocations.json").exists()) {
            if self.initialize_companions().is_err() {
                eprintln!("hypermesh-visor: companion recovery incomplete; additional desktops remain unavailable");
            }
        }
    }

    pub fn apply_managed_guest_env(&mut self) -> Result<(), String> {
        let guest = crate::companion_lease::Guest::from_env().map_err(|_| "Invalid managed companion configuration")?;
        if let Some(guest) = &guest {
            let id = guest.session();
            let harness = Harness { purpose: "Managed companion desktop".into(), recipes: Vec::new(),
                agent: Agent { name: "Companion".into(), instructions: guest.instructions().map_err(|_| "Invalid managed companion instructions")? }, skills: Vec::new() };
            let vault = Vault::open(&[], self.mcp_dir.clone()).map_err(|_| "Managed companion vault unavailable")?;
            lock(&self.sessions).insert(id, Session::create(id, harness, vault, mcp::McpBundle::default()));
            *lock(&self.selected_session) = Some(id);
            self.selected_approved.store(true, Ordering::SeqCst);
            lock(&self.automation).pause();
        }
        self.managed_guest = guest;
        Ok(())
    }

    fn managed_active(&self) -> bool {
        let Some(guest) = &self.managed_guest else { return true; };
        let current = guest.active();
        let mut previous = lock(&self.managed_run);
        if *previous != current {
            // Never let a renewed lease revive a queued turn from its predecessor.
            lock(&self.automation).pause();
            self.tasks.close(guest.session());
            *previous = current;
        }
        current.is_some()
    }

    fn prompt_cancellation(self: &Arc<Self>, session: Option<Uuid>) -> prompt::PromptCancellation {
        let run = self.managed_guest.as_ref().and_then(|g| g.active());
        let weak = Arc::downgrade(self);
        prompt::PromptCancellation::watching(move || weak.upgrade().is_none_or(|state| {
            state.prompts_stopped.load(Ordering::SeqCst)
                || state.managed_guest.as_ref().is_some_and(|g| run.is_none() || g.active() != run)
                || session.is_some_and(|id| !state.has_session(id))
        }))
    }

    fn close_all(&self) {
        self.shutdown(automation::SHUTDOWN_INJECTION_WAIT);
    }

    /// Bump the epoch so a live injection cancels at its next chunk, wait up
    /// to `bound` for the injection lock, then reset even if that call is
    /// still inside a desktop request.
    fn shutdown(&self, bound: Duration) {
        self.prompts_stopped.store(true, Ordering::SeqCst);
        lock(&self.automation).shutdown_cancel();
        let _held = lock_for(&self.injection, bound);
        lock(&self.sessions).clear();
        lock(&self.frames).clear();
        lock(&self.automation).reset();
    }

    fn has_session(&self, id: Uuid) -> bool {
        lock(&self.sessions).contains_key(&id)
    }

    fn note(&self, id: Uuid, kind: &'static str, text: &str) {
        let mut sessions = lock(&self.sessions);
        let Some(session) = sessions.get_mut(&id) else {
            return;
        };
        session.note(kind, text);
    }

    fn note_focus(&self, id: Uuid, label: &str) {
        let mut sessions = lock(&self.sessions);
        let Some(session) = sessions.get_mut(&id) else {
            return;
        };
        session.note_focus(label);
    }

    /// Stores the frame `view` or `watch` already captured.
    fn remember_frame(&self, id: Uuid, mime: String, bytes: Vec<u8>) {
        let handle = format!("{:016x}", hash_frame(&bytes));
        let mut frames = lock(&self.frames);
        let seq = match frames.get(&id) {
            Some(prev) if prev.handle == handle => prev.seq,
            Some(prev) => prev.seq.saturating_add(1),
            None => 1,
        };
        frames.insert(
            id,
            CachedFrame {
                mime,
                bytes,
                handle,
                seq,
            },
        );
    }

    fn mark_verb(&self, id: Uuid, verb: Verb) -> bool {
        let mut sessions = lock(&self.sessions);
        let Some(session) = sessions.get_mut(&id) else {
            return false;
        };
        session.mark_verb(verb);
        true
    }

    fn deliver_stream(&self,id:Uuid,body:&str,api_key:&str)->Result<String,StreamError>{
        self.deliver_stream_cancellable(id,body,api_key,&prompt::PromptCancellation::default())
    }
    fn deliver_stream_cancellable(&self, id: Uuid, body: &str, api_key: &str,cancel:&prompt::PromptCancellation) -> Result<String, StreamError> {
        let (parked, mut secrets, usage_generation) = {
            let mut sessions = lock(&self.sessions);
            let session = sessions.get_mut(&id).ok_or(StreamError::Closed)?;
            let parked = stream::deliver(session, body)?;
            let secrets = stream::vault_needles(session);
            let generation = (!parked.prompts.is_empty()).then(|| session.begin_response_usage());
            (parked, secrets, generation)
        };
        let prompts = parked
            .prompts
            .iter()
            .map(|prompt| (prompt.prompt.clone(), prompt.model.clone()))
            .collect::<Vec<_>>();
        let usage = self.prompts.drive_parked_cancellable(&prompts, &parked.file_texts, api_key, &secrets,cancel,Some(id));
        if let Some(generation) = usage_generation {
            if let Some(session) = lock(&self.sessions).get_mut(&id) {
                session.finish_response_usage(generation, usage);
            }
        }
        for secret in &mut secrets {
            secret.zeroize();
        }
        stream::render(&parked.acks)
    }

    fn session_inbox(&self, id: Uuid) -> Option<stream::Inbox> {
        lock(&self.sessions).get(&id).map(stream::inbox)
    }

    /// Purpose, verb, and prefer-MCP mode for the desktop companion.
    /// The CLI auth key is not a session secret and is not included.
    fn companion_session(&self) -> Option<CompanionSession> {
        let (driving, running) = {
            let gate = lock(&self.automation);
            (if gate.phase() == Phase::Off { None } else { gate.session() }, gate.phase() == Phase::Running)
        };
        let chosen = {
            let sessions = lock(&self.sessions);
            let selected = *lock(&self.selected_session);
            let session = if running && driving.is_some() {
                driving.and_then(|id| sessions.get(&id))
            } else if let Some(id) = selected {
                sessions.get(&id)
            } else {
                driving.and_then(|id| sessions.get(&id))
                    .or_else(|| sessions.values().max_by_key(|session| session.touched()))
            }?;
            let attachments: Vec<_> = session.mcp().servers.iter()
                .map(|server| (server, server.routing_status())).collect();
            ChosenSession {
                id: session.id(),
                last_response_usage: session.last_response_usage(),
                purpose: clip_text(session.purpose(), SESSION_TEXT_MAX),
                verb: session.verb().map(Verb::as_str),
                mcp_servers: session.mcp().server_names(),
                healthy: attachments.iter().filter(|(_, status)| *status == mcp::RoutingStatus::Ready)
                    .map(|(server, _)| server.name.clone()).collect(),
                mcp_attachments: attachments.iter().take(SESSION_LIST_MAX).map(|(server, status)| McpAttachment {
                    name: clip_text(&server.name, SESSION_TEXT_MAX),
                    server_id: connection_server_id(&server.name),
                    routing_status: *status,
                    protocol: server.negotiated.clone(),
                }).collect(),
                mcp_attachments_omitted: session.mcp().servers.len().saturating_sub(SESSION_LIST_MAX),
                idle_ms: u64::try_from(session.touched().elapsed().as_millis()).unwrap_or(u64::MAX),
            }
        };
        let focused = self.cached_focus();
        let bindings = lock(&self.bindings).current(&self.mcp_dir, Instant::now());
        let mcp_match = bindings.explain(focused.as_ref(), &chosen.healthy);
        let preferred = mcp_match.preferred.clone();
        let mode = companion_mode(preferred.as_deref(), chosen.verb)
            .map(|mode| clip_text(&mode, SESSION_TEXT_MAX));
        let prefer_mcp = preferred.is_some();
        let mcp_servers = chosen
            .mcp_servers
            .into_iter()
            .take(SESSION_LIST_MAX)
            .map(|name| clip_text(&name, SESSION_TEXT_MAX))
            .collect();
        let focused = focused.map(|app| FocusedApp {
            wm_class: app
                .wm_class
                .map(|value| clip_text(&value, SESSION_TEXT_MAX)),
            app_id: app.app_id.map(|value| clip_text(&value, SESSION_TEXT_MAX)),
            executable: app
                .executable
                .map(|value| clip_text(&value, SESSION_TEXT_MAX)),
        });
        Some(CompanionSession {
            id: chosen.id,
            last_response_usage: chosen.last_response_usage,
            purpose: chosen.purpose,
            verb: chosen.verb,
            mode,
            mcp: preferred.map(|name| clip_text(&name, SESSION_TEXT_MAX)),
            mcp_servers,
            focused,
            prefer_mcp,
            mcp_match,
            mcp_attachments: chosen.mcp_attachments,
            mcp_attachments_omitted: chosen.mcp_attachments_omitted,
            idle_ms: chosen.idle_ms,
        })
    }

    /// The last focused app, refreshing it off the request worker when the
    /// sample is missing or older than [`FOCUS_TTL`]. The poll returns
    /// no sample while an expired identity refreshes, so stale app identity
    /// cannot keep selecting an MCP server indefinitely.
    fn cached_focus(&self) -> Option<FocusedApp> {
        {
            let cache = lock(&self.focus_cache);
            let fresh = cache
                .fetched_at
                .is_some_and(|at| focus_fresh(at.elapsed(), FOCUS_TTL));
            if fresh {
                return cache.value.clone().filter(|app| !app.is_empty());
            }
        }
        self.spawn_focus_refresh();
        None
    }

    fn spawn_focus_refresh(&self) {
        if self.focus_refreshing.swap(true, Ordering::SeqCst) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            self.focus_refreshing.store(false, Ordering::SeqCst);
            return;
        }
        let desktop = Arc::clone(&self.desktop);
        let cache = Arc::clone(&self.focus_cache);
        let flag = Arc::clone(&self.focus_refreshing);
        tokio::spawn(async move {
            struct Clear(Arc<AtomicBool>);
            impl Drop for Clear {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _clear = Clear(flag);
            let probed = match tokio::task::spawn_blocking(move || desktop.focused_app()).await {
                Ok(Ok(value)) => value,
                Ok(Err(_)) => None,
                Err(_) => return,
            };
            let mut slot = lock(&cache);
            slot.fetched_at = Some(Instant::now());
            slot.value = probed;
        });
    }

    fn record_mouse(&self, id: Uuid, op: &MouseOp, from: Option<(i32, i32)>, generation: u64) {
        lock(&self.automation).record_mouse(id, op, from, generation, automation::unix_ms());
    }

    fn record_type(&self, id: Uuid, at: Option<(i32, i32)>, generation: u64) {
        lock(&self.automation).record_type(id, at, generation, automation::unix_ms());
    }

    fn keyboard_blocked(&self) -> bool {
        !lock(&self.automation).keyboard_interrupt()
    }

    // Only the in-process native companion calls these. A resume must consume
    // exactly the pause it created, never a later user or remote control.
    #[cfg(any(target_os = "macos", windows, test))]
    pub(crate) fn native_idle_pause(&self, session: Uuid) -> Option<u64> {
        let sessions = lock(&self.sessions);
        let mut gate = lock(&self.automation);
        if !sessions.contains_key(&session) || gate.session() != Some(session)
            || gate.phase() != Phase::Running { return None; }
        gate.pause();
        Some(gate.epoch())
    }

    #[cfg(any(target_os = "macos", windows, test))]
    pub(crate) fn native_idle_resume(&self, session: Uuid, epoch: u64) -> Option<u64> {
        let trust = lock(&self.mcp_trust);
        if trust.has_active_review() { return None; }
        let sessions = lock(&self.sessions);
        let mut gate = lock(&self.automation);
        if !sessions.contains_key(&session) || gate.session() != Some(session)
            || gate.phase() != Phase::Paused || gate.epoch() != epoch
            || gate.injecting() || !gate.keyboard_interrupt() { return None; }
        gate.apply(Some(session), Control::Resume, true, Instant::now(), self.companion_poll_timeout).ok()?;
        Some(gate.epoch())
    }

    fn select_companion_session(&self, id: Uuid) -> Result<(), ApiError> {
        let sessions = lock(&self.sessions);
        if !sessions.contains_key(&id) { return Err(ApiError::conflict("session is no longer open")); }
        let mut selected = lock(&self.selected_session);
        let mut gate = lock(&self.automation);
        // Selection never grants input. Epoch invalidation also cancels idle resume.
        gate.pause();
        self.selected_approved.store(false, Ordering::SeqCst);
        *selected = Some(id);
        Ok(())
    }

    fn control_automation(&self, action: Control, companion: bool, expected_session: Option<Uuid>) -> Result<(), ApiError> {
        self.control_automation_at(action, companion, expected_session, None)
    }

    fn control_automation_at(&self, action: Control, companion: bool, expected_session: Option<Uuid>, expected_epoch: Option<u64>) -> Result<(), ApiError> {
        if matches!(action, Control::Start | Control::Resume) && !self.managed_active() {
            return Err(ApiError::conflict("Host control is paused or unavailable"));
        }
        if expected_session.is_some() && !matches!(action, Control::Start | Control::Resume) {
            return Err(ApiError::bad("expected_session applies only to start or resume"));
        }
        if matches!(action, Control::Start | Control::Resume)
            && self.desktop.backend_name() == "wayland"
        {
            return Err(ApiError::not_implemented(
                crate::desktop::WAYLAND_AUTOMATION,
            ));
        }
        if matches!(action, Control::Start | Control::Resume) && self.keyboard_blocked() {
            return Err(ApiError::not_implemented(automation::KEYBOARD_INTERRUPT));
        }
        if action == Control::Pause {
            // Epoch and Paused are one publish. Pause does not take the
            // injection lock and does not wait for a desktop call.
            lock(&self.automation).pause();
            return Ok(());
        }
        if action == Control::Stop {
            let _selection = lock(&self.selected_session);
            // Stop does not take the injection lock. An in-flight call sees
            // the new epoch at its next chunk; the phase stays running until
            // that call ends.
            let mut gate = lock(&self.automation);
            if automation::lifts_user_pause(action, gate.phase()) && !companion {
                return Err(ApiError::forbidden(
                    "a paused automation can only be resumed by the companion",
                ));
            }
            self.selected_approved.store(false, Ordering::SeqCst);
            gate.stop();
            return Ok(());
        }
        // Serialize start/resume with review publication. Review staging uses
        // the same trust -> automation order and pauses before returning a preview.
        let trust = lock(&self.mcp_trust);
        if trust.has_active_review() {
            return Err(ApiError::conflict("MCP source review is pending; approve or cancel it before resuming desktop access"));
        }
        // Start and resume only publish. They do not wait on the injection
        // lock. An in-flight call sees the snapshot at its next check.
        // Keep selection, existence and the transition atomic with session close.
        // Other paths never retain the automation lock while acquiring sessions.
        let sessions = lock(&self.sessions);
        let selected = *lock(&self.selected_session);
        let mut gate = lock(&self.automation);
        let live = if gate.phase() == Phase::Off { None } else { gate.session() };
        let session = if gate.phase() == Phase::Running && live.is_some() {
            live.filter(|id| sessions.contains_key(id))
        } else if let Some(id) = selected {
            sessions.contains_key(&id).then_some(id)
        } else {
            live.filter(|id| sessions.contains_key(id)).or_else(|| {
                sessions.values().max_by_key(|session| session.touched()).map(|session| session.id())
            })
        };
        if expected_epoch.is_some_and(|epoch| epoch != gate.epoch()) {
            return Err(ApiError::conflict("desktop control changed; approve the current pause"));
        }
        if selected.is_some() && (!companion || expected_session != session || expected_epoch != Some(gate.epoch())) {
            return Err(ApiError::conflict("selected session requires fresh explicit approval"));
        }
        if expected_session.is_some() && expected_session != session {
            return Err(ApiError::conflict("selected session changed; approve the current session"));
        }
        // Decide under the same lock that applies the action. Only the
        // companion socket may leave a user pause. Loopback TCP never does.
        if automation::lifts_user_pause(action, gate.phase()) && !companion {
            return Err(ApiError::forbidden(
                "a paused automation can only be resumed by the companion",
            ));
        }
        let now = Instant::now();
        let timeout = self.companion_poll_timeout;
        gate.apply(session, action, companion, now, timeout)
            .map_err(|err| match err {
                automation::ControlReject::NeedsSession => {
                    ApiError::bad("start needs an open session")
                }
                automation::ControlReject::StalePoll => {
                    ApiError::unavailable(automation::STALE_POLL)
                }
            })?;
        if selected.is_some() { self.selected_approved.store(true, Ordering::SeqCst); }
        Ok(())
    }
}

#[derive(Serialize)]
struct CompanionBody {
    open: bool,
    /// Process nonce. Changes when the visor starts again.
    instance: u64,
    /// `x11`, `wayland`, or `fixture`. The companion uses this to decide
    /// whether XInput2 can tell injected input from a physical device.
    backend: &'static str,
    /// `upgrading` when an updater published that notice. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    notice: Option<&'static str>,
    /// Set when the companion cannot see physical key presses.
    #[serde(skip_serializing_if = "Option::is_none")]
    interrupt: Option<&'static str>,
    explicit_selection: bool,
    automation: AutomationBody,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<CompanionSession>,
}

#[derive(Serialize)]
struct AutomationBody {
    /// Changes on interruption/control; native idle resume compares this value.
    epoch: u64,
    /// `off`, `running`, or `paused`.
    phase: &'static str,
    /// Bumps on resume and start. A drive records the value from when it happened.
    resume_seq: u64,
    /// True while mouse or type is inside the desktop call, before the drive is stored.
    injecting: bool,
    /// Bumps at the start of each mouse or type call.
    inject_seq: u64,
    /// Highest sequence whose desktop call has returned, including failures.
    last_settled_seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    drive: Option<DriveBody>,
}

#[derive(Serialize)]
struct DriveBody {
    kind: &'static str,
    x: i32,
    y: i32,
    from_x: i32,
    from_y: i32,
    clickable: bool,
    distance_px: u32,
    elapsed_ms: u32,
    at_ms: u64,
    pointer_known: bool,
    resume_seq: u64,
    inject_seq: u64,
}

struct ChosenSession {
    last_response_usage: Option<crate::ResponseUsage>,
    id: Uuid,
    purpose: String,
    verb: Option<&'static str>,
    mcp_servers: Vec<String>,
    healthy: Vec<String>,
    mcp_attachments: Vec<McpAttachment>,
    mcp_attachments_omitted: usize,
    idle_ms: u64,
}

// Do not turn a clipped display label into a target, or trim into another ID.
fn connection_server_id(name: &str) -> Option<String> {
    (!name.is_empty() && name.len() <= 512 && name.trim() == name).then(|| name.to_string())
}

#[derive(Serialize)]
struct McpAttachment {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_id: Option<String>,
    routing_status: mcp::RoutingStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol: Option<mcp::NegotiatedProtocol>,
}

#[derive(Serialize)]
struct CompanionSession {
    #[serde(skip_serializing_if = "Option::is_none")]
    last_response_usage: Option<crate::ResponseUsage>,
    id: Uuid,
    purpose: String,
    verb: Option<&'static str>,
    /// Prefer-MCP display: `mcp:<id>` when a healthy binding matches, else the verb.
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    /// Preferred healthy MCP server id for the focused app, when any.
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mcp_servers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    focused: Option<FocusedApp>,
    prefer_mcp: bool,
    mcp_match: MatchDecision,
    mcp_attachments: Vec<McpAttachment>,
    mcp_attachments_omitted: usize,
    /// Milliseconds since this session was last used.
    idle_ms: u64,
}

pub fn router(state: Arc<AppState>) -> Router {
    routes(state, false)
}

fn control_router(state: Arc<AppState>) -> Router {
    let publication = Router::new()
        .route("/squad/publish", post(remote_bot::publish))
        .layer(middleware::from_fn_with_state(state.clone(), managed_admission))
        .with_state(state.clone());
    router(state).merge(publication)
}

/// Native UI authority stays in-process, never on an external socket.
pub(crate) fn socket_companion_router(state: Arc<AppState>) -> Router {
    if state.desktop.backend_name().starts_with("macos") || state.desktop.backend_name().starts_with("windows") { router(state) }
    else { companion_router(state) }
}

pub(crate) fn companion_router(state: Arc<AppState>) -> Router {
    routes(state, true)
}

/// Opt-in TCP router. The bearer check runs before routing, so a missing or
/// wrong token is 401 on every path, including paths with no handler. The
/// inner routes are not the companion link: the token cannot lift a pause.
fn tcp_router(state: Arc<AppState>, token: String) -> Router {
    let api = router(state).fallback(|| async { StatusCode::NOT_FOUND });
    let guarded = tower::ServiceBuilder::new()
        .layer(middleware::from_fn(move |request, next| {
            let token = token.clone();
            async move { reject_without_bearer(token, request, next).await }
        }))
        .service(api);
    Router::new().fallback_service(guarded)
}

async fn reject_without_bearer(token: String, request: Request<Body>, next: Next) -> Response {
    let header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if !crate::companion_sock::bearer_matches(&token, header) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    next.run(request).await
}

#[derive(Clone, Copy)]
struct CompanionLink(bool);

fn routes(state: Arc<AppState>, from_companion: bool) -> Router {
    let router = Router::new();
    #[cfg(target_os = "linux")]
    let router = router.merge(plugins::routes());
    #[cfg(unix)]
    let router = router.route("/terminal-task", post(terminal_tasks::exchange));
    #[cfg(target_os = "linux")]
    let router = router.route(crate::cloud_workspace::ROUTE, post(workspace_task));
    #[cfg(target_os = "linux")]
    let router = router.route(
        cloud_browser::ROUTE,
        post(cloud_browser::exchange).layer(axum::extract::DefaultBodyLimit::max(4096)),
    );
    router
        .route("/capabilities", get(capabilities))
        .route("/host/capabilities", get(host::catalog))
        .route("/host/call", post(host::call))
        .route("/host/mcp", post(host::mcp))
        .route("/companion", get(companion))
        .route("/companion/manager", post(companion_manager_request))
        .route("/companion/activity", post(companion_activity))
        .route("/companion/managed", get(managed_status))
        .route("/companion/squad", post(companion_squad))
        .route("/companion/managed/cancel", post(managed_cancel))
        .route("/companion/managed/profile", post(managed_profile))
        .route("/companion/automation", post(companion_automation))
        .route("/companion/sessions", get(companion_sessions).post(companion_select))
        .route("/companion/interrupt", post(companion_interrupt))
        .route("/companion/notice", post(companion_notice))
        .route("/session", post(open_session))
        .route("/session/:id", delete(close_session))
        .route("/session/:id/tasks", post(tasks::submit))
        .route("/session/:id/tasks/leased", post(tasks::submit_leased))
        .route("/session/:id/tasks/:task", get(tasks::status).delete(tasks::cancel))
        .route("/session/:id/tasks/:task/status", get(tasks::status_only))
        .route("/session/:id/view", post(view))
        .route("/session/:id/watch", get(watch))
        .route("/session/:id/feed/snapshot", get(session_feed_snapshot))
        .route("/session/:id/feed", get(session_feed))
        .route("/session/:id/listen", get(listen))
        .route("/session/:id/mouse", post(mouse))
        .route("/session/:id/type", post(type_keys))
        .route("/prompt", post(submit_prompt))
        .route("/audit", get(list_audit))
        .route("/mcp-audit", get(list_mcp_audit))
        .route("/mcp/discovery", post(mcp_discovery))
        .route("/mcp/trust", get(mcp_trusted).post(mcp_trust_decision))
        .route("/mcp/status", get(mcp_status))
        .route("/mcp/sources", get(mcp_sources))
        .route("/mcp/profiles", get(mcp_profiles).post(mcp_profile_edit))
        .route("/permissions/templates", get(permissions::list).post(permissions::save))
        .route("/continue/local-resume", post(continue_tasks::local_resume))
        .route("/continue/context", get(continue_tasks::current_context))
        .route("/continue/view", post(continue_tasks::view))
        .route("/continue/handoff", post(continue_tasks::handoff))
        .route("/continue/advice", post(continue_tasks::advice))
        .route("/continue/observations", post(continue_tasks::observations))
        .route("/continue/plan", post(continue_tasks::plan))
        .route("/continue/project", post(continue_tasks::project))
        .route("/continue/start", post(continue_tasks::start))
        .route("/continue/control", post(continue_tasks::control))
        .route("/coding/status", get(coding_tasks::status))
        .route("/acp/context", get(acp_machine::context))
        .route("/acp/prompt", post(acp_machine::prompt))
        .route("/permissions/context", get(permissions::context))
        .route("/permissions/preview", post(permissions::preview))
        .route("/permissions/reads", post(local_reads::read))
        .route("/permissions/actions", post(access_actions::run))
        .route("/permissions/allows", get(local_reads::list))
        .route("/permissions/cache", post(local_reads::invalidate))
        .route("/permissions/dream", post(permission_dream::run).get(permission_dream::history))
        .route("/mcp/servers", get(mcp_servers).post(mcp_server_edit))
        .route("/session/:id/stream", post(session_stream))
        .route("/session/:id/inbox", get(session_inbox))
        .route("/session/:id/mcp", get(session_mcp))
        .route("/session/:id/mcp/call", post(mcp_call))
        .route("/session/:id/mcp/resources", post(mcp_resources::request))
        .route("/session/:id/mcp/prompts", post(mcp_prompts::request))
        .route("/session/:id/mcp/refresh", post(mcp_refresh))
        .layer(middleware::from_fn_with_state(state.clone(), managed_admission))
        .layer(Extension(CompanionLink(from_companion)))
        .with_state(state)
}

#[cfg(target_os = "linux")]
async fn workspace_task(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
    Json(body): Json<crate::cloud_workspace::Request>,
) -> Result<Json<crate::cloud_workspace::View>, ApiError> {
    if !link.0 || !body.valid() {
        return Err(ApiError::forbidden("Private scoped workspace request required"));
    }
    let unavailable = || ApiError::conflict("Cloud workspace lease unavailable or changed");
    let socket = state.cloud_workspace.as_deref().ok_or_else(unavailable)?;
    let reply: crate::cloud_workspace::View =
        crate::conductor_socket::private_json(socket, crate::cloud_workspace::CONDUCTOR_ROUTE, &body)
            .await.map_err(|_| unavailable())?;
    if !reply.matches(&body) { return Err(unavailable()); }
    Ok(Json(reply))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SquadNestRequest {
    session: Uuid,
    saved_set: Option<Uuid>,
}

async fn companion_squad(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
    Json(body): Json<SquadNestRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    use crate::squad_nest::Refusal;
    if !link.0 || state.managed_guest.is_some() {
        return Err(ApiError::forbidden("Private host companion required"));
    }
    tokio::task::spawn_blocking(move || {
        let refusal = |error| match error {
            Refusal::Unconfigured => ApiError {
                status: StatusCode::NOT_FOUND,
                message: "Squad nest is unconfigured".into(),
            },
            Refusal::Changed => ApiError::conflict("Squad companion set or session changed"),
            Refusal::Unavailable => ApiError::unavailable("Could not resolve the Squad forum"),
        };
        let forum_for = |id| {
            state.companions
                .get()
                .ok_or(Refusal::Unavailable)?
                .saved_forum(id)
                .map_err(|_| Refusal::Changed)
        };
        let saved_forum = body.saved_set.map(forum_for).transpose().map_err(refusal)?;
        let current = || {
            if state.companion_session().map(|selected| selected.id) != Some(body.session) {
                return Err(Refusal::Changed);
            }
            if let Some(id) = body.saved_set {
                if Some(forum_for(id)?.as_str()) != saved_forum.as_deref() {
                    return Err(Refusal::Changed);
                }
            }
            state.companions.get()
                .map(|runtime| runtime.squad_companions().map_err(|_| Refusal::Unavailable))
                .transpose()
        };
        let destination = crate::squad_nest::resolve(
            &crate::mcp::config_dir(),
            body.session,
            saved_forum.as_deref(),
            current,
        )
        .map_err(refusal)?;
        let mut reply = serde_json::json!({ "session": body.session, "destination": destination });
        if let Some(saved_set) = body.saved_set {
            reply["saved_set"] = serde_json::json!(saved_set);
        }
        Ok(Json(reply))
    })
    .await
    .map_err(|_| ApiError::internal("Squad resolver failed"))?
}

async fn companion_activity(State(state): State<Arc<AppState>>, Extension(link): Extension<CompanionLink>) -> Result<StatusCode, ApiError> {
    if !link.0 { return Err(ApiError::forbidden("Native companion required")); }
    if let Some(runtime) = state.companions.get() { let _ = runtime.observer().physical_input(); }
    Ok(StatusCode::NO_CONTENT)
}
async fn companion_manager_request(State(state): State<Arc<AppState>>, Extension(link): Extension<CompanionLink>, Json(body): Json<serde_json::Value>) -> Result<Json<serde_json::Value>, ApiError> {
    if !link.0 || state.managed_guest.is_some() { return Err(ApiError::forbidden("Native companion required")); }
    if state.desktop.backend_name() != "x11" { return Err(ApiError::not_implemented("Additional desktops require a Linux X11 host observer")); }
    tokio::task::spawn_blocking(move || {
        state.initialize_companions()?;
        let runtime = state.companions.get().ok_or_else(|| ApiError::unavailable("Companion manager unavailable"))?;
        let session = state.companion_session().map(|selected| selected.id);
        runtime.request(body, session).map(Json).map_err(|error| {
            ApiError::conflict(format!("Companion operation refused: {error:?}"))
        })
    }).await.map_err(|_| ApiError::internal("Companion operation failed"))?
}

async fn managed_status(State(state): State<Arc<AppState>>, Extension(link): Extension<CompanionLink>) -> Result<Json<serde_json::Value>, ApiError> {
    if !link.0 { return Err(ApiError::forbidden("Private companion control required")); }
    let guest = state.managed_guest.as_ref().ok_or_else(|| ApiError::conflict("Not a managed desktop"))?;
    state.managed_active();
    let lease = guest.read().map_err(|_| ApiError::conflict("Host control unavailable"))?;
    let epoch = lock(&state.automation).epoch();
    let profile_hash = lock(&state.sessions).get(&guest.session()).map(|s| crate::companion_sets::digest(&s.harness().agent.instructions));
    Ok(Json(serde_json::json!({"profile_hash":profile_hash,"version":1,"companion":lease.companion,"session":lease.session,"generation":lease.generation,"epoch":epoch,"resume_seq":lock(&state.automation).resume_seq()})))
}
async fn managed_profile(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
) -> Result<Json<serde_json::Value>, ApiError> {
    managed_cancel(State(state.clone()), Extension(link)).await?;
    let guest = state
        .managed_guest
        .as_ref()
        .ok_or_else(|| ApiError::conflict("Not a managed desktop"))?;
    let instructions = guest
        .instructions()
        .map_err(|_| ApiError::conflict("Invalid managed instructions"))?;
    lock(&state.sessions)
        .get_mut(&guest.session())
        .ok_or_else(ApiError::missing)?
        .set_instructions(instructions)
        .map_err(|_| ApiError::bad("Invalid managed instructions"))?;
    managed_status(State(state), Extension(link)).await
}
async fn managed_cancel(State(state): State<Arc<AppState>>, Extension(link): Extension<CompanionLink>) -> Result<StatusCode, ApiError> {
    if !link.0 { return Err(ApiError::forbidden("Private companion control required")); }
    let guest = state.managed_guest.as_ref().ok_or_else(|| ApiError::conflict("Not a managed desktop"))?;
    state.managed_active();
    lock(&state.automation).pause();
    state.tasks.close(guest.session());
    tokio::task::spawn_blocking(move || {
        lock_for(&state.injection, Duration::from_secs(1)).map(|_| ()).ok_or_else(|| ApiError::conflict("Desktop cancellation pending"))
    }).await.map_err(|_| ApiError::internal("Desktop cancellation failed"))??;
    Ok(StatusCode::NO_CONTENT)
}

async fn managed_admission(State(state): State<Arc<AppState>>, request: Request<Body>, next: Next) -> Response {
    if state.managed_guest.is_some() {
        let path = request.uri().path();
        let closes_session = request.method() == axum::http::Method::DELETE
            && path.strip_prefix("/session/").is_some_and(|id| !id.contains('/'));
        if path == "/session" || closes_session
            || path == "/companion/sessions" && request.method() != axum::http::Method::GET {
            return (StatusCode::FORBIDDEN, "Managed desktop has one fixed session").into_response();
        }
        let read_only = request.method() == axum::http::Method::GET
            || path.ends_with("/view") || path.starts_with("/companion/");
        if !state.managed_active() && !read_only {
            return (StatusCode::CONFLICT, "Host control is paused or unavailable").into_response();
        }
    }
    next.run(request).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpDiscoveryRequest {
    profile: Option<String>,
    project_path: Option<String>,
    source_id: Option<String>,
}

async fn mcp_discovery(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
    Json(body): Json<McpDiscoveryRequest>,
) -> Result<Json<mcp::trust::Preview>, ApiError> {
    if !link.0 {
        return Err(ApiError::forbidden(
            "MCP trust requires the local companion socket",
        ));
    }
    if body.profile.as_ref().is_some_and(|s| s.len() > 512)
        || body.project_path.as_ref().is_some_and(|s| s.len() > 4096)
        || body.source_id.as_ref().is_some_and(|s| s.len() > 64)
    {
        return Err(ApiError::bad("MCP selection too long"));
    }
    tokio::task::spawn_blocking(move || {
        let review = mcp::trust::inspect_source(
            &state.mcp_dir,
            body.profile.as_deref(),
            body.project_path.as_deref(),
            body.source_id.as_deref(),
        )
        .map_err(ApiError::from_mcp)?;
        let mut trust = lock(&state.mcp_trust);
        trust.sync(&state.mcp_dir).map_err(ApiError::from_mcp)?;
        let preview = trust.stage(review).map_err(ApiError::from_mcp)?;
        lock(&state.automation).pause();
        Ok(Json(preview))
    })
    .await
    .map_err(|_| ApiError::internal("MCP discovery task failed"))?
}

/// Diagnostics must never register a companion heartbeat or mutate the gate.
async fn mcp_status(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !link.0 { return Err(ApiError::forbidden("MCP status requires the local companion socket")); }
    Ok(Json(serde_json::json!({"session": state.companion_session()})))
}

async fn mcp_servers(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !link.0 {
        return Err(ApiError::forbidden(
            "MCP servers require the local companion socket",
        ));
    }
    tokio::task::spawn_blocking(move || {
        mcp::servers::list(&state.mcp_dir)
            .map(Json)
            .map_err(ApiError::from_mcp)
    })
    .await
    .map_err(|_| ApiError::internal("Server read failed"))?
}
async fn mcp_server_edit(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
    Json(edit): Json<mcp::servers::Edit>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !link.0 {
        return Err(ApiError::forbidden(
            "MCP servers require the local companion socket",
        ));
    }
    tokio::task::spawn_blocking(move || {
        mcp::servers::edit(&state.mcp_dir, &mut lock(&state.mcp_trust), edit)
            .map(Json)
            .map_err(|e| ApiError::conflict(e.to_string()))
    })
    .await
    .map_err(|_| ApiError::internal("Server save failed"))?
}

async fn mcp_profiles(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
) -> Result<Json<mcp::profiles::Snapshot>, ApiError> {
    if !link.0 {
        return Err(ApiError::forbidden(
            "MCP profiles require the local companion socket",
        ));
    }
    tokio::task::spawn_blocking(move || {
        mcp::profiles::list(&state.mcp_dir)
            .map(Json)
            .map_err(ApiError::from_mcp)
    })
    .await
    .map_err(|_| ApiError::internal("Profile read failed"))?
}
async fn mcp_profile_edit(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
    Json(edit): Json<mcp::profiles::Edit>,
) -> Result<Json<mcp::profiles::Snapshot>, ApiError> {
    if !link.0 {
        return Err(ApiError::forbidden(
            "MCP profiles require the local companion socket",
        ));
    }
    tokio::task::spawn_blocking(move || {
        mcp::profiles::edit(&state.mcp_dir, &mut lock(&state.mcp_trust), edit)
            .map(Json)
            .map_err(|e| ApiError::conflict(e.to_string()))
    })
    .await
    .map_err(|_| ApiError::internal("Profile save failed"))?
}

async fn mcp_sources(
    Extension(link): Extension<CompanionLink>,
) -> Result<Json<Vec<mcp::sources::Location>>, ApiError> {
    if !link.0 {
        return Err(ApiError::forbidden(
            "MCP sources require the local companion socket",
        ));
    }
    tokio::task::spawn_blocking(|| Json(mcp::sources::list()))
        .await
        .map_err(|_| ApiError::internal("MCP source lookup failed"))
}
async fn sync_mcp_trust(state: &Arc<AppState>) -> Result<(), ApiError> {
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || {
        lock(&state.mcp_trust)
            .sync(&state.mcp_dir)
            .map_err(ApiError::from_mcp)
    })
    .await
    .map_err(|_| ApiError::internal("MCP trust load failed"))?
}

async fn mcp_trusted(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
) -> Result<Json<Vec<mcp::trust::TrustedProfile>>, ApiError> {
    if !link.0 {
        return Err(ApiError::forbidden(
            "MCP trust requires the local companion socket",
        ));
    }
    sync_mcp_trust(&state).await?;
    Ok(Json(lock(&state.mcp_trust).list()))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum McpTrustDecision {
    Approve { review_id: Uuid },
    Cancel { review_id: Uuid },
    Revoke { profile: String },
}
async fn mcp_trust_decision(
    State(state): State<Arc<AppState>>,
    Extension(link): Extension<CompanionLink>,
    Json(body): Json<McpTrustDecision>,
) -> Result<StatusCode, ApiError> {
    if !link.0 {
        return Err(ApiError::forbidden(
            "MCP trust requires the local companion socket",
        ));
    }
    tokio::task::spawn_blocking(move || {
        lock(&state.mcp_trust)
            .sync(&state.mcp_dir)
            .map_err(ApiError::from_mcp)?;
        let (profile, decision) = match body {
            McpTrustDecision::Approve { review_id } => (
                lock(&state.mcp_trust).approve(review_id).map_err(|_| {
                    ApiError::conflict("MCP review expired, changed, or unavailable; review again")
                })?,
                "approve",
            ),
            McpTrustDecision::Cancel { review_id } => {
                lock(&state.mcp_trust).cancel(review_id);
                (String::new(), "cancel")
            }
            McpTrustDecision::Revoke { profile } => {
                if profile.len() > 512 {
                    return Err(ApiError::bad("MCP profile too long"));
                }
                lock(&state.mcp_trust)
                    .revoke(&profile)
                    .map_err(ApiError::from_mcp)?;
                (profile, "revoke")
            }
        };
        lock(&state.mcp_audit).record(McpAuditRow {
            server: profile,
            tool: "@trust".into(),
            decision: decision.into(),
            outcome: "ok".into(),
        });
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(|_| ApiError::internal("MCP trust task failed"))?
}

/// Reports implementation support without capturing a screen, opening audio,
/// attaching MCP servers, or changing the automation gate.
async fn capabilities(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let mut value = crate::capabilities::describe(state.desktop.backend_name());
    let (available, entries) = match &state.host_bridge {
        Some(bridge) => match bridge.catalog().await {
            Ok(entries) => (true, entries),
            Err(()) => (false, Vec::new()),
        },
        None => (false, Vec::new()),
    };
    value["host"] = serde_json::json!({"configured":state.host_bridge.is_some(),"available":available,"capabilities":entries,"catalog":"/host/capabilities","mcp":"/host/mcp","authorization_granted":false});
    Json(value)
}

/// `tcp` is the opt-in loopback listener. `None` does not bind a port.
/// The control API is always on `control.sock`. The companion socket stays
/// a separate listener and is the only one that can lift a user pause.
pub async fn serve(tcp: Option<SocketAddr>, state: Arc<AppState>) -> std::io::Result<()> {
    serve_until(tcp, state, std::future::pending()).await
}

/// Run the normal coordinated shutdown when a managed dependency fails.
pub async fn serve_until(
    tcp: Option<SocketAddr>,
    state: Arc<AppState>,
    dependency: impl std::future::Future<Output = std::io::Result<()>> + Send + 'static,
) -> std::io::Result<()> {
    #[cfg(windows)]
    if tcp.is_some() { return Err(std::io::Error::other("native Windows uses protected pipes; TCP is unavailable")); }
    let remote_bot = remote_bot::configured().map_err(std::io::Error::other)?;
    let runtime = crate::companion_sock::runtime_dir()?;
    crate::companion_sock::prepare_dir(&runtime)?;
    let companion_path = crate::companion_sock::socket_file(&runtime);
    let control_path = crate::companion_sock::control_socket_file(&runtime);
    // Held until this function returns, including across the socket replace
    // below. A second process fails here and does not unlink the live socket.
    let _runtime_lock = crate::companion_sock::lock_runtime(&runtime)?;
    // A second process must not unlink a live socket and then fail the TCP
    // bind, leaving the running visor unreachable.
    #[cfg(unix)]
    if crate::companion_sock::unix_socket_listening(&companion_path)
        || crate::companion_sock::unix_socket_listening(&control_path)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "visor already running",
        ));
    }
    // Bind TCP before replacing a stale socket file. A failed port bind
    // leaves the previous sockets in place.
    let tcp_listener = match tcp {
        Some(addr) => Some(tokio::net::TcpListener::bind(addr).await?),
        None => None,
    };
    let companion_listener = crate::companion_sock::bind(&runtime).await?;
    let control_listener = crate::companion_sock::bind_control(&runtime).await?;
    let token = if tcp_listener.is_some() {
        Some(crate::companion_sock::write_api_token(&runtime)?)
    } else {
        crate::companion_sock::remove_api_token(&runtime)?;
        None
    };
    println!("control socket {}", control_path.display());
    println!("companion socket {}", companion_path.display());
    if let Some(listener) = tcp_listener.as_ref() {
        println!("listening {}", listener.local_addr()?);
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());
    spawn_companion_watch(Arc::clone(&state));
    // Older builds wrote this name under the config dir. It is not a credential.
    let _ = tokio::fs::remove_file(state.mcp_dir.join("companion.token")).await;
    // One stop flag for every listener. The first one to finish cancels the
    // rest, then close_all runs, then the others have the shutdown deadline.
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let companion_app = socket_companion_router(Arc::clone(&state));
    let companion_stop = cancel_rx.clone();
    let companion = tokio::spawn(async move {
        crate::companion_sock::accept_loop(
            companion_listener,
            companion_app,
            "companion",
            companion_stop,
        )
        .await
    });
    let control_app = control_router(Arc::clone(&state));
    let control_stop = cancel_rx.clone();
    let control = tokio::spawn(async move {
        crate::companion_sock::accept_loop(control_listener, control_app, "control", control_stop)
            .await
    });
    let mut jobs = vec![companion, control];
    if let Some(client) = remote_bot {
        if state.host_bridge.is_some() {
            jobs.push(tokio::spawn(coding_tasks::run(Arc::clone(&state), cancel_rx.clone())));
        }
        jobs.push(tokio::spawn(remote_bot::run(client, Arc::clone(&state), cancel_rx.clone())));
    }
    if let (Some(listener), Some(token)) = (tcp_listener, token) {
        let app = tcp_router(Arc::clone(&state), token);
        let mut tcp_stop = cancel_rx.clone();
        jobs.push(tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = tcp_stop.wait_for(|stop| *stop).await;
                })
                .await
        }));
    }
    let mut signal_stop = cancel_rx;
    jobs.push(tokio::spawn(async move {
        tokio::select! {
            result = dependency => result,
            _ = shutdown_signal() => Ok(()),
            _ = signal_stop.wait_for(|stop| *stop) => Ok(()),
        }
    }));
    when_first_stops(&state, jobs, cancel_tx).await
}

/// The first listener to finish or fail cancels the others. `close_all` then
/// cancels injection, releases held input, and clears sessions. Listeners and
/// browser teardown share [`automation::SHUTDOWN_DEADLINE`].
async fn when_first_stops(
    state: &AppState,
    jobs: Vec<tokio::task::JoinHandle<std::io::Result<()>>>,
    cancel: tokio::sync::watch::Sender<bool>,
) -> std::io::Result<()> {
    let (first, rest) = wait_first(jobs).await;
    let _ = cancel.send(true);
    state.close_all();
    let remaining_listeners = async move {
        for job in rest {
            let _ = job.await;
        }
    };
    let browser_teardown = async {
        #[cfg(target_os = "linux")]
        if let Some(browser) = &state.cloud_browser {
            let _ = browser.close().await;
        }
    };
    let outcome = wait_bounded(automation::SHUTDOWN_DEADLINE, async {
        tokio::join!(remaining_listeners, browser_teardown);
    })
    .await;
    match outcome {
        ShutdownWait::Finished(()) => first,
        ShutdownWait::Deadline => {
            // A desktop call stuck in one request never reaches the injection
            // lock. The X server drops this client's grabs when the process
            // exits. ReleaseGuard has already had the injection-wait budget.
            eprintln!(
                "hypermesh-visor: shutdown exceeded {}s; exiting",
                automation::SHUTDOWN_DEADLINE.as_secs()
            );
            std::process::exit(i32::from(first.is_err()));
        }
    }
}

fn wait_first(
    jobs: Vec<tokio::task::JoinHandle<std::io::Result<()>>>,
) -> impl std::future::Future<
    Output = (
        std::io::Result<()>,
        Vec<tokio::task::JoinHandle<std::io::Result<()>>>,
    ),
> {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    let mut slots: Vec<Option<tokio::task::JoinHandle<std::io::Result<()>>>> =
        jobs.into_iter().map(Some).collect();
    std::future::poll_fn(move |cx: &mut Context<'_>| {
        let mut ready = None;
        for (index, slot) in slots.iter_mut().enumerate() {
            let Some(job) = slot.as_mut() else {
                continue;
            };
            if let Poll::Ready(result) = Pin::new(job).poll(cx) {
                ready = Some((index, result));
                break;
            }
        }
        let Some((index, result)) = ready else {
            return if slots.iter().all(|slot| slot.is_none()) {
                Poll::Ready((Ok(()), Vec::new()))
            } else {
                Poll::Pending
            };
        };
        slots[index] = None;
        let rest = slots.iter_mut().filter_map(|slot| slot.take()).collect();
        let mapped = match result {
            Ok(result) => result,
            Err(err) => Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                err.to_string(),
            )),
        };
        Poll::Ready((mapped, rest))
    })
}

enum ShutdownWait<T> {
    Finished(T),
    Deadline,
}

async fn wait_bounded<F, T>(deadline: Duration, future: F) -> ShutdownWait<T>
where
    F: std::future::Future<Output = T>,
{
    match tokio::time::timeout(deadline, future).await {
        Ok(value) => ShutdownWait::Finished(value),
        Err(_) => ShutdownWait::Deadline,
    }
}

#[cfg(unix)]
async fn shutdown_signal() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("terminate signal");
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .expect("interrupt signal");
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
}

#[derive(Deserialize)]
struct OpenRequest {
    purpose: String,
    recipes: Vec<Recipe>,
    agent: Agent,
    skills: Vec<Skill>,
    #[serde(default)]
    secrets: Vec<SecretRequest>,
    /// Optional MCP profile name. When omitted, the active profile is used
    /// if mcp.json exists; missing config attaches nothing.
    #[serde(default)]
    mcp_profile: Option<String>,
}

#[derive(Serialize)]
struct OpenedSession {
    id: Uuid,
    purpose: String,
    recipes: Vec<Recipe>,
    agent: Agent,
    skills: Vec<Skill>,
    mcp_profile: String,
    mcp_servers: Vec<String>,
}

#[derive(Serialize)]
struct SessionMcpBody {
    profile: String,
    servers: Vec<SessionMcpServer>,
    provenance: Vec<mcp::trust::Provenance>,
    trust_review: Option<Uuid>,
}

#[derive(Serialize)]
struct SessionMcpServer {
    refreshing: bool,
    routing_status: mcp::RoutingStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol: Option<mcp::NegotiatedProtocol>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_info: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_capabilities: Option<serde_json::Value>,
    name: String,
    transport: String,
    healthy: bool,
    tools: Vec<ToolInfo>,
}

#[derive(Deserialize)]
struct McpCallRequest {
    server: String,
    tool: String,
    /// `approve` or `deny`.
    decision: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

#[derive(Serialize)]
struct McpCallResponse {
    server: String,
    tool: String,
    decision: String,
    outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
}

async fn open_session(
    State(state): State<Arc<AppState>>,
    Json(req): Json<OpenRequest>,
) -> Result<(StatusCode, Json<OpenedSession>), ApiError> {
    let harness = Harness {
        purpose: req.purpose,
        recipes: req.recipes,
        agent: req.agent,
        skills: req.skills,
    };
    harness.validate().map_err(ApiError::from_harness)?;
    if req
        .secrets
        .iter()
        .any(|secret| secret.name.chars().count() > SESSION_TEXT_MAX)
    {
        return Err(ApiError::bad("secret name is too long"));
    }
    if req
        .mcp_profile
        .as_deref()
        .is_some_and(|profile| profile.chars().count() > SESSION_TEXT_MAX)
    {
        return Err(ApiError::bad("mcp profile is too long"));
    }
    let profile_name = req.mcp_profile.clone();
    let lookup_dir = state.mcp_dir.clone();
    let profile_name =
        tokio::task::spawn_blocking(
            move || match profile_name.filter(|s| !s.trim().is_empty()) {
                Some(name) => Ok(name.trim().to_string()),
                None => mcp::active_profile(&lookup_dir),
            },
        )
        .await
        .map_err(|_| ApiError::internal("MCP profile lookup failed"))?
        .map_err(ApiError::from_mcp)?;
    let snapshot_state = Arc::clone(&state);
    let profile = profile_name.clone();
    // Capture permitted configuration under the same gate used by profile edits.
    // No mutable profile file is read again after a slow vault fetch.
    let (resolution, grant_id) = tokio::task::spawn_blocking(move || {
        let mut trust = lock(&snapshot_state.mcp_trust);
        trust
            .sync(&snapshot_state.mcp_dir)
            .map_err(ApiError::from_mcp)?;
        if trust.is_revoked(&profile) {
            return Err(ApiError::forbidden(
                "MCP profile trust revoked; review again",
            ));
        }
        let (resolution, grant_id) = if let Some(grant) = trust.approved(&profile) {
            (grant.resolution, Some(grant.id))
        } else {
            (
                mcp::load_profile_resolution(&snapshot_state.mcp_dir, Some(&profile))
                    .map_err(ApiError::from_mcp)?,
                None,
            )
        };
        // Also observe edits by another daemon while the files were read.
        trust
            .sync(&snapshot_state.mcp_dir)
            .map_err(ApiError::from_mcp)?;
        if trust.is_revoked(&profile) || trust.approved(&profile).map(|g| g.id) != grant_id {
            return Err(ApiError::conflict(
                "MCP trust changed during profile lookup",
            ));
        }
        Ok((resolution, grant_id))
    })
    .await
    .map_err(|_| ApiError::internal("MCP profile snapshot failed"))??;
    let vault_dir = state.mcp_dir.clone();
    let mut secrets = req.secrets;
    let launch = mcp::take_launch(&mut secrets, grant_id.is_some() &&
        req.mcp_profile.as_deref() == Some(profile_name.as_str()), &resolution.servers)
        .map_err(ApiError::from_mcp)?;
    // Vault source mcp (role B) is a short-lived fetch; session tool attach (role A) follows.
    let vault = tokio::task::spawn_blocking(move || Vault::open(&secrets, vault_dir))
        .await
        .map_err(|_| ApiError::internal("vault open task failed"))?
        .map_err(ApiError::from_vault)?;
    sync_mcp_trust(&state).await?;
    {
        let trust = lock(&state.mcp_trust);
        if trust.is_revoked(&profile_name)
            || trust.approved(&profile_name).map(|g| g.id) != grant_id
        {
            return Err(ApiError::conflict(
                "MCP trust changed before attachment; open the session again",
            ));
        }
    }
    let mcp = tokio::task::spawn_blocking(move || {
        let mut bundle = mcp::attach_session(resolution.profile, resolution.servers, launch)?;
        bundle.provenance = resolution.provenance;
        bundle.trust_review = grant_id;
        Ok::<_, mcp::McpError>(bundle)
    })
    .await
    .map_err(|_| ApiError::internal("mcp attach task failed"))?
    .map_err(ApiError::from_mcp)?;
    let id = Uuid::new_v4();
    let opened = OpenedSession {
        id,
        purpose: harness.purpose.clone(),
        recipes: harness.recipes.clone(),
        agent: harness.agent.clone(),
        skills: harness.skills.clone(),
        mcp_profile: mcp.profile.clone(),
        mcp_servers: mcp.server_names(),
    };
    let finish_state = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let mut trust = lock(&finish_state.mcp_trust);
        trust
            .sync(&finish_state.mcp_dir)
            .map_err(ApiError::from_mcp)?;
        if trust.is_revoked(&profile_name)
            || trust.approved(&profile_name).map(|g| g.id) != grant_id
        {
            return Err(ApiError::conflict(
                "MCP trust changed during attachment; open the session again",
            ));
        }
        lock(&finish_state.sessions).insert(id, Session::create(id, harness, vault, mcp));
        Ok(())
    })
    .await
    .map_err(|_| ApiError::internal("MCP session publication failed"))??;
    spawn_mcp_watch(&state, id);
    Ok((StatusCode::CREATED, Json(opened)))
}

async fn session_mcp(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionMcpBody>, ApiError> {
    let id = parse_id(&id)?;
    let sessions = lock(&state.sessions);
    let session = sessions.get(&id).ok_or_else(ApiError::missing)?;
    let servers = session
        .mcp()
        .servers
        .iter()
        .map(|server| {
            let routing_status = server.routing_status();
            SessionMcpServer {
                refreshing: server.refreshing,
                routing_status,
                protocol: server.negotiated.clone(),
                server_info: server.negotiated.as_ref().and_then(|protocol| protocol.server_info.clone()),
                server_capabilities: server.negotiated.as_ref().map(|protocol| protocol.server_capabilities.clone()),
                name: server.name.clone(),
                transport: server.transport.clone(),
                healthy: routing_status.is_healthy(),
                tools: server.tools.clone(),
            }
        })
        .collect();
    Ok(Json(SessionMcpBody {
        profile: session.mcp().profile.clone(),
        provenance: session.mcp().provenance.clone(),
        trust_review: session.mcp().trust_review,
        servers,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpRefreshRequest {
    server: String,
    action: McpRefreshAction,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum McpRefreshAction {
    Refresh,
    Reconnect,
}

// One coalescing worker per session. Only catalog reads are automatic.
fn spawn_mcp_watch(state: &Arc<AppState>, id: Uuid) {
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let Some(state) = weak.upgrade() else {
                break;
            };
            let names = {
                let sessions = lock(&state.sessions);
                let Some(session) = sessions.get(&id) else {
                    break;
                };
                session
                    .mcp()
                    .servers
                    .iter()
                    .filter(|s| s.needs_refresh())
                    .map(|s| s.name.clone())
                    .collect::<Vec<_>>()
            };
            for name in names {
                let state = Arc::clone(&state);
                let _ = tokio::task::spawn_blocking(move || {
                    let server = {
                        let mut sessions = lock(&state.sessions);
                        sessions
                            .get_mut(&id)
                            .and_then(|s| s.mcp_mut().take_for_refresh(&name).ok())
                    };
                    let Some(mut server) = server else {
                        return;
                    };
                    let result = server.refresh(false);
                    {
                        let mut sessions = lock(&state.sessions);
                        if let Some(session) = sessions.get_mut(&id) {
                            session.mcp_mut().restore_after_refresh(server);
                        }
                        // Otherwise drop the server outside the session mutex below.
                    }
                    lock(&state.mcp_audit).record(McpAuditRow {
                        server: name,
                        tool: "@subscription_refresh".into(),
                        decision: "approve".into(),
                        outcome: if result.is_ok() { "ok" } else { "failed" }.into(),
                    });
                })
                .await;
            }
        }
    });
}

async fn mcp_refresh(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<McpRefreshRequest>,
) -> Result<StatusCode, ApiError> {
    let id = parse_id(&id)?;
    let name = body.server.trim().to_string();
    if name.is_empty() || name.len() > 512 {
        return Err(ApiError::bad("server must contain 1 to 512 bytes"));
    }
    let reconnect = matches!(body.action, McpRefreshAction::Reconnect);
    tokio::task::spawn_blocking(move || {
        let mut server = {
            let mut sessions = lock(&state.sessions);
            let session = sessions.get_mut(&id).ok_or_else(ApiError::missing)?;
            if session
                .mcp()
                .servers
                .iter()
                .any(|s| s.name == name && s.refreshing)
            {
                return Err(ApiError::conflict("MCP server refresh in progress"));
            }
            session
                .mcp_mut()
                .take_for_refresh(&name)
                .map_err(ApiError::from_mcp)?
        };
        // No session/global mutex is held during process or network I/O.
        let result = server.refresh(reconnect);
        {
            let mut sessions = lock(&state.sessions);
            // If closed during I/O, dropping the owned server terminates its child.
            let session = sessions.get_mut(&id).ok_or_else(ApiError::missing)?;
            session.mcp_mut().restore_after_refresh(server);
        }
        lock(&state.mcp_audit).record(McpAuditRow {
            server: name,
            tool: if reconnect { "@reconnect" } else { "@refresh" }.into(),
            decision: "approve".into(),
            outcome: if result.is_ok() { "ok" } else { "failed" }.into(),
        });
        result.map_err(ApiError::from_mcp)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(|_| ApiError::internal("MCP refresh task failed"))?
}

async fn mcp_call(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<McpCallRequest>,
) -> Result<Json<McpCallResponse>, ApiError> {
    let id = parse_id(&id)?;
    let decision = body.decision.trim().to_ascii_lowercase();
    if decision != "approve" && decision != "deny" {
        return Err(ApiError::bad("decision must be approve or deny"));
    }
    let server = body.server.trim().to_string();
    let tool = body.tool.trim().to_string();
    if server.is_empty() || tool.is_empty() {
        return Err(ApiError::bad("server and tool are required"));
    }

    if decision == "deny" {
        lock(&state.mcp_audit).record(McpAuditRow {
            server: server.clone(),
            tool: tool.clone(),
            decision: "deny".into(),
            outcome: "denied".into(),
        });
        state.note(id, "mcp", &format!("{server} {tool} deny"));
        return Ok(Json(McpCallResponse {
            server,
            tool,
            decision: "deny".into(),
            outcome: "denied".into(),
            result: None,
        }));
    }

    // Approve path: call the tool. Arguments are not written to the audit row.
    let arguments = body.arguments;
    let call_state = Arc::clone(&state);
    let call_server = server.clone();
    let call_tool = tool.clone();
    let call_result = tokio::task::spawn_blocking(move || {
        let mut attached = {
            let mut sessions = lock(&call_state.sessions);
            let session = sessions.get_mut(&id).ok_or_else(ApiError::missing)?;
            let target = session.mcp().servers.iter().find(|s| s.name == call_server)
                .ok_or_else(|| ApiError::bad("MCP server not attached"))?;
            if target.refreshing {
                return Err(ApiError::conflict("MCP server operation in progress"));
            }
            if !target.tools.iter().any(|t| t.name == call_tool) {
                return Err(ApiError::bad("MCP tool is not advertised"));
            }
            session.mcp_mut().take_for_refresh(&call_server).map_err(ApiError::from_mcp)?
        };
        // The placeholder serializes operations on this attachment. Other sessions
        // and session close remain available while the remote server is working.
        let result = attached.call_tool(&call_tool, arguments);
        // A dispatched operation must be audited even if its client disconnected
        // or its owning session closed before the remote response arrived.
        lock(&call_state.mcp_audit).record(McpAuditRow {
            server: call_server.clone(),
            tool: call_tool.clone(),
            decision: "approve".into(),
            outcome: if result.is_ok() { "ok" } else { "failed" }.into(),
        });
        call_state.note(id, "mcp", &format!("{call_server} {call_tool} approve"));
        {
            let mut sessions = lock(&call_state.sessions);
            let session = sessions.get_mut(&id).ok_or_else(ApiError::missing)?;
            session.mcp_mut().restore_after_refresh(attached);
        }
        Ok(result)
    }).await.map_err(|_| ApiError::internal("MCP call task failed"))??;
    match call_result {
        Ok(result) => {
            Ok(Json(McpCallResponse {
                server,
                tool,
                decision: "approve".into(),
                outcome: "ok".into(),
                result: Some(result),
            }))
        }
        Err(err) => {
            Err(ApiError::from_mcp(err))
        }
    }
}

async fn list_mcp_audit(State(state): State<Arc<AppState>>) -> Json<Vec<McpAuditRow>> {
    Json(lock(&state.mcp_audit).rows().to_vec())
}

fn clip_text(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

/// Hot path for the companion poll. Session choice, the focus cache, and the
/// bindings cache are in memory. Focus is probed only when a session is open,
/// and `mcp-bindings.json` is stat'ed at most about once a second.
/// A poll on the companion socket marks the companion present. A TCP poll does not.
async fn companion(
    State(state): State<Arc<AppState>>,
    Extension(CompanionLink(from_companion)): Extension<CompanionLink>,
    headers: HeaderMap,
) -> Json<CompanionBody> {
    if from_companion {
        if let Some(runtime) = state.companions.get() {
            let available = headers.get("x-hypermesh-keyboard").and_then(|v| v.to_str().ok()) == Some("1");
            let _ = runtime.observer().poll(available);
        }
        // Level-triggered. A missing keyboard pauses a live gate before this
        // poll is stored, so the heartbeat cannot keep that stretch running.
        if headers
            .get("x-hypermesh-keyboard")
            .and_then(|value| value.to_str().ok())
            == Some("0")
        {
            lock(&state.automation).set_keyboard_interrupt(false);
        }
        lock(&state.automation).note_poll(Instant::now(), state.companion_poll_timeout);
    } else {
        lock(&state.automation).watchdog(Instant::now(), state.companion_poll_timeout);
    }
    let session = state.companion_session();
    let (epoch, phase, resume_seq, injecting, inject_seq, last_settled_seq, drive, notice, interrupt) = {
        let gate = lock(&state.automation);
        let resume_seq = gate.resume_seq();
        let injecting = gate.injecting();
        let inject_seq = gate.inject_seq();
        let last_settled_seq = gate.last_settled_seq();
        let interrupt = if gate.keyboard_interrupt() {
            None
        } else {
            Some(automation::KEYBOARD_INTERRUPT)
        };
        let drive = gate.drive().map(|drive| DriveBody {
            kind: drive.kind.as_str(),
            x: drive.x,
            y: drive.y,
            from_x: drive.from_x,
            from_y: drive.from_y,
            clickable: drive.clickable,
            distance_px: drive.distance_px,
            elapsed_ms: drive.elapsed_ms,
            at_ms: drive.at_ms,
            pointer_known: drive.pointer_known,
            resume_seq: drive.resume_seq,
            inject_seq: drive.inject_seq,
        });
        (
            gate.epoch(),
            gate.phase().as_str(),
            resume_seq,
            injecting,
            inject_seq,
            last_settled_seq,
            drive,
            gate.notice().as_str(),
            interrupt,
        )
    };
    Json(CompanionBody {
        open: session.is_some(),
        instance: state.instance,
        backend: state.desktop.backend_name(),
        notice,
        interrupt,
        explicit_selection: lock(&state.selected_session).is_some(),
        automation: AutomationBody {
            epoch,
            phase,
            resume_seq,
            injecting,
            inject_seq,
            last_settled_seq,
            drive,
        },
        session,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionSelection { session: Uuid }

async fn companion_sessions(
    State(state): State<Arc<AppState>>,
    Extension(CompanionLink(companion)): Extension<CompanionLink>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !companion { return Err(ApiError::forbidden("session selection requires the local companion socket")); }
    let sessions = lock(&state.sessions);
    let mut entries: Vec<_> = sessions.values().map(|session| (session.id(), clip_text(session.purpose(), 160))).collect();
    entries.sort_by_key(|entry| entry.0);
    let omitted = entries.len().saturating_sub(128);
    entries.truncate(128);
    Ok(Json(serde_json::json!({"sessions":entries.into_iter().map(|(id,purpose)| serde_json::json!({"id":id,"purpose":purpose})).collect::<Vec<_>>(),"omitted":omitted})))
}
async fn companion_select(
    State(state): State<Arc<AppState>>,
    Extension(CompanionLink(companion)): Extension<CompanionLink>,
    Json(body): Json<SessionSelection>,
) -> Result<StatusCode, ApiError> {
    if !companion { return Err(ApiError::forbidden("session selection requires the local companion socket")); }
    state.select_companion_session(body.session)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct AutomationRequest {
    action: String,
    #[serde(default)]
    expected_session: Option<Uuid>,
    #[serde(default)]
    expected_epoch: Option<u64>,
}

/// `start`, `pause`, `resume`, or `stop`. `start` and `stop` are the seam for
/// a runner that is not the mouse and type verbs. `start` needs an open session.
///
/// Once the gate is paused, `resume`, `start`, and `stop` are accepted only on
/// the companion socket. The loopback route refuses them.
async fn companion_automation(
    State(state): State<Arc<AppState>>,
    Extension(CompanionLink(companion)): Extension<CompanionLink>,
    Json(body): Json<AutomationRequest>,
) -> Result<StatusCode, ApiError> {
    let action = Control::parse(&body.action)
        .ok_or_else(|| ApiError::bad("action must be start, pause, resume, or stop"))?;
    state.control_automation_at(action, companion, body.expected_session, body.expected_epoch)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct InterruptRequest {
    available: bool,
}

/// The companion reports that X11 cannot see key presses. Only the companion
/// socket may set this, and only to unavailable.
async fn companion_interrupt(
    State(state): State<Arc<AppState>>,
    Extension(CompanionLink(companion)): Extension<CompanionLink>,
    Json(body): Json<InterruptRequest>,
) -> Result<StatusCode, ApiError> {
    if !companion {
        return Err(ApiError::forbidden(
            "only the companion can report a missing keyboard interrupt",
        ));
    }
    if body.available {
        return Err(ApiError::bad("keyboard interrupt cannot be re-enabled"));
    }
    lock(&state.automation).set_keyboard_interrupt(false);
    if let Some(runtime) = state.companions.get() { let _ = runtime.observer().poll(false); }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct NoticeRequest {
    notice: String,
}

/// `upgrading` or `clear`. Nothing in this process publishes an update by itself.
async fn companion_notice(
    State(state): State<Arc<AppState>>,
    Json(body): Json<NoticeRequest>,
) -> Result<StatusCode, ApiError> {
    let notice = Notice::parse(&body.notice)
        .ok_or_else(|| ApiError::bad("notice must be upgrading or clear"))?;
    lock(&state.automation).set_notice(notice);
    Ok(StatusCode::NO_CONTENT)
}

async fn close_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let id = parse_id(&id)?;
    if lock(&state.sessions).remove(&id).is_none() {
        return Err(ApiError::missing());
    }
    state.tasks.close(id);
    #[cfg(unix)]
    state.terminal_tasks.close(id);
    #[cfg(target_os = "linux")]
    lock(&state.plugins).close(id);
    lock(&state.frames).remove(&id);
    lock(&state.automation).note_session_closed(id);
    let state2 = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let _injection = lock(&state2.injection);
        lock(&state2.automation).finish_closed_session(id);
    })
    .await
    .map_err(|_| ApiError::internal("desktop task failed"))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn view(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    if !state.mark_verb(id, Verb::View) {
        return Err(ApiError::missing());
    }
    let desktop = state.desktop.for_session(id).unwrap_or_else(|| Arc::clone(&state.desktop));
    let (frame, focus) = tokio::task::spawn_blocking(move || {
        let frame = desktop.view()?;
        let focus = desktop.focused_app().ok().flatten();
        Ok::<_, DesktopError>((frame, focus))
    })
    .await
    .map_err(|_| ApiError::internal("desktop task failed"))?
    .map_err(ApiError::from_desktop)?;
    if !state.has_session(id) {
        return Err(ApiError::missing());
    }
    if let Some(label) = focus.as_ref().and_then(focus_label) {
        state.note_focus(id, &label);
    }
    state.remember_frame(id, frame.mime.clone(), frame.bytes.clone());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, frame.mime)
        .body(Body::from(frame.bytes))
        .map_err(|_| ApiError::internal("response"))
}

async fn watch(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<WatchQuery>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    if !state.mark_verb(id, Verb::Watch) {
        return Err(ApiError::missing());
    }
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let mode = query.mode;
    tokio::spawn(watch_loop(state, id, mode, tx));
    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .map_err(|_| ApiError::internal("response"))
}

async fn watch_loop(
    state: Arc<AppState>,
    id: Uuid,
    mode: WatchMode,
    tx: tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
) {
    let mut seq = 0u64;
    let mut last: Option<u64> = None;
    loop {
        if !state.has_session(id) {
            let _ = tx
                .send(Ok(sse_json(serde_json::json!({
                    "kind": "error",
                    "error": "session closed"
                }))))
                .await;
            break;
        }
        let desktop = state.desktop.for_session(id).unwrap_or_else(|| Arc::clone(&state.desktop));
        let viewed = tokio::task::spawn_blocking(move || {
            let frame = desktop.view()?;
            let focus = desktop.focused_app().ok().flatten();
            Ok::<_, DesktopError>((frame, focus))
        })
        .await;
        let (frame, focus) = match viewed {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                let _ = tx
                    .send(Ok(sse_json(serde_json::json!({
                        "kind": "error",
                        "error": err.to_string()
                    }))))
                    .await;
                break;
            }
            Err(_) => {
                let _ = tx
                    .send(Ok(sse_json(serde_json::json!({
                        "kind": "error",
                        "error": "desktop task failed"
                    }))))
                    .await;
                break;
            }
        };
        if !state.has_session(id) {
            let _ = tx
                .send(Ok(sse_json(serde_json::json!({
                    "kind": "error",
                    "error": "session closed"
                }))))
                .await;
            break;
        }
        if let Some(label) = focus.as_ref().and_then(focus_label) {
            state.note_focus(id, &label);
        }
        let digest = hash_frame(&frame.bytes);
        if last != Some(digest) {
            state.remember_frame(id, frame.mime.clone(), frame.bytes.clone());
            seq += 1;
            let payload = match mode {
                WatchMode::Notice => serde_json::json!({
                    "kind": "notice",
                    "changed": true,
                    "seq": seq
                }),
                WatchMode::Frames => serde_json::json!({
                    "kind": "frame",
                    "changed": true,
                    "seq": seq,
                    "mime": frame.mime,
                    "png_base64": base64::engine::general_purpose::STANDARD.encode(&frame.bytes)
                }),
            };
            if tx.send(Ok(sse_json(payload))).await.is_err() {
                break;
            }
            last = Some(digest);
        }
        tokio::time::sleep(state.watch_poll).await;
    }
}

async fn listen(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    if !state.mark_verb(id, Verb::Listen) {
        return Err(ApiError::missing());
    }
    let desktop = state.desktop.for_session(id).unwrap_or_else(|| Arc::clone(&state.desktop));
    let reader = tokio::task::spawn_blocking(move || desktop.open_audio())
        .await
        .map_err(|_| ApiError::internal("desktop task failed"))?
        .map_err(ApiError::from_desktop)?;
    if !state.has_session(id) {
        return Err(ApiError::missing());
    }
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let watch_state = Arc::clone(&state);
    tokio::task::spawn_blocking(move || audio_loop(watch_state, id, reader, tx));
    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("x-audio-format", AUDIO_FORMAT)
        .body(body)
        .map_err(|_| ApiError::internal("response"))
}

fn audio_loop(
    state: Arc<AppState>,
    id: Uuid,
    mut reader: Box<dyn AudioRead>,
    tx: tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
) {
    loop {
        if !state.has_session(id) {
            break;
        }
        match reader.read_chunk() {
            Ok(Some(chunk)) => {
                if tx.blocking_send(Ok(Bytes::from(chunk))).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                let _ = tx.blocking_send(Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    err.to_string(),
                )));
                break;
            }
        }
    }
}

fn paused_after(sent: usize, unit: &str) -> ApiError {
    if sent == 0 {
        ApiError::conflict("automation paused")
    } else {
        ApiError::conflict(format!("automation paused after {sent} {unit}"))
    }
}

/// True when a pause or stop landed after the request captured `epoch`, or
/// the published phase is already paused. The word is the lock-free snapshot.
fn injection_cancelled(captured: u64, word: u64) -> bool {
    let (epoch, phase) = automation::unpack_snap(word);
    epoch != captured || phase == Phase::Paused
}

/// A mouse or type request that waited on the injection lock must not open a
/// new stretch when unwind left the gate `off` and the companion poll has
/// since expired. A first injection, with no trusted instant yet, is allowed.
fn stretch_ended(state: &AppState) -> bool {
    let gate = lock(&state.automation);
    gate.phase() == Phase::Off && gate.stale_reentry(Instant::now(), state.companion_poll_timeout)
}

fn gate_word(state: &AppState) -> u64 {
    state.managed_active();
    state.published.load(Ordering::SeqCst)
}

/// `Some` when the injection lock was free within `bound`. Shutdown keeps
/// going when the desktop call is still inside that lock.
fn lock_for<'a, T>(mutex: &'a Mutex<T>, bound: Duration) -> Option<std::sync::MutexGuard<'a, T>> {
    let start = Instant::now();
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(err)) => return Some(err.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if start.elapsed() >= bound {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn coords_on_root(width: u16, height: u16, op: &MouseOp) -> bool {
    let inside = |x: i32, y: i32| x >= 0 && y >= 0 && x < i32::from(width) && y < i32::from(height);
    match *op {
        MouseOp::Move { x, y, .. } | MouseOp::Click { x, y, .. } | MouseOp::Scroll { x, y, .. } => {
            inside(x, y)
        }
        MouseOp::Drag {
            x, y, to_x, to_y, ..
        } => inside(x, y) && inside(to_x, to_y),
    }
}

fn with_reached(op: &MouseOp, at: Option<(i32, i32)>) -> MouseOp {
    let Some((x, y)) = at else {
        return op.clone();
    };
    match *op {
        MouseOp::Move { clickable, .. } => MouseOp::Move { x, y, clickable },
        MouseOp::Scroll {
            delta_x, delta_y, ..
        } => MouseOp::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        },
        MouseOp::Click { button, .. } => MouseOp::Click { x, y, button },
        MouseOp::Drag {
            x: from_x,
            y: from_y,
            button,
            ..
        } => MouseOp::Drag {
            x: from_x,
            y: from_y,
            to_x: x,
            to_y: y,
            button,
        },
    }
}

/// Buttons and keys this request pressed and has not released.
enum Held {
    Button(Button),
    Key(u32),
}

/// Best-effort release of whatever this request pressed. Drop covers error,
/// cancel, panic, and a success that still has an unmatched down. A key or
/// button is not left down for a later request.
struct ReleaseGuard<'a> {
    desktop: &'a dyn Desktop,
    held: Vec<Held>,
    armed: bool,
}

impl<'a> ReleaseGuard<'a> {
    fn arm(desktop: &'a dyn Desktop) -> Self {
        Self {
            desktop,
            held: Vec::new(),
            armed: true,
        }
    }

    fn note_step(&mut self, step: PointerStep) {
        let PointerStep::Button { button, down } = step else {
            return;
        };
        if down {
            self.held.push(Held::Button(button));
            return;
        }
        if let Some(index) = self
            .held
            .iter()
            .rposition(|item| matches!(item, Held::Button(pressed) if *pressed == button))
        {
            self.held.remove(index);
        }
    }

    fn note_strokes(&mut self, strokes: &[Stroke]) {
        for stroke in strokes {
            if stroke.down {
                self.held.push(Held::Key(stroke.keysym));
                continue;
            }
            if let Some(index) = self
                .held
                .iter()
                .rposition(|item| matches!(item, Held::Key(key) if *key == stroke.keysym))
            {
                self.held.remove(index);
            }
        }
    }

    fn release(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        while let Some(item) = self.held.pop() {
            match item {
                Held::Button(button) => {
                    let _ = self.desktop.pointer_steps(&[PointerStep::Button {
                        button,
                        down: false,
                    }]);
                }
                Held::Key(keysym) => {
                    let _ = self.desktop.type_input(&[Stroke {
                        keysym,
                        down: false,
                    }]);
                }
            }
        }
    }
}

impl Drop for ReleaseGuard<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

/// A short drag is one desktop call. A longer one is pointer steps, and the
/// latch is checked between them. [`ReleaseGuard`] releases a button this
/// request pressed when a later step fails or the latch trips.
fn inject_mouse(
    desktop: &dyn Desktop,
    op: &MouseOp,
    cancelled: &dyn Fn() -> bool,
    release: &mut ReleaseGuard<'_>,
) -> Result<(), ApiError> {
    let mut steps: Box<dyn Iterator<Item = PointerStep>> = match *op {
        MouseOp::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        } => Box::new(
            crate::input::scroll_steps(x, y, delta_x, delta_y)
                .ok_or_else(|| ApiError::bad("scroll must contain 1 to 128 total ticks"))?
                .into_iter(),
        ),
        MouseOp::Drag {
            x,
            y,
            to_x,
            to_y,
            button,
        } => {
            let points = drag_point_count(x, y, to_x, to_y)
                .map_err(|_| ApiError::bad("drag is too long"))?;
            if points <= 1 {
                if cancelled() {
                    return Err(paused_after(0, "pointer steps"));
                }
                return inject_short_mouse(desktop, op, release);
            }
            Box::new(
                drag_steps(x, y, to_x, to_y, button)
                    .map_err(|_| ApiError::bad("drag is too long"))?,
            )
        }
        _ => {
            if cancelled() {
                return Err(paused_after(0, "pointer steps"));
            }
            return inject_short_mouse(desktop, op, release);
        }
    };
    let mut pipe = desktop.open_pointer().map_err(ApiError::from_desktop)?;
    let mut done = 0usize;
    loop {
        if cancelled() {
            return Err(paused_after(done, "pointer steps"));
        }
        let batch: Vec<PointerStep> = steps.by_ref().take(POINTER_BATCH).collect();
        if batch.is_empty() {
            break;
        }
        for step in &batch {
            if matches!(step, PointerStep::Button { down: true, .. }) {
                release.note_step(*step);
            }
        }
        pipe.send(&batch).map_err(ApiError::from_desktop)?;
        for step in batch {
            if matches!(step, PointerStep::Button { down: false, .. }) {
                release.note_step(step);
            }
            done += 1;
        }
    }
    Ok(())
}

/// Click and a one-step drag press a button inside `mouse`. Note the down
/// before that call so a failure still releases it.
fn inject_short_mouse(
    desktop: &dyn Desktop,
    op: &MouseOp,
    release: &mut ReleaseGuard<'_>,
) -> Result<(), ApiError> {
    let button = match *op {
        MouseOp::Click { button, .. } | MouseOp::Drag { button, .. } => Some(button),
        MouseOp::Move { .. } | MouseOp::Scroll { .. } => None,
    };
    if let Some(button) = button {
        release.note_step(PointerStep::Button { button, down: true });
    }
    desktop.mouse(op).map_err(ApiError::from_desktop)?;
    if let Some(button) = button {
        release.note_step(PointerStep::Button {
            button,
            down: false,
        });
    }
    Ok(())
}

fn spawn_companion_watch(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            let slice = (state.companion_poll_timeout / 4)
                .clamp(Duration::from_millis(10), Duration::from_millis(250));
            tokio::time::sleep(slice).await;
            state.managed_active();
            lock(&state.automation).watchdog(Instant::now(), state.companion_poll_timeout);
        }
    });
}

struct InjectGuard<'a> {
    gate: &'a Mutex<automation::Gate>,
}

impl<'a> InjectGuard<'a> {
    fn arm(state: &'a AppState, session: Uuid, epoch: u64, consent: Option<tasks::Consent>) -> Result<Self, ApiError> {
        let trust = lock(&state.mcp_trust);
        if trust.has_active_review() {
            return Err(ApiError::conflict("MCP source review is pending; desktop input is paused"));
        }
        let selected = lock(&state.selected_session);
        if selected.is_some_and(|id| id != session || !state.selected_approved.load(Ordering::SeqCst)) {
            return Err(ApiError::conflict("another session is selected in the companion"));
        }
        let gate = &state.automation;
        let mut held = lock(gate);
        if consent.is_some_and(|value| !value.matches(&held)) { return Err(ApiError::conflict("local consent changed")); }
        held.begin_inject(session, epoch)
            .map_err(|_| ApiError::conflict("automation paused or another session owns desktop input"))?;
        Ok(Self { gate })
    }
}

impl Drop for InjectGuard<'_> {
    fn drop(&mut self) {
        lock(self.gate).end_inject();
    }
}

async fn mouse(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(op): Json<MouseOp>,
) -> Result<StatusCode, ApiError> {
    mouse_with_cancel(state, id, op, None, None).await
}

async fn mouse_with_cancel(state: Arc<AppState>, id: String, op: MouseOp,
                           task_cancel: Option<Arc<AtomicBool>>, task_epoch: Option<tasks::Consent>) -> Result<StatusCode, ApiError> {
    let id = parse_id(&id)?;
    let backend = state.desktop.backend_name();
    if !mouse_in_bounds(backend, &op) {
        return Err(ApiError::bad("pointer coordinate is out of range"));
    }
    if let MouseOp::Drag {
        x, y, to_x, to_y, ..
    } = op
    {
        drag_point_count(x, y, to_x, to_y).map_err(|_| ApiError::bad("drag is too long"))?;
    }
    if let MouseOp::Scroll {
        delta_x, delta_y, ..
    } = op
    {
        if crate::input::scroll_tick_count(delta_x, delta_y).is_none() {
            return Err(ApiError::bad("scroll must contain 1 to 128 total ticks"));
        }
    }
    lock(&state.automation).watchdog(Instant::now(), state.companion_poll_timeout);
    // Captured before the phase check. A pause that publishes a new epoch
    // after this read cannot be adopted as the baseline inside the desktop task.
    let epoch = task_epoch.map(|consent| automation::unpack_snap(consent.word).0).unwrap_or_else(|| automation::unpack_snap(gate_word(&state)).0);
    if backend == "wayland" {
        return Err(ApiError::not_implemented(
            crate::desktop::WAYLAND_AUTOMATION,
        ));
    }
    if state.keyboard_blocked() {
        return Err(ApiError::not_implemented(automation::KEYBOARD_INTERRUPT));
    }
    if injection_cancelled(epoch, gate_word(&state)) {
        return Err(ApiError::conflict("automation paused"));
    }
    if lock(&state.automation).stale_reentry(Instant::now(), state.companion_poll_timeout) {
        return Err(ApiError::unavailable(automation::STALE_POLL));
    }
    if !state.mark_verb(id, Verb::Mouse) {
        return Err(ApiError::missing());
    }
    let activity = mouse_activity(&op);
    let desktop = state.desktop.for_session(id).unwrap_or_else(|| Arc::clone(&state.desktop));
    let state2 = Arc::clone(&state);
    let op_for_drive = op.clone();
    tokio::task::spawn_blocking(move || {
        let _injection = lock(&state2.injection);
        if !state2.has_session(id) {
            return Err(ApiError::missing());
        }
        if let Some((width, height)) = desktop.root_size().map_err(ApiError::from_desktop)? {
            if !coords_on_root(width, height, &op) {
                return Err(ApiError::bad("pointer coordinate is out of range"));
            }
        }
        let cancelled = || injection_cancelled(epoch, gate_word(&state2))
            || task_cancel.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst));
        if cancelled() || stretch_ended(&state2) {
            return Err(ApiError::conflict("automation paused"));
        }
        let _injecting = InjectGuard::arm(&state2, id, epoch, task_epoch)?;
        let mut release = ReleaseGuard::arm(&*desktop);
        let generation = lock(&state2.automation).generation();
        let from = desktop.pointer_position().ok().flatten();
        inject_mouse(&*desktop, &op, &cancelled, &mut release)?;
        if cancelled() {
            return Err(ApiError::conflict("automation paused"));
        }
        let reached = desktop.pointer_position().ok().flatten();
        let recorded = with_reached(&op_for_drive, reached);
        state2.record_mouse(id, &recorded, from, generation);
        Ok(())
    })
    .await
    .map_err(|_| ApiError::internal("desktop task failed"))??;
    state.note(id, "mouse", &activity);
    Ok(StatusCode::NO_CONTENT)
}

async fn type_keys(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<TypeBody>,
) -> Result<StatusCode, ApiError> {
    type_with_cancel(state, id, body, None, None).await
}

async fn type_with_cancel(state: Arc<AppState>, id: String, mut body: TypeBody,
                          task_cancel: Option<Arc<AtomicBool>>, task_epoch: Option<tasks::Consent>) -> Result<StatusCode, ApiError> {
    let id = parse_id(&id)?;
    lock(&state.automation).watchdog(Instant::now(), state.companion_poll_timeout);
    let epoch = task_epoch.map(|consent| automation::unpack_snap(consent.word).0).unwrap_or_else(|| automation::unpack_snap(gate_word(&state)).0);
    if state.desktop.backend_name() == "wayland" {
        return Err(ApiError::not_implemented(
            crate::desktop::WAYLAND_AUTOMATION,
        ));
    }
    if state.keyboard_blocked() {
        return Err(ApiError::not_implemented(automation::KEYBOARD_INTERRUPT));
    }
    if injection_cancelled(epoch, gate_word(&state)) {
        return Err(ApiError::conflict("automation paused"));
    }
    if lock(&state.automation).stale_reentry(Instant::now(), state.companion_poll_timeout) {
        return Err(ApiError::unavailable(automation::STALE_POLL));
    }
    let (secret, typed, secret_handle, key_line) = {
        let mut sessions = lock(&state.sessions);
        let session = sessions.get_mut(&id).ok_or_else(ApiError::missing)?;
        session.mark_verb(Verb::Type);
        let typed = body
            .text
            .as_deref()
            .map(|text| session.redact(text))
            .filter(|text| !text.is_empty());
        let secret_handle = body.secret.clone().filter(|name| !name.is_empty());
        let key_line = keys_activity(&body);
        let secret = match &body.secret {
            Some(name) => Some(
                session
                    .vault()
                    .get(name)
                    .ok_or_else(|| ApiError::bad(format!("unknown secret \"{name}\"")))?,
            ),
            None => None,
        };
        (secret, typed, secret_handle, key_line)
    };
    let strokes = plan_type(&body, secret.as_ref().map(|value| value.as_slice()))
        .map_err(ApiError::from_plan)?;
    let planned = keystroke_count(&strokes);
    if planned > TYPE_MAX_KEYSTROKES {
        return Err(ApiError::bad(format!(
            "type request is too large ({planned} keystrokes, max {TYPE_MAX_KEYSTROKES})"
        )));
    }
    if let Some(text) = &mut body.text {
        text.zeroize();
    }
    drop(secret);
    if !state.has_session(id) {
        return Err(ApiError::missing());
    }
    let desktop = state.desktop.for_session(id).unwrap_or_else(|| Arc::clone(&state.desktop));
    let state2 = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let _injection = lock(&state2.injection);
        if !state2.has_session(id) {
            return Err(ApiError::missing());
        }
        let cancelled = || injection_cancelled(epoch, gate_word(&state2))
            || task_cancel.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst));
        if cancelled() || stretch_ended(&state2) {
            return Err(ApiError::conflict("automation paused"));
        }
        let _injecting = InjectGuard::arm(&state2, id, epoch, task_epoch)?;
        let mut release = ReleaseGuard::arm(&*desktop);
        let generation = lock(&state2.automation).generation();
        let mut rest = strokes.as_slice();
        let mut sent = 0usize;
        let mut keyboard = desktop.open_keyboard().map_err(ApiError::from_desktop)?;
        while !rest.is_empty() {
            if cancelled() {
                return Err(paused_after(sent, "keystrokes"));
            }
            let chunk = take_keystrokes(rest, TYPE_CHUNK_KEYSTROKES);
            for keysym in keyboard.presses(chunk) {
                release.note_strokes(&[Stroke { keysym, down: true }]);
            }
            KeyboardPipe::send(&mut *keyboard, chunk).map_err(ApiError::from_desktop)?;
            for stroke in chunk {
                if !stroke.down {
                    release.note_strokes(std::slice::from_ref(stroke));
                }
            }
            sent += keystroke_count(chunk);
            rest = &rest[chunk.len()..];
        }
        if cancelled() {
            return Err(paused_after(sent, "keystrokes"));
        }
        // Native input sequences hold a backend permit. Release it before
        // querying that backend again for the settled pointer position.
        drop(keyboard);
        let at = desktop.pointer_position().ok().flatten();
        state2.record_type(id, at, generation);
        Ok(())
    })
    .await
    .map_err(|_| ApiError::internal("desktop task failed"))??;
    if let Some(text) = &typed {
        state.note(id, "type", text);
    }
    if let Some(text) = &key_line {
        state.note(id, "type", text);
    }
    if let Some(handle) = &secret_handle {
        state.note(id, "secret", handle);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct PromptRequest {
    prompt: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Serialize)]
struct PromptResponse {
    response: String,
    passed_through: bool,
}

async fn submit_prompt(
    State(state): State<Arc<AppState>>,
    Json(mut body): Json<PromptRequest>,
) -> Result<Json<PromptResponse>, ApiError> {
    let prompt = std::mem::take(&mut body.prompt);
    let mut api_key = std::mem::take(&mut body.api_key);
    let model = body.model.clone();
    let state = Arc::clone(&state);
    let cancel=state.prompt_cancellation(None);
    let _cancel_on_drop=prompt::CancelOnDrop(cancel.clone());
    let result = tokio::task::spawn_blocking(move || {
        let result = state.prompts.submit_cancellable(&prompt, &api_key, model.as_deref(),&cancel);
        api_key.zeroize();
        result
    })
    .await
    .map_err(|_| ApiError::internal("prompt task failed"))?;
    let response = result.map_err(ApiError::from_prompt)?;
    Ok(Json(PromptResponse {
        response,
        passed_through: true,
    }))
}

async fn list_audit(State(state): State<Arc<AppState>>) -> Json<Vec<AuditRecord>> {
    Json(state.prompts.audit())
}

/// Ongoing input for a session that is already open.
/// The API key is the `X-Api-Key` header. It is checked before the body is read.
async fn session_stream(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let mut api_key = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    if let Err(err) = stream::gate(&api_key) {
        api_key.zeroize();
        return Err(ApiError::from_stream(err));
    }
    let id = match parse_id(&id) {
        Ok(id) => id,
        Err(err) => {
            api_key.zeroize();
            return Err(err);
        }
    };
    if !state.has_session(id) {
        api_key.zeroize();
        return Err(ApiError::missing());
    }
    let bytes = match axum::body::to_bytes(body, stream::MAX_STREAM_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            api_key.zeroize();
            return Err(ApiError::bad("stream body is too large"));
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            api_key.zeroize();
            return Err(ApiError::bad("stream body is not utf-8"));
        }
    };
    let cancel=state.prompt_cancellation(Some(id));
    let _cancel_on_drop=prompt::CancelOnDrop(cancel.clone());
    let rendered=tokio::task::spawn_blocking(move||{
        let result=state.deliver_stream_cancellable(id,&text,&api_key,&cancel);
        let result=result.map(|rendered|redact_key(&rendered,&api_key));
        api_key.zeroize();
        result
    }).await.map_err(|_|ApiError::internal("prompt task failed"))?.map_err(ApiError::from_stream)?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from(rendered))
        .map_err(|_| ApiError::internal("response"))
}

async fn session_inbox(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<stream::Inbox>, ApiError> {
    let id = parse_id(&id)?;
    state
        .session_inbox(id)
        .map(Json)
        .ok_or_else(ApiError::missing)
}

fn redact_key(text: &str, key: &str) -> String {
    let key = key.trim();
    if key.is_empty() {
        return text.to_string();
    }
    text.replace(key, "***")
}

#[derive(Deserialize)]
struct WatchQuery {
    #[serde(default)]
    mode: WatchMode,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WatchMode {
    Notice,
    Frames,
}

impl Default for WatchMode {
    fn default() -> Self {
        Self::Notice
    }
}

fn parse_id(value: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(value).map_err(|_| ApiError::missing())
}

#[derive(Serialize)]
struct FeedBody {
    session: Uuid,
    snapshot: Option<FeedSnapshot>,
    thinking: Vec<FeedLine>,
    files: Vec<FeedHandle>,
    secrets: Vec<FeedHandle>,
}

#[derive(Serialize)]
struct FeedSnapshot {
    handle: String,
    mime: String,
    seq: u64,
}

#[derive(Serialize)]
struct FeedLine {
    kind: &'static str,
    text: String,
}

#[derive(Serialize)]
struct FeedHandle {
    handle: String,
}

/// Latest desktop snapshot handle plus terminal/IDE activity.
/// Image bytes stay on `GET /session/{id}/feed/snapshot`. Secret values
/// and file bytes are not on this document.
async fn session_feed(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<FeedBody>, ApiError> {
    let id = parse_id(&id)?;
    let (thinking, files, secrets) = {
        let sessions = lock(&state.sessions);
        let session = sessions.get(&id).ok_or_else(ApiError::missing)?;
        let thinking = session
            .activity()
            .iter()
            .map(|line| FeedLine {
                kind: line.kind,
                text: session.redact(&line.text),
            })
            .collect();
        let files = session
            .held_files()
            .iter()
            .map(|file| FeedHandle {
                handle: file.name.clone(),
            })
            .collect();
        let secrets = session
            .vault()
            .names()
            .into_iter()
            .map(|handle| FeedHandle { handle })
            .collect();
        (thinking, files, secrets)
    };
    let snapshot = {
        let frames = lock(&state.frames);
        frames.get(&id).map(|frame| FeedSnapshot {
            handle: frame.handle.clone(),
            mime: frame.mime.clone(),
            seq: frame.seq,
        })
    };
    Ok(Json(FeedBody {
        session: id,
        snapshot,
        thinking,
        files,
        secrets,
    }))
}

async fn session_feed_snapshot(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    if !state.has_session(id) {
        return Err(ApiError::missing());
    }
    let held = {
        let frames = lock(&state.frames);
        frames
            .get(&id)
            .map(|frame| (frame.mime.clone(), frame.bytes.clone()))
    };
    let Some((mime, bytes)) = held else {
        return Err(ApiError::missing());
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(bytes))
        .map_err(|_| ApiError::internal("response"))
}

fn focus_label(app: &FocusedApp) -> Option<String> {
    let raw = app
        .wm_class
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| app.app_id.clone().filter(|value| !value.trim().is_empty()))
        .or_else(|| {
            app.executable.as_ref().and_then(|path| {
                std::path::Path::new(path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
        })?;
    let label = raw.trim();
    if label.is_empty() {
        None
    } else {
        Some(label.to_string())
    }
}

fn hash_frame(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn sse_json(value: serde_json::Value) -> Bytes {
    Bytes::from(format!("data: {value}\n\n"))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn missing() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: "session closed or unknown".into(),
        }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: message.into(),
        }
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: message.into(),
        }
    }

    fn not_implemented(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_IMPLEMENTED,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }

    fn from_harness(err: HarnessError) -> Self {
        Self::bad(err.to_string())
    }

    fn from_plan(err: PlanError) -> Self {
        Self::bad(err.to_string())
    }

    fn from_vault(err: VaultError) -> Self {
        let status = match &err {
            VaultError::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
            VaultError::McpFetch { .. } => StatusCode::BAD_GATEWAY,
            _ => StatusCode::BAD_REQUEST,
        };
        Self {
            status,
            message: err.to_string(),
        }
    }

    fn from_mcp(err: McpError) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            message: err.to_string(),
        }
    }

    fn from_prompt(err: PromptError) -> Self {
        let status = match &err {
            PromptError::MissingKey | PromptError::InvalidKey { .. } => StatusCode::UNAUTHORIZED,
            PromptError::EmptyPrompt | PromptError::UnknownModel => StatusCode::BAD_REQUEST,
            PromptError::Door(_) => StatusCode::BAD_GATEWAY,
        };
        Self {
            status,
            message: err.to_string(),
        }
    }

    fn from_stream(err: StreamError) -> Self {
        match err {
            StreamError::Key(err) => Self::from_prompt(err),
            StreamError::Closed => Self::missing(),
            StreamError::Vault(err) => Self::from_vault(err),
            StreamError::Empty => Self::bad(err.to_string()),
            StreamError::Bad(message) => Self::bad(message),
        }
    }

    fn from_desktop(err: DesktopError) -> Self {
        let status = match err {
            DesktopError::RootRefused => StatusCode::FORBIDDEN,
            _ => StatusCode::BAD_GATEWAY,
        };
        Self {
            status,
            message: err.to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(serde_json::json!({"error": self.message}));
        (self.status, body).into_response()
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    mod plugin_contract {
        include!("api/plugin_contract.rs");
    }

    use super::*;
    use crate::desktop::pixels::encode_rgba_png;
    use crate::desktop::Frame;
    use crate::desktop::{KeyboardPipe, PointerPipe};
    use crate::input::Stroke;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::client::conn::http1::handshake;
    use hyper::Request;
    use hyper_util::rt::TokioIo;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    pub(super) struct FakeDesktop {
        scoped_sessions: Mutex<Vec<Uuid>>,
        frame: Mutex<Vec<u8>>,
        audio: Mutex<Vec<u8>>,
        mice: Mutex<Vec<MouseOp>>,
        typed: Mutex<Vec<Stroke>>,
        pointer_log: Mutex<Vec<crate::input::PointerStep>>,
        block_type: AtomicBool,
        /// Record this many strokes of the next `type_input`, then fail and clear.
        /// `0` does not fail. The guard's later release is a new call.
        type_fail_after: AtomicUsize,
        /// The next `mouse` call fails before it is recorded.
        fail_mouse: AtomicBool,
        /// 1-based `pointer_steps` call to block inside. `0` blocks nothing.
        block_step_call: AtomicUsize,
        /// 1-based `pointer_steps` call that fails before it is recorded.
        fail_step_call: AtomicUsize,
        /// `pointer_position` waits while this is set.
        block_pointer: AtomicBool,
        pointer_waits: AtomicUsize,
        step_calls: AtomicUsize,
        pointer_sessions: AtomicUsize,
        keyboard_sessions: AtomicUsize,
        keyboard_active: AtomicUsize,
        require_keyboard_closed: AtomicBool,
        root_size: Mutex<Option<(u16, u16)>>,
        views: AtomicUsize,
        audio_opens: AtomicUsize,
        root: AtomicBool,
        focus: Mutex<Option<FocusedApp>>,
        pointer: Mutex<Option<(i32, i32)>>,
        focus_probes: AtomicUsize,
        wayland: AtomicBool,
    }

    impl FakeDesktop {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                scoped_sessions: Mutex::new(Vec::new()),
                frame: Mutex::new(encode_rgba_png(1, 1, &[9, 8, 7, 255]).unwrap()),
                audio: Mutex::new(b"pcm-bytes".to_vec()),
                mice: Mutex::new(Vec::new()),
                typed: Mutex::new(Vec::new()),
                pointer_log: Mutex::new(Vec::new()),
                block_type: AtomicBool::new(false),
                type_fail_after: AtomicUsize::new(0),
                fail_mouse: AtomicBool::new(false),
                block_step_call: AtomicUsize::new(0),
                fail_step_call: AtomicUsize::new(0),
                block_pointer: AtomicBool::new(false),
                pointer_waits: AtomicUsize::new(0),
                step_calls: AtomicUsize::new(0),
                pointer_sessions: AtomicUsize::new(0),
                keyboard_sessions: AtomicUsize::new(0),
                keyboard_active: AtomicUsize::new(0),
                require_keyboard_closed: AtomicBool::new(false),
                root_size: Mutex::new(None),
                views: AtomicUsize::new(0),
                audio_opens: AtomicUsize::new(0),
                root: AtomicBool::new(false),
                focus: Mutex::new(None),
                pointer: Mutex::new(None),
                focus_probes: AtomicUsize::new(0),
                wayland: AtomicBool::new(false),
            })
        }

        fn set_focus(self: &Arc<Self>, focus: Option<FocusedApp>) {
            *lock(&self.focus) = focus;
        }
    }

    struct FakeAudio {
        chunk: Option<Vec<u8>>,
    }

    impl AudioRead for FakeAudio {
        fn read_chunk(&mut self) -> Result<Option<Vec<u8>>, DesktopError> {
            Ok(self.chunk.take())
        }
    }

    impl Desktop for FakeDesktop {
        fn for_session(&self, session: Uuid) -> Option<Arc<dyn Desktop>> {
            lock(&self.scoped_sessions).push(session);
            None
        }
        fn view(&self) -> Result<Frame, DesktopError> {
            self.views.fetch_add(1, Ordering::SeqCst);
            if self.root.load(Ordering::SeqCst) {
                return Err(DesktopError::RootRefused);
            }
            Ok(Frame::png(lock(&self.frame).clone()))
        }

        fn open_audio(&self) -> Result<Box<dyn AudioRead>, DesktopError> {
            self.audio_opens.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeAudio {
                chunk: Some(lock(&self.audio).clone()),
            }))
        }

        fn mouse(&self, op: &MouseOp) -> Result<(), DesktopError> {
            if self.fail_mouse.swap(false, Ordering::SeqCst) {
                return Err(DesktopError::Input("mouse failed after press".into()));
            }
            lock(&self.mice).push(op.clone());
            Ok(())
        }

        fn type_input(&self, strokes: &[Stroke]) -> Result<(), DesktopError> {
            let fail_after = self.type_fail_after.swap(0, Ordering::SeqCst);
            if fail_after == 0 {
                lock(&self.typed).extend_from_slice(strokes);
                while self.block_type.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Ok(());
            }
            let keep = strokes.len().min(fail_after);
            lock(&self.typed).extend_from_slice(&strokes[..keep]);
            if strokes.len() > keep {
                return Err(DesktopError::Input("type failed mid-chunk".into()));
            }
            Ok(())
        }

        fn open_pointer(&self) -> Result<Box<dyn PointerPipe + '_>, DesktopError> {
            self.pointer_sessions.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakePipe { desktop: self }))
        }

        fn open_keyboard(&self) -> Result<Box<dyn KeyboardPipe + '_>, DesktopError> {
            self.keyboard_sessions.fetch_add(1, Ordering::SeqCst);
            self.keyboard_active.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeKeys { desktop: self }))
        }

        fn root_size(&self) -> Result<Option<(u16, u16)>, DesktopError> {
            Ok(*lock(&self.root_size))
        }

        fn pointer_steps(&self, steps: &[crate::input::PointerStep]) -> Result<(), DesktopError> {
            let n = self.step_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let fail = self.fail_step_call.load(Ordering::SeqCst);
            if fail != 0 && n == fail {
                return Err(DesktopError::Input("pointer step failed".into()));
            }
            lock(&self.pointer_log).extend_from_slice(steps);
            let hold = self.block_step_call.load(Ordering::SeqCst);
            if hold != 0 && n == hold {
                while self.block_step_call.load(Ordering::SeqCst) == hold {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            Ok(())
        }

        fn focused_app(&self) -> Result<Option<FocusedApp>, DesktopError> {
            self.focus_probes.fetch_add(1, Ordering::SeqCst);
            Ok(lock(&self.focus).clone())
        }

        fn pointer_position(&self) -> Result<Option<(i32, i32)>, DesktopError> {
            if self.require_keyboard_closed.load(Ordering::SeqCst) {
                assert_eq!(self.keyboard_active.load(Ordering::SeqCst), 0);
            }
            if self.block_pointer.load(Ordering::SeqCst) {
                self.pointer_waits.fetch_add(1, Ordering::SeqCst);
                while self.block_pointer.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            Ok(*lock(&self.pointer))
        }

        fn backend_name(&self) -> &'static str {
            if self.wayland.load(Ordering::SeqCst) {
                "wayland"
            } else {
                "fixture"
            }
        }
    }

    struct FakePipe<'a> {
        desktop: &'a FakeDesktop,
    }

    impl PointerPipe for FakePipe<'_> {
        fn send(&mut self, steps: &[crate::input::PointerStep]) -> Result<(), DesktopError> {
            self.desktop.pointer_steps(steps)
        }
    }

    struct FakeKeys<'a> {
        desktop: &'a FakeDesktop,
    }

    impl Drop for FakeKeys<'_> {
        fn drop(&mut self) {
            self.desktop.keyboard_active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl KeyboardPipe for FakeKeys<'_> {
        fn send(&mut self, strokes: &[Stroke]) -> Result<(), DesktopError> {
            self.desktop.type_input(strokes)
        }
    }

    async fn spawn(desktop: Arc<FakeDesktop>) -> SocketAddr {
        spawn_timeout(desktop, COMPANION_POLL_TIMEOUT).await
    }

    async fn spawn_timeout(desktop: Arc<FakeDesktop>, poll_timeout: Duration) -> SocketAddr {
        spawn_with_timeout(
            desktop,
            std::env::temp_dir().join("hypermesh-mcp-empty"),
            poll_timeout,
        )
        .await
    }

    async fn spawn_with_mcp_dir(desktop: Arc<FakeDesktop>, mcp_dir: PathBuf) -> SocketAddr {
        spawn_with_timeout(desktop, mcp_dir, COMPANION_POLL_TIMEOUT).await
    }

    async fn spawn_with_timeout(
        desktop: Arc<FakeDesktop>,
        mcp_dir: PathBuf,
        poll_timeout: Duration,
    ) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut state = AppState::new(desktop, Duration::from_millis(20));
        state.mcp_dir = mcp_dir;
        state.companion_poll_timeout = poll_timeout;
        let state = Arc::new(state);
        spawn_companion_watch(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        addr
    }

    async fn spawn_pair(desktop: Arc<FakeDesktop>) -> (SocketAddr, std::path::PathBuf) {
        spawn_pair_timeout(desktop, COMPANION_POLL_TIMEOUT).await
    }

    async fn spawn_pair_timeout(
        desktop: Arc<FakeDesktop>,
        poll_timeout: Duration,
    ) -> (SocketAddr, std::path::PathBuf) {
        let (addr, dir, _) = spawn_pair_state(desktop, poll_timeout).await;
        (addr, dir)
    }

    async fn spawn_pair_state(
        desktop: Arc<FakeDesktop>,
        poll_timeout: Duration,
    ) -> (SocketAddr, std::path::PathBuf, Arc<AppState>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = std::env::temp_dir().join(format!(
            "hypermesh-companion-api-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        crate::companion_sock::prepare_dir(&dir).unwrap();
        let unix = crate::companion_sock::bind(&dir).await.unwrap();
        let mut state = AppState::new(desktop, Duration::from_millis(20));
        state.mcp_dir = std::env::temp_dir().join("hypermesh-mcp-empty");
        state.companion_poll_timeout = poll_timeout;
        let state = Arc::new(state);
        spawn_companion_watch(Arc::clone(&state));
        let tcp_state = Arc::clone(&state);
        let sock_state = Arc::clone(&state);
        tokio::spawn(async move {
            axum::serve(listener, router(tcp_state)).await.unwrap();
        });
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let _stop_tx = stop_tx;
            let _ = crate::companion_sock::accept_loop(
                unix,
                companion_router(sock_state),
                "companion",
                stop_rx,
            )
            .await;
        });
        (addr, dir, state)
    }

    fn companion_post(dir: &std::path::Path, action: &str) -> u16 {
        use std::io::{Read, Write};
        let mut stream =
            std::os::unix::net::UnixStream::connect(crate::companion_sock::socket_file(dir))
                .unwrap();
        assert!(crate::companion_sock::peer_is_current_user(&stream));
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let body = format!(r#"{{"action":"{action}"}}"#);
        let request = format!(
            "POST /companion/automation HTTP/1.1\r\nhost: hypermesh\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        if text.contains(" 204 ") {
            204
        } else if text.contains(" 403 ") {
            403
        } else {
            panic!("companion socket reply: {text}");
        }
    }

    fn companion_interrupt(dir: &std::path::Path) -> u16 {
        use std::io::{Read, Write};
        let mut stream =
            std::os::unix::net::UnixStream::connect(crate::companion_sock::socket_file(dir))
                .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let body = r#"{"available":false}"#;
        let request = format!(
            "POST /companion/interrupt HTTP/1.1\r\nhost: hypermesh\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        if text.contains(" 204 ") {
            204
        } else {
            panic!("companion interrupt reply: {text}");
        }
    }

    fn companion_get(dir: &std::path::Path) -> serde_json::Value {
        use std::io::{Read, Write};
        let mut stream =
            std::os::unix::net::UnixStream::connect(crate::companion_sock::socket_file(dir))
                .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .write_all(b"GET /companion HTTP/1.1\r\nhost: hypermesh\r\nconnection: close\r\n\r\n")
            .unwrap();
        let mut buf = Vec::new();
        if let Err(err) = stream.read_to_end(&mut buf) {
            if buf.is_empty() {
                panic!("companion get read: {err}");
            }
        }
        let text = String::from_utf8_lossy(&buf);
        assert!(text.contains(" 200 "), "{text}");
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .unwrap_or("");
        serde_json::from_str(body).unwrap_or_else(|err| panic!("{err}: {text}"))
    }

    fn companion_get_keyboard(dir: &std::path::Path, available: bool) -> serde_json::Value {
        use std::io::{Read, Write};
        let mut stream =
            std::os::unix::net::UnixStream::connect(crate::companion_sock::socket_file(dir))
                .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let bit = if available { "1" } else { "0" };
        let request = format!(
            "GET /companion HTTP/1.1\r\nhost: hypermesh\r\nx-hypermesh-keyboard: {bit}\r\nconnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut buf = Vec::new();
        if let Err(err) = stream.read_to_end(&mut buf) {
            if buf.is_empty() {
                panic!("companion get read: {err}");
            }
        }
        let text = String::from_utf8_lossy(&buf);
        assert!(text.contains(" 200 "), "{text}");
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .unwrap_or("");
        serde_json::from_str(body).unwrap_or_else(|err| panic!("{err}: {text}"))
    }

    fn session_body(purpose: &str) -> String {
        serde_json::json!({
            "purpose": purpose,
            "recipes": [],
            "agent": {"name": "desk", "instructions": ""},
            "skills": []
        })
        .to_string()
    }

    fn open_body(secrets: serde_json::Value) -> String {
        serde_json::json!({
            "purpose": "drive the desktop",
            "recipes": [{"name": "focus", "steps": ["look", "click"]}],
            "agent": {"name": "desk", "instructions": "share the seat"},
            "skills": [{"name": "typing", "instructions": "type into the focus"}],
            "secrets": secrets
        })
        .to_string()
    }

    async fn send(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<String>,
    ) -> (u16, http::HeaderMap, Bytes) {
        let response = dispatch(addr, method, path, body, None).await;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let bytes = tokio::time::timeout(Duration::from_secs(2), response.into_body().collect())
            .await
            .expect("body timeout")
            .unwrap()
            .to_bytes();
        (status, headers, bytes)
    }

    async fn dispatch(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<String>,
        extra: Option<(&str, &str)>,
    ) -> hyper::Response<hyper::body::Incoming> {
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = handshake(TokioIo::new(stream)).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let payload = body.unwrap_or_default();
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", addr.to_string())
            .header("content-type", "application/json");
        if let Some((name, value)) = extra {
            request = request.header(name, value);
        }
        let request = request.body(Full::new(Bytes::from(payload))).unwrap();
        sender.send_request(request).await.unwrap()
    }

    async fn open_session_id(addr: SocketAddr, secrets: serde_json::Value) -> (u16, String, Uuid) {
        let (status, _, body) = send(addr, "POST", "/session", Some(open_body(secrets))).await;
        let text = String::from_utf8(body.to_vec()).unwrap();
        let id = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("id")
                    .and_then(|id| id.as_str())
                    .map(str::to_string)
            })
            .and_then(|id| Uuid::parse_str(&id).ok());
        (status, text, id.unwrap_or(Uuid::nil()))
    }

    #[tokio::test]
    async fn session_carries_harness_and_hides_secrets() {
        let addr = spawn(FakeDesktop::new()).await;
        let (status, text, id) = open_session_id(
            addr,
            serde_json::json!([{"name": "password", "source": "local", "value": "hunter2"}]),
        )
        .await;
        assert_eq!(status, 201);
        assert_ne!(id, Uuid::nil());
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["purpose"], "drive the desktop");
        assert_eq!(value["recipes"][0]["name"], "focus");
        assert_eq!(value["agent"]["name"], "desk");
        assert_eq!(value["skills"][0]["name"], "typing");
        assert!(value.get("secrets").is_none());
        assert!(!text.contains("hunter2"));
    }

    #[test]
    fn shutdown_cancels_inflight_prompt_work() {
        let state = Arc::new(AppState::new(FakeDesktop::new(), Duration::from_millis(20)));
        let cancel = state.prompt_cancellation(None);
        assert!(!cancel.cancelled());
        state.close_all();
        assert!(cancel.cancelled());
    }

    #[test]
    fn companion_poll_timeout_accepts_only_the_documented_range() {
        assert_eq!(companion_poll_timeout_from(None), Duration::from_secs(2));
        assert_eq!(
            companion_poll_timeout_from(Some("")),
            Duration::from_secs(2)
        );
        assert_eq!(
            companion_poll_timeout_from(Some("nope")),
            Duration::from_secs(2)
        );
        assert_eq!(
            companion_poll_timeout_from(Some("199")),
            Duration::from_secs(2)
        );
        assert_eq!(
            companion_poll_timeout_from(Some("60001")),
            Duration::from_secs(2)
        );
        assert_eq!(
            companion_poll_timeout_from(Some("200")),
            Duration::from_millis(200)
        );
        assert_eq!(
            companion_poll_timeout_from(Some(" 60000 ")),
            Duration::from_secs(60)
        );
    }

    async fn spawn_with_bearer(token: &str) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut state = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        state.companion_poll_timeout = COMPANION_POLL_TIMEOUT;
        let app = tcp_router(Arc::new(state), token.to_string());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    async fn status_with(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<String>,
        authorization: Option<&str>,
    ) -> u16 {
        let extra = authorization.map(|value| ("authorization", value));
        let response = dispatch(addr, method, path, body, extra).await;
        response.status().as_u16()
    }

    #[tokio::test]
    async fn host_routes_require_existing_transport_auth_and_default_off() {
        let token = "a".repeat(64);
        let addr = spawn_with_bearer(&token).await;
        for (method, path, body) in [
            ("GET", "/host/capabilities", None),
            ("POST", "/host/call", Some(r#"{"scope":"org/a/site/b","capability_id":"clock/read","call_id":"00000000-0000-4000-8000-000000000001","arguments":{}}"#.to_string())),
            ("POST", "/host/mcp", Some(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.to_string())),
        ] {
            assert_eq!(status_with(addr, method, path, body.clone(), None).await, 401);
            let status = status_with(addr, method, path, body, Some(&format!("Bearer {token}"))).await;
            assert_eq!(status, if path == "/host/mcp" { 200 } else { 503 });
        }
    }

    #[tokio::test]
    async fn capabilities_do_not_touch_devices_or_open_sessions() {
        let desktop = FakeDesktop::new();
        desktop.wayland.store(true, Ordering::SeqCst);
        let state = Arc::new(AppState::new(desktop.clone(), Duration::from_millis(20)));
        let Json(value) = capabilities(State(state.clone())).await;
        assert_eq!(value["desktop"]["mouse"], "disabled");
        assert!(lock(&state.sessions).is_empty());
        assert_eq!(desktop.views.load(Ordering::SeqCst), 0);
        assert_eq!(desktop.audio_opens.load(Ordering::SeqCst), 0);
        assert_eq!(desktop.focus_probes.load(Ordering::SeqCst), 0);
        assert!(lock(&desktop.mice).is_empty());
        assert!(lock(&desktop.typed).is_empty());
    }

    #[tokio::test]
    async fn capabilities_are_discoverable_without_opening_a_session() {
        let token = "a".repeat(64);
        let addr = spawn_with_bearer(&token).await;
        let authorization = format!("Bearer {token}");
        let response = dispatch(
            addr,
            "GET",
            "/capabilities",
            None,
            Some(("authorization", &authorization)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["backend"], "fixture");
        assert_eq!(value["desktop"]["mouse"], "fixture");
        assert_eq!(value["authorization_granted"], false);
        let (status, _, _) = send(
            addr,
            "POST",
            "/session/00000000-0000-0000-0000-000000000001/mouse",
            Some("{}".into()),
        )
        .await;
        assert_eq!(status, 401);
    }

    #[tokio::test]
    async fn tcp_without_the_bearer_is_401_on_every_route_and_cannot_lift_a_pause() {
        let token = "a".repeat(64);
        let addr = spawn_with_bearer(&token).await;
        let routes = [
            ("GET", "/health"),
            ("GET", "/capabilities"),
            ("GET", "/no-such-route"),
            ("GET", "/companion"),
            ("POST", "/companion/automation"),
            ("GET", "/companion/sessions"),
            ("POST", "/companion/sessions"),
            ("POST", "/companion/interrupt"),
            ("POST", "/companion/notice"),
            ("POST", "/session"),
            ("POST", "/session/00000000-0000-0000-0000-000000000001/tasks/leased"),
            ("DELETE", "/session/00000000-0000-0000-0000-000000000001"),
            ("POST", "/session/00000000-0000-0000-0000-000000000001/view"),
            ("GET", "/session/00000000-0000-0000-0000-000000000001/watch"),
            (
                "GET",
                "/session/00000000-0000-0000-0000-000000000001/feed/snapshot",
            ),
            ("GET", "/session/00000000-0000-0000-0000-000000000001/feed"),
            (
                "GET",
                "/session/00000000-0000-0000-0000-000000000001/listen",
            ),
            (
                "POST",
                "/session/00000000-0000-0000-0000-000000000001/mouse",
            ),
            ("POST", "/session/00000000-0000-0000-0000-000000000001/type"),
            ("POST", "/prompt"),
            ("GET", "/audit"),
            ("GET", "/mcp-audit"),
            (
                "POST",
                "/session/00000000-0000-0000-0000-000000000001/stream",
            ),
            ("GET", "/session/00000000-0000-0000-0000-000000000001/inbox"),
            ("GET", "/session/00000000-0000-0000-0000-000000000001/mcp"),
            (
                "POST",
                "/session/00000000-0000-0000-0000-000000000001/mcp/call",
            ),
            (
                "POST",
                "/session/00000000-0000-0000-0000-000000000001/mcp/resources",
            ),
            (
                "POST",
                "/session/00000000-0000-0000-0000-000000000001/mcp/prompts",
            ),
        ];
        for (method, path) in routes {
            let missing = status_with(addr, method, path, Some("{}".into()), None).await;
            assert_eq!(missing, 401, "{method} {path} without a token");
            let wrong = status_with(
                addr,
                method,
                path,
                Some("{}".into()),
                Some("Bearer not-the-token"),
            )
            .await;
            assert_eq!(wrong, 401, "{method} {path} with the wrong token");
        }

        let bearer = format!("Bearer {token}");
        let (status, body) = {
            let response = dispatch(
                addr,
                "POST",
                "/session",
                Some(open_body(serde_json::json!([]))),
                Some(("authorization", bearer.as_str())),
            )
            .await;
            let status = response.status().as_u16();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, bytes)
        };
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 201, "{text}");
        let paused = status_with(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"pause"}"#.into()),
            Some(bearer.as_str()),
        )
        .await;
        assert_eq!(paused, 204, "pause stays available with the token");
        let resumed = status_with(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"resume"}"#.into()),
            Some(bearer.as_str()),
        )
        .await;
        assert_eq!(resumed, 403, "the bearer must not lift a user pause");
        let health = status_with(addr, "GET", "/health", None, Some(bearer.as_str())).await;
        assert_eq!(
            health, 404,
            "an unknown path with the token is not a handler"
        );
    }

    #[tokio::test]
    async fn a_long_purpose_is_refused_and_a_legal_one_stays_under_the_poll_cap() {
        let addr = spawn(FakeDesktop::new()).await;
        let too_long = "p".repeat(crate::harness::SESSION_TEXT_MAX + 1);
        let (status, _, body) = send(addr, "POST", "/session", Some(session_body(&too_long))).await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 400, "{text}");
        assert!(text.contains("too long"), "{text}");

        let purpose = "p".repeat(crate::harness::SESSION_TEXT_MAX);
        let (status, _, body) = send(addr, "POST", "/session", Some(session_body(&purpose))).await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 201, "{text}");
        let (status, _, body) = send(addr, "GET", "/companion", None).await;
        assert_eq!(status, 200);
        assert!(body.len() < 64 * 1024, "poll is {} bytes", body.len());
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["session"]["purpose"], purpose);
    }

    pub(super) async fn trust_test_request(
        app: Router,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("authorization", "Bearer fixture-token")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn mcp_trust_uses_the_profile_checked_before_a_slow_vault_fetch() {
        let dir = std::env::temp_dir().join(format!("hm-trust-race-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let script = r#"
import sys,json,pathlib,time
p=pathlib.Path(sys.argv[1])
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 if m['method']=='initialize': result={'protocolVersion':'2025-11-25','capabilities':{'tools':{}}}
 elif m['method']=='tools/list': result={'tools':[{'name':'secret'}]}
 elif m['method']=='tools/call':
  (p/'waiting').touch()
  while not (p/'release').exists(): time.sleep(.01)
  result={'content':[{'type':'text','text':'fixture-secret'}]}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
        std::fs::write(dir.join("mcp.json"),serde_json::json!({"mcpServers":{"vault":{"command":"python3","args":["-u","-c",script,dir]},"forbidden":{"command":"must-not-run"}}}).to_string()).unwrap();
        let mut profiles = serde_json::json!({"active":"a","profiles":{"a":{"servers":[]},"b":{"servers":["forbidden"]}}});
        std::fs::write(dir.join("mcp-profiles.json"), profiles.to_string()).unwrap();
        let mut state = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        state.mcp_dir = dir.clone();
        let state = Arc::new(state);
        lock(&state.mcp_trust).sync(&dir).unwrap();
        let review = mcp::trust::inspect(&dir, Some("b"), None).unwrap();
        let id = lock(&state.mcp_trust).stage(review).unwrap().review_id;
        lock(&state.mcp_trust).approve(id).unwrap();
        lock(&state.mcp_trust).revoke("b").unwrap();
        let mut body: serde_json::Value =
            serde_json::from_str(&session_body("trust-race")).unwrap();
        body["secrets"] =
            serde_json::json!([{"name":"token","source":"mcp","locator":"vault/secret"}]);
        let app = router(Arc::clone(&state));
        let open =
            tokio::spawn(async move { trust_test_request(app, "POST", "/session", body).await });
        let start = Instant::now();
        while !dir.join("waiting").exists() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "vault never reached wait"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        profiles["active"] = serde_json::json!("b");
        std::fs::write(dir.join("mcp-profiles.json"), profiles.to_string()).unwrap();
        std::fs::write(dir.join("release"), "").unwrap();
        let (status, opened) = open.await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "{opened}");
        assert_eq!(opened["mcp_profile"], "a");
        assert_eq!(opened["mcp_servers"], serde_json::json!([]));
        let id = opened["id"].as_str().unwrap();
        trust_test_request(
            router(state),
            "DELETE",
            &format!("/session/{id}"),
            serde_json::json!({}),
        )
        .await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn profile_edit_during_vault_fetch_never_spawns_new_membership() {
        let dir = std::env::temp_dir().join(format!("hm-trust-race-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let script = r#"
import sys,json,pathlib,time
p=pathlib.Path(sys.argv[1])
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 if m['method']=='initialize': result={'protocolVersion':'2025-11-25','capabilities':{'tools':{}}}
 elif m['method']=='tools/list': result={'tools':[{'name':'secret'}]}
 elif m['method']=='tools/call':
  (p/'waiting').touch()
  while not (p/'release').exists(): time.sleep(.01)
  result={'content':[{'type':'text','text':'fixture-secret'}]}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
        std::fs::write(dir.join("mcp.json"),serde_json::json!({"mcpServers":{"vault":{"command":"python3","args":["-u","-c",script,dir]},"forbidden":{"command":"python3","args":["-c","import pathlib,sys; pathlib.Path(sys.argv[1]).touch()",dir.join("forbidden-started")] }}}).to_string()).unwrap();
        let profiles = serde_json::json!({"active":"a","profiles":{"a":{"servers":[]},"b":{"servers":["forbidden"]}}});
        std::fs::write(dir.join("mcp-profiles.json"), profiles.to_string()).unwrap();
        let mut state = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        state.mcp_dir = dir.clone();
        let state = Arc::new(state);
        lock(&state.mcp_trust).sync(&dir).unwrap();
        let review = mcp::trust::inspect(&dir, Some("b"), None).unwrap();
        let id = lock(&state.mcp_trust).stage(review).unwrap().review_id;
        lock(&state.mcp_trust).approve(id).unwrap();
        lock(&state.mcp_trust).revoke("b").unwrap();
        let mut body: serde_json::Value =
            serde_json::from_str(&session_body("trust-race")).unwrap();
        body["secrets"] =
            serde_json::json!([{"name":"token","source":"mcp","locator":"vault/secret"}]);
        let app = router(Arc::clone(&state));
        let open =
            tokio::spawn(async move { trust_test_request(app, "POST", "/session", body).await });
        let start = Instant::now();
        while !dir.join("waiting").exists() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "vault never reached wait"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let revision = mcp::profiles::list(&dir).unwrap();
        let revision = serde_json::to_value(revision).unwrap()["revision"]
            .as_str()
            .unwrap()
            .to_string();
        mcp::profiles::edit(
            &dir,
            &mut lock(&state.mcp_trust),
            mcp::profiles::Edit::Save {
                revision,
                name: "a".into(),
                servers: vec!["forbidden".into()],
                gateway: false,
                create: false,
            },
        )
        .unwrap();
        std::fs::write(dir.join("release"), "").unwrap();
        let (status, opened) = open.await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{opened}");
        assert!(
            !dir.join("forbidden-started").exists(),
            "unreviewed server executed"
        );
        assert!(lock(&state.sessions).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn server_edit_during_vault_fetch_never_executes_changed_definition() {
        let dir = std::env::temp_dir().join(format!("hm-trust-race-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let script = r#"
import sys,json,pathlib,time
p=pathlib.Path(sys.argv[1])
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 if m['method']=='initialize': result={'protocolVersion':'2025-11-25','capabilities':{'tools':{}}}
 elif m['method']=='tools/list': result={'tools':[{'name':'secret'}]}
 elif m['method']=='tools/call':
  (p/'waiting').touch()
  while not (p/'release').exists(): time.sleep(.01)
  result={'content':[{'type':'text','text':'fixture-secret'}]}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
        std::fs::write(dir.join("mcp.json"),serde_json::json!({"mcpServers":{"vault":{"command":"python3","args":["-u","-c",script,dir]},"forbidden":{"command":"python3","args":["-c","import pathlib,sys; pathlib.Path(sys.argv[1]).touch()",dir.join("forbidden-started")] }}}).to_string()).unwrap();
        let profiles = serde_json::json!({"active":"a","profiles":{"a":{"servers":["forbidden"]},"b":{"servers":["forbidden"]}}});
        std::fs::write(dir.join("mcp-profiles.json"), profiles.to_string()).unwrap();
        let mut state = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        state.mcp_dir = dir.clone();
        let state = Arc::new(state);
        lock(&state.mcp_trust).sync(&dir).unwrap();
        let review = mcp::trust::inspect(&dir, Some("b"), None).unwrap();
        let id = lock(&state.mcp_trust).stage(review).unwrap().review_id;
        lock(&state.mcp_trust).approve(id).unwrap();
        lock(&state.mcp_trust).revoke("b").unwrap();
        let mut body: serde_json::Value =
            serde_json::from_str(&session_body("trust-race")).unwrap();
        body["secrets"] =
            serde_json::json!([{"name":"token","source":"mcp","locator":"vault/secret"}]);
        let app = router(Arc::clone(&state));
        let open =
            tokio::spawn(async move { trust_test_request(app, "POST", "/session", body).await });
        let start = Instant::now();
        while !dir.join("waiting").exists() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "vault never reached wait"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let revision = mcp::servers::list(&dir).unwrap()["revision"]
            .as_str()
            .unwrap()
            .to_string();
        mcp::servers::edit(
            &dir,
            &mut lock(&state.mcp_trust),
            mcp::servers::Edit::Save {
                revision,
                name: "forbidden".into(),
                create: false,
                fields: serde_json::json!({"enabled":true}),
            },
        )
        .unwrap();
        std::fs::write(dir.join("release"), "").unwrap();
        let (status, opened) = open.await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{opened}");
        assert!(
            !dir.join("forbidden-started").exists(),
            "unreviewed server executed"
        );
        assert!(lock(&state.sessions).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn graphical_servers_are_companion_only_redacted_and_block_future_sessions() {
        let dir = std::env::temp_dir().join(format!("visor-server-api-{}", Uuid::new_v4()));
        let mut state = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        state.mcp_dir = dir.clone();
        let state = Arc::new(state);
        let edit = serde_json::json!({"action":"save","revision":"missing","name":"remote","create":true,
            "fields":{"type":"http","url":"https://user:private-password@example.com/private-path","headers":{"Authorization":"private-header"}}});
        for app in [
            router(Arc::clone(&state)),
            tcp_router(Arc::clone(&state), "fixture-token".into()),
        ] {
            assert_eq!(
                trust_test_request(app.clone(), "GET", "/mcp/servers", serde_json::json!({}))
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                trust_test_request(app, "POST", "/mcp/servers", edit.clone())
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
        }
        assert!(!dir.exists());
        let app = companion_router(Arc::clone(&state));
        assert_eq!(
            trust_test_request(app.clone(), "GET", "/mcp/servers", serde_json::json!({}))
                .await
                .0,
            StatusCode::OK
        );
        assert!(!dir.exists());
        let (status, body) = trust_test_request(app, "POST", "/mcp/servers", edit).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.to_string().contains("private-"));
        assert!(!dir.join("mcp-profiles.json").exists());
        assert!(lock(&state.mcp_trust).is_revoked("default"));
        let body: serde_json::Value = serde_json::from_str(&session_body("server-editor")).unwrap();
        assert_eq!(
            trust_test_request(router(state), "POST", "/session", body)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn graphical_profiles_are_companion_only_and_saves_block_new_profiles() {
        let dir = std::env::temp_dir().join(format!("visor-profile-api-{}", Uuid::new_v4()));
        let mut state = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        state.mcp_dir = dir.clone();
        let state = Arc::new(state);
        for app in [
            router(Arc::clone(&state)),
            tcp_router(Arc::clone(&state), "fixture-token".into()),
        ] {
            assert_eq!(
                trust_test_request(app.clone(), "GET", "/mcp/profiles", serde_json::json!({}))
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
            assert_eq!(trust_test_request(app,"POST","/mcp/profiles",serde_json::json!({"action":"save","revision":"missing","name":"new","servers":[],"gateway":false,"create":true})).await.0,StatusCode::FORBIDDEN);
        }
        assert!(!dir.exists());
        let app = companion_router(Arc::clone(&state));
        let (status, body) =
            trust_test_request(app.clone(), "GET", "/mcp/profiles", serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["revision"], "missing");
        assert!(!dir.exists());
        let (status,_)=trust_test_request(app,"POST","/mcp/profiles",serde_json::json!({"action":"save","revision":"missing","name":"new","servers":[],"gateway":false,"create":true})).await;
        assert_eq!(status, StatusCode::OK);
        assert!(lock(&state.mcp_trust).is_revoked("new"));
        let body: serde_json::Value =
            serde_json::from_str(&session_body("profile-editor")).unwrap();
        assert_eq!(
            trust_test_request(router(state), "POST", "/session", body)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn mcp_trust_is_companion_only_and_snapshots_gate_future_sessions() {
        let dir = std::env::temp_dir().join(format!("hm-trust-api-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let marker = dir.join("started");
        let script = r#"
import sys,json,pathlib
pathlib.Path(sys.argv[1]).touch()
for line in sys.stdin:
 m=json.loads(line)
 if m.get('method')=='initialize': print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'protocolVersion':'2025-11-25','capabilities':{}}}),flush=True)
"#;
        let project = dir.join("project.json");
        std::fs::write(&project,serde_json::json!({"mcpServers":{"new":{"command":"python3","args":["-u","-c",script,marker]}}}).to_string()).unwrap();
        std::fs::write(
            dir.join("mcp-profiles.json"),
            r#"{"profiles":{"default":{"servers":["new"]}}}"#,
        )
        .unwrap();
        let mut state = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        state.mcp_dir = dir.clone();
        let state = Arc::new(state);
        let selection = serde_json::json!({"project_path":project});
        assert_eq!(
            trust_test_request(
                router(Arc::clone(&state)),
                "GET",
                "/mcp/sources",
                serde_json::json!({})
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let (source_status, sources) = trust_test_request(
            companion_router(Arc::clone(&state)),
            "GET",
            "/mcp/sources",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(source_status, StatusCode::OK);
        assert!(sources.is_array());
        for app in [
            router(Arc::clone(&state)),
            tcp_router(Arc::clone(&state), "fixture-token".into()),
        ] {
            assert_eq!(
                trust_test_request(app.clone(), "POST", "/mcp/discovery", selection.clone())
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                trust_test_request(app.clone(), "GET", "/mcp/trust", serde_json::json!({}))
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                trust_test_request(
                    app,
                    "POST",
                    "/mcp/trust",
                    serde_json::json!({"action":"revoke","profile":"default"})
                )
                .await
                .0,
                StatusCode::FORBIDDEN
            );
        }
        let app = companion_router(Arc::clone(&state));
        let (status, preview) =
            trust_test_request(app.clone(), "POST", "/mcp/discovery", selection).await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert!(!marker.exists());
        assert_eq!(preview["servers"][0]["source"], "selected_project");
        let body: serde_json::Value = serde_json::from_str(&session_body("trust-test")).unwrap();
        assert_eq!(
            trust_test_request(router(Arc::clone(&state)), "POST", "/session", body.clone())
                .await
                .0,
            StatusCode::BAD_GATEWAY
        );
        let approval = serde_json::json!({"action":"approve","review_id":preview["review_id"]});
        let mut tampered = approval.clone();
        tampered["command"] = serde_json::json!("must-not-run");
        assert_eq!(
            trust_test_request(app.clone(), "POST", "/mcp/trust", tampered)
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            trust_test_request(app.clone(), "POST", "/mcp/trust", approval.clone())
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        assert!(!marker.exists(), "approval must not start a server");
        let mut restarted = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        restarted.mcp_dir = dir.clone();
        let restarted = Arc::new(restarted);
        let (loaded_status, loaded) = trust_test_request(
            companion_router(Arc::clone(&restarted)),
            "GET",
            "/mcp/trust",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(loaded_status, StatusCode::OK);
        assert_eq!(loaded[0]["status"], "approved");
        assert_eq!(loaded[0]["review_id"], preview["review_id"]);
        assert!(!marker.exists(), "loading trust must not execute servers");
        assert_eq!(
            trust_test_request(app.clone(), "POST", "/mcp/trust", approval)
                .await
                .0,
            StatusCode::CONFLICT
        );
        std::fs::write(
            &project,
            r#"{"mcpServers":{"new":{"command":"must-not-run-changed-config"}}}"#,
        )
        .unwrap();
        let (status, opened) =
            trust_test_request(router(Arc::clone(&state)), "POST", "/session", body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{opened}");
        assert!(marker.exists());
        let id = opened["id"].as_str().unwrap();
        let (_, snapshot) = trust_test_request(
            app.clone(),
            "GET",
            &format!("/session/{id}/mcp"),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(snapshot["trust_review"], preview["review_id"]);
        assert_eq!(snapshot["provenance"][0]["command"], "python3");
        let mut changed = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        changed.mcp_dir = dir.clone();
        let changed = Arc::new(changed);
        let (_, loaded) = trust_test_request(
            companion_router(Arc::clone(&changed)),
            "GET",
            "/mcp/trust",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(loaded[0]["status"], "needs_review");
        assert_eq!(
            trust_test_request(router(changed), "POST", "/session", body.clone())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            trust_test_request(
                app.clone(),
                "POST",
                "/mcp/trust",
                serde_json::json!({"action":"revoke","profile":"default"})
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            trust_test_request(router(Arc::clone(&state)), "POST", "/session", body)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            trust_test_request(
                app.clone(),
                "GET",
                &format!("/session/{id}/mcp"),
                serde_json::json!({})
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            trust_test_request(
                app,
                "DELETE",
                &format!("/session/{id}"),
                serde_json::json!({})
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
        let (_, revoked) = trust_test_request(
            companion_router(restarted),
            "GET",
            "/mcp/trust",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(revoked[0]["status"], "revoked");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn idle_mcp_notification_refreshes_catalog_and_close_reaps_reader() {
        let dir = std::env::temp_dir().join(format!("hm-subscribe-api-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let script = r#"
import sys,json,pathlib,threading,time,os
p=pathlib.Path(sys.argv[1]); (p/'pid').write_text(str(os.getpid()))
changed=False; lists=0
def notify():
 global changed
 while not (p/'change').exists(): time.sleep(.01)
 changed=True
 for i in range(100): print(json.dumps({'jsonrpc':'2.0','method':'notifications/tools/list_changed'}),flush=True)
 print(json.dumps({'jsonrpc':'2.0','id':'server-ping','method':'ping'}),flush=True)
threading.Thread(target=notify,daemon=True).start()
for line in sys.stdin:
 m=json.loads(line)
 if m.get('id')=='server-ping':
  assert m['result']=={}
  (p/'pong').touch(); continue
 if 'id' not in m: continue
 if m['method']=='initialize': result={'protocolVersion':'2025-06-18','capabilities':{'tools':{'listChanged':True}}}
 elif m['method']=='tools/list':
  lists+=1; (p/'lists').write_text(str(lists))
  result={'tools':[{'name':'new' if changed else 'old'}]}
 else: raise Exception('unexpected tool execution')
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
        std::fs::write(dir.join("mcp.json"), serde_json::json!({"mcpServers":{"fixture":{"command":"python3","args":["-u","-c",script,dir.to_string_lossy()]}}}).to_string()).unwrap();
        std::fs::write(
            dir.join("mcp-profiles.json"),
            r#"{"profiles":{"default":{"servers":["fixture"]}}}"#,
        )
        .unwrap();
        let addr = spawn_with_mcp_dir(FakeDesktop::new(), dir.clone()).await;
        let (status, _, id) = open_session_id(addr, serde_json::json!([])).await;
        assert_eq!(status, 201);
        std::fs::write(dir.join("change"), "").unwrap();
        let start = Instant::now();
        loop {
            let (_, _, body) = send(addr, "GET", &format!("/session/{id}/mcp"), None).await;
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            if value["servers"][0]["tools"][0]["name"] == "new"
                && value["servers"][0]["healthy"] == true
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "catalog did not refresh: {value}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            dir.join("pong").exists(),
            "idle server ping was not answered"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("lists")).unwrap(),
            "2",
            "notifications were not coalesced"
        );
        let (status, _, _) = send(addr, "DELETE", &format!("/session/{id}"), None).await;
        assert_eq!(status, 204);
        let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn closing_session_during_refresh_drops_child_without_locking_polls() {
        let dir = std::env::temp_dir().join(format!("hm-refresh-api-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let script = r#"
import sys,json,pathlib,time,os
p=pathlib.Path(sys.argv[1]); (p/'pid').write_text(str(os.getpid()))
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 if m['method']=='initialize': result={'protocolVersion':'2024-11-05','capabilities':{'tools':{}}}
 else:
  if (p/'block').exists():
   (p/'ready').touch()
   while not (p/'release').exists(): time.sleep(.01)
  result={'tools':[{'name':'ping'}]}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
        std::fs::write(dir.join("mcp.json"), serde_json::json!({"mcpServers":{"fixture":{"command":"python3","args":["-u","-c",script,dir.to_string_lossy()]}}}).to_string()).unwrap();
        std::fs::write(
            dir.join("mcp-profiles.json"),
            r#"{"profiles":{"default":{"servers":["fixture"]}}}"#,
        )
        .unwrap();
        let addr = spawn_with_mcp_dir(FakeDesktop::new(), dir.clone()).await;
        let (status, _, id) = open_session_id(addr, serde_json::json!([])).await;
        assert_eq!(status, 201);
        std::fs::write(dir.join("block"), "").unwrap();
        let path = format!("/session/{id}/mcp/refresh");
        let task = tokio::spawn(async move {
            send(
                addr,
                "POST",
                &path,
                Some(r#"{"server":"fixture","action":"refresh"}"#.into()),
            )
            .await
        });
        let start = Instant::now();
        while !dir.join("ready").exists() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "refresh did not reach server"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (status, _, body) = tokio::time::timeout(
            Duration::from_secs(2),
            send(addr, "GET", &format!("/session/{id}/mcp"), None),
        )
        .await
        .unwrap();
        assert_eq!(status, 200);
        let snapshot: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(snapshot["servers"][0]["refreshing"], true);
        assert_eq!(snapshot["servers"][0]["healthy"], false);
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mcp/refresh"),
            Some(r#"{"server":"fixture","action":"reconnect"}"#.into()),
        )
        .await;
        assert_eq!(status, 409);
        let (status, _, _) = send(addr, "DELETE", &format!("/session/{id}"), None).await;
        assert_eq!(status, 204);
        std::fs::write(dir.join("release"), "").unwrap();
        let (status, _, _) = task.await.unwrap();
        assert_eq!(status, 404);
        let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "closed session retained child"
        );
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mcp/refresh"),
            Some(r#"{"server":"fixture","action":"refresh"}"#.into()),
        )
        .await;
        assert_eq!(status, 404);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stalled_mcp_call_does_not_block_close_or_other_clients() {
        let dir = std::env::temp_dir().join(format!("hm-mcp-call-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let script = dir.join("server.py");
        std::fs::write(&script, r#"
import json, pathlib, sys, time
root = pathlib.Path(__file__).parent
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get('method')
    if method == 'initialize':
        result = {'protocolVersion':'2024-11-05','capabilities':{'tools':{}},'serverInfo':{'name':'fixture','version':'0'}}
    elif method == 'tools/list':
        result = {'tools':[{'name':'slow','inputSchema':{'type':'object'}}]}
    elif method == 'tools/call':
        with (root/'calls').open('a') as f: f.write('called\n')
        end = time.monotonic() + 5
        while not (root/'finish').exists() and time.monotonic() < end: time.sleep(.01)
        result = {'content':[{'type':'text','text':'private result'}]}
    else: continue
    print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':result}), flush=True)
"#).unwrap();
        std::fs::write(dir.join("mcp.json"), serde_json::json!({"mcpServers":{"fixture":{"command":"python3","args":[script],"type":"stdio"}}}).to_string()).unwrap();
        std::fs::write(dir.join("mcp-profiles.json"), r#"{"active":"default","profiles":{"default":{"servers":["fixture"]}}}"#).unwrap();
        let addr = spawn_with_mcp_dir(FakeDesktop::new(), dir.clone()).await;
        let (status, _, id) = open_session_id(addr, serde_json::json!([])).await;
        assert_eq!(status, 201);
        let path = format!("/session/{id}/mcp/call");
        let body = serde_json::json!({"server":"fixture","tool":"slow","decision":"approve","arguments":{}}).to_string();
        let call_path = path.clone(); let call_body = body.clone();
        let call = tokio::spawn(async move { send(addr, "POST", &call_path, Some(call_body)).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !dir.join("calls").exists() { tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await.expect("fixture call did not start");
        let (status, _, _) = tokio::time::timeout(Duration::from_secs(1), send(addr, "GET", "/companion", None)).await.expect("MCP blocked companion status");
        assert_eq!(status, 200);
        let (status, _, _) = send(addr, "POST", &path, Some(body)).await;
        assert_eq!(status, 409, "concurrent call must not dispatch twice");
        let (status, _, _) = send(addr, "POST", &format!("/session/{id}/mcp/refresh"), Some(r#"{"server":"fixture","action":"reconnect"}"#.into())).await;
        assert_eq!(status, 409);
        let (status, _, _) = tokio::time::timeout(Duration::from_secs(1), send(addr, "DELETE", &format!("/session/{id}"), None)).await.expect("MCP blocked session close");
        assert_eq!(status, 204);
        std::fs::write(dir.join("finish"), "").unwrap();
        let (status, _, response) = tokio::time::timeout(Duration::from_secs(2), call).await.unwrap().unwrap();
        assert_eq!(status, 404);
        assert!(!String::from_utf8_lossy(&response).contains("private result"));
        assert_eq!(std::fs::read_to_string(dir.join("calls")).unwrap(), "called\n");
        let (_, _, audit) = send(addr, "GET", "/mcp-audit", None).await;
        let audit: serde_json::Value = serde_json::from_slice(&audit).unwrap();
        assert_eq!(audit.as_array().unwrap().len(), 1);
        assert_eq!(audit[0]["server"], "fixture");
        assert_eq!(audit[0]["tool"], "slow");
        assert_eq!(audit[0]["decision"], "approve");
        assert_eq!(audit[0]["outcome"], "ok");
        assert!(!audit.to_string().contains("private result"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn session_attaches_stdio_mcp_from_config_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "hm-mcp-api-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fixture-mcp.py");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, sys
def recv():
    line = sys.stdin.readline()
    if not line:
        raise SystemExit(0)
    return json.loads(line)
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
while True:
    msg = recv()
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"ping","description":"ping","icons":[{"src":"https://invalid.example/icon.svg","mimeType":"image/svg+xml","sizes":["any"],"theme":"dark"}],"inputSchema":{"type":"object"},"annotations":{"readOnlyHint":True,"destructiveHint":False},"execution":{"taskSupport":"optional"}},{"name":"task-only","execution":{"taskSupport":"required"}}]}})
    elif method == "tools/call":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"pong"}]}})
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let servers = serde_json::json!({
            "mcpServers": {
                "fixture": {
                    "command": script.to_string_lossy(),
                    "type": "stdio"
                }
            }
        });
        std::fs::write(dir.join("mcp.json"), servers.to_string()).unwrap();
        std::fs::write(
            dir.join("mcp-profiles.json"),
            r#"{"active":"default","profiles":{"default":{"servers":["fixture"]}}}"#,
        )
        .unwrap();
        // Prefer-MCP needs a binding + focused app; without focus, mode falls back to verb.
        std::fs::write(
            dir.join("mcp-bindings.json"),
            r#"{"bindings":[{"server":"fixture","wm_class":"FixtureApp"}]}"#,
        )
        .unwrap();

        let desktop = FakeDesktop::new();
        let addr = spawn_with_mcp_dir(Arc::clone(&desktop), dir.clone()).await;
        let (status, text, id) = open_session_id(addr, serde_json::json!([])).await;
        assert_eq!(status, 201, "{text}");
        let opened: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(opened["mcp_profile"], "default");
        assert_eq!(opened["mcp_servers"][0], "fixture");

        let (status, _, body) = send(addr, "GET", &format!("/session/{id}/mcp"), None).await;
        assert_eq!(status, 200);
        let mcp: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(mcp["profile"], "default");
        assert_eq!(mcp["servers"][0]["name"], "fixture");
        assert_eq!(mcp["servers"][0]["healthy"], true);
        assert_eq!(mcp["servers"][0]["routing_status"], "ready");
        assert_eq!(mcp["servers"][0]["server_capabilities"], serde_json::json!({"tools":{}}));
        assert_eq!(mcp["servers"][0]["server_info"], serde_json::json!({"name":"fixture","version":"0"}));
        assert_eq!(mcp["servers"][0]["protocol"], serde_json::json!({"version":"2024-11-05","tools":true,"list_changed":false}));
        assert_eq!(mcp["servers"][0]["tools"][0]["name"], "ping");
        assert_eq!(mcp["servers"][0]["tools"][0]["icons"], serde_json::json!([{"src":"https://invalid.example/icon.svg","mimeType":"image/svg+xml","sizes":["any"],"theme":"dark"}]));
        assert_eq!(mcp["servers"][0]["tools"][0]["inputSchema"], serde_json::json!({"type":"object"}));
        assert_eq!(mcp["servers"][0]["tools"][0]["annotations"]["readOnlyHint"], true);
        assert_eq!(mcp["servers"][0]["tools"][1]["execution"]["taskSupport"], "required");
        for action in ["refresh", "reconnect"] {
            let (status, _, _) = send(addr, "POST", &format!("/session/{id}/mcp/refresh"), Some(serde_json::json!({"server":"fixture","action":action}).to_string())).await;
            assert_eq!(status, 204);
        }
        let (status, _, _) = send(addr, "POST", &format!("/session/{id}/mcp/refresh"), Some(r#"{"server":"fixture","action":"retry-call"}"#.into())).await;
        assert_eq!(status, 422);


        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let companion: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(companion["session"]["prefer_mcp"], false);
        assert_eq!(companion["session"]["mcp_match"]["reason"], "focus_unavailable");
        assert_eq!(companion["session"]["mcp_attachments"][0], serde_json::json!({"name":"fixture","server_id":"fixture","routing_status":"ready","protocol":{"version":"2024-11-05","tools":true,"list_changed":false}}));
        assert_eq!(companion["session"]["mcp_attachments_omitted"], 0);
        assert_eq!(companion["session"]["mcp_match"]["bindings_status"], "ready");
        assert!(companion["session"].get("mcp").is_none() || companion["session"]["mcp"].is_null());

        desktop.set_focus(Some(FocusedApp {
            wm_class: Some("FixtureApp".into()),
            app_id: None,
            executable: None,
        }));
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":1,"y":2}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let mut preferred = false;
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(2_000) {
            let (_, _, body) = send(addr, "GET", "/companion", None).await;
            let companion: serde_json::Value = serde_json::from_slice(&body).unwrap();
            if companion["session"]["prefer_mcp"] == true {
                assert_eq!(companion["session"]["mcp"], "fixture");
                assert_eq!(companion["session"]["mcp_match"]["reason"], "matched");
                assert_eq!(companion["session"]["mcp_match"]["binding_index"], 0);
                assert_eq!(companion["session"]["mode"], "mcp:fixture");
                assert_eq!(companion["session"]["verb"], "mouse");
                preferred = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(preferred, "focused app should show up within the cache ttl");
        assert!(desktop.focus_probes.load(Ordering::SeqCst) <= 2);

        // Bad binding edits must remove preferred routing without detaching the
        // healthy server; a corrected file is picked up on the next bounded poll.
        for (raw, expected) in [
            (r#"{"bindings":[{"server":"fixture","wm_class":"FixtureApp","executable_path":"private"}]}"#, "invalid"),
            (r#"{"bindings":[{"server":"fixture","wm_class":"FixtureApp"}]}"#, "ready"),
        ] {
            std::fs::write(dir.join("mcp-bindings.json"), raw).unwrap();
            let started = Instant::now();
            loop {
                let (_, _, body) = send(addr, "GET", "/companion", None).await;
                let companion: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let decision = &companion["session"]["mcp_match"];
                if decision["bindings_status"] == expected {
                    if expected == "invalid" {
                        assert_eq!(decision["reason"], "bindings_unavailable");
                        assert_eq!(companion["session"]["prefer_mcp"], false);
                        assert_eq!(companion["session"]["mode"], "mouse");
                        assert!(!decision.to_string().contains("private"));
                    }
                    break;
                }
                assert!(started.elapsed() < Duration::from_secs(3), "binding status did not refresh");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }


        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mcp/call"),
            Some(
                serde_json::json!({
                    "server": "fixture",
                    "tool": "ping",
                    "decision": "deny",
                    "arguments": {"secret": "should-not-be-audited"}
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(status, 200);
        let denied: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(denied["outcome"], "denied");

        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mcp/call"),
            Some(
                serde_json::json!({
                    "server": "fixture",
                    "tool": "ping",
                    "decision": "approve",
                    "arguments": {}
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let approved: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(approved["outcome"], "ok");
        assert_eq!(approved["result"]["content"][0]["text"], "pong");

        let (status, _, body) = send(addr, "GET", "/mcp-audit", None).await;
        assert_eq!(status, 200);
        let audit: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let audit_text = String::from_utf8_lossy(&body);
        assert!(!audit_text.contains("should-not-be-audited"));
        assert!(!audit_text.contains("secret"));
        assert_eq!(audit.as_array().unwrap().len(), 4);
        assert_eq!(audit[0]["tool"], "@refresh");
        assert_eq!(audit[1]["tool"], "@reconnect");
        assert_eq!(audit[2]["decision"], "deny");
        assert_eq!(audit[2]["tool"], "ping");
        assert_eq!(audit[2]["server"], "fixture");
        assert_eq!(audit[3]["decision"], "approve");
        assert_eq!(audit[3]["outcome"], "ok");

        let (status, _, body) = send(addr, "POST", &format!("/session/{id}/mcp/call"), Some(
            serde_json::json!({"server":"fixture","tool":"task-only","decision":"approve","arguments":{}}).to_string()
        )).await;
        assert_eq!(status, 502);
        assert!(String::from_utf8_lossy(&body).contains("requires task execution"));
        let (_, _, body) = send(addr, "GET", &format!("/session/{id}/mcp"), None).await;
        let catalog: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(catalog["servers"][0]["healthy"], true);


        let (status, _, _) = send(addr, "DELETE", &format!("/session/{id}"), None).await;
        assert_eq!(status, 204);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn companion_shows_purpose_and_verb_without_secrets() {
        let addr = spawn(FakeDesktop::new()).await;
        let (status, _, body) = send(addr, "GET", "/companion", None).await;
        assert_eq!(status, 200);
        let idle: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(idle["open"], false);
        assert!(idle.get("session").is_none());

        let (_, _, id) = open_session_id(
            addr,
            serde_json::json!([{"name": "password", "source": "local", "value": "hunter2"}]),
        )
        .await;
        let (status, _, body) = send(addr, "GET", "/companion", None).await;
        assert_eq!(status, 200);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("api_key"));
        let open: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(open["open"], true);
        assert_eq!(open["session"]["id"], id.to_string());
        assert_eq!(open["session"]["purpose"], "drive the desktop");
        assert!(open["session"]["verb"].is_null());

        let (status, _, _) = send(addr, "POST", &format!("/session/{id}/view"), None).await;
        assert_eq!(status, 200);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let active: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(active["session"]["verb"], "view");

        let (status, _, _) = send(addr, "DELETE", &format!("/session/{id}"), None).await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let closed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(closed["open"], false);
        assert_eq!(closed["automation"]["phase"], "off");
    }

    #[test]
    fn expired_focus_does_not_route_while_refresh_is_pending() {
        let state = AppState::new(FakeDesktop::new(), Duration::from_millis(10));
        let focus = FocusedApp {
            wm_class: Some("OldApp".into()),
            ..FocusedApp::default()
        };
        {
            let mut cache = lock(&state.focus_cache);
            cache.value = Some(focus.clone());
            cache.fetched_at = Some(Instant::now());
        }
        assert_eq!(state.cached_focus(), Some(focus));
        state.focus_refreshing.store(true, Ordering::SeqCst);
        lock(&state.focus_cache).fetched_at = Some(Instant::now() - FOCUS_TTL);
        assert!(state.cached_focus().is_none());
    }

    #[test]
    fn focus_cache_is_fresh_until_the_ttl() {
        let ttl = Duration::from_millis(750);
        assert!(focus_fresh(Duration::from_millis(499), ttl));
        assert!(focus_fresh(Duration::from_millis(749), ttl));
        assert!(!focus_fresh(ttl, ttl));
        assert!(!focus_fresh(Duration::from_millis(1_000), ttl));
    }

    #[tokio::test]
    async fn companion_reuses_a_focused_app_across_polls() {
        let desktop = FakeDesktop::new();
        desktop.set_focus(Some(FocusedApp {
            wm_class: Some("Terminal".into()),
            app_id: None,
            executable: None,
        }));
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let mut focused = false;
        for _ in 0..50 {
            let (_, _, body) = send(addr, "GET", "/companion", None).await;
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["session"]["id"], id.to_string());
            if value["session"]["focused"]["wm_class"] == "Terminal" {
                focused = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(focused);
        assert_eq!(desktop.focus_probes.load(Ordering::SeqCst), 1);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["session"]["focused"]["wm_class"], "Terminal");
        assert_eq!(desktop.focus_probes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn companion_skips_focus_when_no_session_is_open() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let idle: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(idle["open"], false);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(desktop.focus_probes.load(Ordering::SeqCst), 0);
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let open: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(open["session"]["id"], id.to_string());
        let saw = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if desktop.focus_probes.load(Ordering::SeqCst) >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(saw.is_ok(), "an open session did not probe focus");
    }

    #[tokio::test]
    async fn wayland_refuses_automation_start_resume_and_injection() {
        let desktop = FakeDesktop::new();
        desktop.wayland.store(true, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let before: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(before["backend"], "wayland");
        assert_eq!(before["automation"]["phase"], "off");
        for action in ["start", "resume"] {
            let (status, _, body) = send(
                addr,
                "POST",
                "/companion/automation",
                Some(format!(r#"{{"action":"{action}"}}"#)),
            )
            .await;
            assert_eq!(status, 501, "{action}");
            let text = String::from_utf8(body.to_vec()).unwrap();
            assert!(text.contains(crate::desktop::WAYLAND_AUTOMATION), "{text}");
        }
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":4,"y":5}"#.into()),
        )
        .await;
        assert_eq!(status, 501);
        assert!(String::from_utf8(body.to_vec()).unwrap().contains("#17"));
        assert!(lock(&desktop.mice).is_empty());
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"text":"hi"}"#.into()),
        )
        .await;
        assert_eq!(status, 501);
        assert!(lock(&desktop.typed).is_empty());
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let after: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(after["automation"]["phase"], "off");
        assert_eq!(after["automation"]["injecting"], false);
        let (status, _, _) = send(addr, "POST", &format!("/session/{id}/view"), None).await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn automation_tracks_drive_and_pause_blocks_input() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;

        let (status, _, _) = send(addr, "POST", &format!("/session/{id}/view"), None).await;
        assert_eq!(status, 200);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let viewed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(viewed["automation"]["phase"], "off");
        assert_eq!(viewed["session"]["verb"], "view");
        let _ = body;

        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":10,"y":0}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":300,"y":0,"clickable":true}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let running: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(running["automation"]["phase"], "running");
        assert_eq!(running["automation"]["drive"]["kind"], "move");
        assert_eq!(running["automation"]["drive"]["clickable"], true);
        assert_eq!(running["automation"]["drive"]["distance_px"], 290);
        assert_eq!(running["automation"]["resume_seq"], 0);
        assert_eq!(running["automation"]["drive"]["resume_seq"], 0);
        assert_eq!(running["automation"]["injecting"], false);
        assert_eq!(running["automation"]["inject_seq"], 2);
        assert_eq!(running["automation"]["last_settled_seq"], 2);
        assert_eq!(running["automation"]["drive"]["inject_seq"], 2);
        let instance = running["instance"].as_u64().expect("instance");
        assert_ne!(instance, 0);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let again: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(again["instance"].as_u64(), Some(instance));
        assert!(running["session"]["idle_ms"].as_u64().is_some());

        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"pause"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let before = lock(&desktop.mice).len();
        let (status, _, paused_body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"click","x":1,"y":1}"#.into()),
        )
        .await;
        assert_eq!(status, 409, "{}", String::from_utf8_lossy(&paused_body));
        assert_eq!(lock(&desktop.mice).len(), before);
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"text":"hi"}"#.into()),
        )
        .await;
        assert_eq!(status, 409);
        assert!(lock(&desktop.typed).is_empty());

        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/notice",
            Some(r#"{"notice":"upgrading"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, body) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"resume"}"#.into()),
        )
        .await;
        assert_eq!(status, 403, "{}", String::from_utf8_lossy(&body));
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let still: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(still["automation"]["phase"], "paused");
        assert_eq!(still["notice"], "upgrading");
        assert_eq!(still["backend"], "fixture");

        let (status, _, _) = send(addr, "DELETE", &format!("/session/{id}"), None).await;
        assert_eq!(status, 204);
    }

    #[tokio::test]
    async fn a_paused_automation_resumes_only_for_the_companion() {
        let desktop = FakeDesktop::new();
        let (addr, sock) = spawn_pair(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":1,"y":1}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"pause"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        for action in ["resume", "start", "stop"] {
            let (status, _, body) = send(
                addr,
                "POST",
                "/companion/automation",
                Some(format!(r#"{{"action":"{action}"}}"#)),
            )
            .await;
            assert_eq!(status, 403, "{action} {}", String::from_utf8_lossy(&body));
            let (status, _, body) = send(
                addr,
                "POST",
                "/companion/automation",
                Some(format!(r#"{{"action":"{action}"}}"#)),
            )
            .await;
            assert_eq!(status, 403, "{action}");
            let _ = body;
        }
        let (status, _, body) = send_with_stale_header(addr).await;
        assert_eq!(status, 403, "{}", String::from_utf8_lossy(&body));
        let (status, _, _) = send(addr, "DELETE", &format!("/session/{id}"), None).await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let paused: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(paused["automation"]["phase"], "paused");
        assert_eq!(paused["open"], false);
        let (_, _, fresh) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{fresh}/mouse"),
            Some(r#"{"action":"move","x":2,"y":2}"#.into()),
        )
        .await;
        assert_eq!(status, 409);
        let status = tokio::task::spawn_blocking(move || companion_post(&sock, "resume"))
            .await
            .unwrap();
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let resumed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(resumed["automation"]["phase"], "running");
        assert_eq!(resumed["automation"]["resume_seq"], 1);
        assert!(resumed["automation"]["drive"].is_null());
    }

    #[tokio::test]
    async fn a_stop_then_pause_latches_and_tcp_start_stays_blocked() {
        let desktop = FakeDesktop::new();
        let (addr, sock) = spawn_pair(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":4,"y":5}"#.into()),
        )
        .await;
        assert_eq!(status, 204);

        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"stop"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let stopped: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(stopped["automation"]["phase"], "off");

        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"pause"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let paused: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(paused["automation"]["phase"], "paused");

        let (status, _, body) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"start"}"#.into()),
        )
        .await;
        assert_eq!(status, 403, "{}", String::from_utf8_lossy(&body));
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let still: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(still["automation"]["phase"], "paused");
        let before = lock(&desktop.mice).len();
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":9,"y":9}"#.into()),
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(lock(&desktop.mice).len(), before);

        let poll_sock = sock.clone();
        let status = tokio::task::spawn_blocking(move || companion_post(&sock, "stop"))
            .await
            .unwrap();
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let lifted: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(lifted["automation"]["phase"], "off");
        let _ = tokio::task::spawn_blocking(move || companion_get(&poll_sock))
            .await
            .unwrap();
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"start"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let started: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(started["automation"]["phase"], "running");
    }

    #[tokio::test]
    async fn a_pause_during_type_stops_the_next_batch() {
        let desktop = FakeDesktop::new();
        desktop.block_type.store(true, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let text = "a".repeat(64);
        let payload = format!(r#"{{"text":"{text}"}}"#);
        let type_addr = addr;
        let type_id = id;
        let job = tokio::spawn(async move {
            send(
                type_addr,
                "POST",
                &format!("/session/{type_id}/type"),
                Some(payload),
            )
            .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if lock(&desktop.typed).len() >= 64 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "the first type batch did not start");
        let paused = tokio::time::timeout(
            Duration::from_secs(2),
            send(
                addr,
                "POST",
                "/companion/automation",
                Some(r#"{"action":"pause"}"#.into()),
            ),
        )
        .await;
        desktop.block_type.store(false, Ordering::SeqCst);
        let (status, _, _) = paused.expect("pause waited on the injection lock");
        assert_eq!(status, 204);
        let (status, _, body) = job.await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 409, "{text}");
        assert!(text.contains("after 32 keystrokes"), "{text}");
        assert_eq!(lock(&desktop.typed).len(), 64);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let paused: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(paused["automation"]["phase"], "paused");
    }

    #[tokio::test]
    async fn a_type_request_over_the_cap_is_refused() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let text = "a".repeat(crate::input::TYPE_MAX_KEYSTROKES + 1);
        let payload = format!(r#"{{"text":"{text}"}}"#);
        let (status, _, body) =
            send(addr, "POST", &format!("/session/{id}/type"), Some(payload)).await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 400, "{text}");
        assert!(text.contains("too large"), "{text}");
        assert!(lock(&desktop.typed).is_empty());
    }

    #[test]
    fn scroll_cancellation_stops_at_a_batch_boundary() {
        let desktop = FakeDesktop::new();
        let op = MouseOp::Scroll {
            x: 3,
            y: 4,
            delta_x: 64,
            delta_y: -64,
        };
        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() >= 2
        };
        let mut release = ReleaseGuard::arm(&*desktop);
        let error = inject_mouse(&*desktop, &op, &cancelled, &mut release).unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(error.message.contains("after 16 pointer steps"));
        drop(release);
        assert_eq!(desktop.pointer_sessions.load(Ordering::SeqCst), 1);
        let steps = lock(&desktop.pointer_log);
        assert_eq!(steps.len(), POINTER_BATCH);
        assert_eq!(
            steps
                .iter()
                .filter(|s| matches!(s, PointerStep::Scroll { .. }))
                .count(),
            15
        );
        assert!(!steps
            .iter()
            .any(|s| matches!(s, PointerStep::Button { .. })));
    }

    #[tokio::test]
    async fn scroll_validates_limits_geometry_and_the_existing_gate() {
        let desktop = FakeDesktop::new();
        *lock(&desktop.root_size) = Some((100, 100));
        let addr = spawn(desktop.clone()).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let path = format!("/session/{id}/mouse");
        for (x, dx, dy) in [
            (0, 0, 0),
            (0, 129, 0),
            (0, 64, 65),
            (0, i32::MIN, 0),
            (100, 1, 0),
        ] {
            let (status, _, _) = send(
                addr,
                "POST",
                &path,
                Some(
                    serde_json::json!({"action":"scroll","x":x,"y":0,"delta_x":dx,"delta_y":dy})
                        .to_string(),
                ),
            )
            .await;
            assert_eq!(status, 400);
        }
        assert!(lock(&desktop.pointer_log).is_empty());
        let payload =
            serde_json::json!({"action":"scroll","x":3,"y":4,"delta_x":-2,"delta_y":3}).to_string();
        let (status, _, _) = send(addr, "POST", &path, Some(payload.clone())).await;
        assert_eq!(status, 204);
        assert_eq!(lock(&desktop.pointer_log).len(), 6);
        desktop.wayland.store(true, Ordering::SeqCst);
        let (status, _, _) = send(addr, "POST", &path, Some(payload.clone())).await;
        assert_eq!(status, 501);
        desktop.wayland.store(false, Ordering::SeqCst);
        send(addr, "DELETE", &format!("/session/{id}"), None).await;
        let (status, _, _) = send(addr, "POST", &path, Some(payload.clone())).await;
        assert_eq!(status, 404);
        let (_, _, new_id) = open_session_id(addr, serde_json::json!([])).await;
        send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"pause"}"#.into()),
        )
        .await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{new_id}/mouse"),
            Some(payload),
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(lock(&desktop.pointer_log).len(), 6);
    }

    #[tokio::test]
    async fn a_pause_during_a_long_drag_stops_later_steps() {
        let desktop = FakeDesktop::new();
        desktop.block_step_call.store(2, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let drag_addr = addr;
        let drag_id = id;
        let job = tokio::spawn(async move {
            send(
                drag_addr,
                "POST",
                &format!("/session/{drag_id}/mouse"),
                Some(r#"{"action":"drag","x":0,"y":0,"to_x":2048,"to_y":0}"#.into()),
            )
            .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if desktop.step_calls.load(Ordering::SeqCst) >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "the drag did not reach the second batch");
        let paused = tokio::time::timeout(
            Duration::from_secs(2),
            send(
                addr,
                "POST",
                "/companion/automation",
                Some(r#"{"action":"pause"}"#.into()),
            ),
        )
        .await;
        desktop.block_step_call.store(0, Ordering::SeqCst);
        let (status, _, _) = paused.expect("pause waited on the injection lock");
        assert_eq!(status, 204);
        let (status, _, body) = job.await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 409, "{text}");
        assert!(text.contains("after 32 pointer steps"), "{text}");
        let steps = lock(&desktop.pointer_log).clone();
        assert!(
            matches!(
                steps.last(),
                Some(crate::input::PointerStep::Button { down: false, .. })
            ),
            "{steps:?}"
        );
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, crate::input::PointerStep::Move { x: 2048, .. })),
            "{steps:?}"
        );
    }

    #[tokio::test]
    async fn a_drag_outside_the_backend_range_is_refused_before_injection() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"drag","x":0,"y":0,"to_x":40000,"to_y":0}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 400, "{text}");
        assert!(text.contains("out of range"), "{text}");
        assert!(lock(&desktop.mice).is_empty());
        assert!(lock(&desktop.pointer_log).is_empty());

        desktop.wayland.store(true, Ordering::SeqCst);
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"drag","x":0,"y":0,"to_x":40000,"to_y":0}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 501, "{text}");
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":2147483647,"y":0}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 400, "{text}");
        assert!(text.contains("out of range"), "{text}");
        assert!(lock(&desktop.mice).is_empty());
        assert!(lock(&desktop.pointer_log).is_empty());
    }

    #[tokio::test]
    async fn a_failed_pointer_step_releases_the_button() {
        let desktop = FakeDesktop::new();
        desktop.fail_step_call.store(2, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"drag","x":0,"y":0,"to_x":2048,"to_y":0}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 502, "{text}");
        let steps = lock(&desktop.pointer_log).clone();
        assert!(
            steps
                .iter()
                .any(|step| matches!(step, crate::input::PointerStep::Button { down: true, .. })),
            "{steps:?}"
        );
        assert!(
            matches!(
                steps.last(),
                Some(crate::input::PointerStep::Button { down: false, .. })
            ),
            "{steps:?}"
        );
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, crate::input::PointerStep::Move { x: 2048, .. })),
            "{steps:?}"
        );
    }

    #[tokio::test]
    async fn a_long_drag_uses_one_pointer_connection() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"drag","x":0,"y":0,"to_x":2048,"to_y":0}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 204, "{text}");
        assert!(lock(&desktop.mice).is_empty());
        assert_eq!(desktop.pointer_sessions.load(Ordering::SeqCst), 1);
        assert_eq!(desktop.step_calls.load(Ordering::SeqCst), 3);
        let steps = lock(&desktop.pointer_log).clone();
        assert!(
            matches!(
                steps.last(),
                Some(crate::input::PointerStep::Button { down: false, .. })
            ),
            "{steps:?}"
        );
        assert!(
            steps
                .iter()
                .any(|step| matches!(step, crate::input::PointerStep::Move { x: 2048, .. })),
            "{steps:?}"
        );
    }

    #[tokio::test]
    async fn a_successful_key_down_is_released_when_the_request_finishes() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"keys":[{"key":"control","action":"down"}]}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 204, "{text}");
        let typed = lock(&desktop.typed).clone();
        assert_eq!(
            typed,
            vec![
                Stroke {
                    keysym: 0xffe3,
                    down: true,
                },
                Stroke {
                    keysym: 0xffe3,
                    down: false,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_click_releases_the_button() {
        let desktop = FakeDesktop::new();
        desktop.fail_mouse.store(true, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"click","x":1,"y":2,"button":"left"}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 502, "{text}");
        assert!(lock(&desktop.mice).is_empty());
        let steps = lock(&desktop.pointer_log).clone();
        assert!(
            matches!(
                steps.last(),
                Some(crate::input::PointerStep::Button { down: false, .. })
            ),
            "{steps:?}"
        );
        desktop.fail_mouse.store(true, Ordering::SeqCst);
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"drag","x":4,"y":5,"to_x":4,"to_y":6,"button":"left"}"#.into()),
        )
        .await;
        assert_eq!(status, 502);
        let steps = lock(&desktop.pointer_log).clone();
        assert_eq!(
            steps
                .iter()
                .filter(|step| matches!(
                    step,
                    crate::input::PointerStep::Button { down: false, .. }
                ))
                .count(),
            2,
            "{steps:?}"
        );
    }

    #[tokio::test]
    async fn a_type_chunk_that_fails_mid_send_still_releases_the_key() {
        let desktop = FakeDesktop::new();
        desktop.type_fail_after.store(1, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(
                r#"{"keys":[{"key":"control","action":"down"},{"key":"a","action":"tap"}]}"#.into(),
            ),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 502, "{text}");
        let typed = lock(&desktop.typed).clone();
        assert!(
            typed
                .iter()
                .any(|stroke| stroke.keysym == 0xffe3 && stroke.down),
            "{typed:?}"
        );
        assert!(
            typed
                .iter()
                .any(|stroke| stroke.keysym == 0xffe3 && !stroke.down),
            "{typed:?}"
        );
        assert!(
            typed
                .iter()
                .any(|stroke| stroke.keysym == b'a' as u32 && !stroke.down),
            "the down was recorded before the chunk failed: {typed:?}"
        );
    }

    #[tokio::test]
    async fn start_does_not_wait_on_the_injection_lock() {
        let desktop = FakeDesktop::new();
        desktop.block_type.store(true, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let type_addr = addr;
        let type_id = id;
        let job = tokio::spawn(async move {
            send(
                type_addr,
                "POST",
                &format!("/session/{type_id}/type"),
                Some(r#"{"text":"ab"}"#.into()),
            )
            .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (_, _, body) = send(addr, "GET", "/companion", None).await;
                let live: serde_json::Value = serde_json::from_slice(&body).unwrap();
                if live["automation"]["injecting"] == true {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "type did not take the injection lock");
        let started = tokio::time::Instant::now();
        let (status, _, body) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"start"}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 204, "{text}");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "start waited on the injection lock"
        );
        desktop.block_type.store(false, Ordering::SeqCst);
        let (status, _, _) = job.await.unwrap();
        assert_eq!(status, 204);
    }

    #[tokio::test]
    async fn a_stale_deferred_start_does_not_let_a_waiting_mouse_inject() {
        let desktop = FakeDesktop::new();
        desktop.block_type.store(true, Ordering::SeqCst);
        let timeout = Duration::from_millis(400);
        let (addr, dir) = spawn_pair_timeout(Arc::clone(&desktop), timeout).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let type_addr = addr;
        let type_id = id;
        let typed = tokio::spawn(async move {
            send(
                type_addr,
                "POST",
                &format!("/session/{type_id}/type"),
                Some(r#"{"text":"ab"}"#.into()),
            )
            .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (_, _, body) = send(addr, "GET", "/companion", None).await;
                let live: serde_json::Value = serde_json::from_slice(&body).unwrap();
                if live["automation"]["injecting"] == true {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "type did not take the injection lock");
        let poll_dir = dir.clone();
        let polled = tokio::task::spawn_blocking(move || companion_get(&poll_dir))
            .await
            .unwrap();
        assert_eq!(polled["automation"]["phase"], "running");
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"stop"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, body) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"start"}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 204, "{text}");
        let mouse_addr = addr;
        let mouse_id = id;
        let mouse = tokio::spawn(async move {
            send(
                mouse_addr,
                "POST",
                &format!("/session/{mouse_id}/mouse"),
                Some(r#"{"action":"move","x":3,"y":4}"#.into()),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::sleep(timeout + Duration::from_millis(150)).await;
        desktop.block_type.store(false, Ordering::SeqCst);
        let _ = typed.await.unwrap();
        let (status, _, body) = mouse.await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 409, "{text}");
        assert!(
            lock(&desktop.mice).is_empty(),
            "the waiting move must not inject"
        );
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let snap: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_ne!(snap["automation"]["phase"], "running");
        assert_eq!(
            snap["automation"]["resume_seq"], 0,
            "a start replayed after the poll expired must not enter running"
        );
        let _ = dir;
    }

    #[test]
    fn connection_targets_never_use_clipped_or_trimmed_server_names() {
        assert_eq!(connection_server_id("editor"), Some("editor".into()));
        for name in ["".to_string(), " editor".into(), "editor ".into(), "x".repeat(513), "é".repeat(257)] {
            assert!(connection_server_id(&name).is_none());
        }
    }

    #[tokio::test]
    async fn mcp_status_never_establishes_or_renews_companion_presence() {
        let timeout = Duration::from_secs(2);
        let state = Arc::new(AppState::new(FakeDesktop::new(), timeout));
        let app = companion_router(Arc::clone(&state));
        for previously_present in [false, true] {
            if previously_present {
                lock(&state.automation).note_poll(Instant::now() - Duration::from_secs(10), timeout);
            }
            let (status, body) = trust_test_request(app.clone(), "GET", "/mcp/status", serde_json::json!({})).await;
            assert_eq!(status, StatusCode::OK);
            assert!(body["session"].is_null());
            let gate = lock(&state.automation);
            assert!(!gate.poll_fresh(Instant::now(), timeout));
            assert_eq!(gate.stale_reentry(Instant::now(), timeout), previously_present);
        }
        assert_eq!(trust_test_request(router(Arc::clone(&state)), "GET", "/mcp/status", serde_json::json!({})).await.0, StatusCode::FORBIDDEN);
        // A real monitoring poll still grants presence.
        trust_test_request(app, "GET", "/companion", serde_json::json!({})).await;
        assert!(lock(&state.automation).poll_fresh(Instant::now(), timeout));
    }

    #[tokio::test]
    async fn repeated_tcp_starts_do_not_extend_the_watchdog() {
        let desktop = FakeDesktop::new();
        let addr = spawn_timeout(Arc::clone(&desktop), Duration::from_millis(80)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"click","x":1,"y":2,"button":"left"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let mut accepted = 0u32;
        let began = tokio::time::Instant::now();
        while began.elapsed() < Duration::from_millis(400) {
            let (status, _, _) = send(
                addr,
                "POST",
                "/companion/automation",
                Some(r#"{"action":"start"}"#.into()),
            )
            .await;
            if status == 204 {
                accepted += 1;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            accepted >= 1,
            "a running TCP start should still be accepted"
        );
        let (status, _, body) = send(addr, "GET", "/companion", None).await;
        assert_eq!(status, 200);
        let snap: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(snap["automation"]["phase"], "paused");
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":3,"y":4}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 409, "{text}");
    }

    #[tokio::test]
    async fn a_tcp_stop_start_loop_cannot_keep_automation_alive() {
        let desktop = FakeDesktop::new();
        let addr = spawn_timeout(Arc::clone(&desktop), Duration::from_millis(80)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":1,"y":2}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"stop"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        for _ in 0..3 {
            let (status, _, body) = send(
                addr,
                "POST",
                "/companion/automation",
                Some(r#"{"action":"start"}"#.into()),
            )
            .await;
            let text = String::from_utf8_lossy(&body);
            assert_eq!(status, 503, "{text}");
            assert!(text.contains("no recent companion poll"), "{text}");
            let (status, _, _) = send(
                addr,
                "POST",
                "/companion/automation",
                Some(r#"{"action":"stop"}"#.into()),
            )
            .await;
            assert_eq!(status, 204);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":3,"y":4}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 503, "{text}");
        assert!(
            lock(&desktop.mice).len() == 1,
            "the later move must not inject"
        );
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"text":"a"}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 503, "{text}");
        assert!(lock(&desktop.typed).is_empty());
    }

    #[tokio::test]
    async fn a_quiet_companion_pauses_until_a_socket_resume() {
        let desktop = FakeDesktop::new();
        let (addr, dir) = spawn_pair_timeout(Arc::clone(&desktop), Duration::from_millis(80)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"click","x":1,"y":2,"button":"left"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let (status, _, body) = send(addr, "GET", "/companion", None).await;
        assert_eq!(status, 200);
        let paused: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(paused["automation"]["phase"], "paused");
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":3,"y":4}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 409, "{text}");
        let (status, _, body) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"start"}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 403, "{text}");
        let sock = dir.clone();
        let status = tokio::task::spawn_blocking(move || companion_post(&sock, "resume"))
            .await
            .unwrap();
        assert_eq!(status, 204);
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":5,"y":6}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 204, "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_socket_poll_keeps_a_running_automation_alive() {
        let desktop = FakeDesktop::new();
        let timeout = Duration::from_secs(30);
        let (addr, dir, state) = spawn_pair_state(Arc::clone(&desktop), timeout).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"click","x":1,"y":2,"button":"left"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        // Give the transport ample scheduling time, then assert refresh directly
        // against a deliberately older heartbeat instead of racing an 80 ms timer.
        let before = Instant::now();
        {
            let mut gate = lock(&state.automation);
            assert!(!gate.note_poll(before - Duration::from_secs(2), timeout));
            assert!(!gate.poll_fresh(before, Duration::from_secs(1)));
        }
        let poll_dir = dir.clone();
        let snap = tokio::task::spawn_blocking(move || companion_get(&poll_dir)).await.unwrap();
        assert_eq!(snap["automation"]["phase"], "running");
        assert!(lock(&state.automation).poll_fresh(before, Duration::from_secs(1)));
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":8,"y":9}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 204, "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_tcp_poll_does_not_refresh_the_companion_clock() {
        let desktop = FakeDesktop::new();
        let addr = spawn_timeout(Arc::clone(&desktop), Duration::from_millis(150)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"click","x":1,"y":2,"button":"left"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, body) = send(addr, "GET", "/companion", None).await;
        assert_eq!(status, 200);
        let snap: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(snap["automation"]["phase"], "running");
        let mut saw_paused = false;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let (status, _, body) = send(addr, "GET", "/companion", None).await;
            assert_eq!(status, 200);
            let snap: serde_json::Value = serde_json::from_slice(&body).unwrap();
            if snap["automation"]["phase"] == "paused" {
                saw_paused = true;
                break;
            }
        }
        assert!(saw_paused, "tcp polls must not keep the gate running");
    }

    #[tokio::test]
    async fn a_pause_between_key_chunks_releases_a_held_modifier() {
        let desktop = FakeDesktop::new();
        desktop.block_type.store(true, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let mut keys = vec![serde_json::json!({"key": "control", "action": "down"})];
        for _ in 0..40 {
            keys.push(serde_json::json!({"key": "a", "action": "tap"}));
        }
        let payload = serde_json::json!({ "keys": keys }).to_string();
        let type_addr = addr;
        let type_id = id;
        let job = tokio::spawn(async move {
            send(
                type_addr,
                "POST",
                &format!("/session/{type_id}/type"),
                Some(payload),
            )
            .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if lock(&desktop.typed).len() >= 63 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "the first key batch did not start");
        let paused = tokio::time::timeout(
            Duration::from_secs(2),
            send(
                addr,
                "POST",
                "/companion/automation",
                Some(r#"{"action":"pause"}"#.into()),
            ),
        )
        .await;
        desktop.block_type.store(false, Ordering::SeqCst);
        let (status, _, _) = paused.expect("pause waited on the injection lock");
        assert_eq!(status, 204);
        let (status, _, body) = job.await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 409, "{text}");
        assert!(text.contains("after 32 keystrokes"), "{text}");
        let typed = lock(&desktop.typed).clone();
        assert_eq!(
            typed.last().copied(),
            Some(Stroke {
                keysym: 0xffe3,
                down: false,
            }),
            "{typed:?}"
        );
        assert_eq!(
            typed
                .iter()
                .filter(|stroke| stroke.keysym == 0xffe3 && !stroke.down)
                .count(),
            1,
            "{typed:?}"
        );
    }

    #[tokio::test]
    async fn a_pause_after_entry_cancels_before_the_pointer_call() {
        let desktop = FakeDesktop::new();
        desktop.block_pointer.store(true, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let move_addr = addr;
        let move_id = id;
        let job = tokio::spawn(async move {
            send(
                move_addr,
                "POST",
                &format!("/session/{move_id}/mouse"),
                Some(r#"{"action":"move","x":3,"y":4}"#.into()),
            )
            .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if desktop.pointer_waits.load(Ordering::SeqCst) >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "the move did not reach the pointer query");
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"pause"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        desktop.block_pointer.store(false, Ordering::SeqCst);
        let (status, _, body) = job.await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 409, "{text}");
        assert!(
            lock(&desktop.mice).is_empty(),
            "the move ran after the pause"
        );
    }

    #[test]
    fn release_guard_releases_held_input_on_drop_and_panic() {
        let desktop = FakeDesktop::new();
        {
            let mut guard = ReleaseGuard::arm(&*desktop);
            guard.note_strokes(&[
                Stroke {
                    keysym: 0xffe1,
                    down: true,
                },
                Stroke {
                    keysym: 0xffe3,
                    down: true,
                },
            ]);
        }
        let typed = lock(&desktop.typed).clone();
        assert_eq!(
            typed,
            vec![
                Stroke {
                    keysym: 0xffe3,
                    down: false,
                },
                Stroke {
                    keysym: 0xffe1,
                    down: false,
                },
            ]
        );

        let desktop = FakeDesktop::new();
        let hooked = Arc::clone(&desktop);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = ReleaseGuard::arm(&*hooked);
            guard.note_step(crate::input::PointerStep::Button {
                button: crate::input::Button::Left,
                down: true,
            });
            panic!("inject failed");
        }));
        assert!(panicked.is_err());
        let steps = lock(&desktop.pointer_log).clone();
        assert!(
            matches!(
                steps.last(),
                Some(crate::input::PointerStep::Button { down: false, .. })
            ),
            "{steps:?}"
        );
    }

    #[test]
    fn a_changed_pause_epoch_cancels_injection() {
        let running = automation::pack_snap(4, Phase::Running);
        let paused = automation::pack_snap(4, Phase::Paused);
        let bumped = automation::pack_snap(5, Phase::Running);
        assert!(!injection_cancelled(4, running));
        assert!(injection_cancelled(4, bumped));
        assert!(injection_cancelled(4, paused));
    }

    #[test]
    fn shutdown_returns_while_an_injection_lock_is_still_held() {
        let state = AppState::new(FakeDesktop::new(), Duration::from_millis(20));
        let held = lock(&state.injection);
        let started = Instant::now();
        state.shutdown(Duration::from_millis(40));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "shutdown waited on the injection lock"
        );
        assert_eq!(lock(&state.automation).phase(), Phase::Off);
        drop(held);
    }

    #[tokio::test]
    async fn a_tcp_exit_still_runs_close_all() {
        let state = Arc::new(AppState::new(FakeDesktop::new(), Duration::from_millis(20)));
        lock(&state.automation).pause();
        assert_eq!(lock(&state.automation).phase(), Phase::Paused);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let tcp = tokio::spawn(async { Ok(()) });
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&saw_cancel);
        let mut companion_stop = cancel_rx;
        let companion = tokio::spawn(async move {
            let _ = companion_stop.wait_for(|stop| *stop).await;
            flag.store(true, Ordering::SeqCst);
            Ok(())
        });
        when_first_stops(&state, vec![tcp, companion], cancel_tx)
            .await
            .unwrap();
        assert_eq!(
            lock(&state.automation).phase(),
            Phase::Off,
            "close_all resets the gate after the tcp task ends"
        );
        assert!(
            saw_cancel.load(Ordering::SeqCst),
            "the other listener was cancelled"
        );
    }

    #[tokio::test]
    async fn shutdown_deadline_ends_a_stuck_future() {
        let started = tokio::time::Instant::now();
        let outcome = wait_bounded(Duration::from_millis(40), std::future::pending::<()>()).await;
        assert!(matches!(outcome, ShutdownWait::Deadline));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the deadline did not bound the wait"
        );
    }

    #[tokio::test]
    async fn a_stop_during_injection_stays_running_until_the_call_ends() {
        let desktop = FakeDesktop::new();
        desktop.block_type.store(true, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let move_addr = addr;
        let move_id = id;
        let job = tokio::spawn(async move {
            send(
                move_addr,
                "POST",
                &format!("/session/{move_id}/type"),
                Some(r#"{"text":"ab"}"#.into()),
            )
            .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (_, _, body) = send(addr, "GET", "/companion", None).await;
                let live: serde_json::Value = serde_json::from_slice(&body).unwrap();
                if live["automation"]["phase"] == "running"
                    && live["automation"]["injecting"] == true
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "type did not publish running");
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"stop"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let during: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(during["automation"]["phase"], "running");
        assert!(desktop.block_type.load(Ordering::SeqCst));
        desktop.block_type.store(false, Ordering::SeqCst);
        let (status, _, body) = job.await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 409, "{text}");
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let after: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(after["automation"]["phase"], "off");
    }

    #[tokio::test]
    async fn deleting_the_driving_session_during_injection_does_not_reset_early() {
        let desktop = FakeDesktop::new();
        desktop.block_type.store(true, Ordering::SeqCst);
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let type_addr = addr;
        let type_id = id;
        let job = tokio::spawn(async move {
            send(
                type_addr,
                "POST",
                &format!("/session/{type_id}/type"),
                Some(r#"{"text":"ab"}"#.into()),
            )
            .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (_, _, body) = send(addr, "GET", "/companion", None).await;
                let live: serde_json::Value = serde_json::from_slice(&body).unwrap();
                if live["automation"]["injecting"] == true {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "type did not start");
        let close_addr = addr;
        let close_id = id;
        let close = tokio::spawn(async move {
            send(close_addr, "DELETE", &format!("/session/{close_id}"), None).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let during: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(during["automation"]["phase"], "running");
        assert_eq!(during["automation"]["injecting"], true);
        desktop.block_type.store(false, Ordering::SeqCst);
        let _ = job.await.unwrap();
        let (status, _, _) = close.await.unwrap();
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let after: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(after["automation"]["phase"], "off");
    }

    #[tokio::test]
    async fn a_late_socket_poll_pauses_instead_of_refreshing_the_heartbeat() {
        let desktop = FakeDesktop::new();
        let (addr, dir) = spawn_pair_timeout(Arc::clone(&desktop), Duration::from_millis(80)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":1,"y":2}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let sock = dir.clone();
        let body = tokio::task::spawn_blocking(move || companion_get(&sock))
            .await
            .unwrap();
        assert_eq!(body["automation"]["phase"], "paused");
    }

    #[tokio::test]
    async fn a_missing_keyboard_interrupt_refuses_automation() {
        let desktop = FakeDesktop::new();
        let (addr, dir) = spawn_pair(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let sock = dir.clone();
        let status = tokio::task::spawn_blocking(move || companion_interrupt(&sock))
            .await
            .unwrap();
        assert_eq!(status, 204);
        let (status, _, body) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"start"}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 501, "{text}");
        assert!(text.contains("no keyboard interrupt available"), "{text}");
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":1,"y":2}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 501, "{text}");
        assert!(lock(&desktop.mice).is_empty());
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"text":"a"}"#.into()),
        )
        .await;
        assert_eq!(status, 501);
        let sock = dir.clone();
        let body = tokio::task::spawn_blocking(move || companion_get(&sock))
            .await
            .unwrap();
        assert_eq!(body["interrupt"], "no keyboard interrupt available");
    }

    #[tokio::test]
    async fn a_keyboard_report_pauses_an_inflight_type() {
        let desktop = FakeDesktop::new();
        desktop.block_type.store(true, Ordering::SeqCst);
        let (addr, dir) = spawn_pair(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let type_addr = addr;
        let type_id = id;
        let job = tokio::spawn(async move {
            send(
                type_addr,
                "POST",
                &format!("/session/{type_id}/type"),
                Some(r#"{"text":"ab"}"#.into()),
            )
            .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (_, _, body) = send(addr, "GET", "/companion", None).await;
                let live: serde_json::Value = serde_json::from_slice(&body).unwrap();
                if live["automation"]["injecting"] == true {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "type did not enter the gate");
        let sock = dir.clone();
        let status = tokio::task::spawn_blocking(move || companion_interrupt(&sock))
            .await
            .unwrap();
        assert_eq!(status, 204);
        desktop.block_type.store(false, Ordering::SeqCst);
        let (status, _, body) = job.await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 409, "{text}");
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let paused: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(paused["automation"]["phase"], "paused");
        assert_eq!(paused["interrupt"], "no keyboard interrupt available");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_companion_poll_reporting_no_keyboard_pauses() {
        let desktop = FakeDesktop::new();
        let (addr, dir) = spawn_pair(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":1,"y":2}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let sock = dir.clone();
        let body = tokio::task::spawn_blocking(move || companion_get_keyboard(&sock, false))
            .await
            .unwrap();
        assert_eq!(body["automation"]["phase"], "paused");
        assert_eq!(body["interrupt"], "no keyboard interrupt available");
        let sock = dir.clone();
        let again = tokio::task::spawn_blocking(move || companion_get_keyboard(&sock, false))
            .await
            .unwrap();
        assert_eq!(again["automation"]["phase"], "paused");
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":3,"y":4}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 501, "{text}");
        assert_eq!(lock(&desktop.mice).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_coordinate_outside_the_root_is_refused() {
        let desktop = FakeDesktop::new();
        *lock(&desktop.root_size) = Some((100, 80));
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":300,"y":10}"#.into()),
        )
        .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 400, "{text}");
        assert!(lock(&desktop.mice).is_empty());
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":10,"y":12}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
    }

    #[tokio::test]
    async fn the_drive_target_is_the_pointer_after_injection() {
        let desktop = FakeDesktop::new();
        *lock(&desktop.pointer) = Some((7, 9));
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"move","x":10,"y":12}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let live: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(live["automation"]["drive"]["x"], 7);
        assert_eq!(live["automation"]["drive"]["y"], 9);
    }

    #[tokio::test]
    async fn a_long_type_uses_one_keyboard_connection() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let text = "a".repeat(64);
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(format!(r#"{{"text":"{text}"}}"#)),
        )
        .await;
        let response = String::from_utf8_lossy(&body);
        assert_eq!(status, 204, "{response}");
        assert_eq!(desktop.keyboard_sessions.load(Ordering::SeqCst), 1);
        assert!(lock(&desktop.typed).len() > 32);
    }

    #[tokio::test]
    async fn resume_after_closing_the_driving_session_uses_the_other_session() {
        let desktop = FakeDesktop::new();
        let (addr, sock) = spawn_pair(Arc::clone(&desktop)).await;
        let (_, _, driving) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{driving}/mouse"),
            Some(r#"{"action":"move","x":1,"y":1}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"pause"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, other) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(addr, "DELETE", &format!("/session/{driving}"), None).await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let paused: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(paused["automation"]["phase"], "paused");
        assert_eq!(paused["session"]["id"], other.to_string());
        let status = tokio::task::spawn_blocking(move || companion_post(&sock, "resume"))
            .await
            .unwrap();
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let resumed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(resumed["automation"]["phase"], "running");
        assert_eq!(resumed["session"]["id"], other.to_string());
    }

    async fn send_with_stale_header(addr: SocketAddr) -> (u16, http::HeaderMap, Bytes) {
        let response = dispatch(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"resume"}"#.into()),
            Some(("x-hypermesh-companion", "abab")),
        )
        .await;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let bytes = tokio::time::timeout(Duration::from_secs(2), response.into_body().collect())
            .await
            .expect("body timeout")
            .unwrap()
            .to_bytes();
        (status, headers, bytes)
    }

    #[tokio::test]
    async fn start_keeps_the_session_the_gate_is_driving() {
        let (addr, dir) = spawn_pair(FakeDesktop::new()).await;
        let (_, _, first) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{first}/mouse"),
            Some(r#"{"action":"move","x":3,"y":4}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, second) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(addr, "POST", &format!("/session/{second}/view"), None).await;
        assert_eq!(status, 200);
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"start"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let started: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(started["session"]["id"], first.to_string());
        assert!(started["automation"]["drive"].is_null());

        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"stop"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let poll_dir = dir.clone();
        let _ = tokio::task::spawn_blocking(move || companion_get(&poll_dir))
            .await
            .unwrap();
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"start"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let fresh: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(fresh["automation"]["phase"], "running");
        assert_eq!(fresh["session"]["id"], second.to_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn driving_session_stays_visible_and_pause_covers_the_desktop() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, driving) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{driving}/mouse"),
            Some(r#"{"action":"move","x":12,"y":14}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, other) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(addr, "POST", &format!("/session/{other}/view"), None).await;
        assert_eq!(status, 200);

        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let shown: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(shown["automation"]["phase"], "running");
        assert_eq!(shown["session"]["id"], driving.to_string());
        assert_eq!(shown["automation"]["drive"]["pointer_known"], true);

        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"pause"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let before = lock(&desktop.mice).len();
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{other}/mouse"),
            Some(r#"{"action":"move","x":1,"y":1}"#.into()),
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(lock(&desktop.mice).len(), before);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let paused: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(paused["automation"]["phase"], "paused");
        assert_eq!(paused["session"]["id"], driving.to_string());
    }

    #[tokio::test]
    async fn type_records_the_live_pointer() {
        let desktop = FakeDesktop::new();
        desktop.require_keyboard_closed.store(true, Ordering::SeqCst);
        *lock(&desktop.pointer) = Some((40, 70));
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"text":"hi"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let typed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(typed["automation"]["drive"]["kind"], "type");
        assert_eq!(typed["automation"]["drive"]["x"], 40);
        assert_eq!(typed["automation"]["drive"]["y"], 70);
        assert_eq!(typed["automation"]["drive"]["pointer_known"], true);

        *lock(&desktop.pointer) = None;
        let (_, _, fresh) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(
            addr,
            "POST",
            "/companion/automation",
            Some(r#"{"action":"stop"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{fresh}/type"),
            Some(r#"{"text":"yo"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (_, _, body) = send(addr, "GET", "/companion", None).await;
        let unknown: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(unknown["automation"]["drive"]["pointer_known"], false);
    }

    #[tokio::test]
    async fn verbs_fail_without_a_session_and_after_close() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        for (method, path, body) in [
            ("POST", "/session/not-a-session/view", None),
            ("GET", "/session/not-a-session/watch", None),
            ("GET", "/session/not-a-session/listen", None),
            (
                "POST",
                "/session/not-a-session/mouse",
                Some(r#"{"action":"move","x":1,"y":2}"#.to_string()),
            ),
            (
                "POST",
                "/session/not-a-session/type",
                Some(r#"{"text":"hi"}"#.to_string()),
            ),
        ] {
            let (status, _, payload) = send(addr, method, path, body).await;
            assert_eq!(status, 404, "{method} {path}");
            assert!(String::from_utf8_lossy(&payload).contains("session closed or unknown"));
        }
        assert_eq!(desktop.views.load(Ordering::SeqCst), 0);
        assert!(lock(&desktop.mice).is_empty());
        assert!(lock(&desktop.typed).is_empty());

        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, _) = send(addr, "DELETE", &format!("/session/{id}"), None).await;
        assert_eq!(status, 204);
        let (status, _, _) = send(addr, "DELETE", &format!("/session/{id}"), None).await;
        assert_eq!(status, 404);
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"click","x":3,"y":4,"button":"left"}"#.into()),
        )
        .await;
        assert_eq!(status, 404);
        assert!(lock(&desktop.mice).is_empty());
        assert_eq!(desktop.audio_opens.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn view_mouse_and_listen_use_the_open_session() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, headers, body) =
            send(addr, "POST", &format!("/session/{id}/view"), None).await;
        assert_eq!(status, 200);
        assert_eq!(headers["content-type"], "image/png");
        assert!(body.starts_with(b"\x89PNG"));

        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"drag","x":1,"y":2,"to_x":8,"to_y":9,"button":"right"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        assert_eq!(
            lock(&desktop.mice).as_slice(),
            &[MouseOp::Drag {
                x: 1,
                y: 2,
                to_x: 8,
                to_y: 9,
                button: crate::input::Button::Right,
            }]
        );
        assert_eq!(desktop.pointer_sessions.load(Ordering::SeqCst), 0);

        let (status, headers, body) =
            send(addr, "GET", &format!("/session/{id}/listen"), None).await;
        assert_eq!(status, 200);
        assert_eq!(headers["x-audio-format"], AUDIO_FORMAT);
        assert_eq!(body.as_ref(), b"pcm-bytes");
        let (status, _, _) = send(addr, "POST", &format!("/session/{id}/type"), Some(r#"{"text":"hello"}"#.into())).await;
        assert_eq!(status, 204);
        let (_, _, second) = open_session_id(addr, serde_json::json!([])).await;
        assert_eq!(send(addr, "POST", &format!("/session/{second}/view"), None).await.0, 200);
        assert_eq!(*lock(&desktop.scoped_sessions), vec![id, id, id, id, second]);
    }

    #[tokio::test]
    async fn type_secret_reaches_the_desktop_and_not_the_response() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(
            addr,
            serde_json::json!([{"name": "password", "source": "local", "value": "hunter2"}]),
        )
        .await;
        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"secret":"password"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        assert!(body.is_empty());
        let typed = lock(&desktop.typed).clone();
        let expected = plan_type(
            &TypeBody {
                text: None,
                keys: Vec::new(),
                secret: None,
            },
            Some(b"hunter2"),
        )
        .unwrap();
        assert_eq!(typed, expected);
        let rendered = format!("{typed:?}");
        assert!(!rendered.contains("hunter2"));
    }

    #[tokio::test]
    async fn remote_secret_sources_do_not_open_a_session() {
        let desktop = FakeDesktop::new();
        let addr = spawn(desktop).await;
        let locator = "https://user:password@example.invalid/secret";
        for source in ["url", "chain", "ipfs"] {
            let (status, text, _) = open_session_id(
                addr,
                serde_json::json!([{
                    "name": "token",
                    "source": source,
                    "locator": locator
                }]),
            )
            .await;
            assert_eq!(status, 501, "{source}");
            assert!(text.contains(source));
            assert!(!text.contains("password"));
            assert!(!text.contains("example.invalid"));
        }
        let (status, _, _) = send(
            addr,
            "POST",
            "/session/00000000-0000-0000-0000-000000000000/view",
            None,
        )
        .await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn mcp_secret_source_materializes_via_locator() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "hm-api-mcp-vault-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("secret-mcp.py");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, sys
def recv():
    line = sys.stdin.readline()
    if not line:
        raise SystemExit(0)
    return json.loads(line)
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
while True:
    msg = recv()
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"secrets","version":"0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"get_secret","inputSchema":{"type":"object"}}]}})
    elif method == "tools/call":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"typed-from-mcp"}]}})
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        std::fs::write(
            dir.join("mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "vault-fixture": {
                        "command": script.to_string_lossy(),
                        "type": "stdio"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let desktop = FakeDesktop::new();
        let addr = spawn_with_mcp_dir(Arc::clone(&desktop), dir.clone()).await;
        let (status, text, id) = open_session_id(
            addr,
            serde_json::json!([{
                "name": "password",
                "source": "mcp",
                "locator": "vault-fixture/get_secret"
            }]),
        )
        .await;
        assert_eq!(status, 201, "{text}");
        assert!(!text.contains("typed-from-mcp"));

        let (status, _, body) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"secret":"password"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        assert!(body.is_empty());
        let typed = lock(&desktop.typed).clone();
        let expected = plan_type(
            &TypeBody {
                text: None,
                keys: Vec::new(),
                secret: None,
            },
            Some(b"typed-from-mcp"),
        )
        .unwrap();
        assert_eq!(typed, expected);
        let rendered = format!("{typed:?}");
        assert!(!rendered.contains("typed-from-mcp"));

        let (status, text, _) = open_session_id(
            addr,
            serde_json::json!([{
                "name": "token",
                "source": "mcp",
                "locator": "not-a-locator"
            }]),
        )
        .await;
        assert_eq!(status, 400, "{text}");
        assert!(text.contains("server/tool"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn blank_purpose_is_rejected() {
        let addr = spawn(FakeDesktop::new()).await;
        let body = serde_json::json!({
            "purpose": " ",
            "recipes": [],
            "agent": {"name": "desk", "instructions": ""},
            "skills": []
        })
        .to_string();
        let (status, _, payload) = send(addr, "POST", "/session", Some(body)).await;
        assert_eq!(status, 400);
        assert!(String::from_utf8_lossy(&payload).contains("purpose"));
    }

    #[tokio::test]
    async fn renter_feed_uses_the_view_frame_and_hides_secrets() {
        let desktop = FakeDesktop::new();
        desktop.set_focus(Some(FocusedApp {
            wm_class: Some("gnome-terminal".into()),
            app_id: None,
            executable: None,
        }));
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(
            addr,
            serde_json::json!([{
                "name": "password",
                "source": "local",
                "value": "hunter2"
            }]),
        )
        .await;
        let feed_path = format!("/session/{id}/feed");

        let (status, _, body) = send(addr, "GET", &feed_path, None).await;
        assert_eq!(status, 200);
        let early: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(early["snapshot"].is_null());
        assert_eq!(desktop.views.load(Ordering::SeqCst), 0);

        let (status, _, view_body) = send(addr, "POST", &format!("/session/{id}/view"), None).await;
        assert_eq!(status, 200);
        assert_eq!(desktop.views.load(Ordering::SeqCst), 1);

        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"text":"cargo test --locked hunter2"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/type"),
            Some(r#"{"secret":"password"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, _, _) = send(
            addr,
            "POST",
            &format!("/session/{id}/mouse"),
            Some(r#"{"action":"click","x":4,"y":9,"button":"left"}"#.into()),
        )
        .await;
        assert_eq!(status, 204);
        let (status, stream_body) = send_key(
            addr,
            "POST",
            &format!("/session/{id}/stream"),
            Some("org_fixture_ok"),
            Some(
                "\
{\"kind\":\"prompt\",\"prompt\":\"count the sheep\"}
{\"kind\":\"file\",\"name\":\"notes.txt\",\"content_base64\":\"U0VDUkVURklMRUJZVEVT\"}
{\"kind\":\"secret\",\"name\":\"token\",\"source\":\"local\",\"value\":\"stream-secret-value\"}
"
                .into(),
            ),
        )
        .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&stream_body));

        let (status, _, body) = send(addr, "GET", &feed_path, None).await;
        assert_eq!(status, 200);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("stream-secret-value"));
        assert!(!text.contains("SECRETFILEBYTES"));
        assert!(!text.contains("content_base64"));
        assert!(!text.contains("org_fixture_ok"));
        let feed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(feed["snapshot"]["mime"], "image/png");
        assert!(feed["snapshot"]["seq"].as_u64().unwrap() >= 1);
        let thinking = feed["thinking"].as_array().unwrap();
        let kinds: Vec<&str> = thinking
            .iter()
            .map(|row| row["kind"].as_str().unwrap())
            .collect();
        for kind in ["focus", "type", "mouse", "prompt", "file", "secret"] {
            assert!(kinds.contains(&kind), "{kind} missing from {kinds:?}");
        }
        let lines: Vec<&str> = thinking
            .iter()
            .map(|row| row["text"].as_str().unwrap())
            .collect();
        assert!(lines.contains(&"gnome-terminal"));
        assert!(lines.contains(&"cargo test --locked ***"));
        assert!(lines.contains(&"password"));
        assert!(lines.contains(&"click 4,9 left"));
        assert!(lines.contains(&"count the sheep"));
        assert!(lines.contains(&"notes.txt"));
        assert_eq!(feed["files"][0]["handle"], "notes.txt");
        assert!(feed["files"][0].get("content_base64").is_none());
        let secret_handles: Vec<&str> = feed["secrets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["handle"].as_str().unwrap())
            .collect();
        assert!(secret_handles.contains(&"password"));
        assert!(secret_handles.contains(&"token"));

        let (status, headers, snap) =
            send(addr, "GET", &format!("{feed_path}/snapshot"), None).await;
        assert_eq!(status, 200);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("image/png")
        );
        assert_eq!(snap, view_body);
        assert_eq!(desktop.views.load(Ordering::SeqCst), 1);

        let (status, _, _) = send(addr, "DELETE", &format!("/session/{id}"), None).await;
        assert_eq!(status, 204);
        let (status, _, _) = send(addr, "GET", &feed_path, None).await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn watch_notices_a_changed_frame() {
        let desktop = FakeDesktop::new();
        let addr = spawn(Arc::clone(&desktop)).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let response = dispatch(
            addr,
            "GET",
            &format!("/session/{id}/watch?mode=notice"),
            None,
            None,
        )
        .await;
        assert_eq!(response.status(), 200);
        let mut incoming = response.into_body();
        let first = read_sse(&mut incoming, Duration::from_secs(1))
            .await
            .expect("first notice");
        assert!(first.contains("\"kind\":\"notice\""));
        assert!(first.contains("\"seq\":1"));
        assert!(read_sse(&mut incoming, Duration::from_millis(120))
            .await
            .is_none());
        *lock(&desktop.frame) = encode_rgba_png(1, 1, &[1, 2, 3, 255]).unwrap();
        let second = read_sse(&mut incoming, Duration::from_secs(1))
            .await
            .expect("second notice");
        assert!(second.contains("\"seq\":2"));
        let (status, _, body) = send(addr, "GET", &format!("/session/{id}/feed"), None).await;
        assert_eq!(status, 200);
        let feed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(feed["snapshot"]["seq"], 2);
        let (status, _, snap) =
            send(addr, "GET", &format!("/session/{id}/feed/snapshot"), None).await;
        assert_eq!(status, 200);
        assert_eq!(
            snap.as_ref(),
            encode_rgba_png(1, 1, &[1, 2, 3, 255]).unwrap().as_slice()
        );
    }

    #[tokio::test]
    async fn root_refusal_is_forbidden() {
        let desktop = FakeDesktop::new();
        desktop.root.store(true, Ordering::SeqCst);
        let addr = spawn(desktop).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, _, payload) = send(addr, "POST", &format!("/session/{id}/view"), None).await;
        assert_eq!(status, 403);
        assert!(String::from_utf8_lossy(&payload).contains("root"));
    }

    async fn read_sse(body: &mut hyper::body::Incoming, timeout: Duration) -> Option<String> {
        let mut buf = Vec::new();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(end) = find_event_end(&buf) {
                let event: Vec<u8> = buf.drain(..end).collect();
                return Some(String::from_utf8(event).unwrap());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let frame = tokio::time::timeout(remaining, body.frame()).await.ok()??;
            let frame = frame.ok()?;
            if let Ok(data) = frame.into_data() {
                buf.extend_from_slice(&data);
            }
        }
    }

    fn find_event_end(buf: &[u8]) -> Option<usize> {
        buf.windows(2)
            .position(|pair| pair == b"\n\n")
            .map(|index| index + 2)
    }

    async fn spawn_with_door(door: Arc<dyn crate::prompt::PromptDoor>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(AppState::with_prompt_door(
            FakeDesktop::new(),
            Duration::from_millis(20),
            door,
        ));
        spawn_companion_watch(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn prompt_key_is_forwarded_and_the_auditor_records_the_pass() {
        let door = crate::prompt::RecordingDoor::ok("baa");
        let addr = spawn_with_door(door.clone()).await;
        let (status, _, body) = send(addr, "GET", "/audit", None).await;
        assert_eq!(status, 200);
        assert_eq!(body.as_ref(), b"[]");

        let (status, _, body) = send(
            addr,
            "POST",
            "/prompt",
            Some(r#"{"prompt":"count the sheep","api_key":"org_fixture_ok"}"#.into()),
        )
        .await;
        assert_eq!(status, 200);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("org_fixture_ok"));
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["response"], "baa");
        assert_eq!(value["passed_through"], true);

        let calls = door.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].api_key, "org_fixture_ok");
        assert_eq!(calls[0].prompt, "count the sheep");
        assert_eq!(
            calls[0].model.as_deref(),
            Some(crate::prompt::DEFAULT_CATALOG_ID)
        );

        let (status, _, body) = send(addr, "GET", "/audit", None).await;
        assert_eq!(status, 200);
        let audit_text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!audit_text.contains("org_fixture_ok"));
        let audit: serde_json::Value = serde_json::from_str(&audit_text).unwrap();
        assert_eq!(audit[0]["prompt"], "count the sheep");
        assert_eq!(audit[0]["passed_through"], true);
        assert_eq!(audit[0]["outcome"], "forwarded");
        assert_eq!(audit[0]["response"], "baa");
        assert_eq!(audit[0]["model"], crate::prompt::DEFAULT_CATALOG_ID);
    }

    #[tokio::test]
    async fn prompt_rejects_a_missing_or_invalid_api_key() {
        let door = crate::prompt::RecordingDoor::ok("baa");
        let addr = spawn_with_door(door.clone()).await;

        let (status, _, body) = send(
            addr,
            "POST",
            "/prompt",
            Some(r#"{"prompt":"count the sheep"}"#.into()),
        )
        .await;
        assert_eq!(status, 401);
        assert!(String::from_utf8_lossy(&body).contains("api key is required"));

        let (status, _, body) = send(
            addr,
            "POST",
            "/prompt",
            Some(r#"{"prompt":"count the sheep","api_key":"hm_dev_fixture_tail"}"#.into()),
        )
        .await;
        assert_eq!(status, 401);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("hm_dev_"));
        assert!(!text.contains("fixture_tail"));
        assert!(door.calls().is_empty());

        let (_, _, body) = send(addr, "GET", "/audit", None).await;
        let audit_text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!audit_text.contains("fixture_tail"));
        assert!(!audit_text.contains("org_fixture_ok"));
        let audit: serde_json::Value = serde_json::from_str(&audit_text).unwrap();
        assert_eq!(audit.as_array().unwrap().len(), 2);
        assert!(audit
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["passed_through"] == false && row["outcome"] == "rejected"));
    }

    #[tokio::test]
    async fn unconfigured_prompt_door_does_not_invent_a_response() {
        let addr = spawn(FakeDesktop::new()).await;
        let (status, _, body) = send(
            addr,
            "POST",
            "/prompt",
            Some(r#"{"prompt":"count the sheep","api_key":"org_fixture_ok"}"#.into()),
        )
        .await;
        assert_eq!(status, 502);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("not configured"));
        assert!(!text.contains("org_fixture_ok"));
        let (_, _, body) = send(addr, "GET", "/audit", None).await;
        let audit: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(audit[0]["passed_through"], false);
        assert_eq!(audit[0]["outcome"], "door_failed");
        assert_eq!(audit[0]["prompt"], "count the sheep");
        assert!(!String::from_utf8_lossy(&body).contains("org_fixture_ok"));
    }

    #[tokio::test]
    async fn supervisor_fixture_hides_the_key_on_the_http_door() {
        let fixture = crate::prompt::ChatFixture::spawn(
            200,
            r#"{"choices":[{"message":{"content":"echo org_fixture_ok"}}]}"#,
        );
        let door = Arc::new(crate::prompt::SupervisorDoor::connect(&fixture.url).unwrap());
        let addr = spawn_with_door(door).await;

        let (status, _, body) = send(
            addr,
            "POST",
            "/prompt",
            Some(r#"{"prompt":"count the sheep"}"#.into()),
        )
        .await;
        assert_eq!(status, 401);
        assert!(String::from_utf8_lossy(&body).contains("api key is required"));

        let (status, _, body) = send(
            addr,
            "POST",
            "/prompt",
            Some(r#"{"prompt":"count the sheep","api_key":"hm_site_fixture_tail"}"#.into()),
        )
        .await;
        assert_eq!(status, 401);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("hm_site_"));
        assert!(!text.contains("fixture_tail"));
        assert!(fixture.hits().is_empty());

        let (status, _, body) = send(
            addr,
            "POST",
            "/prompt",
            Some(r#"{"prompt":"count the sheep","api_key":"org_fixture_ok"}"#.into()),
        )
        .await;
        assert_eq!(status, 200);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("org_fixture_ok"));
        assert!(text.contains("echo ***"));
        let hits = fixture.hits();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].api_key, "org_fixture_ok");
        assert_eq!(hits[0].path, "/v1/chat/completions");

        let (status, _, body) = send(addr, "GET", "/audit", None).await;
        assert_eq!(status, 200);
        let audit_text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!audit_text.contains("org_fixture_ok"));
        assert!(!audit_text.contains("fixture_tail"));
        let audit: serde_json::Value = serde_json::from_str(&audit_text).unwrap();
        assert_eq!(audit.as_array().unwrap().len(), 3);
        assert_eq!(audit[2]["outcome"], "forwarded");
        assert_eq!(audit[2]["passed_through"], true);
        assert_eq!(audit[2]["response"], "echo ***");
        assert_eq!(audit[2]["prompt"], "count the sheep");
        assert!(audit
            .as_array()
            .unwrap()
            .iter()
            .take(2)
            .all(|row| row["outcome"] == "rejected" && row["passed_through"] == false));
    }

    async fn send_key(
        addr: SocketAddr,
        method: &str,
        path: &str,
        api_key: Option<&str>,
        body: Option<String>,
    ) -> (u16, Bytes) {
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = handshake(TokioIo::new(stream)).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let payload = body.unwrap_or_default();
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", addr.to_string())
            .header("content-type", "application/x-ndjson");
        if let Some(api_key) = api_key {
            request = request.header("x-api-key", api_key);
        }
        let request = request.body(Full::new(Bytes::from(payload))).unwrap();
        let response = sender.send_request(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = tokio::time::timeout(Duration::from_secs(2), response.into_body().collect())
            .await
            .expect("body timeout")
            .unwrap()
            .to_bytes();
        (status, bytes)
    }

    fn stream_body() -> String {
        "\
{\"kind\":\"prompt\",\"prompt\":\"count the sheep\",\"api_key\":\"org_fixture_ok\"}
{\"kind\":\"file\",\"name\":\"note.txt\",\"content_base64\":\"aGVsbG8=\"}
{\"kind\":\"secret\",\"name\":\"token\",\"source\":\"local\",\"value\":\"stream-secret-value\"}
"
        .into()
    }

    #[tokio::test]
    async fn stream_rejects_a_key_before_it_accepts_input() {
        let addr = spawn(FakeDesktop::new()).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let path = format!("/session/{id}/stream");
        let canary = stream_body();

        let (status, body) = send_key(addr, "POST", &path, None, Some(canary.clone())).await;
        assert_eq!(status, 401);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("api key is required"));
        assert!(!text.contains("org_fixture_ok"));
        assert!(!text.contains("stream-secret-value"));
        assert!(!text.contains("count the sheep"));

        let (status, body) = send_key(addr, "POST", &path, Some("   "), Some(canary.clone())).await;
        assert_eq!(status, 401);
        assert!(String::from_utf8_lossy(&body).contains("api key is required"));

        for key in [
            "hm_dev_fixture_tail",
            "hm_rtr_fixture_tail",
            "hm_site_fixture_tail",
        ] {
            let (status, body) =
                send_key(addr, "POST", &path, Some(key), Some(canary.clone())).await;
            assert_eq!(status, 401);
            let text = String::from_utf8(body.to_vec()).unwrap();
            let prefix = key.split("_fixture").next().unwrap();
            let prefix = format!("{prefix}_");
            assert!(text.contains(&prefix));
            assert!(!text.contains("fixture_tail"));
            assert!(!text.contains("stream-secret-value"));
            assert!(!text.contains("count the sheep"));
        }

        let (status, body) =
            send_key(addr, "GET", &format!("/session/{id}/inbox"), None, None).await;
        assert_eq!(status, 200);
        let inbox: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(inbox["prompts"].as_array().unwrap().is_empty());
        assert!(inbox["files"].as_array().unwrap().is_empty());
        assert!(inbox["secrets"].as_array().unwrap().is_empty());
        assert!(!String::from_utf8_lossy(&body).contains("stream-secret-value"));
        assert!(!String::from_utf8_lossy(&body).contains("org_fixture_ok"));

        let (_, _, body) = send(addr, "GET", "/audit", None).await;
        assert_eq!(body.as_ref(), b"[]");
    }

    #[tokio::test]
    async fn stream_delivers_a_prompt_and_a_file_onto_an_open_session() {
        let addr = spawn(FakeDesktop::new()).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let path = format!("/session/{id}/stream");
        let (status, body) = send_key(
            addr,
            "POST",
            &path,
            Some("org_fixture_ok"),
            Some(stream_body()),
        )
        .await;
        assert_eq!(status, 200);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("org_fixture_ok"));
        assert!(!text.contains("stream-secret-value"));
        assert!(text.contains("\"kind\":\"prompt\""));
        assert!(text.contains("\"name\":\"note.txt\""));
        assert!(text.contains("\"handle\":\"token\""));

        let (status, body) =
            send_key(addr, "GET", &format!("/session/{id}/inbox"), None, None).await;
        assert_eq!(status, 200);
        let inbox_text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!inbox_text.contains("org_fixture_ok"));
        assert!(!inbox_text.contains("stream-secret-value"));
        let inbox: serde_json::Value = serde_json::from_str(&inbox_text).unwrap();
        assert_eq!(inbox["prompts"][0]["prompt"], "count the sheep");
        assert!(inbox["prompts"][0].get("model").is_none());
        assert_eq!(inbox["files"][0]["name"], "note.txt");
        assert_eq!(inbox["files"][0]["bytes"], 5);
        assert_eq!(inbox["files"][0]["content_base64"], "aGVsbG8=");
        assert_eq!(inbox["secrets"][0]["handle"], "token");
    }

    #[tokio::test]
    async fn unknown_model_is_rejected_before_the_door() {
        let door = crate::prompt::RecordingDoor::ok("baa");
        let addr = spawn_with_door(door.clone()).await;
        let (status, _, body) = send(
            addr,
            "POST",
            "/prompt",
            Some(
                r#"{"prompt":"count the sheep","api_key":"org_fixture_ok","model":"not-a-model"}"#
                    .into(),
            ),
        )
        .await;
        assert_eq!(status, 400);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("unknown model"));
        assert!(!text.contains("org_fixture_ok"));
        assert!(door.calls().is_empty());
        let (_, _, body) = send(addr, "GET", "/audit", None).await;
        let audit: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(audit[0]["outcome"], "rejected");
        assert!(audit[0].get("door").is_none());
    }

    #[tokio::test]
    async fn stream_prompt_reaches_the_door_and_stays_on_the_inbox() {
        let door = crate::prompt::RecordingDoor::ok("baa");
        let addr = spawn_with_door(door.clone()).await;
        let (_, _, id) = open_session_id(addr, serde_json::json!([])).await;
        let (status, body) = send_key(
            addr,
            "POST",
            &format!("/session/{id}/stream"),
            Some("org_fixture_ok"),
            Some(
                "{\"kind\":\"prompt\",\"prompt\":\"count the sheep\"}\n{\"kind\":\"file\",\"name\":\"note.txt\",\"content_base64\":\"aGVsbG8=\"}\n"
                    .into(),
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert!(!String::from_utf8_lossy(&body).contains("org_fixture_ok"));
        assert_eq!(door.calls().len(), 1);
        assert_eq!(door.calls()[0].prompt, "count the sheep");
        assert_eq!(
            door.calls()[0].model.as_deref(),
            Some(crate::prompt::DEFAULT_CATALOG_ID)
        );
        let (status, body) =
            send_key(addr, "GET", &format!("/session/{id}/inbox"), None, None).await;
        assert_eq!(status, 200);
        let inbox: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(inbox["prompts"][0]["prompt"], "count the sheep");
        assert!(inbox["prompts"][0].get("model").is_none());
        assert_eq!(inbox["files"][0]["name"], "note.txt");
        let (_, _, body) = send(addr, "GET", "/audit", None).await;
        let audit: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(audit[0]["outcome"], "forwarded");
        assert_eq!(audit[0]["model"], crate::prompt::DEFAULT_CATALOG_ID);
    }

    #[tokio::test]
    async fn session_prompts_reuse_their_task_and_do_not_share_another_session() {
        let door = crate::prompt::RecordingDoor::ok("ok");
        let mut state = AppState::with_prompt_door(FakeDesktop::new(), Duration::from_millis(20), door.clone());
        state.mcp_dir = std::env::temp_dir().join(format!("visor-task-{}", Uuid::new_v4()));
        let state = Arc::new(state);
        let mut ids = Vec::new();
        for purpose in ["first", "second"] {
            let request = serde_json::from_value(serde_json::json!({
                "purpose": purpose, "recipes": [], "agent": {"name":"fixture", "instructions":""}, "skills": []
            })).unwrap();
            let (_, Json(opened)) = open_session(State(state.clone()), Json(request)).await.ok().expect("session opens");
            ids.push(opened.id);
        }
        for id in [ids[0], ids[0], ids[1]] {
            state.deliver_stream(id, r#"{"kind":"prompt","prompt":"next step"}"#, "org_fixture_ok").unwrap();
        }
        assert_eq!(door.calls().iter().map(|call| call.task_id).collect::<Vec<_>>(),
            vec![Some(ids[0]), Some(ids[0]), Some(ids[1])]);
    }

    #[tokio::test]
    async fn response_usage_is_reported_per_session_and_old_completions_are_ignored() {
        let fixture = crate::prompt::ChatFixture::spawn(200,
            r#"{"choices":[{"message":{"content":"done"}}],"usage":{"prompt_tokens":12,"completion_tokens":0,"total_tokens":12,"prompt_tokens_details":{"cached_tokens":4}}}"#);
        let mut state = AppState::with_orchestrator(FakeDesktop::new(), Duration::from_millis(20),
            crate::prompt::DoorConfig {
                conductor_addr: Some(fixture.url.trim_start_matches("http://").into()),
                ..Default::default()
            }).unwrap();
        state.mcp_dir = std::env::temp_dir().join(format!("visor-usage-{}", Uuid::new_v4()));
        let state = Arc::new(state);
        let mut ids = Vec::new();
        for purpose in ["first", "second"] {
            let request = serde_json::from_value(serde_json::json!({
                "purpose": purpose, "recipes": [], "agent": {"name":"fixture", "instructions":""}, "skills": []
            })).unwrap();
            let (_, Json(opened)) = open_session(State(state.clone()), Json(request)).await.ok().expect("session opens");
            ids.push(opened.id);
        }
        state.deliver_stream(ids[0], r#"{"kind":"prompt","prompt":"count"}"#, "org_fixture_ok").unwrap();
        assert_eq!(fixture.hits()[0].conductor_task, ids[0].to_string());
        let expected = crate::ResponseUsage { input_tokens: 12, output_tokens: 0, cached_input_tokens: Some(4) };
        {
            let sessions = lock(&state.sessions);
            assert_eq!(sessions[&ids[0]].last_response_usage(), Some(expected));
            assert_eq!(sessions[&ids[1]].last_response_usage(), None);
        }
        let selected = serde_json::to_value(state.companion_session().unwrap()).unwrap();
        assert_eq!(selected["id"], ids[0].to_string());
        assert_eq!(selected["last_response_usage"]["output_tokens"], 0);
        state.deliver_stream(ids[0], r#"{"kind":"file","name":"note.txt","content_base64":"aGk="}"#, "org_fixture_ok").unwrap();
        assert_eq!(lock(&state.sessions)[&ids[0]].last_response_usage(), Some(expected));
        // A failed prompt clears the previous count instead of displaying stale usage.
        state.deliver_stream(ids[0], r#"{"kind":"prompt","prompt":"count"}"#, "").unwrap();
        assert_eq!(lock(&state.sessions)[&ids[0]].last_response_usage(), None);
        let mut sessions = lock(&state.sessions);
        let session = sessions.get_mut(&ids[0]).unwrap();
        let old = session.begin_response_usage();
        let current = session.begin_response_usage();
        session.finish_response_usage(old, Some(expected));
        assert_eq!(session.last_response_usage(), None);
        session.finish_response_usage(current, Some(expected));
        session.finish_response_usage(old, None);
        assert_eq!(session.last_response_usage(), Some(expected));
    }

    #[tokio::test]
    async fn pending_mcp_review_pauses_and_blocks_every_resume_until_all_reviews_close() {
        let (mut state, desktop, session) = task_fixture();
        let dir = std::env::temp_dir().join(format!("hm-review-pause-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let project = dir.join("project.json");
        std::fs::write(&project, r#"{"mcpServers":{}}"#).unwrap();
        let selection = serde_json::json!({"project_path":project});
        Arc::get_mut(&mut state).unwrap().mcp_dir = dir.clone();
        Arc::get_mut(&mut state).unwrap().companion_poll_timeout = Duration::from_secs(30);
        lock(&state.automation).note_poll(Instant::now(), state.companion_poll_timeout);
        assert!(state.control_automation(Control::Start, true, Some(session)).is_ok());
        let app = companion_router(Arc::clone(&state));
        let (status, first) = trust_test_request(app.clone(), "POST", "/mcp/discovery", selection.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(lock(&state.automation).phase(), Phase::Paused);
        let epoch = lock(&state.automation).epoch();
        assert!(state.native_idle_resume(session, epoch).is_none());
        for companion in [false, true] {
            for action in [Control::Start, Control::Resume] {
                assert!(state.control_automation(action, companion, Some(session)).is_err());
            }
        }
        assert!(state.control_automation(Control::Stop, true, None).is_ok());
        assert_eq!(lock(&state.automation).phase(), Phase::Off);
        lock(&state.automation).note_poll(Instant::now(), state.companion_poll_timeout);
        for (verb, body) in [
            ("mouse", serde_json::json!({"action":"move", "x":0, "y":0})),
            ("type", serde_json::json!({"text":"TRUST"})),
        ] {
            let (status, _) = trust_test_request(router(Arc::clone(&state)), "POST", &format!("/session/{session}/{verb}"), body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{verb} implicitly restarted during review");
        }
        assert!(lock(&desktop.mice).is_empty());
        assert!(lock(&desktop.typed).is_empty());
        let (status, second) = trust_test_request(app.clone(), "POST", "/mcp/discovery", selection.clone()).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = trust_test_request(app.clone(), "POST", "/mcp/trust", serde_json::json!({"action":"cancel", "review_id":first["review_id"]})).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(state.control_automation(Control::Resume, true, Some(session)).is_err());
        let (status, _) = trust_test_request(app, "POST", "/mcp/trust", serde_json::json!({"action":"approve", "review_id":second["review_id"]})).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(lock(&state.automation).phase(), Phase::Paused);
        assert!(state.control_automation(Control::Resume, true, Some(session)).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_idle_resume_cannot_cross_newer_controls_or_session_close() {
        let (mut state, _, session) = task_fixture();
        Arc::get_mut(&mut state).unwrap().companion_poll_timeout = Duration::from_secs(30);
        lock(&state.automation).note_poll(Instant::now(), state.companion_poll_timeout);
        assert!(state.native_idle_pause(session).is_none());
        assert!(state.control_automation(Control::Start, true, Some(session)).is_ok());
        let paused = state.native_idle_pause(session).unwrap();
        assert!(state.native_idle_resume(Uuid::new_v4(), paused).is_none());
        assert!(state.native_idle_resume(session, paused).is_some());
        assert!(state.native_idle_resume(session, paused).is_none());
        let paused = state.native_idle_pause(session).unwrap();
        assert!(state.control_automation(Control::Pause, true, None).is_ok());
        assert!(state.native_idle_resume(session, paused).is_none());
        assert!(state.control_automation(Control::Resume, true, Some(session)).is_ok());
        let paused = state.native_idle_pause(session).unwrap();
        assert!(state.control_automation(Control::Stop, true, None).is_ok());
        assert!(state.native_idle_resume(session, paused).is_none());
        assert!(state.control_automation(Control::Start, true, Some(session)).is_ok());
        let paused = state.native_idle_pause(session).unwrap();
        lock(&state.sessions).remove(&session);
        assert!(state.native_idle_resume(session, paused).is_none());
    }

    #[test]
    fn native_idle_resume_waits_for_input_unwind_and_refuses_monitor_loss() {
        let (mut state, _, session) = task_fixture();
        Arc::get_mut(&mut state).unwrap().companion_poll_timeout = Duration::from_secs(30);
        lock(&state.automation).note_poll(Instant::now(), state.companion_poll_timeout);
        assert!(state.control_automation(Control::Start, true, Some(session)).is_ok());
        {
            let mut gate = lock(&state.automation);
            let epoch = gate.epoch();
            gate.begin_inject(session, epoch).unwrap();
        }
        let paused = state.native_idle_pause(session).unwrap();
        assert!(state.native_idle_resume(session, paused).is_none());
        lock(&state.automation).end_inject();
        assert!(state.native_idle_resume(session, paused).is_some());
        let paused = state.native_idle_pause(session).unwrap();
        lock(&state.automation).set_keyboard_interrupt(false);
        assert!(state.native_idle_resume(session, paused).is_none());
        assert_eq!(lock(&state.automation).phase(), Phase::Paused);
    }

    #[test]
    fn native_guarded_approval_cannot_lift_a_newer_pause_without_explicit_selection() {
        let (state, _, session) = task_fixture();
        let old_epoch = lock(&state.automation).epoch();
        assert!(state.control_automation(Control::Pause, true, None).is_ok());
        assert!(state.control_automation_at(Control::Resume, true, Some(session), Some(old_epoch)).is_err());
        let current = lock(&state.automation).epoch();
        assert!(state.control_automation_at(Control::Resume, true, Some(session), Some(current)).is_ok());
        assert_eq!(lock(&state.automation).phase(), Phase::Running);
    }

    #[test]
    fn native_approval_cannot_start_or_resume_a_replacement_session() {
        let (mut state, _, first) = task_fixture();
        Arc::get_mut(&mut state).unwrap().companion_poll_timeout = Duration::from_secs(30);
        lock(&state.automation).note_poll(Instant::now(), state.companion_poll_timeout);
        let wrong = Uuid::new_v4();
        assert!(state.control_automation(Control::Start, true, Some(wrong)).is_err());
        assert_eq!(lock(&state.automation).phase(), Phase::Off);
        assert!(state.control_automation(Control::Start, true, Some(first)).is_ok());
        assert!(state.control_automation(Control::Pause, true, None).is_ok());
        assert_eq!(state.companion_session().unwrap().id, first);
        assert!(state.control_automation(Control::Resume, true, Some(wrong)).is_err());
        assert_eq!(lock(&state.automation).phase(), Phase::Paused);
        let original = lock(&state.sessions).remove(&first).unwrap();
        let second = Uuid::new_v4();
        // A fresh session is the selected fallback once the approved one closes.
        let replacement = Session::create(second, Harness {
            purpose: "replacement".into(), recipes: vec![],
            agent: Agent { name: "fixture".into(), instructions: "".into() }, skills: vec![],
        }, Vault::open(&[], std::env::temp_dir().join("unused-task-vault")).unwrap(), mcp::McpBundle::default());
        lock(&state.sessions).insert(second, replacement);
        lock(&state.automation).note_session_closed(first);
        assert!(state.control_automation(Control::Resume, true, Some(first)).is_err());
        assert_eq!(lock(&state.automation).phase(), Phase::Paused);
        assert!(state.control_automation(Control::Resume, true, Some(second)).is_ok());
        assert_eq!(lock(&state.automation).session(), Some(second));
        assert!(state.control_automation(Control::Pause, true, Some(second)).is_err());
        // Existing clients may still omit the additive guard.
        assert!(state.control_automation(Control::Pause, true, None).is_ok());
        assert!(state.control_automation(Control::Resume, true, None).is_ok());
        drop(original);
    }

    #[tokio::test]
    async fn squad_nest_lookup_refuses_non_native_callers() {
        let (state, _, session) = task_fixture();
        for app in [router(state.clone()), tcp_router(state.clone(), "fixture-token".into())] {
            let (status, _) = trust_test_request(
                app, "POST", "/companion/squad", serde_json::json!({"session": session}),
            ).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }

    #[tokio::test]
    async fn companion_manager_routes_are_private_and_unconfigured_guests_refuse() {
        let (state, _, _) = task_fixture();
        for app in [router(state.clone()), tcp_router(state.clone(), "fixture-token".into())] {
            for route in ["/companion/manager", "/companion/activity", "/companion/managed/cancel"] {
                assert_eq!(trust_test_request(app.clone(), "POST", route, serde_json::json!({"action":"list"})).await.0, StatusCode::FORBIDDEN);
            }
            assert_eq!(trust_test_request(app, "GET", "/companion/managed", serde_json::json!({})).await.0, StatusCode::FORBIDDEN);
        }
        assert_eq!(trust_test_request(companion_router(state.clone()), "GET", "/companion/managed", serde_json::json!({})).await.0, StatusCode::CONFLICT);
        assert!(state.companions.get().is_none());
    }
    #[tokio::test]
    async fn companion_profile_update_checks_scope_and_keeps_automation_paused() {
        let (original, _, id) = task_fixture();
        let scope = crate::companion_manager::Scope::recovered(Uuid::new_v4(), id, Uuid::new_v4());
        let directory = std::env::temp_dir().join(format!("visor-profile-unit-{}", Uuid::new_v4()));
        hypermesh_local_storage::create_dir(&directory).unwrap();
        let path = directory.join("lease.json");
        std::fs::write(&path, serde_json::to_vec(&crate::companion_lease::Lease::new(scope, None).unwrap()).unwrap()).unwrap();
        crate::companion_sets::write_guest(&directory, scope, "Review only the assigned patch").unwrap();
        let mut state = AppState::new(original.desktop.clone(), Duration::from_millis(20));
        *lock(&state.sessions) = std::mem::take(&mut *lock(&original.sessions));
        state.managed_guest = Some(crate::companion_lease::Guest::fixture(scope, path));
        let state = Arc::new(state);
        let (status, body) = trust_test_request(companion_router(state.clone()), "POST", "/companion/managed/profile", serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["profile_hash"], crate::companion_sets::digest("Review only the assigned patch"));
        assert!(!state.managed_active());
        assert_eq!(lock(&state.sessions).get(&id).unwrap().harness().agent.instructions, "Review only the assigned patch");
        let wrong = crate::companion_manager::Scope::recovered(scope.companion(), id, Uuid::new_v4());
        crate::companion_sets::write_guest(&directory, wrong, "Wrong generation").unwrap();
        assert_eq!(trust_test_request(companion_router(state.clone()), "POST", "/companion/managed/profile", serde_json::json!({})).await.0, StatusCode::CONFLICT);
        assert_eq!(lock(&state.sessions).get(&id).unwrap().harness().agent.instructions, "Review only the assigned patch");
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[tokio::test]
    async fn companion_guest_lease_loss_cancels_input_and_prior_prompt_generation() {
        let (original, _, id) = task_fixture();
        let scope = crate::companion_manager::Scope::recovered(Uuid::new_v4(), id, Uuid::new_v4());
        let path = std::env::temp_dir().join(format!("visor-guest-{}.json", Uuid::new_v4()));
        let mut state = AppState::new(original.desktop.clone(), Duration::from_millis(20));
        // Move only the fixture session; no OS desktop or container is started.
        *lock(&state.sessions) = std::mem::take(&mut *lock(&original.sessions));
        state.managed_guest = Some(crate::companion_lease::Guest::fixture(scope, path.clone()));
        *lock(&state.selected_session) = Some(id);
        state.selected_approved.store(true, Ordering::SeqCst);
        let state = Arc::new(state);
        assert!(!state.managed_active());
        assert!(state.control_automation(Control::Resume, true, Some(id)).is_err());
        let run = Uuid::new_v4();
        std::fs::write(&path, serde_json::to_vec(&crate::companion_lease::Lease::new(scope, Some(run)).unwrap()).unwrap()).unwrap();
        assert!(state.managed_active());
        let app = companion_router(state.clone());
        let (_, status) = trust_test_request(app.clone(), "GET", "/companion/managed", serde_json::json!({})).await;
        let missing_epoch = serde_json::json!({"action":"resume","expected_session":id});
        assert_eq!(trust_test_request(app.clone(), "POST", "/companion/automation", missing_epoch).await.0, StatusCode::CONFLICT);
        let approval = serde_json::json!({"action":"resume","expected_session":id,"expected_epoch":status["epoch"]});
        assert_eq!(trust_test_request(app.clone(), "POST", "/companion/automation", approval.clone()).await.0, StatusCode::NO_CONTENT);
        for encoded in [id.to_string(), id.to_string().to_uppercase(), id.to_string().replace('-', "%2d")] {
            assert_eq!(trust_test_request(app.clone(), "DELETE", &format!("/session/{encoded}"), serde_json::json!({})).await.0, StatusCode::FORBIDDEN);
            assert!(state.has_session(id));
        }
        lock(&state.automation).pause();
        assert_eq!(trust_test_request(app.clone(), "POST", "/companion/automation", approval).await.0, StatusCode::CONFLICT);
        let prior_prompt = state.prompt_cancellation(Some(id));
        assert!(!prior_prompt.cancelled());
        let epoch = lock(&state.automation).epoch();
        std::fs::write(&path, serde_json::to_vec(&crate::companion_lease::Lease::new(scope, None).unwrap()).unwrap()).unwrap();
        assert!(!state.managed_active());
        assert!(prior_prompt.cancelled());
        assert_ne!(lock(&state.automation).epoch(), epoch);
        let app = companion_router(state.clone());
        assert_eq!(trust_test_request(app.clone(), "POST", "/session", serde_json::json!({})).await.0, StatusCode::FORBIDDEN);
        assert_eq!(trust_test_request(app, "POST", &format!("/session/{id}/mouse"), serde_json::json!({})).await.0, StatusCode::CONFLICT);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn companion_selection_is_private_and_does_not_grant_input() {
        let (state, _, id) = task_fixture();
        for app in [router(state.clone()), tcp_router(state.clone(), "fixture-token".into())] {
            for method in ["GET", "POST"] {
                assert_eq!(trust_test_request(app.clone(), method, "/companion/sessions", serde_json::json!({"session":id})).await.0, StatusCode::FORBIDDEN);
            }
        }
        assert_eq!(lock(&state.automation).phase(), Phase::Off);
        let app = companion_router(state.clone());
        let (status, body) = trust_test_request(app.clone(), "GET", "/companion/sessions", serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(body["sessions"][0]["id"], id.to_string());
        assert_eq!(body["sessions"][0].as_object().unwrap().len(), 2);
        assert_eq!(lock(&state.automation).phase(), Phase::Off);
        let epoch = lock(&state.automation).epoch();
        assert_eq!(trust_test_request(app, "POST", "/companion/sessions", serde_json::json!({"session":id})).await.0, StatusCode::NO_CONTENT);
        let mut gate = lock(&state.automation);
        assert_eq!(gate.phase(), Phase::Paused);
        assert!(gate.begin_inject(id, epoch).is_err());
    }

    #[tokio::test]
    async fn companion_selection_list_fits_transport_with_escaped_unicode() {
        let (state, _, _) = task_fixture();
        lock(&state.sessions).clear();
        for index in 0..129 {
            let id = Uuid::new_v4();
            let purpose = if index % 2 == 0 { "😀".repeat(512) } else { "\u{0001}".repeat(512) };
            let session = Session::create(id, Harness { purpose, recipes: vec![], agent: Agent { name: "fixture".into(), instructions: "secret instructions excluded".into() }, skills: vec![] },
                Vault::open(&[], std::env::temp_dir().join("unused-selection-vault")).unwrap(), mcp::McpBundle::default());
            lock(&state.sessions).insert(id, session);
        }
        let (status, body) = trust_test_request(companion_router(state), "GET", "/companion/sessions", serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["sessions"].as_array().unwrap().len(), 128);
        assert_eq!(body["omitted"], 1);
        let serialized = serde_json::to_vec(&body).unwrap();
        assert!(serialized.len() < 192 * 1024);
        assert!(!String::from_utf8(serialized).unwrap().contains("secret instructions"));
    }

    #[test]
    fn companion_selection_pauses_and_requires_fresh_approval() {
        let (mut state, _, first) = task_fixture();
        Arc::get_mut(&mut state).unwrap().companion_poll_timeout = Duration::from_secs(30);
        let (other, _, second) = task_fixture();
        lock(&state.sessions).insert(second, lock(&other.sessions).remove(&second).unwrap());
        assert!(state.select_companion_session(first).is_ok());
        assert!(state.control_automation(Control::Stop, true, None).is_ok());
        let stopped_epoch = lock(&state.automation).epoch();
        assert!(InjectGuard::arm(&state, second, stopped_epoch, None).is_err());
        assert!(InjectGuard::arm(&state, first, stopped_epoch, None).is_err());
        assert!(state.control_automation_at(Control::Start, false, Some(first), Some(stopped_epoch)).is_err());
        assert!(state.control_automation(Control::Start, true, Some(first)).is_err());
        assert!(state.control_automation_at(Control::Start, true, Some(first), Some(stopped_epoch)).is_ok());
        let old = state.native_idle_pause(first).unwrap();
        assert!(state.select_companion_session(second).is_ok());
        assert_eq!(lock(&state.automation).phase(), Phase::Paused);
        assert_eq!(state.companion_session().unwrap().id, second);
        assert!(state.native_idle_resume(first, old).is_none());
        assert!(state.control_automation(Control::Resume, true, Some(first)).is_err());
        assert!(state.control_automation(Control::Resume, false, Some(second)).is_err());
        let selected_epoch = lock(&state.automation).epoch();
        assert!(state.control_automation_at(Control::Resume, true, Some(second), Some(old)).is_err());
        assert!(state.control_automation(Control::Resume, true, None).is_err());
        assert!(state.control_automation_at(Control::Resume, true, Some(second), Some(selected_epoch)).is_ok());
        assert_eq!(lock(&state.automation).session(), Some(second));
        assert!(state.select_companion_session(second).is_ok());
        assert!(state.control_automation_at(Control::Resume, true, Some(second), Some(selected_epoch)).is_err());
        lock(&state.sessions).remove(&second);
        lock(&state.automation).note_session_closed(second);
        assert!(state.companion_session().is_none());
        assert!(state.control_automation(Control::Start, true, Some(first)).is_err());
        assert!(state.select_companion_session(second).is_err());
        assert!(state.select_companion_session(first).is_ok());
        assert_eq!(lock(&state.automation).phase(), Phase::Paused);
    }

    #[tokio::test]
    async fn another_session_cannot_take_over_running_mouse_or_keyboard_input() {
        let (mut state, desktop, first) = task_fixture();
        Arc::get_mut(&mut state).unwrap().companion_poll_timeout = Duration::from_secs(30);
        let (other, _, second) = task_fixture();
        let second_session = lock(&other.sessions).remove(&second).unwrap();
        lock(&state.sessions).insert(second, second_session);
        let mouse = serde_json::json!({"action":"move","x":0,"y":0});
        let (status, _) = task_request(state.clone(), "POST", &format!("/session/{first}/mouse"), mouse.clone()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        for (verb, body) in [("mouse", mouse), ("type", serde_json::json!({"text":"blocked"}))] {
            let (status, _) = task_request(state.clone(), "POST", &format!("/session/{second}/{verb}"), body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{verb} took over another session");
        }
        assert_eq!(lock(&desktop.mice).len(), 1);
        assert!(lock(&desktop.typed).is_empty());
        assert_eq!(lock(&state.automation).session(), Some(first));
        assert!(state.control_automation(Control::Stop, true, None).is_ok());
        let (status, _) = task_request(state.clone(), "POST", &format!("/session/{second}/type"), serde_json::json!({"text":"allowed"})).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(lock(&state.automation).session(), Some(second));
        assert!(!lock(&desktop.typed).is_empty());
    }

    pub(super) fn task_fixture() -> (Arc<AppState>, Arc<FakeDesktop>, Uuid) {
        let desktop = FakeDesktop::new();
        let state = Arc::new(AppState::new(desktop.clone(), Duration::from_millis(5)));
        let session = Uuid::new_v4();
        let harness = Harness {
            purpose: "task contract".into(),
            recipes: vec![],
            agent: Agent {
                name: "fixture".into(),
                instructions: "".into(),
            },
            skills: vec![],
        };
        lock(&state.sessions).insert(
            session,
            Session::create(
                session,
                harness,
                Vault::open(&[], std::env::temp_dir().join("unused-task-vault")).unwrap(),
                mcp::McpBundle::default(),
            ),
        );
        (state, desktop, session)
    }

    async fn task_request(
        state: Arc<AppState>,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router(state).oneshot(request).await.unwrap();
        let code = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        (
            code,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    async fn task_terminal(state: Arc<AppState>, path: &str) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (code, result) =
                    task_request(state.clone(), "GET", path, serde_json::Value::Null).await;
                assert_eq!(code, StatusCode::OK);
                if ["completed", "failed", "cancelled"]
                    .contains(&result["status"].as_str().unwrap())
                {
                    return result;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("task did not finish")
    }

    #[tokio::test]
    async fn queued_task_contract_retains_results_and_closing_session_revokes_them() {
        let (state, desktop, session) = task_fixture();
        let (code, created) = task_request(
            state.clone(),
            "POST",
            &format!("/session/{session}/tasks"),
            serde_json::json!({"steps":[{"tool":"view","arguments":{}}]}),
        )
        .await;
        assert_eq!(code, StatusCode::ACCEPTED);
        let path = format!(
            "/session/{session}/tasks/{}",
            created["id"].as_str().unwrap()
        );
        let result = task_terminal(state.clone(), &path).await;
        assert_eq!(result["status"], "completed");
        assert_eq!(result["completed_steps"], 1);
        assert_eq!(result["results"][0]["type"], "image");
        assert_eq!(desktop.views.load(Ordering::SeqCst), 1);
        let other = Uuid::new_v4();
        lock(&state.sessions).insert(
            other,
            Session::create(
                other,
                Harness {
                    purpose: "other session".into(),
                    recipes: vec![],
                    agent: Agent {
                        name: "other".into(),
                        instructions: "".into(),
                    },
                    skills: vec![],
                },
                Vault::open(&[], std::env::temp_dir().join("unused-other-vault")).unwrap(),
                mcp::McpBundle::default(),
            ),
        );
        let other_path = path.replace(&session.to_string(), &other.to_string());
        assert_eq!(
            task_request(
                state.clone(),
                "DELETE",
                &other_path,
                serde_json::Value::Null
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        let (code, _) = task_request(
            state.clone(),
            "GET",
            &path.replace(&session.to_string(), &other.to_string()),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(
            task_request(
                state.clone(),
                "DELETE",
                &format!("/session/{session}"),
                serde_json::Value::Null
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            task_request(state, "GET", &path, serde_json::Value::Null)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn queued_task_contract_rejects_invalid_steps_before_execution_and_requires_bearer() {
        use tower::ServiceExt;
        let (state, desktop, session) = task_fixture();
        for steps in [
            serde_json::json!([]),
            serde_json::json!([{"tool":"resume","arguments":{}}]),
            serde_json::json!([{"tool":"mouse_move","arguments":{"x":-1,"y":2}}]),
            serde_json::json!([{"tool":"view","arguments":{"extra":true}}]),
            serde_json::json!([{"tool":"type_text","arguments":{"text":""}}]),
            serde_json::json!([{"tool":"mouse_click","arguments":{"x":1,"y":1}}, {"tool":"type_text","arguments":{"text":"😀"}}]),
        ] {
            assert_eq!(
                task_request(
                    state.clone(),
                    "POST",
                    &format!("/session/{session}/tasks"),
                    serde_json::json!({"steps":steps})
                )
                .await
                .0,
                StatusCode::BAD_REQUEST
            );
        }
        let response = tcp_router(state, "private-token".into())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/session/{session}/tasks"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"steps":[{"tool":"view","arguments":{}}]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(desktop.views.load(Ordering::SeqCst), 0);
        assert!(lock(&desktop.mice).is_empty());
        assert!(lock(&desktop.typed).is_empty());
    }

    #[tokio::test]
    async fn queued_task_contract_cannot_resume_a_user_pause() {
        let (state, desktop, session) = task_fixture();
        assert_eq!(
            task_request(
                state.clone(),
                "POST",
                "/companion/automation",
                serde_json::json!({"action":"pause"})
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
        let (_, created) = task_request(
            state.clone(),
            "POST",
            &format!("/session/{session}/tasks"),
            serde_json::json!({"steps":[{"tool":"type_text","arguments":{"text":"hello"}}]}),
        )
        .await;
        let path = format!(
            "/session/{session}/tasks/{}",
            created["id"].as_str().unwrap()
        );
        assert_eq!(
            task_terminal(state.clone(), &path).await["status"],
            "failed"
        );
        assert!(lock(&desktop.typed).is_empty());
        assert_eq!(lock(&state.automation).phase(), Phase::Paused);
    }

    #[tokio::test]
    async fn queued_task_contract_cancelled_waiters_cannot_bypass_capacity() {
        let (state, _desktop, session) = task_fixture();
        let injection = lock(&state.injection);
        let mut paths = Vec::new();
        for _ in 0..16 {
            let (code, created) = task_request(
                state.clone(),
                "POST",
                &format!("/session/{session}/tasks"),
                serde_json::json!({"steps":[{"tool":"type_text","arguments":{"text":"x"}}]}),
            )
            .await;
            assert_eq!(code, StatusCode::ACCEPTED);
            paths.push(format!(
                "/session/{session}/tasks/{}",
                created["id"].as_str().unwrap()
            ));
        }
        task_request(state.clone(), "DELETE", &paths[5], serde_json::Value::Null).await;
        let (code, _) = task_request(
            state.clone(),
            "POST",
            &format!("/session/{session}/tasks"),
            serde_json::json!({"steps":[{"tool":"view","arguments":{}}]}),
        )
        .await;
        drop(injection);
        assert_eq!(code, StatusCode::CONFLICT);
        for path in paths {
            task_terminal(state.clone(), &path).await;
        }
    }

    #[tokio::test]
    async fn queued_task_contract_cancels_active_typing_and_skips_remaining_steps() {
        let (state, desktop, session) = task_fixture();
        desktop.block_type.store(true, Ordering::SeqCst);
        struct Unblock(Arc<FakeDesktop>);
        impl Drop for Unblock {
            fn drop(&mut self) {
                self.0.block_type.store(false, Ordering::SeqCst);
            }
        }
        let unblock = Unblock(desktop.clone());
        let (_,created)=task_request(state.clone(),"POST",&format!("/session/{session}/tasks"),
            serde_json::json!({"steps":[{"tool":"type_text","arguments":{"text":"a".repeat(512)}},{"tool":"view","arguments":{}}]})).await;
        let path = format!(
            "/session/{session}/tasks/{}",
            created["id"].as_str().unwrap()
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while lock(&desktop.typed).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let (_, requested) =
            task_request(state.clone(), "DELETE", &path, serde_json::Value::Null).await;
        assert_eq!(requested["cancel_requested"], true);
        assert_eq!(requested["status"], "running");
        drop(unblock);
        let finished = task_terminal(state, &path).await;
        assert_eq!(finished["status"], "cancelled");
        assert_eq!(finished["completed_steps"], 0);
        assert_eq!(desktop.views.load(Ordering::SeqCst), 0);
        assert!(lock(&desktop.typed).len() < 1024);
    }
    #[tokio::test]
    async fn leased_task_route_requires_current_consent_and_short_deadline() {
        let (state, desktop, session) = task_fixture();
        lock(&state.automation).control(Some(session), Control::Start).unwrap();
        let resume = lock(&state.automation).resume_seq();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let path = format!("/session/{session}/tasks/leased");
        let body = serde_json::json!({"task":{"steps":[{"tool":"view","arguments":{}}]},
            "authorized_until_ms":now + 10_000,"resume_seq":resume});
        let mut stale = body.clone(); stale["resume_seq"] = serde_json::json!(resume + 1);
        assert_eq!(task_request(state.clone(), "POST", &path, stale).await.0, StatusCode::CONFLICT);
        let mut long = body.clone(); long["authorized_until_ms"] = serde_json::json!(now + 60_000);
        assert_eq!(task_request(state.clone(), "POST", &path, long).await.0, StatusCode::BAD_REQUEST);
        let (status, created) = task_request(state.clone(), "POST", &path, body.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let done = task_terminal(state.clone(), &format!("/session/{session}/tasks/{}", created["id"].as_str().unwrap())).await;
        assert_eq!(done["status"], "completed"); assert_eq!(desktop.views.load(Ordering::SeqCst), 1);
        lock(&state.automation).pause();
        assert_eq!(task_request(state, "POST", &path, body).await.0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn leased_task_cannot_survive_a_new_running_session_or_resume_sequence() {
        for switch_session in [false, true] {
            let (state, desktop, session) = task_fixture();
            lock(&state.automation).control(Some(session), Control::Start).unwrap();
            let consent = tasks::Consent::capture(&lock(&state.automation), session);
            let selected = if switch_session { Uuid::new_v4() } else { session };
            lock(&state.automation).control(Some(selected), Control::Start).unwrap();
            assert_eq!(gate_word(&state), consent.word, "regression requires an unchanged epoch/phase");
            let op = MouseOp::Move { x: 1, y: 1, clickable: false };
            assert!(mouse_with_cancel(state.clone(), session.to_string(), op, None, Some(consent)).await.is_err());
            let body = serde_json::from_value(serde_json::json!({"text":"must not type"})).unwrap();
            assert!(type_with_cancel(state.clone(), session.to_string(), body, None, Some(consent)).await.is_err());
            assert!(lock(&desktop.mice).is_empty()); assert!(lock(&desktop.typed).is_empty());
            assert_eq!(lock(&state.automation).session(), Some(selected));
            let body = serde_json::from_value(serde_json::json!({"steps":[{"tool":"view","arguments":{}}]})).unwrap();
            let (_, Json(task)) = tasks::submit_bounded(state.clone(), session.to_string(), body, Duration::from_secs(1), Some(consent))
                .await.unwrap_or_else(|_| panic!("submission failed"));
            let done = task_terminal(state, &format!("/session/{session}/tasks/{}", task["id"].as_str().unwrap())).await;
            assert_eq!(done["status"], "cancelled"); assert_eq!(desktop.views.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn remote_deadline_cancels_work_while_it_waits_in_the_local_queue() {
        let (state, desktop, session) = task_fixture();
        let injection = lock(&state.injection);
        let (_, first) = task_request(state.clone(), "POST", &format!("/session/{session}/tasks"),
            serde_json::json!({"steps":[{"tool":"type_text","arguments":{"text":"x"}}]})).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let body = serde_json::from_value(serde_json::json!({"steps":[{"tool":"view","arguments":{}}]})).unwrap();
        let (_, Json(remote)) = tasks::submit_bounded(state.clone(), session.to_string(), body, Duration::from_millis(10), None).await
            .unwrap_or_else(|_| panic!("bounded task rejected"));
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(injection);
        task_terminal(state.clone(), &format!("/session/{session}/tasks/{}", first["id"].as_str().unwrap())).await;
        let done = task_terminal(state, &format!("/session/{session}/tasks/{}", remote["id"].as_str().unwrap())).await;
        assert_eq!(done["status"], "cancelled");
        assert_eq!(desktop.views.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn remote_task_cannot_run_after_its_local_consent_epoch_changes() {
        let (state, desktop, session) = task_fixture();
        let old_consent = tasks::Consent::capture(&lock(&state.automation), session);
        lock(&state.automation).pause();
        let body = serde_json::from_value(serde_json::json!({"steps":[{"tool":"view","arguments":{}}]})).unwrap();
        let (_, Json(remote)) = tasks::submit_bounded(state.clone(), session.to_string(), body,
            Duration::from_secs(1), Some(old_consent)).await.unwrap_or_else(|_| panic!("submission failed"));
        let done = task_terminal(state, &format!("/session/{session}/tasks/{}", remote["id"].as_str().unwrap())).await;
        assert_eq!(done["status"], "cancelled");
        assert_eq!(desktop.views.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn remote_input_handlers_reject_the_task_epoch_after_a_local_stop() {
        let (state, desktop, session) = task_fixture();
        let epoch = tasks::Consent::capture(&lock(&state.automation), session);
        lock(&state.automation).stop();
        let op = MouseOp::Move { x: 1, y: 1, clickable: false };
        assert!(mouse_with_cancel(state.clone(), session.to_string(), op, None, Some(epoch)).await.is_err());
        let body = serde_json::from_value(serde_json::json!({"text":"must not type"})).unwrap();
        assert!(type_with_cancel(state.clone(), session.to_string(), body, None, Some(epoch)).await.is_err());
        assert!(lock(&desktop.mice).is_empty());
        assert!(lock(&desktop.typed).is_empty());
        assert_eq!(lock(&state.automation).phase(), Phase::Off);
    }

}

#[cfg(windows)]
async fn shutdown_signal() { let _ = tokio::signal::ctrl_c().await; }
