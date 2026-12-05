//! Exchange a bounded JSON frame with the same user's Squad signer.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const FRAME_BYTES: usize = 65_536;

#[cfg(unix)]
pub async fn exchange(path: &std::path::Path, mut body: Vec<u8>) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    if !path.is_absolute() || body.len() >= FRAME_BYTES || body.contains(&b'\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid forum reporter request",
        ));
    }
    let checked = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let parent = checked
            .parent()
            .ok_or_else(|| std::io::Error::other("forum reporter directory unavailable"))?;
        let directory = std::fs::symlink_metadata(parent)?;
        let socket = std::fs::symlink_metadata(&checked)?;
        let owner = unsafe { libc::geteuid() };
        if !directory.is_dir()
            || directory.uid() != owner
            || directory.mode() & 0o077 != 0
            || !socket.file_type().is_socket()
            || socket.uid() != owner
        {
            return Err(std::io::Error::other(
                "private forum reporter socket required",
            ));
        }
        Ok(())
    })
    .await
    .map_err(std::io::Error::other)??;
    let mut stream = tokio::net::UnixStream::connect(path).await?;
    if !crate::companion_sock::peer_is_current_user(&stream) {
        return Err(std::io::Error::other(
            "private forum reporter peer required",
        ));
    }
    body.push(b'\n');
    stream.write_all(&body).await?;
    let mut reply = Vec::new();
    BufReader::new(stream.take(1024))
        .read_until(b'\n', &mut reply)
        .await?;
    if reply.last() != Some(&b'\n') {
        return Err(std::io::Error::other("invalid forum reporter reply"));
    }
    Ok(reply)
}

#[cfg(not(unix))]
pub async fn exchange(_path: &std::path::Path, _body: Vec<u8>) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::other("forum reporter socket unavailable"))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    kind: ArtifactKind,
    pub draft: Value,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum ArtifactKind {
    Brief,
    Workbook,
    Preview,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArtifactResult {
    version: u32,
    task_id: Uuid,
    artifact_id: Uuid,
    revision_id: Uuid,
}

impl ArtifactResult {
    pub fn from_draft(draft: &Value) -> Option<Self> {
        let id = |name: &str| {
            draft[name]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .filter(|id| !id.is_nil())
        };
        Some(Self {
            version: 1,
            task_id: id("taskId")?,
            artifact_id: id("artifactId")?,
            revision_id: id("revisionId")?,
        })
    }

    pub fn matching_reply(&self, reply: &[u8]) -> Option<Self> {
        serde_json::from_slice::<Self>(reply)
            .ok()
            .filter(|result| result == self)
    }
}
