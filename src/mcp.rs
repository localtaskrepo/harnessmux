//! `harnessmux mcp`: an MCP server on stdio with tools to start, message, wait for and stop child sessions, so an agent
//! in one session can run others.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

use crate::agents::AgentTable;
use crate::client;
use crate::error::{Error, Result};
use crate::event::EventBody;
use crate::follow::Follower;
use crate::ipc::Request;
use crate::profile::Profile;
use crate::registry::Registry;
use crate::session::{Session, StartOptions};

/// The MCP versions the server supports, oldest first. Not 2025-03-26, whose servers must accept JSON-RPC batches, nor
/// 2026-07-28, which has no `initialize`.
const PROTOCOLS: [&str; 3] = ["2024-11-05", "2025-06-18", NEWEST_PROTOCOL];
const NEWEST_PROTOCOL: &str = "2025-11-25";

/// The version `initialize` answers: the requested one if it is supported, else the newest.
fn negotiated(params: &Value) -> &'static str {
    PROTOCOLS.into_iter().find(|version| params["protocolVersion"] == *version).unwrap_or(NEWEST_PROTOCOL)
}

fn tools() -> Value {
    let name = json!({"type": "string", "description": "Session name"});
    json!([
        {"name": "start", "description": "Start a session of an agent (claude, codex, copilot, …) and send it a first prompt. Returns the session name and turn.",
         "inputSchema": {"type": "object", "additionalProperties": false, "required": ["agent", "prompt"], "properties": {
            "agent": {"type": "string"}, "prompt": {"type": "string"}, "name": name,
            "cwd": {"type": "string", "description": "Working directory; defaults to the server's"},
            "model": {"type": "string"}, "effort": {"type": "string", "enum": ["low", "medium", "high", "xhigh", "max"]},
            "permissions": {"type": "string", "enum": ["sealed", "read-only", "workspace", "full"]}}}},
        {"name": "send", "description": "Send a prompt to a session; it runs after the current turn. Returns the turn.",
         "inputSchema": {"type": "object", "additionalProperties": false, "required": ["name", "prompt"], "properties": {"name": name, "prompt": {"type": "string"}}}},
        {"name": "wait", "description": "Wait until a turn ends (default: the latest) and return the agent's reply and how the turn ended.",
         "inputSchema": {"type": "object", "additionalProperties": false, "required": ["name"], "properties": {"name": name, "turn": {"type": "integer", "minimum": 1},
            "timeout_seconds": {"type": "integer", "minimum": 0, "description": "Default 600"}}}},
        {"name": "cancel", "description": "Cancel the running turn and the queued ones (each ends as turn.finished cancelled), and every open permission request, also without a running turn.", "inputSchema": {"type": "object", "additionalProperties": false, "required": ["name"], "properties": {"name": name}}},
        {"name": "status", "description": "A session's state, running turn and options.", "inputSchema": {"type": "object", "additionalProperties": false, "required": ["name"], "properties": {"name": name}}},
        {"name": "list", "description": "All sessions.", "inputSchema": {"type": "object", "additionalProperties": false, "properties": {}}},
        {"name": "close", "description": "End a session for good.", "inputSchema": {"type": "object", "additionalProperties": false, "required": ["name"], "properties": {"name": name}}}
    ])
}

fn text_result(value: &Value) -> Value {
    json!({"content": [{"type": "text", "text": value.to_string()}], "structuredContent": value})
}

/// Refuses an argument that isn't in the tool's schema: a misspelled `permissions` would run with the default.
fn check_names(tool: &str, args: &Value) -> Result<()> {
    let tools = tools();
    let schema = tools.as_array().into_iter().flatten().find(|entry| entry["name"] == tool);
    let Some(known) = schema.and_then(|entry| entry["inputSchema"]["properties"].as_object()) else { return Ok(()) };
    let Some((key, value)) = args.as_object().into_iter().flatten().find(|(key, _)| !known.contains_key(*key)) else { return Ok(()) };
    let takes = if known.is_empty() { "none".to_string() } else { known.keys().map(String::as_str).collect::<Vec<_>>().join(", ") };
    Err(Error::Invalid(format!("{tool} has no argument {key} (got {value}); it takes {takes}")))
}

/// An optional argument; `null` counts as left out.
fn given<'a>(args: &'a Value, key: &str) -> Option<&'a Value> {
    args.get(key).filter(|value| !value.is_null())
}

fn optional_text<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>> {
    let Some(value) = given(args, key) else { return Ok(None) };
    value.as_str().map(Some).ok_or_else(|| Error::Invalid(format!("argument {key} must be a string, not {value}")))
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    optional_text(args, key)?.ok_or_else(|| Error::Invalid(format!("missing argument {key}")))
}

fn prompt_arg(args: &Value) -> Result<&str> {
    let prompt = arg(args, "prompt")?;
    if prompt.trim().is_empty() {
        return Err(Error::Invalid("the prompt is empty".into()));
    }
    Ok(prompt)
}

/// An optional whole number of 0 or more, also written as `600.0`, which JSON Schema counts as an integer. One too large
/// for a `u64` becomes the largest.
fn whole_number(args: &Value, key: &str) -> Result<Option<u64>> {
    let Some(value) = given(args, key) else { return Ok(None) };
    let float = || value.as_f64().filter(|number| *number >= 0.0 && number.fract() == 0.0).map(|number| number as u64);
    let number = value.as_u64().or_else(float);
    number.map(Some).ok_or_else(|| Error::Invalid(format!("argument {key} must be a whole number of 0 or more, not {value}")))
}

async fn call(registry: &Registry, table: &AgentTable, tool: &str, args: &Value) -> Result<Value> {
    check_names(tool, args)?;
    match tool {
        "start" => {
            let (agent, prompt) = (arg(args, "agent")?, prompt_arg(args)?);
            let mut profile = Profile { model: optional_text(args, "model")?.map(str::to_string), ..Profile::default() };
            if let Some(effort) = optional_text(args, "effort")? {
                profile.effort = Some(effort.parse()?);
            }
            if let Some(permissions) = optional_text(args, "permissions")? {
                profile.permissions = permissions.parse()?;
            }
            let cwd = match optional_text(args, "cwd")? {
                Some(cwd) => PathBuf::from(cwd),
                None => std::env::current_dir().map_err(|error| Error::io("current directory", error))?,
            };
            let options = StartOptions {
                name: optional_text(args, "name")?.map(str::to_string),
                agent: agent.to_string(),
                cwd,
                profile,
                idle_ttl: Some(client::DEFAULT_IDLE_TTL),
            };
            let record = Session::prepare(registry, table, &options)?;
            let turn = client::spawn_prepared_with_prompt(registry, &record, client::DEFAULT_IDLE_TTL, &[], prompt).await?;
            Ok(json!({"name": record.name, "turn": turn}))
        }
        "send" => {
            let name = arg(args, "name")?;
            let turn = client::send(registry, name, prompt_arg(args)?).await?;
            Ok(json!({"name": name, "turn": turn}))
        }
        "wait" => {
            let name = arg(args, "name")?;
            let turn = whole_number(args, "turn")?;
            let timeout = Duration::from_secs(whole_number(args, "timeout_seconds")?.unwrap_or(600));
            // Counts the queued turns too.
            let last = registry.load(name)?.turns;
            if last == 0 {
                return Err(Error::Invalid(format!("session {name} has no turns yet")));
            }
            let turn = turn.unwrap_or(last);
            if !(1..=last).contains(&turn) {
                return Err(Error::Invalid(format!("session {name} has no turn {turn}; its last turn is {last}")));
            }
            let mut follower = Follower::from_start(&registry.events_path(name));
            let mut reply = String::new();
            let end = client::wait_turn(registry, name, &mut follower, turn, Some(timeout), |event| {
                if let EventBody::Message { text } = &event.body {
                    reply.push_str(text);
                }
            })
            .await?;
            let outcome = match &end.body {
                EventBody::TurnFinished { stop_reason, .. } => json!({"finished": stop_reason}),
                EventBody::TurnFailed { error, kind, resets_at, retryable } => {
                    json!({"failed": error, "kind": kind, "resets_at": resets_at, "retryable": retryable})
                }
                EventBody::SessionEnded { reason } => json!({"session_ended": reason}),
                _ => Value::Null,
            };
            Ok(json!({"name": name, "turn": turn, "reply": reply, "outcome": outcome}))
        }
        "cancel" => {
            client::request_running(registry, arg(args, "name")?, &Request::Cancel).await?;
            Ok(json!({"cancelled": true}))
        }
        "close" => {
            client::close(registry, arg(args, "name")?).await?;
            Ok(json!({"closed": true}))
        }
        "status" => client::status(registry, arg(args, "name")?).await,
        "list" => {
            let sessions = client::list(registry, None).await?;
            // An object: MCP before 2026-07-28 allows nothing else as structuredContent.
            Ok(json!({"sessions": sessions.iter().map(|(record, gone)| client::record_json(record, *gone)).collect::<Vec<_>>()}))
        }
        other => Err(Error::Invalid(format!("unknown tool {other}"))),
    }
}

/// The calls that change a session and still run, by session name; each receiver closes when its call is done. A call
/// waits for the ones before it on its session, so a `send` and a `wait` sent together keep their order, while a `wait`,
/// `status` or `list` holds up nothing.
#[derive(Default)]
struct Order(HashMap<String, watch::Receiver<()>>);

impl Order {
    /// What the call must wait for, and what to drop when it is done.
    fn enter(&mut self, tool: &str, args: &Value) -> (Vec<watch::Receiver<()>>, watch::Sender<()>) {
        self.0.retain(|_, running| running.has_changed().is_ok());
        let (done, running) = watch::channel(());
        let mut before = Vec::new();
        if let Some(name) = args.get("name").and_then(Value::as_str) {
            before.extend(self.0.get(name).cloned());
            if matches!(tool, "start" | "send" | "cancel" | "close") {
                self.0.insert(name.to_string(), running.clone());
            }
        }
        (before, done)
    }
}

/// Serves MCP on stdin and stdout until stdin closes and every call received is answered. Tool calls run at the same
/// time, so replies come in the order they are ready.
pub async fn serve(registry: Registry, table: AgentTable) -> Result<()> {
    let mut input = BufReader::new(tokio::io::stdin());
    // Kept here, so that the part of a line already read stays when a reply is ready before the rest comes.
    let mut line = Vec::new();
    let mut out = tokio::io::stdout();
    let (replies, mut ready) = mpsc::unbounded_channel::<Value>();
    // Each running call holds a clone; this one goes when stdin closes, and `ready` ends with the last call.
    let mut replies = Some(replies);
    let mut order = Order::default();
    loop {
        tokio::select! {
            read = input.read_until(b'\n', &mut line), if replies.is_some() => {
                read.map_err(|error| Error::io("reading stdin", error))?;
                if let Some(replies) = &replies {
                    receive(&line, &registry, &table, &mut order, replies);
                }
                // Only the end of stdin ends a line without a newline.
                if !line.ends_with(b"\n") {
                    replies = None;
                }
                line.clear();
            }
            reply = ready.recv() => {
                let Some(reply) = reply else { return Ok(()) };
                let text = format!("{reply}\n");
                out.write_all(text.as_bytes()).await.map_err(|error| Error::io("writing stdout", error))?;
                out.flush().await.map_err(|error| Error::io("writing stdout", error))?;
            }
        }
    }
}

/// Answers one message on `replies`, a tool call from a task of its own. A line that isn't JSON in UTF-8 is skipped.
fn receive(line: &[u8], registry: &Registry, table: &AgentTable, order: &mut Order, replies: &mpsc::UnboundedSender<Value>) {
    let Ok(message) = serde_json::from_slice::<Value>(line) else { return };
    let Some(id) = message.get("id").cloned() else { return }; // notifications need no answer
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let answer = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
    let refuse = |code: i32, message: String| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
    let reply = match message.get("method").and_then(Value::as_str).unwrap_or_default() {
        "initialize" => answer(json!({
            "protocolVersion": negotiated(&params),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "harnessmux", "version": env!("CARGO_PKG_VERSION")},
        })),
        "ping" => answer(json!({})),
        "tools/list" => answer(json!({"tools": tools()})),
        "tools/call" => {
            let tool = params.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            if !tools().as_array().into_iter().flatten().any(|known| known["name"] == tool) {
                let _ = replies.send(refuse(-32602, format!("unknown tool: {tool}")));
                return;
            }
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let (before, done) = order.enter(&tool, &args);
            let (registry, table, replies) = (registry.clone(), table.clone(), replies.clone());
            tokio::spawn(async move {
                for mut call in before {
                    let _ = call.changed().await; // fails once that call is done
                }
                let result = match call(&registry, &table, &tool, &args).await {
                    Ok(value) => text_result(&value),
                    Err(error) => json!({"content": [{"type": "text", "text": error.to_string()}], "isError": true}),
                };
                drop(done);
                let _ = replies.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
            });
            return;
        }
        other => refuse(-32601, format!("method not found: {other}")),
    };
    let _ = replies.send(reply);
}
