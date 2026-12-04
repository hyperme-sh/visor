use serde_json::{json, Value};
use std::io::{Read, Write};
use std::process::ExitCode;
use std::time::Duration;
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_BEARER_BYTES: usize = 8192;
const MAX_CONTEXT_BYTES: usize = 16 * 1024;
const MAX_ARTIFACT_BYTES: usize = 384 * 1024;
const MAX_CURSOR: u64 = (1 << 53) - 1;
const USAGE: &str = "usage: hypermesh-visor squad-resume HTTPS_ORIGIN FORUM PLANE_TASK_ID AGENT [CURSOR SQUAD_TASK_ID [--sources BRIEF_REVISION WORKBOOK_REVISION [--preview-base PREVIEW_REVISION]]]
       hypermesh-visor squad-resume --local HTTPS_ORIGIN FORUM SQUAD_TASK_ID AGENT [CURSOR [--sources BRIEF_REVISION WORKBOOK_REVISION [--preview-base PREVIEW_REVISION]]]";

struct ResumeRequest {
    url: Url,
    forum: String,
    delivery: Option<String>,
    agent: String,
    cursor: u64,
    task: Option<String>,
    sources: Option<RevisionSources>,
}

struct RevisionSources {
    brief: String,
    workbook: String,
    preview_base: Option<String>,
}

fn canonical_id(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

fn identity_part(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

impl ResumeRequest {
    fn parse(args: &[String]) -> Result<Self, &'static str> {
        let local = args.first().is_some_and(|arg| arg == "--local");
        let args = if local { &args[1..] } else { args };
        let [origin, forum, reference, agent, tail @ ..] = args else {
            return Err(USAGE);
        };
        let (cursor_arg, task, source_args) = match tail {
            [] => (None, local.then(|| reference.clone()), &[][..]),
            [cursor, rest @ ..] if local => (Some(cursor), Some(reference.clone()), rest),
            [cursor, task, rest @ ..] if canonical_id(task) => {
                (Some(cursor), Some(task.clone()), rest)
            }
            _ => return Err(USAGE),
        };
        let cursor = match cursor_arg {
            None => 0,
            Some(cursor) => cursor
                .parse::<u64>()
                .ok()
                .filter(|&value| value <= MAX_CURSOR)
                .ok_or("invalid Squad cursor")?,
        };
        let sources = match source_args {
            [] => None,
            [flag, brief, workbook, preview @ ..]
                if cursor_arg.is_some_and(|cursor| cursor == "0")
                    && flag == "--sources"
                    && canonical_id(brief)
                    && canonical_id(workbook) =>
            {
                let preview_base = match preview {
                    [] => None,
                    [flag, revision] if flag == "--preview-base" && canonical_id(revision) => {
                        Some(revision.clone())
                    }
                    _ => return Err(USAGE),
                };
                Some(RevisionSources {
                    brief: brief.clone(),
                    workbook: workbook.clone(),
                    preview_base,
                })
            }
            _ => return Err(USAGE),
        };
        let mut url = Url::parse(origin).map_err(|_| "invalid Squad origin")?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("Squad resume requires a credential-free HTTPS origin");
        }
        let valid_forum = forum.strip_prefix("forum_").is_some_and(|key| {
            !key.is_empty()
                && key.len() <= 249
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        });
        let valid_agent = agent
            .split_once('.')
            .is_some_and(|(key, suffix)| identity_part(key) && identity_part(suffix));
        if !valid_forum || !canonical_id(reference) || !valid_agent {
            return Err("invalid Squad forum, task reference, or enrolled agent");
        }
        url.set_path(&format!("/api/squad/{forum}/project"));
        Ok(Self {
            url,
            forum: forum.clone(),
            delivery: (!local).then(|| reference.clone()),
            agent: agent.clone(),
            cursor,
            task,
            sources,
        })
    }

    fn body(&self, since: u64) -> Value {
        if let Some(delivery) = &self.delivery {
            json!({"action":"resume", "forum":self.forum, "planeTaskId":delivery, "since":since})
        } else {
            // Check the current direct assignment. A compact upstream reply at a
            // saved cursor does not identify whether it came from a Plane delivery.
            json!({"action":"resume", "forum":self.forum, "taskId":self.task, "since":0})
        }
    }

    fn context(&self, value: Value, since: u64) -> Result<Value, &'static str> {
        let cursor = value["cursor"].as_u64().ok_or("invalid Squad cursor")?;
        let valid_task = value["taskId"].as_str().is_some_and(|task| {
            canonical_id(task) && self.task.as_deref().is_none_or(|expected| task == expected)
        });
        let bound = match (&self.delivery, value["changed"].as_bool()) {
            (Some(_), Some(false)) => {
                cursor == since
                    && cursor != 0
                    && value["planeTaskId"].is_null()
                    && value["delegate"].is_null()
            }
            (Some(delivery), Some(true)) => {
                cursor > since
                    && value["planeTaskId"].as_str() == Some(delivery.as_str())
                    && value["delegate"].as_str() == Some(self.agent.as_str())
            }
            (None, Some(true)) => {
                cursor != 0
                    && cursor >= self.cursor
                    && value["planeTaskId"].is_null()
                    && value["delegate"].as_str() == Some(self.agent.as_str())
                    && value["owner"].as_str() == Some(self.agent.as_str())
                    && value["taskRevision"]
                        .as_u64()
                        .is_some_and(|revision| revision <= MAX_CURSOR)
            }
            _ => false,
        };
        if cursor > MAX_CURSOR || !valid_task || !bound {
            return Err("Squad context differs from the enrolled task");
        }
        if self.delivery.is_none() && cursor == self.cursor {
            return Ok(json!({"taskId":value["taskId"], "cursor":cursor, "changed":false}));
        }
        Ok(value)
    }

    fn artifact_body(&self, action: &str, task: &str, revision: &str) -> Value {
        json!({"action":action, "forum":self.forum, "taskId":task, "revisionId":revision})
    }

    fn read(
        &self,
        mut fetch: impl FnMut(Value, usize) -> Result<Value, &'static str>,
    ) -> Result<Value, &'static str> {
        let context = self.context(
            fetch(self.body(self.cursor), MAX_CONTEXT_BYTES)?,
            self.cursor,
        )?;
        let Some(sources) = &self.sources else {
            return Ok(context);
        };
        let task = self.task.as_deref().ok_or("missing Squad source task")?;
        let brief = selected_revision(
            fetch(
                self.artifact_body("brief-read", task, &sources.brief),
                MAX_ARTIFACT_BYTES,
            )?,
            "brief",
            task,
            &sources.brief,
        )?;
        let workbook = selected_revision(
            fetch(
                self.artifact_body("workbook-read", task, &sources.workbook),
                MAX_ARTIFACT_BYTES,
            )?,
            "workbook",
            task,
            &sources.workbook,
        )?;
        let mut result = json!({"context":context, "brief":brief, "workbook":workbook});
        if let Some(revision) = &sources.preview_base {
            let prior = fetch(
                self.artifact_body("preview-read", task, revision),
                MAX_ARTIFACT_BYTES,
            )?;
            result["previewBase"] = preview_base(&prior, task, revision)?;
        }
        // Revalidate the assignment after artifact reads, which are scoped by task.
        if self.delivery.is_some() {
            let cursor = result["context"]["cursor"]
                .as_u64()
                .ok_or("invalid Squad cursor")?;
            let current = self.context(fetch(self.body(cursor), MAX_CONTEXT_BYTES)?, cursor)?;
            if current["changed"] != false {
                return Err("Squad delivery changed while reading handoff sources");
            }
        } else {
            let current = self.context(fetch(self.body(0), MAX_CONTEXT_BYTES)?, 0)?;
            if current != result["context"] {
                return Err("Squad assignment changed while reading sources");
            }
        }
        Ok(result)
    }
}

fn preview_base(view: &Value, task: &str, revision: &str) -> Result<Value, &'static str> {
    let preview = &view["preview"];
    let id = preview["id"].as_str().filter(|id| canonical_id(id));
    if preview["taskId"].as_str() != Some(task)
        || preview["selected"]["id"].as_str() != Some(revision)
        || preview["current"].as_str() != Some(revision)
        || id.is_none()
    {
        return Err("Squad preview base differs from the current handoff");
    }
    Ok(json!({"artifactId": id, "revisionId": revision}))
}

fn bounded_json(response: impl Read, limit: usize) -> Result<Value, &'static str> {
    let mut bytes = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "could not read the Squad response")?;
    if bytes.len() > limit {
        return Err("Squad response exceeds its limit");
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid Squad response")
}

fn selected_revision(
    mut view: Value,
    kind: &str,
    task: &str,
    revision: &str,
) -> Result<Value, &'static str> {
    let artifact = view
        .get_mut(kind)
        .ok_or("Squad source revision unavailable")?;
    if artifact["taskId"].as_str() != Some(task)
        || artifact["selected"]["id"].as_str() != Some(revision)
        || !artifact["id"].as_str().is_some_and(canonical_id)
    {
        return Err("Squad source revision differs from the handoff");
    }
    let valid_content = if kind == "workbook" {
        artifact["selected"]["inputs"].is_object()
            && artifact["sheet"].as_str() == Some("Pricing")
            && artifact["totalCell"].as_str() == Some("B5")
            && artifact["totalCents"].as_u64().is_some()
    } else {
        artifact["selected"]["markdown"].is_string()
    };
    if !valid_content {
        return Err("invalid Squad source content");
    }
    let mut selected = json!({
        "id": artifact["id"],
        "selected": artifact["selected"].take(),
    });
    if kind == "workbook" {
        selected["sheet"] = artifact["sheet"].take();
        selected["totalCell"] = artifact["totalCell"].take();
        selected["totalCents"] = artifact["totalCents"].take();
    }
    Ok(selected)
}

fn read_bearer(input: impl Read) -> Result<Zeroizing<String>, &'static str> {
    let mut token = Zeroizing::new(String::new());
    input
        .take(MAX_BEARER_BYTES as u64 + 3)
        .read_to_string(&mut token)
        .map_err(|_| "could not read agent session from stdin")?;
    let length = token.trim_end_matches(['\r', '\n']).len();
    if token.len() > MAX_BEARER_BYTES + 2
        || length == 0
        || length > MAX_BEARER_BYTES
        || !token[..length]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    {
        return Err("invalid agent session");
    }
    token.truncate(length);
    Ok(token)
}

pub(super) fn run(
    args: impl Iterator<Item = String>,
    input: impl Read,
    out: impl Write,
) -> ExitCode {
    let session = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(15))
        .build();
    run_with_transport(args, input, out, |url, authorization, body| {
        let response = session
            .post(url.as_str())
            .set("Authorization", authorization)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
            .map_err(|_| "Squad refused the enrolled task or is unavailable")?;
        Ok((response.status(), response.into_reader()))
    })
}

fn run_with_transport(
    args: impl Iterator<Item = String>,
    input: impl Read,
    mut out: impl Write,
    mut post: impl FnMut(&Url, &str, Value) -> Result<(u16, Box<dyn Read + Send + Sync>), &'static str>,
) -> ExitCode {
    let request = match ResumeRequest::parse(&args.collect::<Vec<_>>()) {
        Ok(request) => request,
        Err(error) => {
            eprintln!("hypermesh-visor: {error}");
            return ExitCode::from(2);
        }
    };
    let result = (|| {
        let token = read_bearer(input)?;
        let authorization = Zeroizing::new(format!("Bearer {}", token.as_str()));
        let context = request.read(|body, limit| {
            let (status, response) = post(&request.url, authorization.as_str(), body)?;
            if status != 200 {
                return Err("Squad refused the enrolled task or is unavailable");
            }
            bounded_json(response, limit)
        })?;
        serde_json::to_writer(&mut out, &context).map_err(|_| "could not write Squad context")?;
        writeln!(out).map_err(|_| "could not write Squad context")
    })();
    match result {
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

    const TASK: &str = "9f9e472b-07d2-4fb9-a24a-31244ed7daba";
    const DELIVERY: &str = "727c899b-e8c4-8581-b9b1-6b795c2d11e1";

    fn args(origin: &str) -> Vec<String> {
        vec![
            origin.into(),
            "forum_partner_fixture".into(),
            DELIVERY.into(),
            format!("{}.{}", "a".repeat(43), "b".repeat(43)),
        ]
    }

    #[test]
    fn enrolled_task_contract_preserves_task_after_restart_and_refuses_ineligible_resumes() {
        const NODE: &str = "b213d69b-ba64-4e6a-8c9b-e0bd5db4234a";
        const REVISION: &str = "a43d9524-9404-493a-8501-92bc81bb1a56";
        const NEXT_DELIVERY: &str = "be350433-d10e-41ad-9310-26d5436e062d";
        let origin = "https://squad.example.test";
        let forum = format!("forum_p_{}_{}", "a".repeat(128), "b".repeat(32));
        let mut base = args(origin);
        base[1] = forum.clone();
        let agent = base[3].clone();
        let saved = json!({
            "changed":true, "cursor":9, "taskId":TASK, "planeTaskId":DELIVERY,
            "delegate":agent, "branch":[{"id":NODE,"parentId":null,"title":"Partner pilot"}],
            "sources":["https://sources.example.test/brief"],
            "stage":"execution",
            "handoff":{"taskId":TASK,"to":agent,"operation":"handoff","note":"Review the existing brief"}
        });
        let next_agent = format!("{}.{}", "c".repeat(43), "d".repeat(43));
        let mut successor = saved.clone();
        successor["cursor"] = json!(10);
        successor["planeTaskId"] = json!(NEXT_DELIVERY);
        successor["delegate"] = json!(next_agent);
        successor["handoff"]["to"] = json!(next_agent);
        let reassigned = std::cell::Cell::new(false);
        let mut calls = 0;
        let mut fixture = |url: &Url, authorization: &str, body: Value| {
            calls += 1;
            assert_eq!(url.origin().ascii_serialization(), origin);
            assert_eq!(url.query(), None);
            let selected_forum = format!("/api/squad/{}/project", body["forum"].as_str().unwrap());
            assert_eq!(url.path(), selected_forum);
            let token = authorization.strip_prefix("Bearer ").expect("bearer authorization");
            let (status, data) = if body["forum"].as_str() != Some(forum.as_str()) {
                (404, json!({}))
            } else if token == "successor.fixture" {
                assert!(reassigned.get());
                assert_eq!(body, json!({
                    "action":"resume", "forum":forum, "planeTaskId":NEXT_DELIVERY, "since":0,
                }));
                (200, successor.clone())
            } else if token == "stale.fixture" {
                (404, json!({}))
            } else if token != "current.fixture" {
                (403, json!({}))
            } else if reassigned.get() {
                assert_eq!(body["planeTaskId"], DELIVERY);
                (404, json!({}))
            } else {
                match body["action"].as_str() {
                    Some("resume") if body["since"] == 0 => {
                        assert_eq!(body["planeTaskId"], DELIVERY);
                        (200, saved.clone())
                    }
                    Some("resume") => {
                        assert_eq!(body["since"], 9);
                        (200, json!({"changed":false, "cursor":9, "taskId":TASK}))
                    }
                    Some("brief-read") | Some("workbook-read") => {
                        assert_eq!(body["taskId"], TASK);
                        assert_eq!(body["revisionId"], REVISION);
                        (200, json!({
                            "brief":{"id":NODE,"taskId":TASK,"selected":{"id":REVISION,"markdown":"Prior draft"}},
                            "workbook":{"id":NODE,"taskId":TASK,"selected":{"id":REVISION,"inputs":{}},
                                "sheet":"Pricing","totalCell":"B5","totalCents":100},
                        }))
                    }
                    _ => panic!("unexpected project action"),
                }
            };
            Ok((status, Box::new(std::io::Cursor::new(data.to_string())) as Box<dyn Read + Send + Sync>))
        };
        let mut out = Vec::new();
        let mut first = base.clone();
        first.extend(["0", TASK, "--sources", REVISION, REVISION].map(String::from));
        assert_eq!(
            run_with_transport(first.into_iter(), &b"current.fixture\n"[..], &mut out, &mut fixture),
            ExitCode::SUCCESS
        );
        let first: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(first["context"], saved);
        assert_eq!(first["brief"]["selected"]["id"], REVISION);
        assert_eq!(first["workbook"]["selected"]["id"], REVISION);

        let mut restarted = base.clone();
        restarted.extend([first["context"]["cursor"].to_string(), TASK.into()]);
        out.clear();
        assert_eq!(
            run_with_transport(restarted.into_iter(), &b"current.fixture\n"[..], &mut out, &mut fixture),
            ExitCode::SUCCESS
        );
        let restarted: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(restarted, json!({"changed":false,"cursor":9,"taskId":TASK}));

        let mut wrong_forum = base.clone();
        wrong_forum[1] = format!("forum_p_{}_{}", "a".repeat(128), "c".repeat(32));
        for (input, bearer) in [
            (wrong_forum, "current.fixture"),
            (base.clone(), "stale.fixture"),
            (base.clone(), "revoked.fixture"),
        ] {
            out.clear();
            assert_eq!(
                run_with_transport(input.into_iter(), bearer.as_bytes(), &mut out, &mut fixture),
                ExitCode::from(1)
            );
            assert!(out.is_empty());
        }
        // The previous grant may remain valid for the forum after its delivery is replaced.
        reassigned.set(true);
        out.clear();
        assert_eq!(
            run_with_transport(base.clone().into_iter(), &b"current.fixture\n"[..], &mut out, &mut fixture),
            ExitCode::from(1)
        );
        assert!(out.is_empty());

        let mut handoff = base;
        handoff[2] = NEXT_DELIVERY.into();
        handoff[3] = next_agent;
        handoff.extend([
            "0".into(),
            first["context"]["taskId"].as_str().unwrap().into(),
        ]);
        assert_eq!(
            run_with_transport(handoff.into_iter(), &b"successor.fixture\n"[..], &mut out, &mut fixture),
            ExitCode::SUCCESS
        );
        let resumed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(resumed, successor);
        assert_eq!(resumed["taskId"], first["context"]["taskId"]);
        assert_eq!(resumed["branch"], first["context"]["branch"]);
        assert_eq!(resumed["sources"], first["context"]["sources"]);
        assert_eq!(resumed["stage"], first["context"]["stage"]);
        assert_eq!(resumed["handoff"]["note"], first["context"]["handoff"]["note"]);
        assert_eq!(calls, 10);
    }

    fn local_args(tail: &[&str]) -> Vec<String> {
        let mut args = args("https://squad.example.test");
        args[2] = TASK.into();
        args.insert(0, "--local".into());
        args.extend(tail.iter().map(ToString::to_string));
        args
    }

    #[test]
    fn local_resume_checks_the_direct_assignment_even_at_the_saved_cursor() {
        let args = local_args(&["7"]);
        let request = ResumeRequest::parse(&args).unwrap();
        let context = json!({"taskId":TASK, "changed":true, "cursor":7, "taskRevision":3,
            "delegate":request.agent, "owner":request.agent, "sources":["https://squad.example.test/pricing"]});
        let mut out = Vec::new();
        let status = run_with_transport(
            args.into_iter(),
            &b"agent.fixture\n"[..],
            &mut out,
            |url, bearer, body| {
                assert_eq!(url.path(), "/api/squad/forum_partner_fixture/project");
                assert_eq!(bearer, "Bearer agent.fixture");
                assert_eq!(
                    body,
                    json!({"action":"resume", "forum":"forum_partner_fixture", "taskId":TASK, "since":0})
                );
                Ok((200, Box::new(std::io::Cursor::new(context.to_string()))))
            },
        );
        assert_eq!(status, ExitCode::SUCCESS);
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({"taskId":TASK,"cursor":7,"changed":false})
        );
        for (key, value) in [
            ("taskId", json!(DELIVERY)),
            ("planeTaskId", json!(DELIVERY)),
            ("owner", json!("someone else")),
            ("delegate", json!("someone else")),
            ("taskRevision", json!(MAX_CURSOR + 1)),
            ("cursor", json!(6)),
            ("changed", json!(false)),
        ] {
            let mut changed = context.clone();
            changed[key] = value;
            assert!(request.context(changed, 7).is_err(), "{key}");
        }
    }

    #[test]
    fn local_resume_rechecks_assignment_and_revision_after_reading_exact_sources() {
        let request =
            ResumeRequest::parse(&local_args(&["0", "--sources", TASK, DELIVERY])).unwrap();
        let context = json!({"taskId":TASK, "changed":true, "cursor":7, "taskRevision":3,
            "delegate":request.agent, "owner":request.agent});
        let brief = json!({"brief":{"taskId":TASK,"id":TASK,"selected":{"id":TASK,"markdown":"Partner brief"}}});
        let workbook = json!({"workbook":{"taskId":TASK,"id":DELIVERY,"selected":{"id":DELIVERY,"inputs":{}},
            "sheet":"Pricing","totalCell":"B5","totalCents":108000}});
        let mut changed = context.clone();
        changed["taskRevision"] = json!(4);
        for recheck in [
            Ok(context.clone()),
            Ok(changed),
            Err("enrolled grant revoked"),
        ] {
            let expected_ok = recheck.as_ref() == Ok(&context);
            let mut steps = [
                Ok(context.clone()),
                Ok(brief.clone()),
                Ok(workbook.clone()),
                recheck,
            ]
            .into_iter();
            let mut actions = Vec::new();
            let result = request.read(|body, _| {
                actions.push(body);
                steps.next().expect("unexpected Squad request")
            });
            assert_eq!(
                actions,
                [
                    request.body(0),
                    request.artifact_body("brief-read", TASK, TASK),
                    request.artifact_body("workbook-read", TASK, DELIVERY),
                    request.body(0),
                ]
            );
            if expected_ok {
                let result = result.unwrap();
                assert_eq!(result["context"]["taskRevision"], 3);
                assert_eq!(result["workbook"]["selected"]["id"], DELIVERY);
                assert_eq!(result["workbook"]["totalCents"], 108000);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn uses_only_the_configured_origin_and_exact_delivery() {
        let request = ResumeRequest::parse(&args("https://squad.example.test")).unwrap();
        assert_eq!(
            request.url.as_str(),
            "https://squad.example.test/api/squad/forum_partner_fixture/project"
        );
        assert_eq!(
            request.body(0),
            json!({"action":"resume", "forum":"forum_partner_fixture", "planeTaskId":DELIVERY, "since":0})
        );
        for origin in [
            "http://squad.example.test",
            "https://name:token@squad.example.test",
            "https://squad.example.test/wrong",
            "https://squad.example.test/?query=x",
        ] {
            assert!(ResumeRequest::parse(&args(origin)).is_err());
        }
    }

    #[test]
    fn requires_a_single_canonical_forum_path_segment() {
        let mut args = args("https://squad.example.test");
        args[1] = "forum_another-Squad_2".into();
        let request = ResumeRequest::parse(&args).unwrap();
        assert_eq!(
            request.url.path(),
            "/api/squad/forum_another-Squad_2/project"
        );
        assert_eq!(request.body(0)["forum"], args[1].as_str());

        for forum in [
            "pilot",
            "forum_",
            "forum_one/../forum_two",
            "forum_one%2Fforum_two",
            "forum_one?forum=forum_two",
            "forum_one#forum_two",
        ] {
            args[1] = forum.into();
            assert!(ResumeRequest::parse(&args).is_err(), "{forum}");
        }
    }

    #[test]
    fn rejects_mismatched_delivery_principal_or_cursor() {
        let request = ResumeRequest::parse(&args("https://squad.example.test")).unwrap();
        let context = json!({"changed":true, "cursor":4, "taskId":TASK,
            "planeTaskId":DELIVERY, "delegate":request.agent, "branch":[], "sources":[]});
        let read = |value: &Value| request.context(value.clone(), 0);
        assert_eq!(read(&context).unwrap(), context);
        for (key, value) in [
            ("planeTaskId", json!(TASK)),
            ("delegate", json!("another agent")),
            ("taskId", json!("wrong task")),
            ("cursor", json!(0)),
            ("cursor", json!(MAX_CURSOR + 1)),
        ] {
            let mut altered = context.clone();
            altered[key] = value;
            assert!(read(&altered).is_err(), "{key}");
        }
        assert!(bounded_json(&vec![b' '; MAX_CONTEXT_BYTES + 1][..], MAX_CONTEXT_BYTES).is_err());
    }

    #[test]
    fn accepts_an_unchanged_response_at_the_saved_cursor() {
        let mut args = args("https://squad.example.test");
        args.push("4".into());
        assert!(ResumeRequest::parse(&args).is_err());
        args.push(TASK.into());
        let request = ResumeRequest::parse(&args).unwrap();
        let value = json!({"taskId":TASK,"cursor":4,"changed":false});
        assert_eq!(request.context(value.clone(), 4).unwrap(), value);
        let wrong_task = json!({"taskId":DELIVERY,"cursor":4,"changed":false});
        assert!(request.context(wrong_task, 4).is_err());
    }

    #[test]
    fn a_fresh_handoff_read_can_require_the_original_squad_task() {
        let mut args = args("https://squad.example.test");
        args.extend(["0".into(), TASK.into()]);
        let request = ResumeRequest::parse(&args).unwrap();
        let mut response = json!({"changed":true, "cursor":4, "taskId":TASK,
            "planeTaskId":DELIVERY, "delegate":request.agent});
        assert!(request.context(response.clone(), 0).is_ok());
        response["taskId"] = json!(DELIVERY);
        assert!(request.context(response, 0).is_err());
    }

    #[test]
    fn reads_only_explicit_revisions_from_the_original_task() {
        let mut args = args("https://squad.example.test");
        args.extend([
            "0".into(),
            TASK.into(),
            "--sources".into(),
            TASK.into(),
            DELIVERY.into(),
        ]);
        let request = ResumeRequest::parse(&args).unwrap();
        let sources = request.sources.as_ref().unwrap();
        assert_eq!(request.task.as_deref(), Some(TASK));
        assert_eq!(
            (sources.brief.as_str(), sources.workbook.as_str()),
            (TASK, DELIVERY)
        );
        assert!(sources.preview_base.is_none());
        assert_eq!(
            request.artifact_body("workbook-read", TASK, DELIVERY),
            json!({
                "action":"workbook-read","forum":"forum_partner_fixture",
                "taskId":TASK,"revisionId":DELIVERY,
            })
        );
        args[4] = "3".into();
        assert!(ResumeRequest::parse(&args).is_err());
    }

    #[test]
    fn checks_current_preview_base_from_the_original_task() {
        let mut args = args("https://squad.example.test");
        args.extend(
            [
                "0",
                TASK,
                "--sources",
                TASK,
                DELIVERY,
                "--preview-base",
                DELIVERY,
            ]
            .map(String::from),
        );
        let request = ResumeRequest::parse(&args).unwrap();
        assert_eq!(
            request.sources.unwrap().preview_base.as_deref(),
            Some(DELIVERY)
        );
        args.pop();
        assert!(ResumeRequest::parse(&args).is_err());

        let mut response = json!({"preview": {
            "id": TASK, "taskId": TASK, "current": DELIVERY,
            "selected": {"id": DELIVERY, "html": "<p>Prior one-pager</p>"},
        }});
        assert_eq!(
            preview_base(&response, TASK, DELIVERY).unwrap(),
            json!({"artifactId": TASK, "revisionId": DELIVERY})
        );
        assert!(preview_base(&response, DELIVERY, DELIVERY).is_err());
        response["preview"]["current"] = json!(TASK);
        assert!(preview_base(&response, TASK, DELIVERY).is_err());
    }

    #[test]
    fn returns_selected_sources_and_rejects_another_task_or_revision() {
        let response = json!({"workbook":{"id":TASK,"taskId":TASK,"selected":{"id":DELIVERY,"inputs":{}},
            "sheet":"Pricing","totalCell":"B5","totalCents":108000,"comments":["extra context"]}});
        assert_eq!(
            selected_revision(response.clone(), "workbook", TASK, DELIVERY).unwrap(),
            json!({
                "id":TASK,"selected":{"id":DELIVERY,"inputs":{}},"sheet":"Pricing","totalCell":"B5","totalCents":108000,
            })
        );
        assert!(selected_revision(response.clone(), "workbook", DELIVERY, DELIVERY).is_err());
        assert!(selected_revision(response, "workbook", TASK, TASK).is_err());
        assert!(selected_revision(json!(false), "brief", TASK, TASK).is_err());
    }

    #[test]
    fn handoff_reads_the_owner_edited_workbook_under_the_successor_assignment() {
        const SUCCESSOR: &str = "b213d69b-ba64-4e6a-8c9b-e0bd5db4234a";
        const BRIEF: &str = "13247cd0-9a88-4688-8402-115c4f4222b1";
        const EDITED: &str = "a43d9524-9404-493a-8501-92bc81bb1a56";
        const PRIOR: &str = "ee211992-1608-4545-926b-bda040fe6574";
        let mut original_args = args("https://squad.example.test");
        original_args.extend(["0", TASK].map(String::from));
        let original = ResumeRequest::parse(&original_args).unwrap();
        let mut successor_args = original_args;
        successor_args[2] = SUCCESSOR.into();
        successor_args[3] = format!("{}.{}", "c".repeat(43), "d".repeat(43));
        successor_args.extend(["--sources", BRIEF, EDITED, "--preview-base", PRIOR].map(String::from));
        let successor = ResumeRequest::parse(&successor_args).unwrap();
        let context = json!({"taskId":TASK, "changed":true, "cursor":9,
            "planeTaskId":SUCCESSOR, "delegate":successor.agent});
        assert!(original.read(|_, _| Ok(context.clone())).is_err());
        assert!(successor.read(|_, _| Err("enrolled grant revoked")).is_err());

        let script = [
            ("resume", SUCCESSOR, context),
            ("brief-read", BRIEF, json!({"brief":{"taskId":TASK,"id":BRIEF,
                "selected":{"id":BRIEF,"markdown":"A 30-day pilot for 10 seats"}}})),
            ("workbook-read", EDITED, json!({"workbook":{"taskId":TASK,"id":DELIVERY,
                "sheet":"Pricing","totalCell":"B5","totalCents":108000,
                "selected":{"id":EDITED,"inputs":{"quantity":10,"unitPriceCents":12000,"discountBps":1000}}}})),
            ("preview-read", PRIOR, json!({"preview":{"taskId":TASK,"id":SUCCESSOR,
                "current":PRIOR,"selected":{"id":PRIOR}}})),
        ];
        let unchanged = json!({"taskId":TASK,"changed":false,"cursor":9});
        let advanced = json!({"taskId":TASK,"changed":true,"cursor":10,
            "planeTaskId":SUCCESSOR,"delegate":successor.agent});
        let mut wrong_task = unchanged.clone();
        wrong_task["taskId"] = json!(DELIVERY);
        for (status, check, expected_exit) in [
            (403, json!({}), ExitCode::from(1)),
            (404, json!({}), ExitCode::from(1)),
            (200, advanced, ExitCode::from(1)),
            (200, wrong_task, ExitCode::from(1)),
            (200, unchanged, ExitCode::SUCCESS),
        ] {
            let mut requests = script.iter();
            let mut rechecked = false;
            let mut out = Vec::new();
            let exit = run_with_transport(
                successor_args.clone().into_iter(),
                &b"successor.fixture\n"[..],
                &mut out,
                |url, authorization, body| {
                    assert_eq!(url.path(), "/api/squad/forum_partner_fixture/project");
                    assert_eq!(
                        authorization.strip_prefix("Bearer "),
                        Some("successor.fixture")
                    );
                    let (status, response) = if let Some((action, id, response)) = requests.next() {
                        let expected = if *action == "resume" {
                            json!({"action":action,"forum":"forum_partner_fixture","planeTaskId":id,"since":0})
                        } else {
                            json!({"action":action,"forum":"forum_partner_fixture","taskId":TASK,"revisionId":id})
                        };
                        assert_eq!(body, expected);
                        (200, response)
                    } else {
                        assert!(!rechecked);
                        rechecked = true;
                        assert_eq!(body, json!({"action":"resume","forum":"forum_partner_fixture",
                            "planeTaskId":SUCCESSOR,"since":9}));
                        (status, &check)
                    };
                    let response = Box::new(std::io::Cursor::new(response.to_string()));
                    Ok((status, response as Box<dyn Read + Send + Sync>))
                },
            );
            assert_eq!(exit, expected_exit);
            assert!(requests.next().is_none());
            assert!(rechecked);
            if exit == ExitCode::SUCCESS {
                let handoff: Value = serde_json::from_slice(&out).unwrap();
                assert_eq!(handoff["context"]["taskId"], TASK);
                assert_eq!(handoff["brief"]["selected"]["id"], BRIEF);
                assert_eq!(handoff["workbook"]["selected"]["id"], EDITED);
                assert_eq!(handoff["workbook"]["totalCents"], 108000);
                assert_eq!(handoff["previewBase"]["revisionId"], PRIOR);
            } else {
                assert!(out.is_empty());
            }
        }
    }

    #[test]
    fn bounds_stdin_and_rejects_non_bearer_characters() {
        assert_eq!(
            read_bearer(&b"agent.fixture\n"[..]).unwrap().as_str(),
            "agent.fixture"
        );
        for input in ["", "token\nsecond-token", " bearer", "token\t"] {
            assert!(read_bearer(input.as_bytes()).is_err());
        }
        assert!(read_bearer("a".repeat(MAX_BEARER_BYTES + 1).as_bytes()).is_err());
    }
}
