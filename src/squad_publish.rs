use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use hypermesh_visor::squad_reporter::{self, Artifact, ArtifactResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;
use uuid::Uuid;

const MAX_DRAFT_BYTES: u64 = 65_536;

fn request_body(args: &[String], input: impl Read) -> Result<Vec<u8>, &'static str> {
    let [id] = args else {
        return Err("usage: hypermesh-visor squad-publish PLANE_TASK_ID | --local REPORTER_SOCKET");
    };
    let task = Uuid::parse_str(id)
        .ok()
        .filter(|task| !task.is_nil() && task.to_string() == *id)
        .ok_or("invalid Plane task ID")?;
    let artifact = serde_json::from_slice::<Value>(&read_draft(input)?)
        .map_err(|_| "invalid Squad artifact JSON")?;
    serde_json::to_vec(&json!({ "planeTaskId": task, "artifact": artifact }))
        .map_err(|_| "invalid Squad artifact")
}

fn read_draft(input: impl Read) -> Result<Vec<u8>, &'static str> {
    let mut draft = Vec::new();
    input
        .take(MAX_DRAFT_BYTES + 1)
        .read_to_end(&mut draft)
        .map_err(|_| "could not read unsigned Squad artifact")?;
    if draft.len() as u64 > MAX_DRAFT_BYTES {
        return Err("unsigned Squad artifact exceeds frame limit");
    }
    Ok(draft)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LocalDraft {
    version: u32,
    task_revision: u64,
    artifact: Artifact,
}

fn local_request(input: impl Read) -> Result<(Vec<u8>, ArtifactResult), &'static str> {
    let request: LocalDraft = serde_json::from_slice(&read_draft(input)?)
        .map_err(|_| "invalid local Squad draft JSON")?;
    let draft = request
        .artifact
        .draft
        .as_object()
        .ok_or("invalid unsigned Squad draft")?;
    if request.version != 1
        || request.task_revision > (1_u64 << 53) - 1
        || draft.contains_key("signature")
    {
        return Err("invalid local Squad draft version, revision or signature");
    }
    let expected = ArtifactResult::from_draft(&request.artifact.draft)
        .ok_or("Squad draft requires task, artifact and revision IDs")?;
    let frame = serde_json::to_vec(&request).map_err(|_| "invalid local Squad draft")?;
    if frame.len() >= squad_reporter::FRAME_BYTES {
        return Err("local Squad draft exceeds reporter frame limit");
    }
    Ok((frame, expected))
}

async fn publish_local(
    path: &Path,
    frame: Vec<u8>,
    expected: ArtifactResult,
) -> Result<Bytes, &'static str> {
    let reply = squad_reporter::exchange(path, frame)
        .await
        .map_err(|_| "Squad reporter reply unavailable, retry with the same draft")?;
    if reply == b"refused\n" {
        return Err("Squad reporter refused the draft");
    }
    let accepted = expected
        .matching_reply(&reply)
        .ok_or("Squad reporter reply differs from the draft")?;
    serde_json::to_vec(&accepted)
        .map(Bytes::from)
        .map_err(|_| "invalid Squad publication response")
}

async fn publish(body: Vec<u8>) -> Result<Bytes, &'static str> {
    let runtime = hypermesh_visor::runtime_dir().map_err(|_| "could not resolve Visor runtime")?;
    let socket = hypermesh_visor::control_socket_file(&runtime);
    let endpoint = hypermesh_local_transport::Endpoint::unix(socket)
        .map_err(|_| "invalid Visor control socket")?;
    let stream = hypermesh_local_transport::connect(&endpoint)
        .await
        .map_err(|_| "could not reach private Visor control socket")?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| "Visor control handshake failed")?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = hyper::Request::post("/squad/publish")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("connection", "close")
        .body(Full::new(Bytes::from(body)))
        .map_err(|_| "invalid Visor publication request")?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|_| "Visor publication request failed")?;
    match response.status() {
        hyper::StatusCode::OK => {}
        hyper::StatusCode::FORBIDDEN => {
            return Err("current completed Squad delivery and local consent required")
        }
        hyper::StatusCode::CONFLICT => return Err("Squad artifact was refused"),
        hyper::StatusCode::SERVICE_UNAVAILABLE => {
            return Err("Squad reporter unavailable, retry with the same draft")
        }
        _ => return Err("invalid Squad publication request"),
    }
    Limited::new(response.into_body(), 1024)
        .collect()
        .await
        .map(|body| body.to_bytes())
        .map_err(|_| "invalid Visor publication response")
}

pub(super) fn run(
    args: impl Iterator<Item = String>,
    input: impl Read,
    mut output: impl Write,
) -> ExitCode {
    let run = || {
        let args: Vec<_> = args.collect();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "could not start Visor publication client")?;
        let result = match args.as_slice() {
            [flag, socket] if flag == "--local" => {
                let path = Path::new(socket);
                if !path.is_absolute() {
                    return Err("local Squad reporter socket must use an absolute path");
                }
                let (frame, expected) = local_request(input)?;
                runtime.block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(22),
                        publish_local(path, frame, expected),
                    )
                    .await
                    .map_err(|_| "publication reply timed out, retry with the same draft")?
                })?
            }
            _ => {
                let body = request_body(&args, input)?;
                runtime.block_on(async {
                    tokio::time::timeout(Duration::from_secs(15), publish(body))
                        .await
                        .map_err(|_| "publication reply timed out, retry with the same draft")?
                })?
            }
        };
        output
            .write_all(&result)
            .and_then(|()| output.write_all(b"\n"))
            .map_err(|_| "could not write publication IDs")
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hypermesh-visor: {error}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attaches_plane_scope_without_rewriting_artifact() {
        let task = Uuid::new_v4();
        let artifact = json!({"kind": "brief", "draft": {"markdown": "10 seats for 30 days"}});
        let input = serde_json::to_vec(&artifact).unwrap();
        let result = request_body(&[task.to_string()], input.as_slice()).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&result).unwrap(),
            json!({
                "planeTaskId": task, "artifact": artifact,
            })
        );
    }

    #[test]
    fn refuses_extra_arguments_and_oversized_frames() {
        let task = Uuid::new_v4().to_string();
        assert!(request_body(&[task.clone(), "extra".into()], &b"{}"[..]).is_err());
        let oversized = vec![b' '; MAX_DRAFT_BYTES as usize + 1];
        assert!(request_body(&[task], oversized.as_slice()).is_err());
    }

    fn local_draft() -> Value {
        json!({
            "version": 1,
            "taskRevision": 3,
            "artifact": {
                "kind": "brief",
                "draft": {
                    "taskId": Uuid::new_v4(), "artifactId": Uuid::new_v4(), "revisionId": Uuid::new_v4(),
                    "base": null, "markdown": "# Partner\n10 seats for 30 days"
                }
            }
        })
    }

    #[test]
    fn local_draft_rejects_managed_and_signed_frames() {
        let parse = |value: &Value| local_request(serde_json::to_vec(value).unwrap().as_slice());
        let request = local_draft();
        let (frame, _) = parse(&request).unwrap();
        assert!(!frame.contains(&b'\n'));
        assert_eq!(serde_json::from_slice::<Value>(&frame).unwrap(), request);
        for (field, value) in [
            ("version", json!(2)),
            ("taskRevision", json!(9_007_199_254_740_992_u64)),
            ("report", json!({"status": "completed"})),
        ] {
            let mut modified = request.clone();
            modified[field] = value;
            assert!(parse(&modified).is_err());
        }
        let mut signed = request;
        signed["artifact"]["draft"]["signature"] = json!("signed");
        assert!(parse(&signed).is_err());
    }

    #[tokio::test]
    async fn local_reporter_checks_private_socket_and_confirms_only_the_same_revision() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let unique = Uuid::new_v4().simple().to_string();
        let directory = std::env::temp_dir().join(format!("vsq-{}", &unique[..16]));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let path = directory.join("reporter.sock");
        let reporter = tokio::net::UnixListener::bind(&path).unwrap();
        let draft = local_draft();
        let input = serde_json::to_vec(&draft).unwrap();
        let ids = &draft["artifact"]["draft"];
        let reply = json!({"version":1,"taskId":ids["taskId"],"artifactId":ids["artifactId"],"revisionId":ids["revisionId"]});
        let mut wrong = reply.clone();
        wrong["revisionId"] = json!(Uuid::new_v4());

        let submit = || async {
            let (frame, expected) = local_request(input.as_slice()).unwrap();
            tokio::time::timeout(
                Duration::from_secs(2),
                publish_local(&path, frame, expected),
            )
            .await
            .unwrap()
        };
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(submit().await.is_err());
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();

        let server = tokio::spawn({
            let reply = reply.clone();
            async move {
                for response in [None, Some(reply), Some(wrong)] {
                    let (connection, _) = reporter.accept().await.unwrap();
                    let mut connection = BufReader::new(connection);
                    let mut frame = String::new();
                    connection.read_line(&mut frame).await.unwrap();
                    assert_eq!(serde_json::from_str::<Value>(&frame).unwrap(), draft);
                    if let Some(response) = response {
                        connection
                            .get_mut()
                            .write_all(format!("{response}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }
            }
        });
        assert!(submit().await.is_err());
        assert_eq!(
            serde_json::from_slice::<Value>(&submit().await.unwrap()).unwrap(),
            reply
        );
        assert_eq!(
            submit().await.unwrap_err(),
            "Squad reporter reply differs from the draft"
        );
        server.await.unwrap();
    }
}
