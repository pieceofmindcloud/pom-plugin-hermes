//! The plugin's MCP tools (`tools` in `release/manifest.json`).
//!
//! The node calls a tool as the `rpc.tools.call` query and gives it 10 s. Each
//! tool is one request to the Hermes API server that the bridge enables on
//! loopback with a per-launch key (`runtime.py` `api_server`): `/v1/runs` for
//! work, which answers at once, and `/api/sessions` for the chats. A run that
//! `send_message` starts is watched by a thread of its own, outside the IPC,
//! which publishes `run.needs_approval` and then `run.finished`, `run.failed`
//! or `run.cancelled` to the node (`POST <host_api>/event`): the Chat that
//! started it hears how it went without polling.

use crate::context::HostApi;
use crate::supervisor::Supervisor;
use serde_json::{json, Value};
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Under the node's 10 s for one call, which may make two requests.
const CALL_TIMEOUT: Duration = Duration::from_secs(4);
/// The node takes at most 1 MiB of result.
const MAX_REPLY_BYTES: usize = 1 << 20;
/// The node takes at most 64 KiB of event payload.
const MAX_EVENT_OUTPUT_CHARS: usize = 16_000;
const POLL: Duration = Duration::from_secs(2);
/// A run still going after this is left alone (nothing is published).
const WATCH_FOR: Duration = Duration::from_secs(6 * 3600);
/// Hermes unreachable this long (stopped, not restarted) ends a watch.
const UNREACHABLE_FOR: Duration = Duration::from_secs(120);
const LIVE_STATUSES: [&str; 4] = ["queued", "started", "running", "waiting_for_approval"];
/// How long `send_message` waits to report a run that fails as it starts.
const SETTLE_FOR: Duration = Duration::from_secs(3);
const FAILED_HINT: &str = "Hermes Agent did not do the task. Tell the person why. If its model is not available, hermes.list_models lists the models Hermes can use: send_message again with one of them as model, or the person picks another model in Hermes.";
/// The provider `installer::register_pom` gives Hermes for POM's models.
const POM_PROVIDER: &str = "pom";

fn encode_segment(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn required<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, String> {
    arguments[name]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{name} is required"))
}

/// The Hermes API request for one tool: `(method, path, body)`.
pub fn route(
    name: &str,
    arguments: &Value,
) -> Result<(&'static str, String, Option<Value>), String> {
    let run = || required(arguments, "run_id").map(encode_segment);
    let limit =
        |default: u64, max: u64| arguments["limit"].as_u64().unwrap_or(default).clamp(1, max);
    Ok(match name {
        "list_chats" => {
            let mut path = format!("/api/sessions?limit={}", limit(20, 50));
            if let Some(search) = arguments["search"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                path.push_str(&format!("&title={}", encode_segment(search)));
            }
            ("GET", path, None)
        }
        "send_message" => {
            let mut body = json!({"input": required(arguments, "text")?});
            if let Some(chat) = arguments["chat"]
                .as_str()
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                body["session_id"] = json!(chat);
            }
            if let Some(model) = arguments["model"]
                .as_str()
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                body["model"] = json!(model);
                body["provider"] = json!(POM_PROVIDER);
            }
            ("POST", "/v1/runs".into(), Some(body))
        }
        "read_run" => ("GET", format!("/v1/runs/{}", run()?), None),
        "read_chat" => (
            "GET",
            format!(
                "/api/sessions/{}/messages?limit={}&order=latest&tool_preview_chars=300",
                encode_segment(required(arguments, "chat")?),
                limit(20, 100)
            ),
            None,
        ),
        "steer_run" => (
            "POST",
            format!("/v1/runs/{}/steer", run()?),
            Some(json!({"text": required(arguments, "text")?})),
        ),
        "stop_run" => ("POST", format!("/v1/runs/{}/stop", run()?), Some(json!({}))),
        "answer_approval" => {
            let choice = required(arguments, "choice")?;
            if !["once", "session", "always", "deny"].contains(&choice) {
                return Err("choice must be once, session, always or deny".into());
            }
            (
                "POST",
                format!("/v1/runs/{}/approval", run()?),
                Some(json!({"choice": choice})),
            )
        }
        "list_models" => (
            "GET",
            "/api/model/options?include_unconfigured=false".into(),
            None,
        ),
        _ => return Err(format!("unknown tool: {name}")),
    })
}

/// One request to the Hermes API server on loopback; `(status, body)`.
pub(crate) fn http(
    port: u16,
    key: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, String), String> {
    let request = ureq::AgentBuilder::new()
        .timeout(CALL_TIMEOUT)
        .try_proxy_from_env(false)
        .build()
        .request(method, &format!("http://127.0.0.1:{port}{path}"))
        .set("authorization", &format!("Bearer {key}"));
    let reply = match body {
        Some(body) => request
            .set("content-type", "application/json")
            .send_string(&body.to_string()),
        None => request.call(),
    };
    let response = match reply {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(error) => return Err(format!("the Hermes API is not reachable yet: {error}")),
    };
    let status = response.status();
    let mut text = String::new();
    response
        .into_reader()
        .take((MAX_REPLY_BYTES + 64 * 1024) as u64)
        .read_to_string(&mut text)
        .map_err(|error| format!("the Hermes API did not answer: {error}"))?;
    Ok((status, text))
}

fn cut(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// One MCP text block, cut until the serialized result fits the node's 1 MiB
/// (JSON escaping can grow the text up to six times).
fn text_result(text: String, is_error: bool) -> Value {
    let build = |text: &str| {
        let mut result = json!({"content": [{"type": "text", "text": text}]});
        if is_error {
            result["is_error"] = json!(true);
        }
        result
    };
    let mut text = text;
    loop {
        let result = build(&text);
        let size = result.to_string().len();
        if size <= MAX_REPLY_BYTES - 1024 {
            return result;
        }
        let mut end =
            (text.len() as u128 * (MAX_REPLY_BYTES - 1024) as u128 / size as u128) as usize;
        end = end.min(text.len() * 9 / 10);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

/// Why no tool runs now; an installed Hermes that is not running is started.
fn not_ready(supervisor: &Arc<Supervisor>) -> Value {
    let status = supervisor.status();
    let starting = matches!(status.phase.as_str(), "starting" | "installing")
        || (supervisor.installed() && supervisor.launch(None));
    text_result(
        if starting {
            "Hermes Agent is starting on this machine; call the tool again in about 30 seconds."
                .into()
        } else if status.phase == "error" {
            format!("Hermes Agent is not running: {}", status.detail)
        } else {
            "Hermes Agent is not installed yet: open Hermes Agent in POM once to install it.".into()
        },
        true,
    )
}

/// `rpc.tools.call {params: {name, arguments}}`.
pub fn call(supervisor: &Arc<Supervisor>, request: &Value) -> Value {
    let params = &request["params"];
    let name = params["name"].as_str().unwrap_or_default();
    let arguments = if params["arguments"].is_object() {
        params["arguments"].clone()
    } else {
        json!({})
    };
    let (method, path, body) = match route(name, &arguments) {
        Ok(route) => route,
        Err(error) => return text_result(error, true),
    };
    let Some((port, key)) = supervisor.status().api() else {
        return not_ready(supervisor);
    };
    match http(port, &key, method, &path, body.as_ref()) {
        Ok((status, text)) if status < 400 && name == "send_message" => {
            started(supervisor, port, &key, &text)
        }
        Ok((status, text)) => text_result(text, status >= 400),
        Err(error) => text_result(error, true),
    }
}

/// The reply of `send_message`: the run and the chat it went to, its watch started.
fn started(supervisor: &Arc<Supervisor>, port: u16, key: &str, admitted: &str) -> Value {
    let Some(run_id) = serde_json::from_str::<Value>(admitted)
        .ok()
        .and_then(|reply| reply["run_id"].as_str().map(str::to_owned))
    else {
        return text_result(admitted.to_owned(), false);
    };
    // A run that cannot start (no model, a model the network no longer serves)
    // fails within a second: say so in this answer, where the caller is
    // looking, rather than only in a later event.
    let path = format!("/v1/runs/{}", encode_segment(&run_id));
    let settle = Instant::now() + SETTLE_FOR;
    let mut record;
    loop {
        record = http(port, key, "GET", &path, None)
            .ok()
            .filter(|(status, _)| *status < 400)
            .and_then(|(_, text)| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null);
        let status = record["status"].as_str().unwrap_or_default();
        if !matches!(status, "queued" | "started" | "running") || Instant::now() >= settle {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if let Some((kind, payload)) = event_for(&run_id, &record) {
        if kind != "run.needs_approval" {
            // Ended already: the answer is the outcome, and no event follows.
            return text_result(
                json!({"event": kind, "result": payload}).to_string(),
                kind != "run.finished",
            );
        }
    }
    if let Some(host) = supervisor.host_api() {
        watch(Arc::clone(supervisor), host, run_id.clone());
    }
    text_result(
        json!({
            "run_id": run_id,
            "chat": record["session_id"],
            "status": record["status"].as_str().unwrap_or("started"),
            "note": "Runs in the background: its end arrives as a run.finished (or run.failed, run.cancelled) event, and run.needs_approval when Hermes asks before a command. Continue the same chat by passing chat to send_message."
        })
        .to_string(),
        false,
    )
}

/// The event a run's record calls for, `(type, payload)`, or `None` while it goes on.
pub fn event_for(run_id: &str, record: &Value) -> Option<(String, Value)> {
    // No record (an unreadable answer) says nothing about the run yet.
    let status = record["status"].as_str()?;
    let mut payload = json!({"run_id": run_id, "chat": record["session_id"], "status": status});
    if status == "waiting_for_approval" {
        payload["approval"] = record["approval"].clone();
        return Some(("run.needs_approval".into(), payload));
    }
    if LIVE_STATUSES.contains(&status) {
        return None;
    }
    let output = match &record["output"] {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let error = match record["error"].as_str().filter(|e| !e.trim().is_empty()) {
        Some(error) => Some(error.to_owned()),
        // Hermes puts why a run failed in its output ("Model … isn't available"):
        // as `error`, the caller cannot take it for the agent's answer.
        None if status == "failed" => Some(if output.trim().is_empty() {
            "Hermes Agent failed without saying why; see its chat in Hermes".into()
        } else {
            output.clone()
        }),
        None => None,
    };
    match error {
        Some(error) => {
            payload["error"] = json!(cut(&error, MAX_EVENT_OUTPUT_CHARS));
            if status == "failed" {
                payload["hint"] = json!(FAILED_HINT);
            }
            if output != error {
                payload["output"] = json!(cut(&output, MAX_EVENT_OUTPUT_CHARS));
            }
        }
        None => payload["output"] = json!(cut(&output, MAX_EVENT_OUTPUT_CHARS)),
    }
    let kind = match status {
        "completed" => "run.finished",
        "cancelled" => "run.cancelled",
        _ => "run.failed",
    };
    Some((kind.into(), payload))
}

fn post_event(host: &HostApi, kind: &str, payload: &Value) {
    let _ = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .try_proxy_from_env(false)
        .build()
        .post(&format!("{}/event", host.base_url))
        .set("x-pom-plugin-host-token", &host.token)
        .set("content-type", "application/json")
        .send_string(&json!({"type": kind, "payload": payload}).to_string());
}

/// Follow one run until it ends, publishing what the Chat must hear.
fn watch(supervisor: Arc<Supervisor>, host: HostApi, run_id: String) {
    std::thread::spawn(move || {
        let started = Instant::now();
        let mut reachable = Instant::now();
        let mut announced = Value::Null;
        let path = format!("/v1/runs/{}", encode_segment(&run_id));
        while started.elapsed() < WATCH_FOR {
            std::thread::sleep(POLL);
            let reply = supervisor
                .status()
                .api()
                .ok_or_else(String::new)
                .and_then(|(port, key)| http(port, &key, "GET", &path, None));
            let record = match reply {
                Ok((status, text)) if status < 400 => {
                    reachable = Instant::now();
                    serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)
                }
                Ok((404, _)) => {
                    // Runs live in the gateway's memory: a restart forgot this one.
                    let payload = json!({"run_id": run_id, "status": "failed",
                        "error": "Hermes restarted before the run finished"});
                    post_event(&host, "run.failed", &payload);
                    return;
                }
                _ if reachable.elapsed() > UNREACHABLE_FOR => {
                    let payload = json!({"run_id": run_id, "status": "failed",
                        "error": "Hermes Agent stopped before the run finished"});
                    post_event(&host, "run.failed", &payload);
                    return;
                }
                _ => continue,
            };
            match event_for(&run_id, &record) {
                Some((kind, payload)) if kind == "run.needs_approval" => {
                    if payload["approval"] != announced {
                        announced = payload["approval"].clone();
                        post_event(&host, &kind, &payload);
                    }
                }
                Some((kind, payload)) => {
                    post_event(&host, &kind, &payload);
                    return;
                }
                None => announced = Value::Null,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_manifest_tool_has_a_route() {
        let manifest: Value =
            serde_json::from_str(include_str!("../release/manifest.json")).unwrap();
        let tools = manifest["tools"]["list"].as_array().unwrap();
        assert!(tools.len() <= 16);
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "list_chats",
                "send_message",
                "read_run",
                "read_chat",
                "steer_run",
                "stop_run",
                "answer_approval",
                "list_models"
            ]
        );
        let all = json!({"run_id": "run_1", "chat": "c", "text": "x", "choice": "once"});
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            route(name, &all).unwrap();
            assert!(tool["input_schema"].is_object());
            assert!(tool["description"].as_str().unwrap().len() > 20);
        }
        let approval = tools
            .iter()
            .find(|t| t["name"] == "answer_approval")
            .unwrap();
        assert_eq!(approval["destructive"], true);
        assert!(route("nope", &json!({})).is_err());
    }

    #[test]
    fn send_message_starts_a_run_in_the_chosen_chat_on_a_pom_model() {
        assert_eq!(
            route(
                "send_message",
                &json!({"text": "fix the build", "chat": "s 1", "model": "glm"})
            )
            .unwrap(),
            (
                "POST",
                "/v1/runs".into(),
                Some(
                    json!({"input": "fix the build", "session_id": "s 1", "model": "glm", "provider": "pom"})
                )
            )
        );
        assert_eq!(
            route("send_message", &json!({"text": "hi", "chat": " "}))
                .unwrap()
                .2,
            Some(json!({"input": "hi"}))
        );
        assert!(route("send_message", &json!({"text": "  "})).is_err());
    }

    #[test]
    fn paths_are_encoded_and_limits_bounded() {
        assert_eq!(
            route("read_chat", &json!({"chat": "a/b c", "limit": 900}))
                .unwrap()
                .1,
            "/api/sessions/a%2Fb%20c/messages?limit=100&order=latest&tool_preview_chars=300"
        );
        assert_eq!(
            route("list_chats", &json!({"search": "deploy x"}))
                .unwrap()
                .1,
            "/api/sessions?limit=20&title=deploy%20x"
        );
        assert_eq!(
            route("stop_run", &json!({"run_id": "run_1"})).unwrap(),
            ("POST", "/v1/runs/run_1/stop".into(), Some(json!({})))
        );
        assert!(route("answer_approval", &json!({"run_id": "r", "choice": "yes"})).is_err());
        assert!(route("read_run", &json!({})).is_err());
    }

    #[test]
    fn a_run_record_maps_to_the_event_the_chat_hears() {
        assert!(event_for("r", &json!({"status": "running"})).is_none());
        assert!(event_for("r", &Value::Null).is_none());
        // Hermes puts why it failed in output: it travels as the error, with what to do.
        let (kind, payload) = event_for(
            "r",
            &json!({"status": "failed", "output": "Model 'q' isn't available on custom."}),
        )
        .unwrap();
        assert_eq!(kind, "run.failed");
        assert_eq!(payload["error"], "Model 'q' isn't available on custom.");
        assert!(payload["output"].is_null());
        assert!(payload["hint"].as_str().unwrap().contains("list_models"));
        let (kind, payload) = event_for(
            "r",
            &json!({"status": "waiting_for_approval", "session_id": "s", "approval": {"command": "rm -rf x"}}),
        )
        .unwrap();
        assert_eq!(kind, "run.needs_approval");
        assert_eq!(payload["approval"]["command"], "rm -rf x");
        let (kind, payload) = event_for(
            "r",
            &json!({"status": "completed", "session_id": "s", "output": "é".repeat(20_000)}),
        )
        .unwrap();
        assert_eq!(kind, "run.finished");
        assert_eq!(payload["chat"], "s");
        assert!(payload.to_string().len() < 64 * 1024);
        assert_eq!(
            event_for("r", &json!({"status": "cancelled"})).unwrap().0,
            "run.cancelled"
        );
        let (kind, payload) =
            event_for("r", &json!({"status": "failed", "error": "boom"})).unwrap();
        assert_eq!(
            (kind.as_str(), payload["error"].as_str()),
            ("run.failed", Some("boom"))
        );
    }

    #[test]
    fn the_result_fits_one_mib_after_json_escaping() {
        let result = text_result("\u{1}".repeat(400_000), false);
        assert!(result.to_string().len() <= MAX_REPLY_BYTES);
        assert!(!result["content"][0]["text"].as_str().unwrap().is_empty());
    }

    #[test]
    fn requests_carry_the_key_and_errors_keep_their_body() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let reply = r#"{"error":"no run"}"#;
            write!(
                &stream,
                "HTTP/1.1 404 X\r\ncontent-length: {}\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
            head
        });
        let (status, body) = http(port, "k3y", "GET", "/v1/runs/x", None).unwrap();
        assert_eq!((status, body.as_str()), (404, r#"{"error":"no run"}"#));
        let head = server.join().unwrap().to_lowercase();
        assert!(head.starts_with("get /v1/runs/x http/1.1"), "{head}");
        assert!(head.contains("authorization: bearer k3y"), "{head}");
    }
}
