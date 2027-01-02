//! T3 Code's MCP endpoint (`<origin>/mcp`), for what its CLI can't do: start a thread in an existing worktree, send
//! with a request id, settle a thread. The T3 Code server's origin comes from `<T3CODE_HOME>/userdata/server-runtime.json`
//! (`~/.t3` without `T3CODE_HOME`).
//!
//! Sign-in: harnessmux registers as an OAuth client of T3 Code and approves its own sign-in with a pairing code from
//! `t3 auth pairing create` (scopes below, two minutes), with full access, as Tencent/teamai-cli does. The token lasts
//! 30 days; it is kept in `t3-credential.json` in the state directory (0600) and reused while valid. An expired token,
//! or one `/mcp` refuses, signs in again. T3 Code lists the sign-in as a session labelled `harnessmux`
//! (`t3 auth session list`; `t3 auth session revoke <id>` ends it). The pairing code and the token are never printed.
//! A session on a linked environment signs in here too: this server relays a call that names the environment.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, watch};

use crate::error::{Error, Result};
use crate::paths;
use crate::spawn::Refusals;

const SCOPES: [&str; 4] = ["orchestration:read", "orchestration:operate", "settings:write", "source-control:write"];
const CLIENT_NAME: &str = "harnessmux";
/// T3 Code sends the authorization code here; nothing listens, the code is read from the decision's answer.
const REDIRECT: &str = "http://127.0.0.1/callback";
const PROTOCOL: &str = "2025-06-18";
/// The stateless MCP revision T3 Code serves events on (SEP-3415): no session, the version in headers and `_meta`.
const EVENTS_PROTOCOL: &str = "2026-07-28";
/// How often T3 Code sends a heartbeat on an event stream; a stream silent for three of them has dropped.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// A request T3 Code doesn't answer in this time fails.
const TIMEOUT: Duration = Duration::from_secs(120);
/// A `t3` command that doesn't end in this time is killed.
const T3_LIMIT: Duration = Duration::from_secs(30);
/// Seconds in place of [`T3_LIMIT`], for the tests; a release build doesn't read it.
#[cfg(debug_assertions)]
const T3_LIMIT_ENV: &str = "HARNESSMUX_TEST_T3_LIMIT";
/// A token this close to its end signs in again.
const MARGIN: u64 = 10 * 60;

/// How to run T3's CLI (`t3 auth pairing create`), and the environment that names T3 Code's data directory.
pub struct Cli {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    /// The linked T3 Code environment the session's tool calls name; none: this machine's T3 Code.
    pub environment: Option<Environment>,
    /// A notice said that a thread read fell back to `t3 thread show` (`t3::show`).
    pub read_fallback_noted: std::sync::atomic::AtomicBool,
    /// A notice said that T3 Code needs a restart, as its CLI found the running server owns the database (`t3::show`).
    pub restart_noted: std::sync::atomic::AtomicBool,
    /// When T3 Code's MCP sign-in or connection last failed: thread reads use `t3 thread show` for a while (`t3::show`).
    pub sign_in_failed: std::sync::Mutex<Option<std::time::Instant>>,
    /// Thread items (thread id, item id) whose text went on after all the reads `t3::full_text` takes: they aren't
    /// read part by part again, so their reads go to `t3 thread show` (HARN-84).
    pub too_long: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    /// The sign-in's wait for a free process.
    pub starts: Starts,
}

/// The wait of a turn's sign-in for a free process: `t3 auth pairing create` is tried again while the system refuses to
/// start it ([`Error::NoFreeProcess`]). Outside a turn, where no cancel comes, such a start fails at once.
#[derive(Default)]
pub struct Starts {
    phase: watch::Sender<Phase>,
    refusals: std::sync::Mutex<Refusals>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    NoTurn,
    Turn,
    /// A start was refused and is tried again soon.
    Waiting,
    /// A cancel or close came during the wait: the turn makes no more calls.
    Stopped,
}

impl Starts {
    pub fn turn_begins(&self) {
        self.phase.send_replace(Phase::Turn);
        self.started();
    }

    pub fn turn_ends(&self) {
        self.phase.send_replace(Phase::NoTurn);
    }

    /// Ends the wait and the turn's calls: they fail from now on.
    pub fn stop(&self) {
        self.phase.send_replace(Phase::Stopped);
    }

    pub fn stopped(&self) -> bool {
        *self.phase.borrow() == Phase::Stopped
    }

    /// Returns once a wait goes on (`true`) or none does (`false`).
    pub async fn waiting(&self, wanted: bool) {
        // The sender is in `self`, so it can't be gone.
        let _ = self.phase.subscribe().wait_for(|phase| (*phase == Phase::Waiting) == wanted).await;
    }

    /// A start worked: the next refused one gets the whole time again.
    fn started(&self) {
        *self.refusals.lock().unwrap_or_else(PoisonError::into_inner) = Refusals::default();
    }

    /// When the first of the starts refused in a row was; it tells one wait from the next.
    pub fn refused_since(&self) -> Option<tokio::time::Instant> {
        self.refusals.lock().unwrap_or_else(PoisonError::into_inner).since
    }

    /// After a refused start: waits until it is to be tried again. `false` when it isn't.
    async fn try_again(&self) -> bool {
        /// Ends the phase also when the turn drops the wait.
        struct Wait<'a>(&'a watch::Sender<Phase>);
        impl Drop for Wait<'_> {
            fn drop(&mut self) {
                self.0.send_if_modified(|phase| {
                    let waits = *phase == Phase::Waiting;
                    if waits {
                        *phase = Phase::Turn;
                    }
                    waits
                });
            }
        }
        if *self.phase.borrow() != Phase::Turn {
            return false;
        }
        let Some(next) = self.refusals.lock().unwrap_or_else(PoisonError::into_inner).next_try() else { return false };
        let _wait = Wait(&self.phase);
        self.phase.send_replace(Phase::Waiting);
        tokio::select! {
            biased;
            () = self.waiting(false) => false,
            () = tokio::time::sleep_until(next) => true,
        }
    }
}

impl Cli {
    /// What `t3 <args>` prints; one that hasn't ended after [`T3_LIMIT`] is killed, and is an error.
    pub async fn output(&self, args: &[&str]) -> Result<std::process::Output> {
        let limit = t3_limit();
        let mut command = tokio::process::Command::new(&self.program);
        command.args(&self.args).args(args).envs(&self.env).current_dir(&self.cwd).kill_on_drop(true);
        match tokio::time::timeout(limit, crate::spawn::output(&mut command)).await {
            Ok(output) => output.map_err(|error| Error::start(format!("starting {}", self.program.display()), error, Error::Io)),
            Err(_) => {
                let call: Vec<&str> = args.iter().copied().take_while(|arg| !arg.starts_with('-')).collect();
                Err(Error::Agent(format!("`t3 {}` didn't end within {} seconds", call.join(" "), limit.as_secs())))
            }
        }
    }
}

fn t3_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(seconds) = std::env::var(T3_LIMIT_ENV).ok().and_then(|value| value.parse().ok()) {
        return Duration::from_secs(seconds);
    }
    T3_LIMIT
}

/// A linked T3 Code environment (`t3 environment list`), reached through this machine's T3 Code server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Environment {
    pub id: String,
    pub label: String,
}

/// The kept sign-in. No `Debug`: it holds the token.
#[derive(Serialize, Deserialize)]
struct Credential {
    origin: String,
    access_token: String,
    /// Unix seconds.
    expires_at: u64,
}

/// A signed-in connection to T3 Code's `/mcp`.
pub struct Mcp {
    origin: String,
    token: String,
    session: Option<String>,
    next_id: u64,
}

enum Failure {
    /// `/mcp` refused the token.
    Unauthorized,
    /// `/mcp` doesn't know the request's MCP session (404), as after a restart of T3 Code, which keeps its sessions in
    /// memory; it refuses such a request before running it.
    UnknownSession(Error),
    /// The request went out whole and got no usable answer, so T3 Code may have run it.
    Lost(Error),
    Other(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

/// Why [`post`] got no answer.
struct NoAnswer {
    error: Error,
    /// The whole request went out before that.
    sent: bool,
}

impl From<NoAnswer> for Failure {
    fn from(failure: NoAnswer) -> Self {
        if failure.sent { Self::Lost(failure.error) } else { Self::Other(failure.error) }
    }
}

impl From<NoAnswer> for Error {
    fn from(failure: NoAnswer) -> Self {
        failure.error
    }
}

impl Mcp {
    /// Connects with the kept credential, or signs in when there is none for this server, it has expired, or `/mcp`
    /// refuses it.
    pub async fn connect(cli: &Cli) -> Result<Self> {
        let origin = origin(cli)?;
        if let Some(credential) = load_credential().filter(|c| c.origin == origin && c.expires_at > now() + MARGIN) {
            match Self::start(origin.clone(), credential.access_token).await {
                Ok(mcp) => return Ok(mcp),
                Err(Failure::Unauthorized) => {}
                Err(Failure::UnknownSession(error) | Failure::Lost(error) | Failure::Other(error)) => return Err(error),
            }
        }
        Self::sign_in(cli, origin).await
    }

    /// Signs in; a failure is noted in `cli.sign_in_failed`.
    async fn sign_in(cli: &Cli, origin: String) -> Result<Self> {
        let signed_in = Self::sign_in_once(cli, origin).await;
        if signed_in.is_err()
            && let Ok(mut failed) = cli.sign_in_failed.lock()
        {
            *failed = Some(std::time::Instant::now());
        }
        signed_in
    }

    async fn sign_in_once(cli: &Cli, origin: String) -> Result<Self> {
        let credential = sign_in(cli, &origin).await?;
        save_credential(&credential)?;
        match Self::start(origin, credential.access_token).await {
            Ok(mcp) => Ok(mcp),
            Err(Failure::Unauthorized) => Err(Error::Agent("T3 Code refused the token it just issued to harnessmux".into())),
            Err(Failure::UnknownSession(error) | Failure::Lost(error) | Failure::Other(error)) => Err(error),
        }
    }

    /// Whether T3 Code runs at another address than this connection's: it restarted on another port. False while its
    /// runtime file is missing, as T3 Code removes it when it stops.
    pub fn moved(&self, cli: &Cli) -> bool {
        origin(cli).is_ok_and(|origin| origin != self.origin)
    }

    /// Calls a T3 Code tool and returns its structured result. An unknown MCP session is replaced by a new one, and a
    /// refused token signs in again, once each; T3 Code ran the call in neither case, so repeating it runs nothing twice.
    pub async fn call(&mut self, cli: &Cli, tool: &str, arguments: Value) -> std::result::Result<Value, CallFailure> {
        let params = json!({"name": tool, "arguments": arguments});
        let reply = match self.call_signed_in(&params).await {
            Err(Failure::Unauthorized) => {
                *self = Self::sign_in(cli, self.origin.clone()).await.map_err(CallFailure::Failed)?;
                self.rpc("tools/call", params).await
            }
            other => other,
        };
        Self::result(tool, reply)
    }

    /// Makes a call again whose answer was lost ([`CallFailure::Lost`]), with the same arguments and so the same
    /// `clientRequestId`, for which T3 Code returns what the first call did. It keeps those ids per sign-in, so unlike
    /// [`Mcp::call`] this never signs in again: under a new sign-in the call would run a second time.
    pub async fn repeat(&mut self, tool: &str, arguments: Value) -> std::result::Result<Value, CallFailure> {
        let reply = self.call_signed_in(&json!({"name": tool, "arguments": arguments})).await;
        Self::result(tool, reply)
    }

    /// `tools/call` under this sign-in, in a new MCP session when T3 Code doesn't know this one.
    async fn call_signed_in(&mut self, params: &Value) -> std::result::Result<Value, Failure> {
        match self.rpc("tools/call", params.clone()).await {
            Err(Failure::UnknownSession(_)) => {
                // Until the new session has started, the old one stays, so that a later call gets here again.
                *self = Self::start(self.origin.clone(), self.token.clone()).await.map_err(|failure| match failure {
                    // Lost was the answer to the new session's start, not to the call.
                    Failure::Lost(error) => Failure::Other(error),
                    failure => failure,
                })?;
                self.rpc("tools/call", params.clone()).await
            }
            reply => reply,
        }
    }

    /// The structured result in the JSON-RPC `reply` to a call of `tool`.
    fn result(tool: &str, reply: std::result::Result<Value, Failure>) -> std::result::Result<Value, CallFailure> {
        let reply = match reply {
            Ok(reply) => reply,
            Err(Failure::Unauthorized) => return Err(CallFailure::Failed(Error::Agent(format!("T3 Code refused harnessmux's sign-in for {tool}")))),
            Err(Failure::Lost(error)) => return Err(CallFailure::Lost(error)),
            Err(Failure::UnknownSession(error) | Failure::Other(error)) => return Err(CallFailure::Failed(error)),
        };
        if let Some(error) = reply.get("error") {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("no message").to_string();
            return Err(CallFailure::Refused { code: None, message });
        }
        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(tool_failure(&tool_text(&result)));
        }
        Ok(match result.get("structuredContent") {
            Some(content) => content.clone(),
            None => serde_json::from_str(&tool_text(&result)).unwrap_or(Value::Null),
        })
    }

    /// Subscribes to T3 Code's MCP events `names` (SEP-3415 `events/stream`) with `arguments` (`threadIds`,
    /// `projectIds`), from now on.
    pub fn events(&self, names: &[&str], arguments: &Value) -> Events {
        let (sender, signals) = mpsc::unbounded_channel();
        let tasks = names
            .iter()
            .map(|name| {
                let (origin, token, name, arguments, sender) =
                    (self.origin.clone(), self.token.clone(), (*name).to_string(), arguments.clone(), sender.clone());
                tokio::spawn(async move {
                    let signal = match stream_events(&origin, &token, &name, &arguments, &sender).await {
                        Ok(()) => Signal::Ended(format!("{name}: T3 Code ended the stream")),
                        Err(None) => Signal::Refused,
                        Err(Some(why)) => Signal::Ended(format!("{name}: {why}")),
                    };
                    let _ = sender.send(signal);
                })
            })
            .collect();
        Events { tasks, signals }
    }

    /// Signs in again, after T3 Code refused the token ([`Signal::Refused`]).
    pub async fn renew(&mut self, cli: &Cli) -> Result<()> {
        *self = Self::sign_in(cli, self.origin.clone()).await?;
        Ok(())
    }

    /// Starts an MCP session with `token`.
    async fn start(origin: String, token: String) -> std::result::Result<Self, Failure> {
        let mut mcp = Self { origin, token, session: None, next_id: 1 };
        let params = json!({"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")}});
        let reply = mcp.rpc("initialize", params).await?;
        if let Some(error) = reply.get("error") {
            return Err(Error::Agent(format!("T3 Code's MCP endpoint refused to start a session: {error}")).into());
        }
        mcp.post(json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})).await?;
        Ok(mcp)
    }

    async fn rpc(&mut self, method: &str, params: Value) -> std::result::Result<Value, Failure> {
        let id = self.next_id;
        self.next_id += 1;
        let response = self.post(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
        let body = if response.header("content-type").is_some_and(|ct| ct.starts_with("text/event-stream")) {
            // The answer is the event whose data is the JSON-RPC response to this id.
            response
                .body
                .split("\n\n")
                .filter_map(sse_data)
                .filter_map(|data| serde_json::from_str::<Value>(&data).ok())
                .find(|v| v.get("id") == Some(&json!(id)))
        } else {
            serde_json::from_str(&response.body).ok()
        };
        body.ok_or_else(|| Failure::Lost(Error::Agent(format!("T3 Code's answer to {method} is not JSON-RPC: {}", excerpt(&response.body)))))
    }

    async fn post(&mut self, body: Value) -> std::result::Result<Response, Failure> {
        let authorization = format!("Bearer {}", self.token);
        let mut headers = vec![("accept", "application/json, text/event-stream"), ("authorization", authorization.as_str())];
        let session = self.session.clone();
        if let Some(session) = &session {
            headers.push(("mcp-session-id", session));
        }
        let response = post(&self.origin, "/mcp", "application/json", body.to_string().as_bytes(), &headers).await?;
        if response.status == 401 {
            return Err(Failure::Unauthorized);
        }
        if !(200..300).contains(&response.status) {
            let error = Error::Agent(format!("T3 Code's MCP endpoint answered {}: {}", response.status, excerpt(&response.body)));
            return Err(if response.status == 404 && session.is_some() { Failure::UnknownSession(error) } else { error.into() });
        }
        if let Some(session) = response.header("mcp-session-id") {
            self.session = Some(session.to_string());
        }
        Ok(response)
    }
}

/// Why a tool call failed.
pub enum CallFailure {
    /// T3 Code refused the call: its `OrchestratorMcpFailure` code when it names one (`thread_not_found`,
    /// `capability_denied`, `orchestration_error`, …), and its message.
    Refused { code: Option<String>, message: String },
    /// The call went out, but the server didn't answer or answered something other than JSON-RPC: T3 Code may have run it.
    Lost(Error),
    /// The call didn't get through: no sign-in, no connection, or an HTTP error as the answer.
    Failed(Error),
}

/// A tool error's text as T3 Code sends it: `{"_tag":"OrchestratorMcpFailure","code":…,"message":…}`, else plain text.
fn tool_failure(text: &str) -> CallFailure {
    let failure = serde_json::from_str::<Value>(text).ok();
    let field = |name: &str| failure.as_ref().and_then(|failure| failure.get(name)).and_then(Value::as_str).map(str::to_string);
    match (field("code"), field("message")) {
        (Some(code), Some(message)) => CallFailure::Refused { code: Some(code), message },
        _ => CallFailure::Refused { code: None, message: text.to_string() },
    }
}

/// What an event stream sends.
#[derive(Debug)]
pub enum Signal {
    /// A subscription is active: events from here on come.
    Active,
    Event {
        name: String,
        data: Value,
    },
    /// A subscription ended, with the reason; no more events come from it.
    Ended(String),
    /// T3 Code refused the token for a subscription ([`Mcp::renew`]).
    Refused,
}

/// Running event subscriptions; dropping it ends them.
pub struct Events {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    pub signals: mpsc::UnboundedReceiver<Signal>,
}

impl Drop for Events {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// One `events/stream` subscription to `name`, sending its events until it ends; `Err` with the reason it ended, none
/// when T3 Code refused the token.
async fn stream_events(
    origin: &str,
    token: &str,
    name: &str,
    arguments: &Value,
    sender: &mpsc::UnboundedSender<Signal>,
) -> std::result::Result<(), Option<String>> {
    let (host, address) = address(origin).map_err(|error| Some(error.to_string()))?;
    let meta = json!({"io.modelcontextprotocol/protocolVersion": EVENTS_PROTOCOL, "io.modelcontextprotocol/clientCapabilities": {}});
    let params = json!({"name": name, "arguments": arguments, "cursor": null, "heartbeatMs": HEARTBEAT.as_millis() as u64, "_meta": meta});
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "events/stream", "params": params}).to_string();
    let request = format!(
        "POST /mcp HTTP/1.1\r\nhost: {host}\r\ncontent-type: application/json\r\ncontent-length: {}\r\naccept: application/json, text/event-stream\r\nauthorization: Bearer {token}\r\nmcp-protocol-version: {EVENTS_PROTOCOL}\r\nmcp-method: events/stream\r\nmcp-name: {name}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let silence = HEARTBEAT * 3;
    let mut stream = match tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect(&address)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return Err(Some(format!("could not reach the T3 Code server: {error}"))),
        Err(_) => return Err(Some("could not reach the T3 Code server".into())),
    };
    stream.write_all(request.as_bytes()).await.map_err(|error| Some(error.to_string()))?;
    let mut raw = Vec::new();
    let mut body = Body::default();
    let mut buffer = [0u8; 8192];
    loop {
        let read = match tokio::time::timeout(silence, stream.read(&mut buffer)).await {
            Ok(Ok(read)) => read,
            Ok(Err(error)) => return Err(Some(error.to_string())),
            Err(_) => return Err(Some(format!("no heartbeat in {} seconds", silence.as_secs()))),
        };
        raw.extend_from_slice(&buffer[..read]);
        if !body.started {
            let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                if read == 0 {
                    return Err(Some("T3 Code's answer is not HTTP".into()));
                }
                continue;
            };
            let head = parse_head(&raw[..split]).ok_or_else(|| Some("T3 Code's answer is not HTTP".to_string()))?;
            raw.drain(..split + 4);
            if !head.header("content-type").is_some_and(|ct| ct.starts_with("text/event-stream")) || head.status != 200 {
                // An error answer: the rest of it, for its message.
                let mut rest = raw.clone();
                let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest)).await;
                return Err((head.status != 401).then(|| refusal(&head, &rest)));
            }
            body.chunked = head.header("transfer-encoding").is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
            body.started = true;
        }
        body.take(&mut raw);
        while let Some(event) = body.next_event() {
            let Some(message) = sse_data(&event).and_then(|data| serde_json::from_str::<Value>(&data).ok()) else { continue };
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            match message.get("method").and_then(Value::as_str) {
                Some("notifications/events/active") => {
                    let _ = sender.send(Signal::Active);
                }
                Some("notifications/events/event") => {
                    let name = params.get("name").and_then(Value::as_str).unwrap_or(name).to_string();
                    let _ = sender.send(Signal::Event { name, data: params.get("data").cloned().unwrap_or(Value::Null) });
                }
                Some("notifications/events/error" | "notifications/events/terminated") => return Err(Some(reason_of(&params))),
                Some(_) => {}
                None if message.get("error").is_some() => return Err(Some(reason_of(&message))),
                None => {}
            }
        }
        if read == 0 {
            return Ok(());
        }
    }
}

/// Why T3 Code refused a subscription: its JSON-RPC error message, else the status.
fn refusal(head: &Response, rest: &[u8]) -> String {
    let chunked = head.header("transfer-encoding").is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
    let body = if chunked { dechunk(rest).unwrap_or_else(|| rest.to_vec()) } else { rest.to_vec() };
    let text = String::from_utf8_lossy(&body);
    let parsed =
        serde_json::from_str::<Value>(text.trim()).ok().or_else(|| text.split("\n\n").filter_map(sse_data).find_map(|data| serde_json::from_str(&data).ok()));
    match parsed {
        Some(message) if message.get("error").is_some() => reason_of(&message),
        _ => format!("T3 Code answered {}: {}", head.status, excerpt(&text)),
    }
}

/// The message of an error or termination.
fn reason_of(value: &Value) -> String {
    let error = value.get("error").unwrap_or(value);
    error.get("message").and_then(Value::as_str).map_or_else(|| format!("T3 Code ended the stream: {error}"), str::to_string)
}

/// An event stream's body as it arrives: chunked transfer decoded, cut into server-sent events.
#[derive(Default)]
struct Body {
    /// The answer's head has been read.
    started: bool,
    chunked: bool,
    text: Vec<u8>,
}

impl Body {
    /// Moves what `raw` holds of the body into `text`, keeping a chunk not yet whole in `raw`.
    fn take(&mut self, raw: &mut Vec<u8>) {
        if !self.chunked {
            self.text.append(raw);
            return;
        }
        loop {
            let Some(end) = raw.windows(2).position(|w| w == b"\r\n") else { return };
            let Some(size) = std::str::from_utf8(&raw[..end]).ok().and_then(|line| usize::from_str_radix(line.split(';').next()?.trim(), 16).ok()) else {
                return;
            };
            if size == 0 || raw.len() < end + 2 + size + 2 {
                return;
            }
            self.text.extend_from_slice(&raw[end + 2..end + 2 + size]);
            raw.drain(..end + 2 + size + 2);
        }
    }

    /// The next whole server-sent event.
    fn next_event(&mut self) -> Option<String> {
        let (end, gap) = self
            .text
            .windows(2)
            .position(|w| w == b"\n\n")
            .map(|at| (at, 2))
            .into_iter()
            .chain(self.text.windows(4).position(|w| w == b"\r\n\r\n").map(|at| (at, 4)))
            .min()?;
        let event = String::from_utf8_lossy(&self.text[..end]).replace('\r', "");
        self.text.drain(..end + gap);
        Some(event)
    }
}

/// The OAuth sign-in, approved with a pairing code.
async fn sign_in(cli: &Cli, origin: &str) -> Result<Credential> {
    let registration = json!({
        "client_name": CLIENT_NAME,
        "redirect_uris": [REDIRECT],
        "grant_types": ["authorization_code"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "scope": SCOPES.join(" "),
    });
    let registered = post_json(origin, "/oauth/mcp/register", &registration, "registering harnessmux with T3 Code").await?;
    let client_id =
        registered.get("client_id").and_then(Value::as_str).ok_or_else(|| Error::Agent("T3 Code registered harnessmux without a client id".into()))?;
    let code = pairing_code(cli).await?;
    let verifier = base64url(&random::<32>()?);
    let challenge = base64url(&sha2::Sha256::digest(verifier.as_bytes()));
    let resource = format!("{origin}/mcp");
    let decision = json!({
        "authorization": {
            "response_type": "code",
            "client_id": client_id,
            "redirect_uri": REDIRECT,
            "code_challenge": challenge,
            "code_challenge_method": "S256",
            "state": base64url(&random::<16>()?),
            "resource": resource,
        },
        "decision": {"_tag": "pairing-code", "access": "full-access", "code": code},
    });
    let approved = post_json(origin, "/oauth/mcp/decision", &decision, "approving harnessmux's sign-in with a pairing code").await?;
    let redirect = approved.get("redirectTo").and_then(Value::as_str).unwrap_or_default();
    let authorization_code = query_param(redirect, "code").ok_or_else(|| {
        let error = query_param(redirect, "error_description").or_else(|| query_param(redirect, "error")).unwrap_or_else(|| "no code".into());
        Error::Agent(format!("T3 Code didn't approve harnessmux's sign-in: {error}"))
    })?;
    let form = form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", &authorization_code),
        ("redirect_uri", REDIRECT),
        ("client_id", client_id),
        ("code_verifier", &verifier),
        ("resource", &resource),
    ]);
    let response = post(origin, "/oauth/mcp/token", "application/x-www-form-urlencoded", form.as_bytes(), &[]).await?;
    let token: Value = answer(response, "getting harnessmux's T3 Code token")?;
    let access_token = token.get("access_token").and_then(Value::as_str).ok_or_else(|| Error::Agent("T3 Code issued no access token".into()))?;
    let expires_in = token.get("expires_in").and_then(Value::as_u64).unwrap_or(0);
    Ok(Credential { origin: origin.to_string(), access_token: access_token.to_string(), expires_at: now() + expires_in })
}

/// A two-minute pairing code from `t3 auth pairing create`.
async fn pairing_code(cli: &Cli) -> Result<String> {
    let mut args = vec!["auth", "pairing", "create", "--json", "--ttl", "2m", "--label", CLIENT_NAME];
    for scope in SCOPES {
        args.extend(["--scope", scope]);
    }
    let output = loop {
        match cli.output(&args).await {
            Err(Error::NoFreeProcess(..)) if cli.starts.try_again().await => {}
            output => break output?,
        }
    };
    cli.starts.started();
    let parsed: Option<Value> = serde_json::from_slice(&output.stdout).ok();
    match parsed.as_ref().and_then(|v| v.get("credential")).and_then(Value::as_str) {
        Some(code) if output.status.success() => Ok(code.to_string()),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let why = stderr.lines().rfind(|line| !super::t3::is_noise(line) && !line.trim().is_empty()).unwrap_or("no pairing code in its output");
            Err(Error::Agent(format!("`t3 auth pairing create` failed ({}): {}", output.status, why.trim())))
        }
    }
}

/// T3 Code's home, which holds its `userdata`.
pub(super) fn t3_home(cli: &Cli) -> Result<PathBuf> {
    cli.env
        .get("T3CODE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("T3CODE_HOME").filter(|v| !v.is_empty()).map(PathBuf::from))
        .or_else(|| paths::home().map(|home| home.join(".t3")))
        .ok_or_else(|| Error::Agent("no home directory to find T3 Code's data in; set T3CODE_HOME".into()))
}

/// How an error starts when T3 Code doesn't run: its runtime file is missing, or nothing listens at its address. The
/// request that got it never went out.
const NOT_RUNNING: &str = "the T3 Code server doesn't run (";

/// Whether `error`, the text of a failed call, says that T3 Code doesn't run.
pub(super) fn not_running(error: &str) -> bool {
    error.starts_with(NOT_RUNNING)
}

/// The T3 Code server's origin from its runtime file, which T3 Code removes when it stops.
fn origin(cli: &Cli) -> Result<String> {
    let file = t3_home(cli)?.join("userdata/server-runtime.json");
    let text = std::fs::read_to_string(&file).map_err(|error| {
        let why = format!("{}: {error}", file.display());
        Error::Agent(if error.kind() == std::io::ErrorKind::NotFound { format!("{NOT_RUNNING}{why})") } else { why })
    })?;
    let runtime: Value = serde_json::from_str(&text).map_err(|error| Error::Agent(format!("{}: {error}", file.display())))?;
    let origin = runtime.get("origin").and_then(Value::as_str).ok_or_else(|| Error::Agent(format!("{} names no origin", file.display())))?;
    Ok(origin.trim_end_matches('/').to_string())
}

fn credential_path() -> PathBuf {
    paths::state_dir().join("t3-credential.json")
}

fn load_credential() -> Option<Credential> {
    serde_json::from_str(&std::fs::read_to_string(credential_path()).ok()?).ok()
}

/// Writes the credential readable only by the user, replacing the old one in one step.
fn save_credential(credential: &Credential) -> Result<()> {
    let path = credential_path();
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|error| Error::io(format!("creating {}", dir.display()), error))?;
    // Unique per call: sessions in one process may save at the same time.
    static SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = SAVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let partial = path.with_extension(format!("json.{}.{count}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let text = serde_json::to_string(credential).map_err(|error| Error::Agent(format!("writing the T3 Code credential: {error}")))?;
    let write = || -> std::io::Result<()> {
        use std::io::Write as _;
        let mut file = options.open(&partial)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&partial, &path)
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&partial);
        Error::io(format!("writing {}", path.display()), error)
    })
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|error| Error::Agent(format!("no random bytes for the T3 Code sign-in: {error}")))?;
    Ok(bytes)
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
        }
    }
    out
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    let encode = |text: &str| -> String {
        text.bytes()
            .map(|b| if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') { char::from(b).to_string() } else { format!("%{b:02X}") })
            .collect()
    };
    pairs.iter().map(|(key, value)| format!("{}={}", encode(key), encode(value))).collect::<Vec<_>>().join("&")
}

/// A query parameter of a URL, percent-decoded.
fn query_param(url: &str, name: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next()?;
    let raw = query.split('&').find_map(|pair| pair.split_once('=').filter(|(key, _)| *key == name).map(|(_, value)| value))?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                Some(b) => {
                    out.push(b);
                    i += 3;
                    continue;
                }
                None => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// The text of a tool result's content.
fn tool_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The data of one server-sent event.
fn sse_data(event: &str) -> Option<String> {
    let lines: Vec<&str> = event.lines().filter_map(|line| line.strip_prefix("data:")).map(|data| data.strip_prefix(' ').unwrap_or(data)).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn excerpt(body: &str) -> String {
    let body = body.trim();
    match body.char_indices().nth(500) {
        Some((at, _)) => format!("{}…", &body[..at]),
        None => body.to_string(),
    }
}

async fn post_json(origin: &str, path: &str, body: &Value, what: &str) -> Result<Value> {
    answer(post(origin, path, "application/json", body.to_string().as_bytes(), &[]).await?, what)
}

/// The JSON body of a 2xx answer; T3's error text otherwise.
fn answer(response: Response, what: &str) -> Result<Value> {
    if !(200..300).contains(&response.status) {
        let parsed: Option<Value> = serde_json::from_str(&response.body).ok();
        let text = parsed
            .as_ref()
            .and_then(|v| v.get("error_description").or_else(|| v.get("message")).or_else(|| v.get("error")))
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .unwrap_or_else(|| excerpt(&response.body));
        return Err(Error::Agent(format!("{what}: T3 Code answered {}: {text}", response.status)));
    }
    serde_json::from_str(&response.body).map_err(|error| Error::Agent(format!("{what}: T3 Code's answer is not JSON ({error})")))
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }
}

/// One HTTP/1.1 POST to the T3 Code server, which listens on plain HTTP on this machine.
async fn post(origin: &str, path: &str, content_type: &str, body: &[u8], headers: &[(&str, &str)]) -> std::result::Result<Response, NoAnswer> {
    let unreachable = |why: String, sent: bool| NoAnswer { error: Error::Agent(format!("Could not reach the T3 Code server at {origin}: {why}")), sent };
    let (host, address) = address(origin).map_err(|error| NoAnswer { error, sent: false })?;
    let mut sent = false;
    let exchange = async {
        let mut stream = tokio::net::TcpStream::connect(&address).await?;
        let mut request =
            format!("POST {path} HTTP/1.1\r\nhost: {host}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n", body.len());
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await?;
        stream.write_all(body).await?;
        sent = true;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        Ok::<_, std::io::Error>(raw)
    };
    let raw = match tokio::time::timeout(TIMEOUT, exchange).await {
        Ok(Ok(raw)) => raw,
        // Only the connect is refused, so nothing was sent.
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
            let NoAnswer { error, sent } = unreachable(error.to_string(), sent);
            return Err(NoAnswer { error: Error::Agent(format!("{NOT_RUNNING}{error})")), sent });
        }
        Ok(Err(error)) => return Err(unreachable(error.to_string(), sent)),
        Err(_) => return Err(unreachable(format!("no answer in {} seconds", TIMEOUT.as_secs()), sent)),
    };
    parse_response(&raw).ok_or_else(|| unreachable("its answer is not HTTP".into(), sent))
}

/// The host header and the socket address of an `http://` origin.
fn address(origin: &str) -> Result<(&str, String)> {
    let host = origin
        .strip_prefix("http://")
        .ok_or_else(|| Error::Agent(format!("the T3 Code server's origin {origin} is not http://; harnessmux talks to it on this machine only")))?;
    Ok((host, if host.contains(':') { host.to_string() } else { format!("{host}:80") }))
}

fn parse_response(raw: &[u8]) -> Option<Response> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let mut response = parse_head(&raw[..split])?;
    let mut body = raw[split + 4..].to_vec();
    if response.header("transfer-encoding").is_some_and(|value| value.eq_ignore_ascii_case("chunked")) {
        body = dechunk(&body)?;
    }
    response.body = String::from_utf8_lossy(&body).into_owned();
    Some(response)
}

/// The status line and headers, before the blank line; no body.
fn parse_head(head: &[u8]) -> Option<Response> {
    let head = std::str::from_utf8(head).ok()?;
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let headers = lines.filter_map(|line| line.split_once(':')).map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_string())).collect();
    Some(Response { status, headers, body: String::new() })
}

fn dechunk(mut raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let end = raw.windows(2).position(|w| w == b"\r\n")?;
        let size_text = std::str::from_utf8(&raw[..end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        raw = &raw[end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(raw.get(..size)?);
        raw = raw.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_has_no_padding() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn the_pkce_challenge_is_rfc_7636s_example() {
        let challenge = base64url(&sha2::Sha256::digest(b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"));
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn form_values_and_query_parameters_are_percent_coded() {
        assert_eq!(form_encode(&[("a b", "x/y=z"), ("c", "~ok")]), "a%20b=x%2Fy%3Dz&c=~ok");
        assert_eq!(query_param("http://127.0.0.1/callback?state=s&code=a%2Fb+c#x", "code").as_deref(), Some("a/b c"));
        assert_eq!(query_param("http://127.0.0.1/callback?error=access_denied", "code"), None);
    }

    #[test]
    fn responses_parse_with_and_without_chunks() {
        let plain = parse_response(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: s1\r\n\r\n{}").unwrap();
        assert_eq!((plain.status, plain.header("mcp-session-id"), plain.body.as_str()), (200, Some("s1"), "{}"));
        let chunked = parse_response(b"HTTP/1.1 401 Unauthorized\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!((chunked.status, chunked.body.as_str()), (401, "abcde"));
        assert_eq!(sse_data("event: message\ndata: {\"id\":1}").as_deref(), Some("{\"id\":1}"));
    }

    #[test]
    fn event_streams_decode_as_their_chunks_arrive() {
        let mut body = Body { started: true, chunked: true, text: Vec::new() };
        let mut raw = b"f\r\ndata: {\"a\":".to_vec();
        body.take(&mut raw);
        assert!(body.next_event().is_none(), "a chunk not yet whole stays out");
        raw.extend_from_slice(b"1}\n\n\r\n7\r\ndata: \xc3\r\n");
        body.take(&mut raw);
        assert_eq!(body.next_event().as_deref(), Some("data: {\"a\":1}"));
        assert!(body.next_event().is_none());
        raw.extend_from_slice(b"3\r\n\xa4\n\n\r\n");
        body.take(&mut raw);
        assert_eq!(body.next_event().as_deref(), Some("data: \u{e4}"), "a character split by chunks comes whole");
        assert!(raw.is_empty() && body.next_event().is_none());
    }
}
