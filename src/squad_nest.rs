//! Resolve an owner-registered companion set using a fresh forum-scoped agent bearer.
use crate::companion_manager::Scope;
use crate::session_destinations::{configured, Destination};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    io::{Read, Take},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_BINDING: u64 = 16 * 1024;
const MAX_BEARER: u64 = 8192;
static LOOKUP: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Unconfigured,
    Changed,
    Unavailable,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Binding {
    origin: String,
    forum: String,
    tenant: Uuid,
    machine_id: Uuid,
    set_id: Uuid,
    set_generation: Uuid,
    bearer_provider: Provider,
    native: Companion,
    #[serde(default)]
    managed: Vec<Companion>,
    #[serde(default)]
    external: Vec<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Provider {
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Companion {
    principal: String,
    companion: Uuid,
    session: Uuid,
    generation: Uuid,
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(tag = "role", rename_all = "lowercase")]
enum Member<'a> {
    Companion(&'a Companion),
    External { principal: &'a str },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    version: u8,
    forum_id: String,
    set_id: Uuid,
    set_generation: Uuid,
    destination: String,
}

pub(crate) fn canonical_forum(forum: &str) -> bool {
    let Some((key, nonce)) = forum
        .strip_prefix("forum_p_")
        .and_then(|s| s.split_once('_'))
    else {
        return false;
    };
    let hex = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    key.len() == 128 && nonce.len() == 32 && hex(key) && hex(nonce)
}

fn canonical_origin(origin: &str) -> bool {
    url::Url::parse(origin)
        .is_ok_and(|url| url.scheme() == "https" && url.origin().ascii_serialization() == origin)
}

fn read_binding(directory: &Path) -> Result<Binding, Refusal> {
    hypermesh_local_storage::check_dir(directory).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Refusal::Unconfigured
        } else {
            Refusal::Unavailable
        }
    })?;
    let path = directory.join("squad-nest.json");
    let file =
        hypermesh_local_storage::open(&path, hypermesh_local_storage::Open::Read { private: true })
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Refusal::Unconfigured
                } else {
                    Refusal::Unavailable
                }
            })?;
    let mut bytes = Vec::new();
    file.take(MAX_BINDING + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Refusal::Unavailable)?;
    if bytes.len() as u64 > MAX_BINDING {
        return Err(Refusal::Unavailable);
    }
    let binding: Binding = serde_json::from_slice(&bytes).map_err(|_| Refusal::Unavailable)?;
    if !canonical_origin(&binding.origin)
        || !canonical_forum(&binding.forum)
        || !binding.bearer_provider.program.is_absolute()
        || 1 + binding.managed.len() + binding.external.len() > 8
    {
        return Err(Refusal::Unavailable);
    }
    Ok(binding)
}

fn configured_task(directory: &Path, session: Uuid) -> Option<String> {
    let forum = configured(directory, &session.to_string(), Destination::Forum).ok()?;
    // The shared validator allows a query only on a canonical Squad task link.
    forum.argument.contains('?').then_some(forum.argument)
}

pub(crate) fn registered_forum(directory: &Path, session: Uuid) -> Option<String> {
    let binding = read_binding(directory).ok()?;
    (binding.native.session == session).then_some(binding.forum)
}

impl Binding {
    fn forum_for<'a>(&'a self, saved_forum: Option<&'a str>) -> Result<&'a str, Refusal> {
        let forum = saved_forum.unwrap_or(&self.forum);
        if forum != self.forum {
            return Err(Refusal::Changed);
        }
        Ok(forum)
    }

    fn members(&self, session: Uuid, live: Option<&[Scope]>) -> Result<Vec<Member<'_>>, Refusal> {
        if self.native.session != session {
            return Err(Refusal::Changed);
        }
        let mut principals = HashSet::new();
        let mut companions = HashSet::new();
        for member in std::iter::once(&self.native).chain(&self.managed) {
            if !companions.insert(member.companion) || !principals.insert(member.principal.as_str())
            {
                return Err(Refusal::Unavailable);
            }
        }
        if self
            .external
            .iter()
            .any(|principal| !principals.insert(principal.as_str()))
        {
            return Err(Refusal::Unavailable);
        }
        // Missing runtime state cannot establish that a managed desktop was removed.
        if live.is_none() && !self.managed.is_empty() {
            return Err(Refusal::Unavailable);
        }
        let active = self.managed.iter().filter(|member| {
            live.unwrap_or_default().iter().any(|scope| {
                scope.companion() == member.companion
                    && scope.session() == member.session
                    && scope.generation() == member.generation
            })
        });
        Ok(std::iter::once(&self.native)
            .chain(active)
            .map(Member::Companion)
            .chain(
                self.external
                    .iter()
                    .map(|principal| Member::External { principal }),
            )
            .collect())
    }

    fn destination(&self, reply: Reply, task: Option<String>) -> Result<String, Refusal> {
        let expected = format!("{}/feed/squad?forum={}", self.origin, self.forum);
        if reply.version != 1
            || reply.forum_id != self.forum
            || reply.set_id != self.set_id
            || reply.set_generation != self.set_generation
            || reply.destination != expected
        {
            return Err(Refusal::Unavailable);
        }
        if let Some(task) = task {
            if !task
                .strip_prefix(&expected)
                .is_some_and(|query| query.starts_with("&task="))
            {
                return Err(Refusal::Changed);
            }
            return Ok(task);
        }
        Ok(reply.destination)
    }
}

fn provider_output(mut reader: Take<impl Read>) -> std::io::Result<Zeroizing<Vec<u8>>> {
    let mut output = Zeroizing::new(Vec::new());
    reader.read_to_end(&mut output)?;
    Ok(output)
}

fn bearer(provider: &Provider) -> Result<Zeroizing<Vec<u8>>, Refusal> {
    let mut command = Command::new(&provider.program);
    command
        .args(&provider.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|_| Refusal::Unavailable)?;
    let stdout = child.stdout.take().expect("provider stdout was piped");
    let (send, receive) = mpsc::sync_channel(1);
    let deadline = Instant::now() + Duration::from_secs(8);
    if thread::Builder::new()
        .spawn(move || {
            let _ = send.send(provider_output(stdout.take(MAX_BEARER + 1)));
        })
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Refusal::Unavailable);
    }

    let output = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    let output = match output {
        Ok(Ok(output)) if output.len() as u64 <= MAX_BEARER => output,
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Refusal::Unavailable);
        }
    };
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(output),
            Ok(Some(_)) => return Err(Refusal::Unavailable),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(Refusal::Unavailable)
}

pub(crate) fn resolve(
    directory: &Path,
    session: Uuid,
    saved_forum: Option<&str>,
    current: impl Fn() -> Result<Option<Vec<Scope>>, Refusal>,
) -> Result<String, Refusal> {
    let _guard = LOOKUP.try_lock().map_err(|_| Refusal::Unavailable)?;
    let binding = read_binding(directory)?;
    let forum = binding.forum_for(saved_forum)?;
    binding.members(session, current()?.as_deref())?;
    let current_task = || match saved_forum {
        Some(_) => None,
        None => configured_task(directory, session),
    };
    let task = current_task();

    let output = bearer(&binding.bearer_provider)?;
    let token = std::str::from_utf8(&output).map_err(|_| Refusal::Unavailable)?;
    let token = token.trim_end_matches(['\r', '\n']);
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Refusal::Unavailable);
    }
    if read_binding(directory)? != binding {
        return Err(Refusal::Changed);
    }
    let members = binding.members(session, current()?.as_deref())?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Refusal::Unavailable)?;
    let body = serde_json::json!({
        "version": 1,
        "evaluatedAt": now.as_secs(),
        "tenant": binding.tenant,
        "machineId": binding.machine_id,
        "setId": binding.set_id,
        "setGeneration": binding.set_generation,
        "members": members,
    });
    let authorization = Zeroizing::new(format!("Bearer {token}"));
    let response = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(8))
        .build()
        .post(&format!(
            "{}/api/squad/{}/visor-companion",
            binding.origin, forum
        ))
        .set("Content-Type", "application/json")
        .set("Authorization", &authorization)
        .send_string(&body.to_string())
        .map_err(|_| Refusal::Unavailable)?;
    if response.status() != 200 {
        return Err(Refusal::Unavailable);
    }
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_BINDING + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Refusal::Unavailable)?;
    if bytes.len() as u64 > MAX_BINDING {
        return Err(Refusal::Unavailable);
    }
    let reply = serde_json::from_slice(&bytes).map_err(|_| Refusal::Unavailable)?;
    if read_binding(directory)? != binding {
        return Err(Refusal::Changed);
    }
    if binding.members(session, current()?.as_deref())? != members || current_task() != task {
        return Err(Refusal::Changed);
    }
    binding.destination(reply, task)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Binding {
        Binding {
            origin: "https://squad.example".into(),
            forum: format!("forum_p_{}_{}", "a".repeat(128), "b".repeat(32)),
            tenant: Uuid::new_v4(),
            machine_id: Uuid::new_v4(),
            set_id: Uuid::new_v4(),
            set_generation: Uuid::new_v4(),
            bearer_provider: Provider {
                program: PathBuf::new(),
                args: Vec::new(),
            },
            native: Companion {
                principal: "native".into(),
                companion: Uuid::new_v4(),
                session: Uuid::new_v4(),
                generation: Uuid::new_v4(),
            },
            managed: vec![Companion {
                principal: "guest".into(),
                companion: Uuid::new_v4(),
                session: Uuid::new_v4(),
                generation: Uuid::new_v4(),
            }],
            external: vec!["other".into()],
        }
    }

    #[test]
    fn sends_exact_wire_members_and_omits_removed_allocations() {
        let binding = fixture();
        let guest = &binding.managed[0];
        let active = Scope::recovered(guest.companion, guest.session, guest.generation);
        let session = binding.native.session;
        let live = binding.members(session, Some(&[active])).unwrap();
        let wire = serde_json::to_value(&live).unwrap();
        assert_eq!(
            wire[1],
            serde_json::json!({
                "role": "companion", "principal": "guest", "companion": guest.companion,
                "session": guest.session, "generation": guest.generation,
            })
        );
        assert_eq!(
            wire[2],
            serde_json::json!({"role": "external", "principal": "other"})
        );
        let removed = binding.members(session, Some(&[])).unwrap();
        assert_eq!(removed.len(), 2);
        assert!(binding.members(session, None).is_err());
        assert!(binding.members(Uuid::new_v4(), Some(&[active])).is_err());
    }

    #[test]
    fn opens_only_the_exact_forum_for_the_current_set() {
        let binding = fixture();
        let destination = format!("{}/feed/squad?forum={}", binding.origin, binding.forum);
        assert!(canonical_forum(&binding.forum));
        assert!(canonical_origin(&binding.origin));
        assert!(!canonical_origin("https://user@squad.example"));
        let reply = |url: String, set_generation| Reply {
            version: 1,
            forum_id: binding.forum.clone(),
            set_id: binding.set_id,
            set_generation,
            destination: url,
        };
        assert!(binding
            .destination(reply(destination.clone(), binding.set_generation), None)
            .is_ok());
        assert!(binding
            .destination(reply(destination.clone(), Uuid::new_v4()), None)
            .is_err());
        assert!(binding
            .destination(
                reply(destination + "&bearer=secret", binding.set_generation),
                None,
            )
            .is_err());
    }

    #[test]
    fn saved_forum_requires_the_same_forum_with_a_fresh_local_registration() {
        let original = fixture();
        let mut fresh = fixture();
        let forum = original.forum.as_str();
        assert_ne!(fresh.machine_id, original.machine_id);
        assert_ne!(fresh.set_id, original.set_id);
        assert_ne!(fresh.native.session, original.native.session);
        assert_eq!(fresh.forum_for(Some(forum)), Ok(forum));

        let destination = format!("{}/feed/squad?forum={forum}", fresh.origin);
        let fresh_reply = |set_id| Reply {
            version: 1,
            forum_id: forum.into(),
            set_id,
            set_generation: fresh.set_generation,
            destination: destination.clone(),
        };
        assert_eq!(
            fresh.destination(fresh_reply(fresh.set_id), None),
            Ok(destination.clone())
        );
        assert_eq!(
            fresh.destination(fresh_reply(original.set_id), None),
            Err(Refusal::Unavailable)
        );

        fresh.forum = format!("forum_p_{}_{}", "a".repeat(128), "c".repeat(32));
        assert_eq!(fresh.forum_for(Some(forum)), Err(Refusal::Changed));
    }

    #[test]
    fn opens_the_selected_task_revision_only_in_the_resolved_squad() {
        let binding = fixture();
        let directory = std::env::temp_dir().join(format!("visor-squad-task-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let session = binding.native.session;
        let task = Uuid::new_v4();
        let revision = Uuid::new_v4();
        let destination = format!("{}/feed/squad?forum={}", binding.origin, binding.forum);
        let configure = |url: &str| {
            std::fs::write(
                directory.join("companion.toml"),
                format!("[sessions.\"{session}\"]\nforum_url = \"{url}\"\n"),
            )
            .unwrap();
        };
        let reply = || Reply {
            version: 1,
            forum_id: binding.forum.clone(),
            set_id: binding.set_id,
            set_generation: binding.set_generation,
            destination: destination.clone(),
        };

        let exact = format!("{destination}&task={task}&briefRevision={revision}");
        configure(&exact);
        assert_eq!(
            binding.destination(reply(), configured_task(&directory, session)),
            Ok(exact.clone()),
        );
        assert_eq!(configured_task(&directory, Uuid::new_v4()), None);

        for link in [
            exact.replace(&binding.origin, "https://other.example"),
            exact.replace(&binding.forum, &format!("{}_other", binding.forum)),
        ] {
            configure(&link);
            assert_eq!(
                binding.destination(reply(), configured_task(&directory, session)),
                Err(Refusal::Changed),
            );
        }

        configure(&format!("{exact}&bearer=secret"));
        assert_eq!(configured_task(&directory, session), None);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
