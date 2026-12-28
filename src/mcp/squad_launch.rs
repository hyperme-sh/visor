//! Private session inputs never enter ServerSpec or the reusable session vault.
use super::{config::ServerSpec, McpError};
use crate::vault::{SecretRequest, SecretSource};
use zeroize::Zeroizing;

pub(super) const SERVER: &str = "squad-owner";
const GRANT: &str = "squad-owner-grant";
const TOKEN: &str = "squad-aiuditor-token";
const TENANT: &str = "squad-aiuditor-tenant";

pub(crate) struct Launch {
    grant: Zeroizing<String>,
    token: Zeroizing<String>,
    tenant: Zeroizing<String>,
}

fn refused() -> McpError {
    McpError::message("Squad requires a reviewed Linux owner profile and fresh session inputs")
}

pub(crate) fn take_launch(
    secrets: &mut Vec<SecretRequest>,
    approved: bool,
    servers: &std::collections::BTreeMap<String, ServerSpec>,
) -> Result<Option<Launch>, McpError> {
    let Some(spec) = servers.get(SERVER) else {
        if secrets
            .iter()
            .any(|s| matches!(s.name.as_str(), GRANT | TOKEN | TENANT))
        {
            return Err(refused());
        }
        return Ok(None);
    };
    if !cfg!(target_os = "linux")
        || !approved
        || servers.len() != 1
        || spec.transport() != "stdio"
        || spec.command.as_deref() != Some("/usr/bin/conductor")
        || spec.args != ["squad-mcp", "/etc/hypermesh/conductor.json"]
        || !spec.env.is_empty()
        || !spec.headers.is_empty()
        || spec.cwd.is_some()
        || spec.url.is_some()
        || !spec.is_enabled()
    {
        return Err(refused());
    }
    let mut take = |name: &str, limit: usize| {
        let index = secrets
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(refused)?;
        let s = secrets.remove(index);
        if s.source != SecretSource::Local
            || s.locator.is_some()
            || secrets.iter().any(|other| other.name == name)
        {
            return Err(refused());
        }
        s.value
            .filter(|v| !v.is_empty() && v.len() <= limit && !v.contains('\0'))
            .ok_or_else(refused)
    };
    Ok(Some(Launch {
        grant: take(GRANT, 16384)?,
        token: take(TOKEN, 4096)?,
        tenant: take(TENANT, 36)?,
    }))
}

#[cfg(target_os = "linux")]
impl Launch {
    pub(super) fn spawn(
        self,
        cmd: &mut std::process::Command,
    ) -> Result<std::process::Child, McpError> {
        use std::{
            io::Write,
            os::{fd::AsRawFd, unix::process::CommandExt},
        };
        let (reader, mut writer) = std::io::pipe().map_err(|_| refused())?;
        // Do not block before exec if the grant exceeds this kernel's pipe capacity.
        if unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(refused());
        }
        writer
            .write_all(self.grant.as_bytes())
            .map_err(|_| refused())?;
        drop(writer);
        cmd.env_clear()
            .env("CONDUCTOR_AIUDITOR_TOKEN", self.token.as_str())
            .env("CONDUCTOR_AIUDITOR_TENANT_ID", self.tenant.as_str())
            .current_dir("/");
        let fd = reader.as_raw_fd();
        // Only async-signal-safe operations between fork and exec. If fd is
        // already 3, dup2 is a no-op and CLOEXEC still needs clearing.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().map_err(|_| refused())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::process::{Command, Stdio};

    #[test]
    fn only_reviewed_session_can_supply_the_private_pipe() {
        let mut servers = [(
            SERVER.to_owned(),
            serde_json::from_value::<ServerSpec>(json!({
                "command":"/usr/bin/conductor","args":["squad-mcp","/etc/hypermesh/conductor.json"]
            }))
            .unwrap(),
        )]
        .into();
        let mut inputs: Vec<_> = [(GRANT, "synthetic"), (TOKEN, "fixture"), (TENANT, "tenant")]
            .into_iter()
            .map(|(name, value)| SecretRequest {
                name: name.into(),
                source: SecretSource::Local,
                value: Some(Zeroizing::new(value.to_owned())),
                locator: None,
            })
            .collect();
        assert!(take_launch(&mut inputs, false, &servers).is_err());
        let spec = servers.get_mut(SERVER).unwrap();
        spec.env.insert("EXTRA".into(), "x".into());
        assert!(take_launch(&mut inputs, true, &servers).is_err());
        servers.get_mut(SERVER).unwrap().env.clear();
        let launch = take_launch(&mut inputs, true, &servers).unwrap().unwrap();
        assert!(inputs.is_empty());
        assert!(take_launch(&mut inputs, true, &servers).is_err());
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.args([
            "-c",
            r#"import os,sys
value=os.fdopen(3,'rb').read()
assert value==b'synthetic'
assert not any(value.decode() in x for x in sys.argv[1:]+list(os.environ.values()))
assert os.environ['CONDUCTOR_AIUDITOR_TOKEN']=='fixture'
assert os.environ['CONDUCTOR_AIUDITOR_TENANT_ID']=='tenant'"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
        assert!(launch.spawn(&mut cmd).unwrap().wait().unwrap().success());
    }
}
