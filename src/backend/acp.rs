//! The ACP driver: starts the agent's ACP server, creates or resumes the session, applies the profile and runs turns.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, Implementation, InitializeRequest, InitializeResponse, LoadSessionRequest, McpServer as AcpMcpServer, NewSessionRequest,
    PermissionOptionKind, PromptRequest, PromptResponse, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
    SelectedPermissionOutcome, SessionId, SessionNotification, SetSessionConfigOptionRequest, SetSessionModeRequest, TextContent, ToolKind,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, Client, JsonRpcMessage, JsonRpcResponse};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::acp_process::AgentProcess;
use super::{Command, Report, Reporter, Start, notice_not_applied, notice_runs_without, record_path};
use crate::acp_map::{self, ConfigOption};
use crate::agents::AgentSpec;
use crate::error::{Error, Result};
use crate::event::{EventBody, Failure, FailureKind, OUTPUT_LIMIT, PermissionOption, StopReason};
use crate::paths;
use crate::profile::{McpServer, PermissionPolicy, Permissions, Profile};
use crate::registry;
use crate::replay::Recorder;

/// Antigravity's `--app-data-dir` name so macOS Keychain OAuth stays shared while `--gemini-dir` is per-session.
const ANTIGRAVITY_APP_DATA_DIR: &str = "antigravity-cli";

/// How long the agent may take to answer a `set`: less than the caller waits for the owner (`ipc::ANSWER_TIMEOUT`), so
/// the caller gets this error.
const SET_TIMEOUT: Duration = Duration::from_secs(25);

/// The agent's answer to an option change; None for one that lists no options (`session/set_mode`).
type ChangeFuture = Pin<Box<dyn Future<Output = std::result::Result<Option<Value>, agent_client_protocol::Error>> + Send>>;
/// The `session/prompt` result as the agent sent it: the typed response has no `usage`, which adapters send there.
type PromptFuture = Pin<Box<dyn Future<Output = std::result::Result<Value, agent_client_protocol::Error>> + Send>>;

pub async fn run(start: Start, commands: mpsc::UnboundedReceiver<Command>, reporter: Reporter) -> Result<()> {
    notice_not_applied(&start, &reporter);
    let (program, mut args) = start.spec.launch_command().await?;
    let mut env: Vec<(String, String)> = start.spec.env.iter().chain(&start.record.profile.env).map(|(k, v)| (k.clone(), v.clone())).collect();
    prepare_antigravity_sandbox(&start, &mut args, &mut env)?;
    let recorder = match record_path() {
        Some(path) => Some(Recorder::create(&path)?),
        None => None,
    };
    let (mut process, agent) = AgentProcess::start(&program, args, env, recorder)?;

    let (notify_tx, notify_rx) = mpsc::unbounded_channel::<Value>();
    let (permission_tx, permission_rx) = mpsc::unbounded_channel::<(RequestPermissionRequest, Responder<RequestPermissionResponse>)>();
    let driver = Driver { start, reporter: reporter.clone(), commands, notify_rx, permission_rx, arrived_ended: HashSet::new() };
    let driven: Arc<Mutex<Option<Result<()>>>> = Arc::default();
    let outcome = driven.clone();
    let connection = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                if let Ok(value) = serde_json::to_value(&notification) {
                    let _ = notify_tx.send(value);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _cx| {
                // The driver answers it; held here, the dispatch loop would stop until then.
                let _ = permission_tx.send((request, responder));
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, async move |cx: ConnectionTo<Agent>| {
            let result = match driver.drive(cx).await {
                Ok(()) => Ok(()),
                // How the agent exited and what it wrote to stderr make the error.
                Err(DriveError::Closed(error)) => return Err(error),
                Err(DriveError::Own(error)) => Err(error),
            };
            let reply = result.as_ref().copied().map_err(|error| agent_client_protocol::Error::internal_error().data(error.to_string()));
            if let Ok(mut slot) = outcome.lock() {
                *slot = Some(result);
            }
            reply
        });
    let result = process.connected(connection).await;
    // harnessmux's own errors (a model the agent doesn't list) come back as they are, without the agent's stderr. After a
    // stop, how the agent exits doesn't matter: a write to the closed pipe can crash it.
    if let Some(result) = driven.lock().ok().and_then(|mut slot| slot.take()) {
        if result.is_ok() {
            process.end().await;
        }
        return result;
    }
    match result {
        Ok(()) => Ok(()),
        Err(error) => Err(connection_failed(&program, &error, process).await),
    }
}

/// The connection's error with how the agent exited and its stderr.
async fn connection_failed(program: &Path, error: &agent_client_protocol::Error, process: AgentProcess) -> Error {
    Error::Agent(format!("{}: {}", program.display(), process.failure(describe(error)).await))
}

/// Why the driver stopped.
enum DriveError {
    /// The agent's output closed with a request open (the agent died): how it exited and its stderr say why.
    Closed(agent_client_protocol::Error),
    /// harnessmux's own error, or the agent's refusal of a request.
    Own(Error),
}

type DriveResult<T> = std::result::Result<T, DriveError>;

impl DriveError {
    /// `refusal` makes the error of a request the agent answered with one.
    fn of_request(error: agent_client_protocol::Error, refusal: impl FnOnce(agent_client_protocol::Error) -> Error) -> Self {
        if agent_client_protocol::is_incoming_transport_closed(&error) { Self::Closed(error) } else { Self::Own(refusal(error)) }
    }
}

impl From<agent_client_protocol::Error> for DriveError {
    fn from(error: agent_client_protocol::Error) -> Self {
        Self::of_request(error, Error::from)
    }
}

impl From<Error> for DriveError {
    fn from(error: Error) -> Self {
        Self::Own(error)
    }
}

/// The agent's refusal of `session/resume` or `session/load`.
fn not_resumable(error: agent_client_protocol::Error) -> DriveError {
    DriveError::of_request(error, |error| Error::NotResumable(error.to_string()))
}

/// The SDK error's message plus its data (where the driver's own errors go).
fn describe(error: &agent_client_protocol::Error) -> String {
    match serde_json::to_value(error).ok().and_then(|value| value.get("data").and_then(Value::as_str).map(str::to_string)) {
        Some(data) => data,
        None => error.to_string(),
    }
}

/// A failed ACP request as a `turn.failed` and its raw JSON-RPC error.
fn turn_failed(error: &agent_client_protocol::Error) -> (EventBody, Option<Value>) {
    match serde_json::to_value(error) {
        // The SDK's own error when the agent's output closed with the request open (the agent died): a lost connection.
        Ok(raw) if agent_client_protocol::is_incoming_transport_closed(error) => {
            (Failure::new(error.message.clone(), FailureKind::Transport).into(), Some(raw))
        }
        Ok(raw) => (Failure::from_acp_error(&raw).into(), Some(raw)),
        Err(_) => (EventBody::failed(error.to_string()), None),
    }
}

/// Brings `options` up to date with the agent's answer to a change of option `id`.
fn apply_change(options: &mut Vec<ConfigOption>, id: &str, value: &str, answer: Option<Value>) {
    let Some(answer) = answer else {
        if let Some(mode) = options.iter_mut().find(|o| o.id == id) {
            mode.current = value.to_string();
        }
        return;
    };
    acp_map::replace_options(options, &answer);
}

struct Driver {
    start: Start,
    reporter: Reporter,
    commands: mpsc::UnboundedReceiver<Command>,
    notify_rx: mpsc::UnboundedReceiver<Value>,
    permission_rx: mpsc::UnboundedReceiver<(RequestPermissionRequest, Responder<RequestPermissionResponse>)>,
    /// The ids of tool calls whose `tool_call` said they had ended: their `tool.finished` is out.
    arrived_ended: HashSet<String>,
}

/// The values `set` gave options before a resume, while the resume applies them.
struct Kept {
    /// Not tried yet: option id to value.
    values: BTreeMap<String, String>,
    /// Option ids whose value the agent took.
    applied: Vec<String>,
}

struct Pending {
    responder: Responder<RequestPermissionResponse>,
    options: Vec<PermissionOption>,
    turn: Option<u64>,
}

/// A `set` on its way: queued, or waiting for the agent.
struct Set {
    option: String,
    value: String,
    reply: oneshot::Sender<Result<()>>,
    deadline: Instant,
}

/// The messages of a turn's reply.
#[derive(Default)]
struct Reply {
    messages: Vec<String>,
    /// ACP's `messageId` of the last chunk; not every agent sends one.
    last_id: Option<String>,
    /// A tool started after the last chunk.
    tool_since: bool,
}

impl Reply {
    /// Adds a chunk to the last message, or starts a new one: when the `messageId` changed or, without ids, when a tool
    /// ran in between.
    fn push(&mut self, chunk: &str, id: Option<&str>) {
        if chunk.is_empty() {
            return;
        }
        let after_tool = std::mem::take(&mut self.tool_since);
        let same = self.last_id.as_deref() == id && (id.is_some() || !after_tool);
        match self.messages.last_mut() {
            Some(message) if same => message.push_str(chunk),
            _ => self.messages.push(chunk.to_string()),
        }
        self.last_id = id.map(str::to_string);
    }

    /// The messages with a blank line between them; line breaks the agent sent there count towards it.
    fn text(&self) -> String {
        let mut text = String::new();
        for message in &self.messages {
            if !text.is_empty() {
                let breaks = text.len() - text.trim_end_matches('\n').len() + message.len() - message.trim_start_matches('\n').len();
                text.push_str(&"\n".repeat(2_usize.saturating_sub(breaks)));
            }
            text.push_str(message);
        }
        text
    }
}

/// What a running turn has seen so far.
struct Turn {
    id: u64,
    /// `cancel` came: permission requests that still arrive are answered as cancelled.
    cancelled: bool,
    reply: Reply,
    /// The latest message chunk: codex-acp sends an error as a chunk of its own.
    last_chunk: String,
    ran_tools: bool,
    /// Each running tool's terminal output so far (codex-acp sends it in chunks, not as the result), at most
    /// [`OUTPUT_LIMIT`] bytes, and how many bytes more it had.
    terminal: HashMap<String, (String, usize)>,
    /// The input so far of each running tool call that hands in the output schema's result (the table's `output`).
    output_calls: HashMap<String, Value>,
    /// The input of the last such call that completed.
    output: Option<Value>,
    future: PromptFuture,
}

impl Turn {
    /// Follows the tool calls titled `tool`: the input of the last one that completed is the turn's result.
    fn track_output(&mut self, update: &Value, tool: &str) {
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else { return };
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        if kind == Some("tool_call") && update.get("title").and_then(Value::as_str) == Some(tool) {
            self.output_calls.insert(id.to_string(), Value::Null);
        }
        if !matches!(kind, Some("tool_call" | "tool_call_update")) {
            return;
        }
        let Some(input) = self.output_calls.get_mut(id) else { return };
        if let Some(raw) = update.get("rawInput") {
            input.clone_from(raw);
        }
        match update.get("status").and_then(Value::as_str) {
            Some("completed") => {
                if let Some(input) = self.output_calls.remove(id).filter(|input| !input.is_null()) {
                    self.output = Some(input);
                }
            }
            Some("failed") => {
                self.output_calls.remove(id);
            }
            _ => {}
        }
    }
}

impl Driver {
    async fn drive(mut self, cx: ConnectionTo<Agent>) -> DriveResult<()> {
        let init: InitializeResponse = cx
            .send_request(InitializeRequest::new(ProtocolVersion::V1).client_info(Implementation::new("harnessmux", env!("CARGO_PKG_VERSION"))))
            .block_task()
            .await?;
        let (session_id, mut options) = self.open_session(&cx, &init).await?;
        self.apply_profile(&cx, &session_id, &mut options).await?;
        self.reporter.report(Report::Options(options.clone()));
        self.reporter.report(Report::Ready);

        let mut turn: Option<Turn> = None;
        let mut queued: VecDeque<(u64, String)> = VecDeque::new();
        let mut pending: BTreeMap<String, Pending> = BTreeMap::new();
        let mut next_request = 0_u64;
        // One change at a time: which values an option takes can depend on the change before it.
        let mut sets: VecDeque<Set> = VecDeque::new();
        let mut setting: Option<(Set, ChangeFuture)> = None;
        loop {
            while setting.is_none()
                && let Some(set) = sets.pop_front()
            {
                match self.begin_set(&cx, &session_id, &options, &set) {
                    Ok(answer) => setting = Some((set, answer)),
                    Err(error) => {
                        let _ = set.reply.send(Err(error));
                    }
                }
            }
            if turn.is_none()
                && let Some((id, text)) = queued.pop_front()
            {
                turn = Some(self.begin_turn(&cx, &session_id, id, text));
            }
            tokio::select! {
                biased;
                Some(notification) = self.notify_rx.recv() => self.on_notification(&notification, turn.as_mut(), &mut options),
                command = self.commands.recv() => match command {
                    None | Some(Command::Close) => {
                        self.cancel_requests(std::mem::take(&mut pending));
                        for set in setting.take().map(|(set, _)| set).into_iter().chain(sets) {
                            let error = format!("the session stopped before {} answered the change of {} to {}", self.start.spec.name, set.option, set.value);
                            let _ = set.reply.send(Err(Error::Agent(error)));
                        }
                        return Ok(());
                    }
                    Some(Command::Prompt { turn: id, text }) => queued.push_back((id, text)),
                    Some(Command::Cancel) => {
                        if let Some(current) = turn.as_mut() {
                            current.cancelled = true;
                            cx.send_notification(CancelNotification::new(session_id.clone()))?;
                        }
                        self.cancel_requests(std::mem::take(&mut pending));
                    }
                    Some(Command::Answer { request, option, reply }) => {
                        let result = match pending.remove(&request) {
                            None => Err(Error::Invalid(format!("no open permission request {request}; open: {}", pending.keys().cloned().collect::<Vec<_>>().join(", ")))),
                            Some(open) if !open.options.iter().any(|o| o.id == option) => {
                                let ids = open.options.iter().map(|o| o.id.clone()).collect::<Vec<_>>().join(", ");
                                pending.insert(request.clone(), open);
                                Err(Error::Invalid(format!("{option} is not an option of request {request}; options: {ids}")))
                            }
                            Some(open) => {
                                let outcome = RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option.clone()));
                                let sent = open.responder.respond(RequestPermissionResponse::new(outcome)).map_err(Error::from);
                                self.reporter.event(open.turn, EventBody::PermissionAnswered { request, option: Some(option), by: "caller".into() }, None);
                                sent
                            }
                        };
                        let _ = reply.send(result);
                    }
                    Some(Command::Set { option, value, reply }) => sets.push_back(Set { option, value, reply, deadline: Instant::now() + SET_TIMEOUT }),
                },
                Some((request, responder)) = self.permission_rx.recv() => {
                    next_request += 1;
                    let id = format!("p{next_request}");
                    if let Some(open) = self.decide(id.clone(), turn.as_ref(), request, responder) {
                        pending.insert(id, open);
                    }
                }
                answer = async {
                    let (set, answer) = setting.as_mut().expect("guarded by the select precondition");
                    tokio::time::timeout_at(set.deadline, answer).await
                }, if setting.is_some() => {
                    let (set, _) = setting.take().expect("the branch runs only with a set");
                    self.drain_updates(turn.as_mut(), &mut options);
                    let answer = match answer {
                        Ok(answer) => answer.map_err(Error::from),
                        Err(_) => Err(self.unanswered(&set)),
                    };
                    match answer {
                        Ok(answer) => {
                            apply_change(&mut options, &set.option, &set.value, answer);
                            let changed = EventBody::ConfigChanged { option: set.option.clone(), value: set.value.clone() };
                            self.reporter.event(turn.as_ref().map(|t| t.id), changed, None);
                            self.reporter.report(Report::Options(options.clone()));
                            self.reporter.report(Report::Set { option: set.option, value: set.value, reply: set.reply });
                        }
                        Err(error) => {
                            let _ = set.reply.send(Err(error));
                        }
                    }
                }
                done = async { turn.as_mut().map(|t| &mut t.future).expect("guarded by the select precondition").await }, if turn.is_some() => {
                    let mut finished = turn.take().expect("the branch runs only with a turn");
                    // The SDK hands notifications to the channel before it resolves the prompt that follows them on
                    // the wire; those still in the channel belong to this turn.
                    self.drain_updates(Some(&mut finished), &mut options);
                    // The same for the permission requests of a cancelled turn: the next turn must not approve them.
                    while finished.cancelled && let Ok((request, responder)) = self.permission_rx.try_recv() {
                        next_request += 1;
                        self.decide(format!("p{next_request}"), Some(&finished), request, responder);
                    }
                    // A request from between two turns stays open.
                    self.cancel_requests(pending.extract_if(.., |_, open| open.turn == Some(finished.id)));
                    self.end_turn(finished, done);
                }
            }
        }
    }

    /// Handles the updates the agent sent before an answer that has just come: they are older than what it says.
    fn drain_updates(&mut self, mut turn: Option<&mut Turn>, options: &mut Vec<ConfigOption>) {
        while let Ok(notification) = self.notify_rx.try_recv() {
            self.on_notification(&notification, turn.as_deref_mut(), options);
        }
    }

    fn on_notification(&mut self, notification: &Value, mut turn: Option<&mut Turn>, options: &mut Vec<ConfigOption>) {
        let turn_id = turn.as_ref().map(|t| t.id);
        let update = notification.get("update").cloned().unwrap_or(Value::Null);
        if let (Some(current), Some(output)) =
            (turn.as_deref_mut(), self.start.spec.output.as_ref().filter(|_| self.start.record.profile.output_schema.is_some()))
        {
            current.track_output(&update, &output.tool);
        }
        if let (Some(current), Some(chunk)) = (turn.as_deref_mut(), acp_map::terminal_output(&update)) {
            let id = update.get("toolCallId").and_then(Value::as_str).unwrap_or_default().to_string();
            let (text, dropped) = current.terminal.entry(id).or_default();
            let mut room = OUTPUT_LIMIT.saturating_sub(text.len()).min(chunk.len());
            while !chunk.is_char_boundary(room) {
                room -= 1;
            }
            text.push_str(&chunk[..room]);
            *dropped += chunk.len() - room;
        }
        let bodies = acp_map::map_update(&update);
        match bodies.as_slice() {
            [EventBody::ToolStarted { .. }, EventBody::ToolFinished { id, .. }] => {
                self.arrived_ended.insert(id.clone());
            }
            [EventBody::ToolStarted { id, .. }] => {
                self.arrived_ended.remove(id);
            }
            // An update after the end: a second `tool.finished`, or a `tool.updated` that reopens the tool for readers.
            [EventBody::ToolUpdated { id, .. } | EventBody::ToolFinished { id, .. }, ..] if self.arrived_ended.contains(id) => return,
            _ => {}
        }
        for mut body in bodies {
            if let Some(current) = turn.as_deref_mut() {
                match &mut body {
                    EventBody::MessageDelta { text } => {
                        current.reply.push(text, update.get("messageId").and_then(Value::as_str));
                        current.last_chunk.clone_from(text);
                    }
                    EventBody::ToolStarted { .. } => {
                        current.ran_tools = true;
                        current.reply.tool_since = true;
                    }
                    EventBody::ToolFinished { id, output, .. } => {
                        if let Some((text, dropped)) = current.terminal.remove(id.as_str())
                            && output.is_none()
                            && !text.trim().is_empty()
                        {
                            *output = Some(acp_map::cap_output(&text, dropped));
                        }
                    }
                    _ => {}
                }
            }
            self.reporter.event(turn_id, body, Some(notification.clone()));
        }
        if acp_map::update_options(options, &update) {
            self.reporter.report(Report::Options(options.clone()));
        }
    }

    async fn open_session(&mut self, cx: &ConnectionTo<Agent>, init: &InitializeResponse) -> DriveResult<(SessionId, Vec<ConfigOption>)> {
        let record = &self.start.record;
        let cwd = if record.profile.permissions == Permissions::Sealed { sealed_dir(&self.start.session_dir)? } else { record.cwd.clone() };
        check_sse(&self.start.spec.name, &record.profile, init)?;
        let mcp = acp_mcp_servers(&record.profile)?;
        let meta = self.start.spec.session_meta(record.profile.permissions, &record.profile.rules, record.profile.output_schema.as_ref());
        let caps = &init.agent_capabilities;
        // In ACP a capability the agent doesn't report is one it doesn't support.
        let mut add_dirs = record.profile.add_dirs.clone();
        if !add_dirs.is_empty() && caps.session_capabilities.additional_directories.is_none() {
            add_dirs.clear();
            notice_runs_without(&self.start, &self.reporter, &["--add-dir"]);
        }
        let adapter = self.start.spec.adapter.as_ref().map(|a| format!("{}@{}", a.npm, a.version));
        let agent_name = init.agent_info.as_ref().map(|info| format!("{} {}", info.name, info.version));
        let adapter_label = adapter.clone().or(agent_name);

        if self.start.resume
            && let Some(previous) = record.agent_session.clone()
        {
            if caps.session_capabilities.resume.is_some() {
                let response = cx
                    .send_request(
                        ResumeSessionRequest::new(previous.clone(), cwd.clone())
                            .additional_directories(add_dirs.clone())
                            .mcp_servers(mcp.clone())
                            .meta(meta.clone()),
                    )
                    .block_task()
                    .await
                    .map_err(not_resumable)?;
                return Ok(self.started(previous, "resumed", adapter_label, &json_of(&response)));
            }
            if caps.load_session {
                let response = cx
                    .send_request(
                        LoadSessionRequest::new(previous.clone(), cwd.clone())
                            .additional_directories(add_dirs.clone())
                            .mcp_servers(mcp.clone())
                            .meta(meta.clone()),
                    )
                    .block_task()
                    .await
                    .map_err(not_resumable)?;
                let (id, mut options) = self.started(previous, "loaded", adapter_label, &json_of(&response));
                // session/load replays the history as updates before it answers (the SDK queues them before it resolves
                // the request); the log already has it. Only a changed option or mode still counts.
                while let Ok(notification) = self.notify_rx.try_recv() {
                    acp_map::update_options(&mut options, notification.get("update").unwrap_or(&Value::Null));
                }
                return Ok((id, options));
            }
            self.reporter
                .notice(None, format!("{} can neither resume nor load sessions; this is a new session without the earlier turns", self.start.spec.name));
        }
        let response = cx.send_request(NewSessionRequest::new(cwd).additional_directories(add_dirs).mcp_servers(mcp).meta(meta)).block_task().await?;
        let id = response.session_id.to_string();
        Ok(self.started(id, "new", adapter_label, &json_of(&response)))
    }

    fn started(&self, id: String, how: &str, adapter: Option<String>, response: &Value) -> (SessionId, Vec<ConfigOption>) {
        let record = &self.start.record;
        self.reporter.report(Report::AgentSession { id: id.clone(), adapter: adapter.clone() });
        self.reporter.event(
            None,
            EventBody::SessionStarted {
                agent: self.start.spec.name.clone(),
                cwd: record.cwd.display().to_string(),
                agent_session: Some(id.clone()),
                how: how.into(),
                adapter,
                link: None,
            },
            Some(response.clone()),
        );
        (SessionId::new(id), acp_map::config_options(response))
    }

    /// Model, effort, mode and other options from the profile. A model the agent doesn't list is an error; an effort
    /// or mode it doesn't offer is a notice. A value `set` earlier in the session takes the place of the profile's; one
    /// the agent refuses now is a notice, and the profile's applies. The model comes first: the other options' values
    /// can depend on it.
    async fn apply_profile(&mut self, cx: &ConnectionTo<Agent>, session: &SessionId, options: &mut Vec<ConfigOption>) -> DriveResult<()> {
        let Start { spec, record, .. } = self.start.clone();
        let profile = &record.profile;
        let mut kept = Kept { values: record.set_options.clone(), applied: Vec::new() };
        let model_id = acp_map::find_option(options, spec.options.model.as_deref(), "model").map(|o| o.id.clone());
        let model_kept = self.apply_kept(cx, session, options, &mut kept, model_id.as_deref()).await?;
        let mut inferred_effort: Option<(String, String)> = None;
        if let Some(model) = &profile.model {
            let model_opt = acp_map::find_option(options, spec.options.model.as_deref(), "model").cloned();
            let effort_opt = acp_map::find_option(options, spec.options.effort.as_deref(), "thought_level").cloned();
            match model_opt {
                Some(option) => match acp_map::split_model_effort(model, &option, effort_opt.as_ref()) {
                    Some((base, effort)) => {
                        if !model_kept {
                            self.set_option(cx, session, options, &option.id, base).await?;
                        }
                        inferred_effort = Some((model.clone(), effort.to_string()));
                    }
                    None if model_kept => {}
                    None => self.set_option(cx, session, options, &option.id, model).await?,
                },
                None => self.reporter.notice(None, format!("{} offers no model option; the model {model} is not applied", spec.name)),
            }
        }
        let effort_id = acp_map::find_option(options, spec.options.effort.as_deref(), "thought_level").map(|o| o.id.clone());
        if self.apply_kept(cx, session, options, &mut kept, effort_id.as_deref()).await? {
            // The profile's effort, also one in its model's name, no longer counts.
        } else if let Some(effort) = profile.effort {
            if let Some((model, inferred)) = inferred_effort
                && spec.effort_value(effort) != Some(inferred.as_str())
            {
                self.reporter.notice(None, format!("model {model} includes effort {inferred}; using effort {effort} instead"));
            }
            match (effort_id, spec.effort_value(effort)) {
                (Some(id), Some(value)) => {
                    let value = value.to_string();
                    self.try_option(cx, session, options, &id, &value, &format!("effort {effort}")).await?;
                }
                _ => self.reporter.notice(None, format!("{} offers no effort setting; effort {effort} is not applied", spec.name)),
            }
        } else if let Some((_, value)) = inferred_effort
            && let Some(id) = effort_id
        {
            self.try_option(cx, session, options, &id, &value, &format!("effort {value}")).await?;
        }
        let mode = spec.mode_value(profile.permissions).map(str::to_string);
        let option = acp_map::find_option(options, spec.options.mode.as_deref(), "mode").map(|o| o.id.clone());
        let mode_kept = self.apply_kept(cx, session, options, &mut kept, option.as_deref()).await?;
        match (option, mode) {
            _ if mode_kept => {}
            (Some(id), Some(value)) => {
                self.try_option(cx, session, options, &id, &value, &format!("permissions {} (mode {value})", profile.permissions)).await?;
            }
            (_, None) => self.reporter.notice(
                None,
                format!("{} has no mode for {} permissions; permission requests follow the {} policy", spec.name, profile.permissions, profile.policy()),
            ),
            (None, Some(value)) => self.reporter.notice(None, format!("{} offers no mode option; mode {value} is not applied", spec.name)),
        }
        for (id, value) in &profile.options {
            if !self.apply_kept(cx, session, options, &mut kept, Some(id)).await? {
                self.set_option(cx, session, options, id, value).await?;
            }
        }
        for id in kept.values.keys().cloned().collect::<Vec<_>>() {
            self.apply_kept(cx, session, options, &mut kept, Some(&id)).await?;
        }
        Ok(())
    }

    /// Applies the value `set` gave option `id` earlier in the session, if any; false when the profile's value counts.
    async fn apply_kept(
        &mut self,
        cx: &ConnectionTo<Agent>,
        session: &SessionId,
        options: &mut Vec<ConfigOption>,
        kept: &mut Kept,
        id: Option<&str>,
    ) -> DriveResult<bool> {
        let Some(id) = id else { return Ok(false) };
        if let Some(value) = kept.values.remove(id)
            && self.try_option(cx, session, options, id, &value, &format!("{id} {value} (from `set`)")).await?
        {
            kept.applied.push(id.to_string());
        }
        Ok(kept.applied.iter().any(|applied| applied == id))
    }

    /// Changes an option the session can start without: a refusal is a notice that `what` is not applied, and false. An
    /// agent that died is an error.
    async fn try_option(
        &mut self,
        cx: &ConnectionTo<Agent>,
        session: &SessionId,
        options: &mut Vec<ConfigOption>,
        id: &str,
        value: &str,
        what: &str,
    ) -> DriveResult<bool> {
        match self.set_option(cx, session, options, id, value).await {
            Ok(()) => Ok(true),
            Err(DriveError::Own(error)) => {
                self.reporter.notice(None, format!("{what} not applied: {error}"));
                Ok(false)
            }
            Err(closed @ DriveError::Closed(_)) => Err(closed),
        }
    }

    /// A sealed session keeps the mode the agent table maps `sealed` to: another mode could let the agent act.
    fn sealed_mode(&self, options: &[ConfigOption], option: &str) -> Option<Error> {
        let mode = acp_map::find_option(options, self.start.spec.options.mode.as_deref(), "mode")?;
        (self.start.record.profile.permissions == Permissions::Sealed && mode.id == option)
            .then(|| Error::Invalid(format!("a sealed session keeps its mode; {option} can't be changed")))
    }

    /// Asks the agent for a `set`'s change, unless it is refused here or waited too long behind an unanswered one.
    fn begin_set(&self, cx: &ConnectionTo<Agent>, session: &SessionId, options: &[ConfigOption], set: &Set) -> Result<ChangeFuture> {
        if let Some(error) = self.sealed_mode(options, &set.option) {
            return Err(error);
        }
        if set.deadline <= Instant::now() {
            return Err(self.unanswered(set));
        }
        self.request_change(cx, session, options, &set.option, &set.value)
    }

    fn unanswered(&self, set: &Set) -> Error {
        let (agent, limit) = (&self.start.spec.name, SET_TIMEOUT.as_secs());
        Error::Agent(format!("{agent} did not answer the change of {} to {} within {limit} s", set.option, set.value))
    }

    /// Changes an option while the session starts; [`Self::begin_set`] does it later.
    async fn set_option(&mut self, cx: &ConnectionTo<Agent>, session: &SessionId, options: &mut Vec<ConfigOption>, id: &str, value: &str) -> DriveResult<()> {
        let answer = self.request_change(cx, session, options, id, value)?.await?;
        self.drain_updates(None, options);
        apply_change(options, id, value, answer);
        Ok(())
    }

    /// Checks the value and sends the change to the agent; the future is its answer, for [`apply_change`].
    fn request_change(&self, cx: &ConnectionTo<Agent>, session: &SessionId, options: &[ConfigOption], id: &str, value: &str) -> Result<ChangeFuture> {
        let names = || options.iter().map(|o| o.id.clone()).collect::<Vec<_>>().join(", ");
        let option =
            options.iter().find(|o| o.id == id).ok_or_else(|| Error::Invalid(format!("{} has no option {id}; options: {}", self.start.spec.name, names())))?;
        if !option.allows(value) {
            let allowed = if option.is_boolean() { "true, false".to_string() } else { option.values.join(", ") };
            return Err(Error::Invalid(format!("{value} is not a value of {} option {id}; values: {allowed}", self.start.spec.name)));
        }
        if option.legacy_mode {
            let sent = cx.send_request(SetSessionModeRequest::new(session.clone(), value.to_string()));
            return Ok(Box::pin(async move { sent.block_task().await.map(|_| None) }));
        }
        let request = if option.is_boolean() {
            SetSessionConfigOptionRequest::new(session.clone(), id.to_string(), value == "true")
        } else {
            SetSessionConfigOptionRequest::new(session.clone(), id.to_string(), value)
        };
        let sent = cx.send_request(request);
        Ok(Box::pin(async move { sent.block_task().await.map(|response| Some(json_of(&response))) }))
    }

    fn begin_turn(&self, cx: &ConnectionTo<Agent>, session: &SessionId, id: u64, text: String) -> Turn {
        self.reporter.event(Some(id), EventBody::TurnStarted { prompt: text.clone() }, None);
        let cx = cx.clone();
        let request = PromptRequest::new(session.clone(), vec![ContentBlock::Text(TextContent::new(text))]);
        let future: PromptFuture = Box::pin(async move {
            let raw = cx.send_request(request.to_untyped_message()?).block_task().await?;
            // A result that isn't a prompt response fails the turn.
            PromptResponse::from_json(request.method(), raw.clone())?;
            Ok(raw)
        });
        Turn {
            id,
            cancelled: false,
            reply: Reply::default(),
            last_chunk: String::new(),
            ran_tools: false,
            terminal: HashMap::new(),
            output_calls: HashMap::new(),
            output: None,
            future,
        }
    }

    fn end_turn(&self, turn: Turn, done: std::result::Result<Value, agent_client_protocol::Error>) {
        let id = Some(turn.id);
        let reply = turn.reply.text();
        if !reply.is_empty() {
            self.reporter.event(id, EventBody::Message { text: reply.clone() }, None);
        }
        match done {
            Err(error) => {
                let (body, raw) = turn_failed(&error);
                self.reporter.event(id, body, raw);
            }
            Ok(raw) => {
                let stop_reason: StopReason = raw.get("stopReason").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or(StopReason::EndTurn);
                // A result handed in for the output schema proves that the model call worked, whatever the text says.
                let failure = if turn.output.is_some() { None } else { acp_map::failure_in_reply(&reply, &turn.last_chunk, turn.ran_tools) };
                match failure {
                    Some(error) if stop_reason != StopReason::Cancelled => self.reporter.event(id, EventBody::failed(error), Some(raw)),
                    _ => {
                        if self.start.record.profile.output_schema.is_some() && stop_reason != StopReason::Cancelled {
                            match turn.output {
                                Some(output) => self.reporter.event(id, EventBody::Output { output }, None),
                                None => self.reporter.notice(id, format!("{} handed in no result for the output schema this turn", self.start.spec.name)),
                            }
                        }
                        self.reporter.event(id, EventBody::TurnFinished { stop_reason, usage: acp_map::prompt_usage(&raw) }, Some(raw));
                    }
                }
            }
        }
    }

    fn cancel_requests(&self, requests: impl IntoIterator<Item = (String, Pending)>) {
        for (id, request) in requests {
            self.cancel_request(id, request.turn, request.responder);
        }
    }

    /// ACP: once a turn is cancelled, the client answers its permission requests with cancelled.
    fn cancel_request(&self, id: String, turn: Option<u64>, responder: Responder<RequestPermissionResponse>) {
        let _ = responder.respond(RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled));
        self.reporter.event(turn, EventBody::PermissionAnswered { request: id, option: None, by: "cancel".into() }, None);
    }

    /// Answers a permission request by the policy (as cancelled in a cancelled turn), or keeps it open for `answer`
    /// (policy ask).
    fn decide(&self, id: String, turn: Option<&Turn>, request: RequestPermissionRequest, responder: Responder<RequestPermissionResponse>) -> Option<Pending> {
        let cancelled = turn.is_some_and(|t| t.cancelled);
        let turn = turn.map(|t| t.id);
        let options: Vec<PermissionOption> = request
            .options
            .iter()
            .map(|o| PermissionOption {
                id: o.option_id.to_string(),
                name: o.name.clone(),
                kind: serde_json::to_value(o.kind).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default(),
            })
            .collect();
        let title = request.tool_call.fields.title.clone().unwrap_or_else(|| "tool call".into());
        let raw = serde_json::to_value(&request).ok();
        self.reporter.event(turn, EventBody::PermissionRequested { request: id.clone(), title, options: options.clone() }, raw.clone());
        if cancelled {
            self.cancel_request(id, turn, responder);
            return None;
        }
        let record = &self.start.record;
        let policy = record.profile.policy();
        let roots: Vec<PathBuf> = std::iter::once(record.cwd.clone()).chain(record.profile.add_dirs.iter().cloned()).collect();
        let reads = matches!(request.tool_call.fields.kind, Some(ToolKind::Read | ToolKind::Search | ToolKind::Think | ToolKind::Fetch));
        let mut read = raw.clone();
        if self.start.spec.title_is_command
            && let Some(read) = &mut read
        {
            crate::rules::read_command_from_title(read);
        }
        let (allow, by) = match read.as_ref().and_then(|read| record.profile.rules.decide(read, &roots)) {
            Some((false, by)) => (false, by),
            _ if record.profile.permissions != crate::profile::Permissions::Full && raw.as_ref().is_some_and(crate::rules::bypasses_sandbox) => {
                (false, format!("permissions {}: BypassSandbox is refused", record.profile.permissions))
            }
            Some((true, by)) => (true, by),
            None => match policy {
                PermissionPolicy::Ask => return Some(Pending { responder, options, turn }),
                PermissionPolicy::Allow => (true, format!("policy {policy}")),
                PermissionPolicy::AllowReads => (reads, format!("policy {policy}")),
                PermissionPolicy::Deny => (false, format!("policy {policy}")),
            },
        };
        let kinds: &[PermissionOptionKind] = if allow {
            &[PermissionOptionKind::AllowOnce, PermissionOptionKind::AllowAlways]
        } else {
            &[PermissionOptionKind::RejectOnce, PermissionOptionKind::RejectAlways]
        };
        let preferred = if allow {
            None
        } else {
            self.start.spec.reject.iter().find_map(|id| request.options.iter().find(|o| kinds.contains(&o.kind) && o.option_id.0.as_ref() == id))
        };
        let chosen = preferred.or_else(|| kinds.iter().find_map(|kind| request.options.iter().find(|o| o.kind == *kind))).map(|o| o.option_id.to_string());
        let outcome = match &chosen {
            Some(option) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option.clone())),
            None => RequestPermissionOutcome::Cancelled,
        };
        let _ = responder.respond(RequestPermissionResponse::new(outcome));
        self.reporter.event(turn, EventBody::PermissionAnswered { request: id, option: chosen, by }, None);
        None
    }
}

fn json_of(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// ACP lets a client pass an SSE server only to an agent that reports support for it.
fn check_sse(agent: &str, profile: &Profile, init: &InitializeResponse) -> Result<()> {
    if init.agent_capabilities.mcp_capabilities.sse {
        return Ok(());
    }
    let names: Vec<&str> = profile.mcp_servers.iter().filter(|(_, server)| matches!(server, McpServer::Sse { .. })).map(|(name, _)| name.as_str()).collect();
    if names.is_empty() {
        return Ok(());
    }
    Err(Error::Invalid(format!("{agent} doesn't support MCP servers of type sse: {}; use the server's http endpoint or leave it out", names.join(", "))))
}

/// The profile's MCP servers in ACP's shape (`env` and `headers` as name/value lists).
fn acp_mcp_servers(profile: &Profile) -> Result<Vec<AcpMcpServer>> {
    let pairs = |map: &BTreeMap<String, String>| map.iter().map(|(name, value)| json!({ "name": name, "value": value })).collect::<Vec<_>>();
    profile
        .mcp_servers
        .iter()
        .map(|(name, server)| {
            let value = match server {
                McpServer::Stdio { command, args, env } => json!({ "name": name, "command": command, "args": args, "env": pairs(env) }),
                McpServer::Http { url, headers } => json!({ "type": "http", "name": name, "url": url, "headers": pairs(headers) }),
                McpServer::Sse { url, headers } => json!({ "type": "sse", "name": name, "url": url, "headers": pairs(headers) }),
            };
            serde_json::from_value(value).map_err(|error| Error::Invalid(format!("MCP server {name}: {error}")))
        })
        .collect()
}

/// For `capabilities`: start the agent, open a session in `cwd` and report what it offers.
pub async fn probe(spec: &AgentSpec, cwd: &std::path::Path, timeout: Duration) -> Result<Value> {
    let (program, args) = spec.launch_command().await?;
    let (mut process, agent) = AgentProcess::start(&program, args, spec.env.clone().into_iter().collect(), None)?;
    let cwd = cwd.to_path_buf();
    let (answered, mut answer) = oneshot::channel();
    let connection = Client.v1().connect_with(agent, async move |cx: ConnectionTo<Agent>| {
        let init: InitializeResponse = cx
            .send_request(InitializeRequest::new(ProtocolVersion::V1).client_info(Implementation::new("harnessmux", env!("CARGO_PKG_VERSION"))))
            .block_task()
            .await?;
        let session = cx.send_request(NewSessionRequest::new(cwd)).block_task().await?;
        let _ = answered.send((json_of(&init), json_of(&session)));
        Ok(())
    });
    // Giving up drops `process`, which kills the agent and the processes it started.
    let ended = tokio::time::timeout(timeout, process.connected(connection)).await;
    // Its answers count, not how it ends: claude-agent-acp still writes after `session/new`, and crashes (EPIPE) when
    // the pipe is closed by then.
    let (init, session) = match (answer.try_recv(), ended) {
        (Ok(answers), _) => {
            process.end().await;
            answers
        }
        (Err(_), Ok(Err(error))) => return Err(connection_failed(&program, &error, process).await),
        (Err(_), _) => {
            let message = format!("{} ({}) did not answer within {} s", spec.name, program.display(), timeout.as_secs());
            return Err(Error::Agent(format!("{message}\n{}", process.stderr()).trim_end().to_string()));
        }
    };
    let caps = init.get("agentCapabilities").cloned().unwrap_or(Value::Null);
    let session_caps = caps.get("sessionCapabilities").cloned().unwrap_or(Value::Null);
    let has = |key: &str| session_caps.get(key).is_some_and(|v| !v.is_null());
    Ok(json!({
        "agent_info": init.get("agentInfo"),
        "resume": has("resume"),
        "load": caps.get("loadSession").and_then(Value::as_bool).unwrap_or(false),
        "list": has("list"),
        "fork": has("fork"),
        "close": has("close"),
        "additional_directories": has("additionalDirectories"),
        "mcp": caps.get("mcpCapabilities"),
        "prompt": caps.get("promptCapabilities"),
        "auth_methods": init.get("authMethods"),
        "options": acp_map::config_options(&session),
    }))
}

/// A sealed session's working folder, `<session dir>/sealed`: made on the first start, and the same one if an agent
/// table without `persistSession = false` lets it resume (the agent keeps its transcripts by folder). It must be
/// empty: no files the agent could be told about.
fn sealed_dir(session_dir: &Path) -> Result<PathBuf> {
    let dir = session_dir.join("sealed");
    std::fs::create_dir_all(&dir).map_err(|error| Error::io(format!("creating {}", dir.display()), error))?;
    let mut entries = std::fs::read_dir(&dir).map_err(|error| Error::io(format!("reading {}", dir.display()), error))?;
    if entries.next().is_some() {
        return Err(Error::Invalid(format!("the sealed session's working folder {} is not empty", dir.display())));
    }
    Ok(dir)
}

/// Materializes a per-session `--gemini-dir` with `config/projects/default-cli-project.json` grants so
/// `agy acp --sandbox` can write the workspace (at `workspace` and `full`), read `~/.gitconfig.local` (at `full` the
/// whole home directory), use toolchain caches and reach only the configured package registries while keeping every
/// `run_command` asking permission. `full` needs grants too: its mode `auto` always runs commands in agy's terminal
/// sandbox, which denies home dotfiles such as `~/.gitconfig.local` and lotar's home config (HARN-64). Also puts the
/// `cargo` shim of [`write_cargo_shim`] first on the agent's PATH.
fn prepare_antigravity_sandbox(start: &Start, args: &mut Vec<String>, env: &mut Vec<(String, String)>) -> Result<()> {
    let permissions = start.record.profile.permissions;
    let Some(hosts) = start.spec.sandbox_hosts.as_deref() else {
        return Ok(());
    };
    if !args.iter().any(|arg| arg == "--sandbox") || args.iter().any(|arg| arg == "--gemini-dir") {
        return Ok(());
    }
    let home =
        start.record.profile.env.get("HOME").or_else(|| start.spec.env.get("HOME")).filter(|value| !value.is_empty()).map(PathBuf::from).or_else(paths::home);
    let git_dir = matches!(permissions, Permissions::Workspace | Permissions::Full).then(|| registry::git_common_dir(&start.record.cwd)).flatten();
    let allow = antigravity_sandbox_grants(&start.record.cwd, &start.record.profile.add_dirs, git_dir.as_deref(), home.as_deref(), permissions, hosts);
    let gemini_dir = start.session_dir.join("gemini");
    let projects_dir = gemini_dir.join("config").join("projects");
    std::fs::create_dir_all(&projects_dir).map_err(|error| Error::io(format!("creating {}", projects_dir.display()), error))?;
    let project_path = projects_dir.join("default-cli-project.json");
    let project = json!({
        "permissionGrants": {
            "permissionGrants": {
                "allow": allow,
            }
        }
    });
    let text = serde_json::to_string_pretty(&project).map_err(|error| Error::Invalid(error.to_string()))?;
    std::fs::write(&project_path, text + "\n").map_err(|error| Error::io(format!("writing {}", project_path.display()), error))?;
    args.push("--gemini-dir".into());
    args.push(gemini_dir.to_string_lossy().into_owned());
    args.push("--app-data-dir".into());
    args.push(ANTIGRAVITY_APP_DATA_DIR.into());
    if cfg!(unix) {
        let bin = start.session_dir.join("bin");
        write_cargo_shim(&bin)?;
        let inherited = env.iter().rev().find(|(name, _)| name == "PATH").map(|(_, value)| value.into()).or_else(|| std::env::var_os("PATH"));
        let path = std::env::join_paths(std::iter::once(bin).chain(inherited.iter().flat_map(std::env::split_paths)))
            .map_err(|error| Error::Invalid(format!("PATH for the cargo shim: {error}")))?;
        env.push(("PATH".into(), path.to_string_lossy().into_owned()));
    }
    Ok(())
}

/// `agy`'s sandbox proxy exports `SSL_CERT_FILE` (and `CURL_CA_BUNDLE`, `npm_config_cafile`, ...) for its temporary
/// CA, but not `CARGO_HTTP_CAINFO`, so cargo on macOS fails crates.io with TLS error 60 (HARN-45). This `cargo` sets
/// `CARGO_HTTP_CAINFO` from `SSL_CERT_FILE` unless already set, drops its own directory from PATH (every spelling of
/// it, by physical path, HARN-47, relative entries too whatever `CDPATH` says, HARN-53) and runs the next `cargo`.
fn write_cargo_shim(bin: &Path) -> Result<()> {
    const SCRIPT: &str = r#"#!/bin/sh
# Written by harnessmux: agy's sandbox proxy exports SSL_CERT_FILE for its CA but not CARGO_HTTP_CAINFO.
if [ -z "${CARGO_HTTP_CAINFO:-}" ] && [ -n "${SSL_CERT_FILE:-}" ]; then
    export CARGO_HTTP_CAINFO="$SSL_CERT_FILE"
fi
# Directories compare by their physical path, so `dir/`, `dir//` or a symlinked parent can't run this shim again.
# CDPATH is cleared for `cd`: with it set, a relative entry was looked up only under CDPATH (HARN-53).
shim_dir=$(cd -P SHIM_DIR && pwd -P) || exit 127
rest=
set -f
IFS=:
for dir in $PATH; do
    [ -n "$dir" ] && [ "$(CDPATH= cd -P "$dir" 2>/dev/null && pwd -P)" = "$shim_dir" ] || rest="${rest:+$rest:}$dir"
done
unset IFS
set +f
PATH=$rest
export PATH
exec cargo "$@"
"#;
    let script = SCRIPT.replace("SHIM_DIR", &format!("'{}'", bin.to_string_lossy().replace('\'', r"'\''")));
    std::fs::create_dir_all(bin).map_err(|error| Error::io(format!("creating {}", bin.display()), error))?;
    let cargo = bin.join("cargo");
    std::fs::write(&cargo, script).map_err(|error| Error::io(format!("writing {}", cargo.display()), error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| Error::io(format!("making {} executable", cargo.display()), error))?;
    }
    Ok(())
}

fn antigravity_sandbox_grants(
    cwd: &Path,
    add_dirs: &[PathBuf],
    git_common_dir: Option<&Path>,
    home: Option<&Path>,
    permissions: Permissions,
    hosts: &[String],
) -> Vec<String> {
    let mut allow = Vec::new();
    let mut push = |grant: String| {
        if !allow.contains(&grant) {
            allow.push(grant);
        }
    };
    let canon = |path: &Path| {
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        std::fs::canonicalize(&abs).unwrap_or(abs)
    };
    if matches!(permissions, Permissions::Workspace | Permissions::Full) {
        push(format!("write_file({})", canon(cwd).display()));
        for dir in add_dirs {
            push(format!("write_file({})", canon(dir).display()));
        }
        if let Some(git_dir) = git_common_dir {
            push(format!("write_file({})", canon(git_dir).display()));
        }
    }
    if let Some(home) = home {
        let gitconfig_local = home.join(".gitconfig.local");
        if permissions == Permissions::Full {
            push(format!("read_file({})", canon(home).display()));
        } else if gitconfig_local.exists() {
            push(format!("read_file({})", canon(&gitconfig_local).display()));
        }
        for cache in [".cargo/registry", ".cargo/git", ".npm/_cacache"] {
            let path = home.join(cache);
            if path.exists() {
                push(format!("write_file({})", canon(&path).display()));
            }
        }
    }
    for host in hosts {
        let host = host.trim();
        if !host.is_empty() {
            push(format!("read_url({host})"));
        }
    }
    allow
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{AgentTable, BUILTIN};
    use crate::registry::SessionRecord;

    #[test]
    fn a_sealed_session_works_in_an_empty_folder_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions/s1");
        let sealed = sealed_dir(&session_dir).unwrap();
        assert_eq!(sealed, session_dir.join("sealed"));
        assert_eq!(sealed_dir(&session_dir).unwrap(), sealed, "the same folder again on resume");
        std::fs::write(sealed.join("CLAUDE.md"), "secret").unwrap();
        let error = sealed_dir(&session_dir).unwrap_err().to_string();
        assert!(error.ends_with("is not empty"), "{error}");
    }

    #[test]
    fn a_reply_gets_a_blank_line_between_messages_and_only_there() {
        type Chunk = (&'static str, Option<&'static str>);
        const TOOL: Chunk = ("<tool>", None);
        let (a, b) = (Some("a"), Some("b"));
        let cases: &[(&[Chunk], &str)] = &[
            (&[("One ", a), ("piece.", a)], "One piece."),
            (&[("One ", a), TOOL, ("piece.", a)], "One piece."),
            (&[("One.", a), ("Two.", b)], "One.\n\nTwo."),
            (&[("One.", a), ("Two.", None)], "One.\n\nTwo."),
            (&[("One.", None), ("Two.", b)], "One.\n\nTwo."),
            (&[("One.", None), TOOL, ("Two ", None), ("more.", None)], "One.\n\nTwo more."),
            (&[("One ", None), ("piece.", None)], "One piece."),
            // Line breaks at the join count, also those in chunks of their own.
            (&[("One.\n\n", a), ("Two.", b)], "One.\n\nTwo."),
            (&[("One.\n", a), ("\nTwo.", b)], "One.\n\nTwo."),
            (&[("One.\n", a), ("Two.", b)], "One.\n\nTwo."),
            (&[("One.", a), ("\n", b), ("\n", b), ("Two.", b)], "One.\n\nTwo."),
            (&[("One.\n\n\n", a), ("Two.", b)], "One.\n\n\nTwo."),
            // An empty chunk adds nothing and hides no new message.
            (&[("One.", a), ("", b)], "One."),
            (&[("One.", a), ("", b), ("Two.", b)], "One.\n\nTwo."),
            (&[("One ", a), ("", b), ("piece.", a)], "One piece."),
            (&[("One.", None), TOOL, ("", None), ("Two.", None)], "One.\n\nTwo."),
            (&[TOOL, ("", None), ("One.", None)], "One."),
        ];
        for (chunks, expected) in cases {
            let mut reply = Reply::default();
            for chunk in *chunks {
                if *chunk == TOOL { reply.tool_since = true } else { reply.push(chunk.0, chunk.1) }
            }
            assert_eq!(reply.text(), *expected, "{chunks:?}");
        }
    }

    #[test]
    fn the_last_completed_output_tool_call_is_the_turns_result() {
        let mut turn = Turn {
            id: 1,
            cancelled: false,
            reply: Reply::default(),
            last_chunk: String::new(),
            ran_tools: false,
            terminal: HashMap::new(),
            output_calls: HashMap::new(),
            output: None,
            future: Box::pin(std::future::pending()),
        };
        let mut send = |update: Value| turn.track_output(&update, "StructuredOutput");
        send(json!({"sessionUpdate": "tool_call", "toolCallId": "a", "title": "StructuredOutput", "rawInput": {}}));
        send(json!({"sessionUpdate": "tool_call_update", "toolCallId": "a", "rawInput": {"n": 1}}));
        send(json!({"sessionUpdate": "tool_call_update", "toolCallId": "a", "status": "completed"}));
        send(json!({"sessionUpdate": "tool_call", "toolCallId": "b", "title": "StructuredOutput", "rawInput": {"n": 2}}));
        send(json!({"sessionUpdate": "tool_call_update", "toolCallId": "b", "status": "failed"}));
        send(json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "Read", "rawInput": {"n": 3}}));
        send(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "completed"}));
        assert_eq!(turn.output, Some(json!({"n": 1})), "a failed call and other tools don't count");
        let mut send = |update: Value| turn.track_output(&update, "StructuredOutput");
        send(json!({"sessionUpdate": "tool_call", "toolCallId": "d", "title": "StructuredOutput", "rawInput": {"n": 4}, "status": "completed"}));
        assert_eq!(turn.output, Some(json!({"n": 4})), "the last completed one wins");
    }

    #[test]
    fn antigravity_sandbox_grants_follow_permissions_and_existing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("wt");
        let add_dir = dir.path().join("extra");
        let git_dir = dir.path().join("repo/.git");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&add_dir).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(home.join(".cargo/registry")).unwrap();
        std::fs::create_dir_all(home.join(".cargo/git")).unwrap();
        std::fs::write(home.join(".gitconfig.local"), "").unwrap();
        let hosts = vec!["index.crates.io".into(), "registry.npmjs.org".into()];
        let c = |p: &Path| std::fs::canonicalize(p).unwrap().display().to_string();

        // Workspace: cwd, add_dirs (deduplicated with git_dir), git_dir, existing caches/gitconfig.local, hosts.
        let ws = antigravity_sandbox_grants(&cwd, &[add_dir.clone(), git_dir.clone()], Some(&git_dir), Some(&home), Permissions::Workspace, &hosts);
        assert_eq!(
            ws,
            vec![
                format!("write_file({})", c(&cwd)),
                format!("write_file({})", c(&add_dir)),
                format!("write_file({})", c(&git_dir)),
                format!("read_file({})", c(&home.join(".gitconfig.local"))),
                format!("write_file({})", c(&home.join(".cargo/registry"))),
                format!("write_file({})", c(&home.join(".cargo/git"))),
                "read_url(index.crates.io)".into(),
                "read_url(registry.npmjs.org)".into(),
            ]
        );

        // Full: workspace grants, but the whole home directory readable instead of only ~/.gitconfig.local (HARN-64).
        let full = antigravity_sandbox_grants(&cwd, std::slice::from_ref(&add_dir), Some(&git_dir), Some(&home), Permissions::Full, &hosts);
        assert_eq!(
            full,
            vec![
                format!("write_file({})", c(&cwd)),
                format!("write_file({})", c(&add_dir)),
                format!("write_file({})", c(&git_dir)),
                format!("read_file({})", c(&home)),
                format!("write_file({})", c(&home.join(".cargo/registry"))),
                format!("write_file({})", c(&home.join(".cargo/git"))),
                "read_url(index.crates.io)".into(),
                "read_url(registry.npmjs.org)".into(),
            ]
        );

        // ReadOnly: omits cwd, add_dirs and git_dir; keeps shared grants and hosts.
        let ro = antigravity_sandbox_grants(&cwd, &[add_dir], Some(&git_dir), Some(&home), Permissions::ReadOnly, &hosts);
        assert_eq!(
            ro,
            vec![
                format!("read_file({})", c(&home.join(".gitconfig.local"))),
                format!("write_file({})", c(&home.join(".cargo/registry"))),
                format!("write_file({})", c(&home.join(".cargo/git"))),
                "read_url(index.crates.io)".into(),
                "read_url(registry.npmjs.org)".into(),
            ]
        );
    }

    #[test]
    fn prepare_antigravity_sandbox_skips_non_sandbox_commands() {
        let dir = tempfile::tempdir().unwrap();
        let table = AgentTable::parse(BUILTIN, None).unwrap();
        let spec = table.get("antigravity").unwrap().clone();
        let session_dir = dir.path().join("state/sessions/s1");
        let mut env = Vec::new();

        // Replay / non-sandbox command keeps args unchanged.
        let ws_profile = Profile { permissions: Permissions::Workspace, ..Profile::default() };
        let ws_start = Start {
            spec,
            record: SessionRecord::new("s1", "antigravity", dir.path(), ws_profile).unwrap(),
            resume: false,
            interrupted: false,
            follow_interrupted: false,
            session_dir: session_dir.clone(),
            registry: crate::registry::Registry::new(dir.path().join("state")),
        };
        let mut replay_args = vec!["replay".into(), "rec.jsonl".into()];
        prepare_antigravity_sandbox(&ws_start, &mut replay_args, &mut env).unwrap();
        assert_eq!(replay_args, ["replay", "rec.jsonl"]);
        assert!(!session_dir.exists());

        // Workspace with --sandbox writes default-cli-project.json and appends --gemini-dir and --app-data-dir.
        let mut ws_args = vec!["acp".into(), "--sandbox".into()];
        let mut ws_env = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
        prepare_antigravity_sandbox(&ws_start, &mut ws_args, &mut ws_env).unwrap();
        assert_eq!(ws_args, ["acp", "--sandbox", "--gemini-dir", &session_dir.join("gemini").to_string_lossy(), "--app-data-dir", "antigravity-cli"]);
        assert!(session_dir.join("gemini/config/projects/default-cli-project.json").exists());
        if cfg!(unix) {
            // The cargo shim's directory goes first on the PATH the agent inherits; a PATH set by the profile stays after it.
            assert_eq!(ws_env.last().unwrap(), &("PATH".to_string(), format!("{}:/usr/bin:/bin", session_dir.join("bin").display())));
            assert!(session_dir.join("bin/cargo").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_shim_sets_cainfo_from_ssl_cert_file_and_runs_the_next_cargo() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("shim dir's bin");
        let real_dir = dir.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("cargo");
        std::fs::write(&real, "#!/bin/sh\necho \"cainfo=$CARGO_HTTP_CAINFO path=$PATH args=$*\"\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_cargo_shim(&shim_dir).unwrap();
        let path = format!("{}:{}:/usr/bin:/bin", shim_dir.display(), real_dir.display());
        let run = |cainfo: Option<&str>| {
            let mut command = std::process::Command::new(shim_dir.join("cargo"));
            command.args(["search", "serde"]).env("PATH", &path).env("SSL_CERT_FILE", "/tmp/exebox-cert-1.crt").env_remove("CARGO_HTTP_CAINFO");
            if let Some(cainfo) = cainfo {
                command.env("CARGO_HTTP_CAINFO", cainfo);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap()
        };
        let expected_path = format!("{}:/usr/bin:/bin", real_dir.display());
        assert_eq!(run(None), format!("cainfo=/tmp/exebox-cert-1.crt path={expected_path} args=search serde\n"));
        // A CARGO_HTTP_CAINFO already set wins over the proxy's SSL_CERT_FILE.
        assert_eq!(run(Some("/etc/own.pem")), format!("cainfo=/etc/own.pem path={expected_path} args=search serde\n"));
    }

    /// A temporary directory with the cargo shim in `bin` and a `real/cargo` that prints its PATH.
    #[cfg(unix)]
    fn shim_with_real_cargo() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("bin");
        let real_dir = dir.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("cargo");
        std::fs::write(&real, "#!/bin/sh\necho \"path=$PATH\"\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_cargo_shim(&shim_dir).unwrap();
        (dir, shim_dir, real_dir)
    }

    /// The shim ends within 10 s, having run the real cargo with its own directory left out of PATH.
    #[cfg(unix)]
    fn assert_shim_ran_real_cargo(mut child: std::process::Child, real_dir: &std::path::Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                panic!("the cargo shim still runs after 10 s: it re-runs itself");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(String::from_utf8(output.stdout).unwrap(), format!("path={}:/usr/bin:/bin\n", real_dir.display()));
    }

    /// HARN-47: with its directory in PATH under other spellings, the shim re-ran itself forever.
    #[cfg(unix)]
    #[test]
    fn cargo_shim_skips_every_spelling_of_its_own_dir() {
        let (dir, shim_dir, real_dir) = shim_with_real_cargo();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        let shim = shim_dir.display();
        let path = format!("{shim}:{shim}/:{shim}//:{}/bin:{}:/usr/bin:/bin", link.display(), real_dir.display());
        let child = std::process::Command::new(shim_dir.join("cargo"))
            .env("PATH", &path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert_shim_ran_real_cargo(child, &real_dir);
    }

    /// HARN-53: with `CDPATH` set, `cd -P bin` looked only under CDPATH, so a relative entry naming the shim's dir
    /// stayed in PATH and the shim re-ran itself forever.
    #[cfg(unix)]
    #[test]
    fn cargo_shim_skips_a_relative_entry_with_cdpath_set() {
        let (dir, shim_dir, real_dir) = shim_with_real_cargo();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let path = format!("bin:{}:/usr/bin:/bin", real_dir.display());
        let child = std::process::Command::new(shim_dir.join("cargo"))
            .current_dir(dir.path())
            .env("PATH", &path)
            .env("CDPATH", &elsewhere)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert_shim_ran_real_cargo(child, &real_dir);
    }
}
