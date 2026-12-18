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
//!
//! The agents (Hermes profiles) are not on the API server: `list_agents`,
//! `create_agent` and `delete_agent` go to the bridge's `/_pom/agents`, which
//! asks the Webapp's REST API and, for a new agent, gives it this launch's API
//! key and POM's /mcp. Hermes takes about ten seconds to make or remove one:
//! what ends within [`AGENT_WAIT`] is the answer, anything later arrives as
//! `agent.created`/`agent.create_failed` or `agent.deleted`/`agent.delete_failed`.

use crate::context::HostApi;
use crate::supervisor::{Api, Supervisor};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::{mpsc, Arc, Mutex};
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
/// How long `create_agent`/`delete_agent` wait to answer with the outcome
/// (the node gives the call 10 s); later, the outcome is an event.
const AGENT_WAIT: Duration = Duration::from_secs(7);
/// Hermes's own ceiling on making or removing a profile, with margin.
const AGENT_TIMEOUT: Duration = Duration::from_secs(180);
/// One Hermes request: `(method, path, body)`.
type Request = (&'static str, String, Option<Value>);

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

/// The `profile` argument: `None` for the default profile.
fn profile_argument(arguments: &Value) -> Result<Option<String>, String> {
    let Some(name) = arguments["profile"]
        .as_str()
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty() && name != "default")
    else {
        return Ok(None);
    };
    profile_name(name).map(Some)
}

/// A Hermes profile name as Hermes takes it (`hermes_cli.profiles`):
/// lowercase letters, digits, `-` and `_`, at most 64.
fn profile_name(name: String) -> Result<String, String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    if valid {
        Ok(name)
    } else {
        Err(format!(
            "{name:?} is not a Hermes agent name: lowercase letters, digits, - and _ (at most 64)"
        ))
    }
}

/// The agent an agent tool names: a profile name, never `default`.
fn agent_argument(arguments: &Value) -> Result<String, String> {
    let name = profile_name(required(arguments, "name")?.to_ascii_lowercase())?;
    if name == "default" {
        return Err("default is Hermes's main agent: it cannot be created or deleted".into());
    }
    Ok(name)
}

/// The bridge request for an agent tool: `(method, path, body)`, or `None`
/// for a tool of the API server.
pub fn agent_route(name: &str, arguments: &Value) -> Result<Option<Request>, String> {
    let optional = |field: &str| {
        arguments[field]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    Ok(Some(match name {
        "list_agents" => ("GET", "/_pom/agents".into(), None),
        "create_agent" => {
            let mut body = json!({"name": agent_argument(arguments)?});
            if let Some(description) = optional("description") {
                body["description"] = json!(description);
            }
            if let Some(instructions) = optional("instructions") {
                // Hermes's SOUL.md: who the agent is and how it works.
                body["soul"] = json!(instructions);
            }
            if let Some(model) = optional("model") {
                body["model"] = json!(model);
                body["provider"] = json!(POM_PROVIDER);
            }
            if let Some(source) = optional("clone_from") {
                body["clone_from"] = json!(profile_name(source.to_ascii_lowercase())?);
            }
            ("POST", "/_pom/agents".into(), Some(body))
        }
        "delete_agent" => (
            "DELETE",
            format!("/_pom/agents/{}", agent_argument(arguments)?),
            None,
        ),
        _ => return Ok(None),
    }))
}

/// Fields of a chat a caller needs to pick one; Hermes's record has thirty.
const CHAT_FIELDS: [&str; 10] = [
    "id",
    "title",
    "source",
    "model",
    "started_at",
    "last_active",
    "ended_at",
    "end_reason",
    "message_count",
    "preview",
];

/// A profile's chats and whether it has more, or why it could not list them.
type ChatPage = Result<(Vec<Value>, bool), String>;

/// One page of `/api/sessions`, each chat cut to [`CHAT_FIELDS`] and named
/// with its profile; `(chats, has_more)`.
fn compact_chats(text: &str, profile: &str) -> ChatPage {
    let page: Value =
        serde_json::from_str(text).map_err(|_| "Hermes listed its chats unreadably".to_owned())?;
    let chats = page["data"]
        .as_array()
        .map(|chats| {
            chats
                .iter()
                .map(|chat| {
                    let mut short = json!({"profile": profile});
                    for field in CHAT_FIELDS {
                        match &chat[field] {
                            Value::Null => {}
                            Value::String(text) if field == "preview" => {
                                short[field] = json!(cut(text, 120))
                            }
                            value => short[field] = value.clone(),
                        }
                    }
                    short
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((chats, page["has_more"].as_bool().unwrap_or(false)))
}

/// `list_chats` without a profile: every profile's chats, most recently
/// active first, each profile asked at once (the call has 10 s in all).
fn list_every_profile(api: &Api, path: &str, limit: usize) -> Value {
    let profiles: Vec<Option<String>> = std::iter::once(None)
        .chain(api.profiles.keys().cloned().map(Some))
        .collect();
    let replies: Vec<(String, ChatPage)> = std::thread::scope(|scope| {
        let asks: Vec<_> = profiles
            .iter()
            .map(|profile| {
                scope.spawn(move || {
                    let name = profile.clone().unwrap_or_else(|| "default".into());
                    let reply =
                        api.profile(profile.as_deref()).and_then(|(prefix, key)| {
                            match http(api.port, &key, "GET", &format!("{prefix}{path}"), None)? {
                                (status, text) if status < 400 => compact_chats(&text, &name),
                                (status, text) => {
                                    Err(format!("HTTP {status}: {}", cut(&text, 300)))
                                }
                            }
                        });
                    (name, reply)
                })
            })
            .collect();
        asks.into_iter()
            .map(|ask| {
                ask.join()
                    .unwrap_or_else(|_| (String::new(), Err("failed".into())))
            })
            .collect()
    });
    let mut chats = Vec::new();
    let mut has_more = false;
    let mut errors = serde_json::Map::new();
    for (profile, reply) in replies {
        match reply {
            Ok((found, more)) => {
                chats.extend(found);
                has_more |= more;
            }
            Err(error) => {
                errors.insert(profile, json!(error));
            }
        }
    }
    let active = |chat: &Value| {
        chat["last_active"]
            .as_f64()
            .or_else(|| chat["started_at"].as_f64())
            .unwrap_or(0.0)
    };
    chats.sort_by(|a, b| active(b).total_cmp(&active(a)));
    has_more |= chats.len() > limit;
    chats.truncate(limit);
    let mut answer = json!({
        "chats": chats,
        "has_more": has_more,
        "profiles": profiles.iter().map(|p| p.as_deref().unwrap_or("default")).collect::<Vec<_>>(),
    });
    if !errors.is_empty() {
        answer["errors"] = Value::Object(errors);
    }
    text_result(answer.to_string(), false)
}

/// The Hermes API request for one tool: `(method, path, body)`.
pub fn route(name: &str, arguments: &Value) -> Result<Request, String> {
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
    match agent_route(name, &arguments) {
        Ok(Some(route)) => return agent_call(supervisor, name, &arguments, route),
        Ok(None) => {}
        Err(error) => return text_result(error, true),
    }
    let (method, path, body) = match route(name, &arguments) {
        Ok(route) => route,
        Err(error) => return text_result(error, true),
    };
    let profile = match profile_argument(&arguments) {
        Ok(profile) => profile,
        Err(error) => return text_result(error, true),
    };
    let Some(api) = supervisor.status().api() else {
        return not_ready(supervisor);
    };
    if name == "list_chats" && profile.is_none() {
        let limit = arguments["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
        return list_every_profile(&api, &path, limit);
    }
    let (prefix, key) = match api.profile(profile.as_deref()) {
        Ok(found) => found,
        Err(error) => return text_result(error, true),
    };
    let profile_name = profile.as_deref().unwrap_or("default");
    match http(
        api.port,
        &key,
        method,
        &format!("{prefix}{path}"),
        body.as_ref(),
    ) {
        Ok((status, text)) if status < 400 && name == "send_message" => {
            started(supervisor, profile.as_deref(), &text)
        }
        Ok((status, text)) if status < 400 && name == "list_chats" => {
            match compact_chats(&text, profile_name) {
                Ok((chats, has_more)) => text_result(
                    json!({"chats": chats, "has_more": has_more}).to_string(),
                    false,
                ),
                Err(error) => text_result(error, true),
            }
        }
        Ok((status, text)) => text_result(text, status >= 400),
        Err(error) => text_result(error, true),
    }
}

/// One request to the bridge's `/_pom/` routes; `(status, body)`.
fn control_http(
    port: u16,
    control: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, String), String> {
    let request = ureq::AgentBuilder::new()
        .timeout(AGENT_TIMEOUT)
        .try_proxy_from_env(false)
        .build()
        .request(method, &format!("http://127.0.0.1:{port}{path}"))
        .set("x-pom-bridge-control", control);
    let reply = match body {
        Some(body) => request
            .set("content-type", "application/json")
            .send_string(&body.to_string()),
        None => request.call(),
    };
    let response = match reply {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(error) => return Err(format!("Hermes Agent did not answer: {error}")),
    };
    let status = response.status();
    let mut text = String::new();
    response
        .into_reader()
        .take(MAX_REPLY_BYTES as u64)
        .read_to_string(&mut text)
        .map_err(|error| format!("Hermes Agent did not answer: {error}"))?;
    Ok((status, text))
}

/// The event that tells how an agent tool ended, `(type, payload)`: the
/// bridge's answer without the agent's API key.
pub fn agent_event(
    tool: &str,
    agent: &str,
    outcome: Result<(u16, String), String>,
) -> (String, Value) {
    let (done, failed) = match tool {
        "create_agent" => ("agent.created", "agent.create_failed"),
        _ => ("agent.deleted", "agent.delete_failed"),
    };
    let reply = outcome.and_then(|(status, text)| {
        let reply = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
        if status < 400 && reply.is_object() {
            Ok(reply)
        } else {
            Err(reply["error"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Hermes Agent answered HTTP {status}")))
        }
    });
    match reply {
        Ok(mut reply) => {
            if let Some(fields) = reply.as_object_mut() {
                fields.remove("key");
            }
            reply["agent"] = json!(agent);
            if tool == "create_agent" {
                reply["note"] = json!("Pass the agent as profile to send_message to give it work.");
            }
            (done.into(), reply)
        }
        Err(error) => (
            failed.into(),
            json!({"agent": agent, "error": cut(&error, 2000)}),
        ),
    }
}

/// `list_agents`, `create_agent` and `delete_agent`: one request to the bridge.
/// A change that takes longer than [`AGENT_WAIT`] goes on in its own thread
/// and ends with an event.
fn agent_call(
    supervisor: &Arc<Supervisor>,
    tool: &str,
    arguments: &Value,
    (method, path, body): Request,
) -> Value {
    let Some((port, control)) = supervisor.status().control() else {
        return not_ready(supervisor);
    };
    if tool == "list_agents" {
        return match control_http(port, &control, method, &path, None) {
            Ok((status, text)) => text_result(text, status >= 400),
            Err(error) => text_result(error, true),
        };
    }
    let agent = agent_argument(arguments).unwrap_or_default();
    let mut body = body;
    if let (Some(body), Some(mcp)) = (body.as_mut(), supervisor.mcp()) {
        // The new agent gets POM's tools as every other profile has them.
        body["mcp"] = json!({"url": mcp.url, "key": mcp.api_key});
    }
    let (sender, receiver) = mpsc::channel();
    // Whoever takes the sender reports: the call while it waits, else the event.
    let waiting = Arc::new(Mutex::new(Some(sender)));
    {
        let supervisor = Arc::clone(supervisor);
        let waiting = Arc::clone(&waiting);
        let tool = tool.to_owned();
        let agent = agent.clone();
        std::thread::spawn(move || {
            let outcome = control_http(port, &control, method, &path, body.as_ref());
            if let Ok((status, text)) = &outcome {
                if *status < 400 {
                    if tool == "delete_agent" {
                        supervisor.set_profile_key(&agent, None);
                    } else if let Some(key) = serde_json::from_str::<Value>(text)
                        .ok()
                        .and_then(|reply| reply["key"].as_str().map(str::to_owned))
                    {
                        supervisor.set_profile_key(&agent, Some(key));
                    }
                }
            }
            let (kind, payload) = agent_event(&tool, &agent, outcome);
            let sender = waiting.lock().unwrap().take();
            match sender {
                Some(sender) => {
                    let _ = sender.send((kind, payload));
                }
                None => {
                    if let Some(host) = supervisor.host_api() {
                        post_event(&host, &kind, &payload);
                    }
                }
            }
        });
    }
    let answer = receiver.recv_timeout(AGENT_WAIT).ok().or_else(|| {
        // Taken already: the outcome is on its way here, not to an event.
        let gone = waiting.lock().unwrap().take().is_none();
        gone.then(|| receiver.recv().ok()).flatten()
    });
    match answer {
        Some((kind, payload)) => text_result(
            json!({"event": kind, "result": payload}).to_string(),
            kind.ends_with("_failed"),
        ),
        None => {
            let (verb, done, failed) = match tool {
                "create_agent" => ("being created", "agent.created", "agent.create_failed"),
                _ => ("being deleted", "agent.deleted", "agent.delete_failed"),
            };
            text_result(
                json!({
                    "agent": agent,
                    "status": verb,
                    "note": format!("Hermes is still working on it: the outcome arrives as a {done} (or {failed}) event. Do not call this again for the same agent; list_agents shows the agents now."),
                })
                .to_string(),
                false,
            )
        }
    }
}

/// One request about a run of `profile`, with the key Hermes holds for it now.
fn run_request(
    supervisor: &Supervisor,
    profile: Option<&str>,
    method: &str,
    path: &str,
) -> Result<(u16, String), String> {
    let api = supervisor
        .status()
        .api()
        .ok_or_else(|| "Hermes Agent is not running".to_owned())?;
    let (prefix, key) = api.profile(profile)?;
    http(api.port, &key, method, &format!("{prefix}{path}"), None)
}

/// The reply of `send_message`: the run and the chat it went to, its watch started.
fn started(supervisor: &Arc<Supervisor>, profile: Option<&str>, admitted: &str) -> Value {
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
        record = run_request(supervisor, profile, "GET", &path)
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
    if let Some((kind, mut payload)) = event_for(&run_id, &record) {
        if kind != "run.needs_approval" {
            if let Some(profile) = profile {
                payload["profile"] = json!(profile);
            }
            // Ended already: the answer is the outcome, and no event follows.
            return text_result(
                json!({"event": kind, "result": payload}).to_string(),
                kind != "run.finished",
            );
        }
    }
    if let Some(host) = supervisor.host_api() {
        watch(
            Arc::clone(supervisor),
            host,
            run_id.clone(),
            profile.map(str::to_owned),
        );
    }
    text_result(
        json!({
            "run_id": run_id,
            "chat": record["session_id"],
            "profile": profile.unwrap_or("default"),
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
fn watch(supervisor: Arc<Supervisor>, host: HostApi, run_id: String, profile: Option<String>) {
    std::thread::spawn(move || {
        let started = Instant::now();
        let mut reachable = Instant::now();
        let mut announced = Value::Null;
        let path = format!("/v1/runs/{}", encode_segment(&run_id));
        while started.elapsed() < WATCH_FOR {
            std::thread::sleep(POLL);
            let reply = run_request(&supervisor, profile.as_deref(), "GET", &path);
            let post = |kind: &str, mut payload: Value| {
                if let Some(profile) = &profile {
                    payload["profile"] = json!(profile);
                }
                post_event(&host, kind, &payload);
            };
            let record = match reply {
                Ok((status, text)) if status < 400 => {
                    reachable = Instant::now();
                    serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)
                }
                Ok((404, _)) => {
                    // Runs live in the gateway's memory: a restart forgot this one.
                    post(
                        "run.failed",
                        json!({"run_id": run_id, "status": "failed",
                            "error": "Hermes restarted before the run finished"}),
                    );
                    return;
                }
                _ if reachable.elapsed() > UNREACHABLE_FOR => {
                    post(
                        "run.failed",
                        json!({"run_id": run_id, "status": "failed",
                            "error": "Hermes Agent stopped before the run finished"}),
                    );
                    return;
                }
                _ => continue,
            };
            match event_for(&run_id, &record) {
                Some((kind, payload)) if kind == "run.needs_approval" => {
                    if payload["approval"] != announced {
                        announced = payload["approval"].clone();
                        post(&kind, payload);
                    }
                }
                Some((kind, payload)) => {
                    post(&kind, payload);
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
    fn a_profile_is_a_plain_name_and_default_is_none() {
        assert_eq!(profile_argument(&json!({})), Ok(None));
        assert_eq!(profile_argument(&json!({"profile": " Default "})), Ok(None));
        assert_eq!(
            profile_argument(&json!({"profile": "Llama-CPP"})),
            Ok(Some("llama-cpp".into()))
        );
        assert!(profile_argument(&json!({"profile": "../x"})).is_err());
        assert!(profile_argument(&json!({"profile": "a/b"})).is_err());
    }

    #[test]
    fn a_chat_list_keeps_what_picks_a_chat_and_names_its_profile() {
        let text = json!({"object": "list", "has_more": true, "data": [{
            "id": "s1", "title": "Fork", "source": "local", "model": "m",
            "started_at": 1.0, "last_active": 2.0, "ended_at": null, "end_reason": null,
            "message_count": 57, "preview": "x".repeat(500), "input_tokens": 9,
            "has_system_prompt": true, "cache_read_tokens": 0
        }]})
        .to_string();
        let (chats, more) = compact_chats(&text, "llama-cpp").unwrap();
        assert!(more);
        let chat = &chats[0];
        assert_eq!(chat["profile"], "llama-cpp");
        assert_eq!(chat["message_count"], 57);
        assert!(chat.get("input_tokens").is_none() && chat.get("ended_at").is_none());
        assert!(chat["preview"].as_str().unwrap().chars().count() <= 121);
    }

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
                "list_models",
                "list_agents",
                "create_agent",
                "delete_agent"
            ]
        );
        let all =
            json!({"run_id": "run_1", "chat": "c", "text": "x", "choice": "once", "name": "a"});
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            match agent_route(name, &all).unwrap() {
                Some(_) => assert!(["list_agents", "create_agent", "delete_agent"].contains(&name)),
                None => {
                    route(name, &all).unwrap();
                }
            }
            assert!(tool["input_schema"].is_object());
            assert!(tool["description"].as_str().unwrap().len() > 20);
        }
        // The POM Chat asks the person before each of these.
        let destructive: Vec<_> = tools
            .iter()
            .filter(|t| t["destructive"] == true)
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            destructive,
            ["answer_approval", "create_agent", "delete_agent"]
        );
        assert!(route("nope", &json!({})).is_err());
        assert_eq!(agent_route("nope", &json!({})), Ok(None));
    }

    #[test]
    fn agent_tools_go_to_the_bridge_with_a_valid_name() {
        assert_eq!(
            agent_route(
                "create_agent",
                &json!({"name": " Inbox-Mail ", "description": "Mail", "instructions": "Be brief.",
                    "model": "glm", "clone_from": "llama-cpp", "ignored": 1})
            ),
            Ok(Some((
                "POST",
                "/_pom/agents".into(),
                Some(
                    json!({"name": "inbox-mail", "description": "Mail", "soul": "Be brief.",
                    "model": "glm", "provider": "pom", "clone_from": "llama-cpp"})
                )
            )))
        );
        assert_eq!(
            agent_route("create_agent", &json!({"name": "x"})),
            Ok(Some((
                "POST",
                "/_pom/agents".into(),
                Some(json!({"name": "x"}))
            )))
        );
        assert_eq!(
            agent_route("delete_agent", &json!({"name": "llama_cpp"})),
            Ok(Some(("DELETE", "/_pom/agents/llama_cpp".into(), None)))
        );
        assert_eq!(
            agent_route("list_agents", &json!({})),
            Ok(Some(("GET", "/_pom/agents".into(), None)))
        );
        for bad in [
            "",
            "default",
            "Default",
            "../x",
            "a/b",
            "-x",
            "a b",
            &"x".repeat(65),
        ] {
            for tool in ["create_agent", "delete_agent"] {
                assert!(
                    agent_route(tool, &json!({"name": bad})).is_err(),
                    "{tool} {bad:?}"
                );
            }
        }
        assert!(agent_route("create_agent", &json!({"name": "a", "clone_from": "../b"})).is_err());
        assert!(agent_route("delete_agent", &json!({})).is_err());
    }

    #[test]
    fn an_agent_event_never_carries_its_key() {
        let (kind, payload) = agent_event(
            "create_agent",
            "mail",
            Ok((
                200,
                r#"{"agent":"mail","key":"profile-key-private","model_set":true}"#.into(),
            )),
        );
        assert_eq!(kind, "agent.created");
        assert!(!payload.to_string().contains("profile-key-private"));
        assert_eq!(payload["agent"], "mail");
        assert_eq!(payload["model_set"], true);
        assert!(payload["note"].as_str().unwrap().contains("profile"));
        let (kind, payload) = agent_event(
            "create_agent",
            "mail",
            Ok((409, r#"{"error":"Profile 'mail' already exists"}"#.into())),
        );
        assert_eq!(kind, "agent.create_failed");
        assert_eq!(
            payload,
            json!({"agent": "mail", "error": "Profile 'mail' already exists"})
        );
        let (kind, payload) = agent_event(
            "delete_agent",
            "mail",
            Ok((200, r#"{"agent":"mail"}"#.into())),
        );
        assert_eq!(
            (kind.as_str(), payload["agent"].as_str()),
            ("agent.deleted", Some("mail"))
        );
        let (kind, payload) = agent_event("delete_agent", "mail", Err("down".into()));
        assert_eq!(kind, "agent.delete_failed");
        assert_eq!(payload["error"], "down");
        let (kind, _) = agent_event("delete_agent", "mail", Ok((502, "not json".into())));
        assert_eq!(kind, "agent.delete_failed");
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
