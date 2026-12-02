//! Explicit local destinations for one session. Remote session text is never a command.
use std::io::Read;
use std::path::{Path, PathBuf};

pub fn canonical_session(value: &str) -> Option<String> {
    (value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        }))
    .then(|| value.to_ascii_lowercase())
}

#[derive(Clone, Copy)]
pub enum Destination {
    Forum,
    Editor,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Launch {
    pub program: &'static str,
    pub argument: String,
}

pub fn configured(dir: &Path, session: &str, destination: Destination) -> Result<Launch, String> {
    let session = canonical_session(session).ok_or("No valid active session")?;
    let file = std::fs::File::open(dir.join("companion.toml"))
        .map_err(|_| "Configure this session's destination in companion.toml")?;
    let mut text = String::new();
    file.take(65537)
        .read_to_string(&mut text)
        .map_err(|_| "Cannot read companion destinations")?;
    if text.len() > 65536 {
        return Err("Companion configuration is too large".into());
    }
    let table: toml::Value =
        toml::from_str(&text).map_err(|_| "Invalid companion configuration")?;
    let key = match destination {
        Destination::Forum => "forum_url",
        Destination::Editor => "workspace",
    };
    let value = table
        .get("sessions")
        .and_then(|v| v.get(&session))
        .and_then(|v| v.get(key))
        .and_then(|v| v.as_str())
        .ok_or("Configure this session's destination in companion.toml")?;
    resolve(value, destination)
}

fn squad_id(value: &str) -> bool {
    canonical_session(value).as_deref() == Some(value)
        && matches!(value.as_bytes()[14], b'1'..=b'8')
        && matches!(value.as_bytes()[19], b'8' | b'9' | b'a' | b'b')
}

fn squad_forum_id(value: &str) -> bool {
    value
        .strip_prefix("forum_p_")
        .and_then(|value| value.split_once('_'))
        .is_some_and(|(owner, suffix)| {
            owner.len() == 128
                && suffix.len() == 32
                && owner
                    .bytes()
                    .chain(suffix.bytes())
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

fn squad_query(path: &str, query: &str) -> bool {
    if path != "/feed/squad" {
        return false;
    }
    let mut fields = query.split('&');
    if !fields
        .next()
        .and_then(|field| field.strip_prefix("forum="))
        .is_some_and(squad_forum_id)
    {
        return false;
    }
    let Some(task) = fields.next() else {
        return true;
    };
    if !task.strip_prefix("task=").is_some_and(squad_id) {
        return false;
    }
    let mut revisions = std::collections::HashSet::new();
    fields.all(|field| {
        field.split_once('=').is_some_and(|(key, value)| {
            matches!(
                key,
                "briefRevision" | "workbookRevision" | "previewRevision"
            ) && squad_id(value)
                && revisions.insert(key)
        })
    })
}

fn resolve(value: &str, destination: Destination) -> Result<Launch, String> {
    if value.len() > 4096 || value.chars().any(char::is_control) {
        return Err("Invalid session destination".into());
    }
    match destination {
        Destination::Forum => {
            let url = url::Url::parse(value).map_err(|_| "Invalid forum URL")?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url
                    .query()
                    .is_some_and(|query| !squad_query(url.path(), query))
                || url.fragment().is_some()
            {
                return Err(
                    "Forum destination must be HTTPS without credentials or fragments. Only Squad links may include a query.".into(),
                );
            }
            Ok(Launch {
                program: "xdg-open",
                argument: url.into(),
            })
        }
        Destination::Editor => {
            let path = PathBuf::from(value);
            if !path.is_absolute() || !path.is_dir() {
                return Err("Workspace must be an existing absolute directory".into());
            }
            Ok(Launch {
                program: "code",
                argument: value.into(),
            })
        }
    }
}

pub fn open(launch: Launch) -> Result<(), String> {
    // A single literal argument; no shell, command template or remote environment.
    std::process::Command::new(launch.program)
        .arg(launch.argument)
        .spawn()
        .map(|_| ())
        .map_err(|_| "Could not open this session destination".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forum_refuses_credentials_and_command_schemes() {
        for value in [
            "file:///tmp/a",
            "javascript:alert(1)",
            "http://example.test/t/1",
            "https://owner:token@example.test/t/1",
            "https://example.test/t/1?token=x",
            "https://example.test/t/1#secret",
            "https://example.test/\n",
        ] {
            assert!(resolve(value, Destination::Forum).is_err());
        }
        assert_eq!(
            resolve("https://forum.example.test/t/123", Destination::Forum).unwrap(),
            Launch {
                program: "xdg-open",
                argument: "https://forum.example.test/t/123".into()
            }
        );
    }
    #[test]
    fn forum_allows_only_canonical_squad_task_and_revision_queries() {
        let task = "227c4510-9847-47c4-84ac-11cdf847099c";
        let revision = "703f3281-025b-4da5-a7a9-50114e6a6246";
        let forum = format!("forum_p_{}_{}", "a".repeat(128), "b".repeat(32));
        let root = format!("https://forum.example.test/feed/squad?forum={forum}");
        let url = format!("{root}&task={task}");
        for value in [
            root.clone(),
            url.clone(),
            format!("{url}&briefRevision={revision}"),
            format!("{url}&workbookRevision={revision}"),
            format!("{url}&previewRevision={revision}&workbookRevision={revision}"),
        ] {
            assert_eq!(resolve(&value, Destination::Forum).unwrap().argument, value);
        }
        for value in [
            format!("https://forum.example.test/t/1?task={task}"),
            format!("https://forum.example.test/feed/squad?task={task}"),
            format!(
                "https://forum.example.test/feed/squad?forum={}",
                forum.to_uppercase()
            ),
            format!("{root}&previewRevision={revision}"),
            format!("{url}&forum={forum}"),
            format!("{url}&token=x"),
            format!("{url}&task={task}"),
            format!("{url}&briefRevision={revision}&briefRevision={revision}"),
            format!("{url}&briefRevision={revision}&"),
            format!("{url}&%62riefRevision={revision}"),
            format!("{url}&workbookRevision={}", revision.to_uppercase()),
            format!("{url}&previewRevision="),
            format!("{root}&previewRevision={revision}&task={task}"),
            format!("{url}#fragment"),
            format!("{root}&task={}", task.to_uppercase()),
            format!("{root}&task=00000000-0000-0000-0000-000000000000"),
        ] {
            assert!(resolve(&value, Destination::Forum).is_err(), "{value}");
        }
    }

    #[test]
    fn workspace_is_a_literal_absolute_directory() {
        assert!(resolve("--install-extension", Destination::Editor).is_err());
        assert!(resolve("./workspace", Destination::Editor).is_err());
        let path =
            std::env::temp_dir().join(format!("visor-workspace-{}-$(false)", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let plan = resolve(path.to_str().unwrap(), Destination::Editor).unwrap();
        assert_eq!(plan.argument, path.to_str().unwrap());
        std::fs::remove_dir(&path).unwrap();
    }
    #[test]
    fn destinations_do_not_fall_back_to_another_session() {
        let dir = std::env::temp_dir().join(format!("visor-destinations-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let forum = format!("forum_p_{}_{}", "a".repeat(128), "b".repeat(32));
        std::fs::write(
            dir.join("companion.toml"),
            format!("[sessions.\"{id}\"]\nforum_url = \"https://forum.example.test/feed/squad?forum={forum}&task={id}&previewRevision=703f3281-025b-4da5-a7a9-50114e6a6246\"\n"),
        )
        .unwrap();
        assert!(configured(&dir, id, Destination::Forum).is_ok());
        assert!(configured(
            &dir,
            "00000000-0000-4000-8000-000000000002",
            Destination::Forum
        )
        .is_err());
        assert!(configured(&dir, id, Destination::Editor).is_err());
        assert!(configured(&dir, "bad", Destination::Forum).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
