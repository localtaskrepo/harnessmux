//! A session's owner: holds the agent connection, queues prompts, writes the event log and serves the socket.
//!
//! The process that starts or resumes a session owns it (lotar's process for lotar's jobs, `harnessmux serve` for the
//! CLI). Other processes reach it through [`crate::ipc`].

use std::collections::{HashSet, VecDeque};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::acp_map::ConfigOption;
use crate::agents::{AgentKind, AgentSpec, AgentTable};
use crate::backend::{self, Command, Report, Reporter};
use crate::error::{Error, Result, note_err};
use crate::event::{self, Event, EventBody, Failure, FailureKind, StopReason, Usage};
use crate::ipc::{self, Reply, Request};
use crate::profile::Profile;
use crate::registry::{Registry, SessionRecord, SessionState, name_taken};

/// What a new session starts with.
#[derive(Debug, Clone)]
pub struct StartOptions {
    /// Defaults to `<agent>-<date>-<time>`, with `-2`, `-3`, … when a session has that name.
    pub name: Option<String>,
    pub agent: String,
    pub cwd: PathBuf,
    pub profile: Profile,
    /// Close the agent after this long without a turn; the session stays resumable. None keeps it open.
    pub idle_ttl: Option<Duration>,
}

/// A session's state as `status` reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub name: String,
    pub agent: String,
    pub state: SessionState,
    /// The agent isn't ready yet; prompts wait for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub starting: bool,
    /// The agent stops after its idle time; the next prompt resumes the session with a new owner.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopping: bool,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// The running turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    pub queued: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ConfigOption>,
    pub events: PathBuf,
}

enum Ask {
    Send(String, oneshot::Sender<Result<u64>>),
    /// [`Request::First`].
    First(String, oneshot::Sender<Result<u64>>),
    Cancel(oneshot::Sender<Result<()>>),
    Answer(String, String, oneshot::Sender<Result<()>>),
    Set(String, String, oneshot::Sender<Result<()>>),
    Status(oneshot::Sender<Status>),
    Close(oneshot::Sender<Result<()>>),
}

/// A session owned by this process. Dropping it leaves the owner running until [`Session::close`], the idle TTL or
/// the end of the process.
#[derive(Debug, Clone)]
pub struct Session {
    name: String,
    asks: mpsc::UnboundedSender<Ask>,
    events: broadcast::Sender<Event>,
    finished: tokio::sync::watch::Receiver<bool>,
}

/// Aborts the task when dropped, until [`AbortOnDrop::disarm`].
struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn handle(&mut self) -> &mut tokio::task::JoinHandle<T> {
        self.0.as_mut().expect("armed until disarm")
    }

    /// Aborts the task and waits for its end: dropping the driver kills the agent. A driver that doesn't stop in time
    /// ends with this process.
    async fn stop(&mut self) {
        self.handle().abort();
        let _ = tokio::time::timeout(STOP_WAIT, self.handle()).await;
    }

    fn disarm(mut self) -> tokio::task::JoinHandle<T> {
        self.0.take().expect("armed until disarm")
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

/// Until disarmed, undoes what an owner that never got its agent ready leaves behind when it returns early or the
/// caller drops its future: the socket file, and the record's `owner_pid` while it still names this process (HARN-72).
struct OwnGuard {
    registry: Registry,
    name: String,
    armed: bool,
}

impl Drop for OwnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.registry.remove_own_socket(&self.name);
        if let Ok(mut record) = self.registry.load(&self.name)
            && record.owner_pid == Some(std::process::id())
        {
            record.owner_pid = None;
            let _ = self.registry.save(&record);
        }
    }
}

fn check_directory(what: &str, dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let problem = if dir.exists() { "is not a directory" } else { "does not exist" };
    Err(Error::Invalid(format!("{what} {} {problem}", dir.display())))
}

/// `dir` resolved against this process's directory, if it is a directory.
fn absolute_directory(what: &str, dir: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(dir).map_err(|error| Error::io(format!("{what} {}", dir.display()), error))?;
    check_directory(what, &absolute)?;
    Ok(absolute)
}

/// Refuses a resume that can't work, before an owner or agent starts; the session stays as it is.
pub(crate) fn check_resume(spec: &AgentSpec, record: &SessionRecord) -> Result<()> {
    record.profile.check_resume()?;
    // A T3 Code thread runs in its server, in a checkout of its own choice. Without one the directory says where the new
    // thread runs: a worktree that is gone would put it in the main checkout.
    if spec.kind == AgentKind::T3 && record.agent_session.is_some() {
        return Ok(());
    }
    check_directory("working directory", &record.cwd)
}

impl Session {
    /// Starts a new session.
    pub async fn start(registry: Registry, table: &AgentTable, options: StartOptions) -> Result<Self> {
        let record = Self::prepare(&registry, table, &options)?;
        Self::own(registry, table, record, false, false, options.idle_ttl, None).await
    }

    /// Registers a new session without starting it; [`Session::open`] with `resume: false` starts it (the CLI does
    /// that in a `harnessmux serve` process).
    pub fn prepare(registry: &Registry, table: &AgentTable, options: &StartOptions) -> Result<SessionRecord> {
        let spec = table.get(&options.agent)?;
        spec.check_permissions(options.profile.permissions)?;
        spec.check_bans(&options.profile)?;
        options.profile.check_sealed()?;
        options.profile.check_rules()?;
        spec.check_output_schema(options.profile.output_schema.as_ref())?;
        let name = options.name.clone().unwrap_or_else(|| default_name(&options.agent));
        let cwd = absolute_directory("working directory", &options.cwd)?;
        let mut profile = options.profile.clone();
        for dir in &mut profile.add_dirs {
            *dir = absolute_directory("extra directory (--add-dir)", dir)?;
        }
        let mut record = SessionRecord::new(&name, &spec.name, &cwd, profile)?;
        // Whole seconds, rounded up: 0 means never.
        record.idle_ttl = Some(options.idle_ttl.map_or(0, |ttl| ttl.as_millis().div_ceil(1000).max(1) as u64));
        registry.claim(&mut record, options.name.is_some())?;
        Ok(record)
    }

    /// Takes over a session no process owns: the agent resumes it (`session/resume`, else `session/load`).
    pub async fn resume(registry: Registry, table: &AgentTable, name: &str, idle_ttl: Option<Duration>) -> Result<Self> {
        Self::open(registry, table, name, true, idle_ttl).await
    }

    /// [`Session::resume`], except that a t3 session whose owner stopped during a turn doesn't send its first prompt:
    /// that turn follows the thread's run to its end and answers with that run's reply, as 0.6.1 did (HARN-93). Other
    /// agents resume as with [`Session::resume`].
    pub async fn resume_following(registry: Registry, table: &AgentTable, name: &str, idle_ttl: Option<Duration>) -> Result<Self> {
        let record = Self::load_open(&registry, name)?;
        Self::own(registry, table, record, true, true, idle_ttl, None).await
    }

    /// Owns a registered session: a prepared one (`resume: false`) or one to resume.
    pub async fn open(registry: Registry, table: &AgentTable, name: &str, resume: bool, idle_ttl: Option<Duration>) -> Result<Self> {
        let record = Self::load_open(&registry, name)?;
        Self::own(registry, table, record, resume, false, idle_ttl, None).await
    }

    /// What `harnessmux serve` runs: [`Session::open`], or with `follow` [`Session::resume_following`], but a start that
    /// takes longer than 5 minutes fails. It stops the agent, no prompt runs, and a resumed session stays resumable. The
    /// owner does this itself, as the process that started it may be gone by then (HARN-164).
    pub async fn serve(registry: Registry, table: &AgentTable, name: &str, resume: bool, follow: bool, idle_ttl: Option<Duration>) -> Result<Self> {
        let record = Self::load_open(&registry, name)?;
        Self::own(registry, table, record, resume, follow, idle_ttl, Some(crate::client::start_limit())).await
    }

    fn load_open(registry: &Registry, name: &str) -> Result<SessionRecord> {
        let record = registry.load(name)?;
        if record.state == SessionState::Ended {
            return Err(Error::Invalid(format!("session {name} was closed; start a new one with `harnessmux run`")));
        }
        Ok(record)
    }

    async fn own(
        registry: Registry,
        table: &AgentTable,
        mut record: SessionRecord,
        resume: bool,
        follow_interrupted: bool,
        idle_ttl: Option<Duration>,
        start_limit: Option<Duration>,
    ) -> Result<Self> {
        let give_up = start_limit.map(|limit| (limit, tokio::time::Instant::now() + limit));
        let spec = table.get(&record.agent)?.clone();
        spec.check_permissions(record.profile.permissions)?;
        spec.check_bans(&record.profile)?;
        record.profile.check_sealed()?;
        if resume {
            check_resume(&spec, &record)?;
        }
        let mut listener = ipc::listen(&registry, &record.name).await?;
        // Declared after the listener, so it drops first: the socket file goes before the listener lets go of it.
        let mut guard = OwnGuard { registry: registry.clone(), name: record.name.clone(), armed: true };
        // Read again now that no other process can own it: by now the session may have changed, been closed, or its name
        // gone to another one, whose record this must not replace.
        let start_lock = registry.start_lock()?;
        let current = Self::load_open(&registry, &record.name)?;
        if !current.same_session(&record) {
            return Err(name_taken(&record.name));
        }
        record = current;
        let interrupted = resume && matches!(record.state, SessionState::Running | SessionState::Waiting);
        let mut log = EventLog::open(&registry, &record)?;
        // While a turn waits for an earlier turn's run, its own prompt isn't sent: there is no run of its own to follow.
        let follow = interrupted && follow_interrupted && spec.kind == AgentKind::T3 && !record.agent_run_open;
        let following = log.recover(&mut record, follow)?;
        // A turn kept open for following leaves the record running, which tells the next owner the same.
        record.agent_run_open |= interrupted && !follow && spec.kind == AgentKind::T3 && record.agent_session.is_some();
        record.owner_pid = Some(std::process::id());
        record.state = if following.is_some() { SessionState::Running } else { SessionState::Idle };
        registry.save(&record)?;
        drop(start_lock);

        let (asks_tx, mut asks_rx) = mpsc::unbounded_channel();
        let (events_tx, _) = broadcast::channel(1024);
        let (finished_tx, finished_rx) = tokio::sync::watch::channel(false);
        let session = Self { name: record.name.clone(), asks: asks_tx.clone(), events: events_tx.clone(), finished: finished_rx };

        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (report_tx, mut report_rx) = mpsc::unbounded_channel();
        let start = backend::Start {
            spec,
            record: record.clone(),
            resume,
            interrupted,
            follow_interrupted: follow,
            session_dir: registry.session_dir(&record.name),
            registry: registry.clone(),
        };
        // Aborted if the caller drops this future before the agent is ready: dropping the driver ends the agent.
        let mut driver = AbortOnDrop(Some(tokio::spawn(backend::run(start, command_rx, Reporter::new(report_tx)))));

        let mut owner = Owner {
            log,
            registry,
            record,
            events: events_tx,
            commands: command_tx,
            following,
            starting: true,
            held: Vec::new(),
            running: None,
            queue: VecDeque::new(),
            waiting: 0,
            options: Vec::new(),
            idle_ttl,
            stopping: false,
            closing: Vec::new(),
        };
        // Until the agent runs with the profile applied, requests are answered but no prompt is passed on; a start error
        // goes to the caller.
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Some(report) = report_rx.recv() => {
                    if matches!(report, Report::Ready) {
                        break;
                    }
                    owner.on_report(report);
                }
                Some(ask) = asks_rx.recv() => {
                    owner.on_ask(ask);
                    if owner.closing.is_empty() {
                        continue;
                    }
                    driver.stop().await;
                    while let Ok(report) = report_rx.try_recv() {
                        owner.on_report(report);
                    }
                    let error = closed_while_starting(&owner.record.name);
                    owner.finish(&Err(error.to_string()));
                    answered(owner, clients).await;
                    return Err(error);
                }
                stream = listener.next_client() => {
                    let asks = asks_tx.clone();
                    clients.spawn(ipc::serve_one(stream, move |request| answer(asks, request)));
                }
                result = driver.handle() => {
                    while let Ok(report) = report_rx.try_recv() {
                        owner.on_report(report);
                    }
                    let error = match result {
                        Ok(Ok(())) => Error::Agent(format!("{} stopped before the session started", owner.record.agent)),
                        Ok(Err(error)) => error,
                        Err(error) => Error::Agent(format!("the driver stopped: {error}")),
                    };
                    owner.start_failed(&error);
                    answered(owner, clients).await;
                    return Err(error);
                }
                Some(limit) = passed(give_up) => {
                    driver.stop().await;
                    while let Ok(report) = report_rx.try_recv() {
                        owner.on_report(report);
                    }
                    let error = not_ready_in_time(&owner.record.name, limit);
                    owner.start_failed(&error);
                    answered(owner, clients).await;
                    return Err(error);
                }
            }
        }
        let driver = driver.disarm();
        guard.armed = false;
        owner.ready();
        let server_asks = asks_tx;
        let (stop, mut stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let serve = |stream| {
                let asks = server_asks.clone();
                ipc::serve_one(stream, move |request| answer(asks, request))
            };
            loop {
                tokio::select! {
                    stream = listener.next_client() => drop(clients.spawn(serve(stream))),
                    Some(_) = clients.join_next() => {}
                    _ = &mut stopped => break,
                }
            }
            // Who connected before the socket went is told that nothing was done, so it can ask the next owner.
            listener.last_clients(LAST_CLIENTS_WAIT, |stream| drop(clients.spawn(serve(stream)))).await;
            all_answered(clients).await;
        });
        tokio::spawn(async move {
            owner.run(asks_rx, report_rx, driver).await;
            drop(stop);
            let _ = server.await;
            let _ = finished_tx.send(true);
        });
        Ok(session)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    async fn ask<T>(&self, make: impl FnOnce(oneshot::Sender<T>) -> Ask) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.asks.send(make(tx)).map_err(|_| Error::Invalid(format!("session {} has ended", self.name)))?;
        rx.await.map_err(|_| Error::Invalid(format!("session {} has ended", self.name)))
    }

    /// Queues a prompt; returns its turn number.
    pub async fn send(&self, prompt: impl Into<String>) -> Result<u64> {
        let prompt = prompt.into();
        self.ask(|tx| Ask::Send(prompt, tx)).await?
    }

    pub async fn cancel(&self) -> Result<()> {
        self.ask(Ask::Cancel).await?
    }

    /// Answers a permission request (`permission.requested`) with one of its option ids.
    pub async fn answer(&self, request: impl Into<String>, option: impl Into<String>) -> Result<()> {
        let (request, option) = (request.into(), option.into());
        self.ask(|tx| Ask::Answer(request, option, tx)).await?
    }

    /// Sets one of the agent's config options (`capabilities` lists them). The record keeps the value: a resume applies
    /// it instead of the profile's.
    pub async fn set(&self, option: impl Into<String>, value: impl Into<String>) -> Result<()> {
        let (option, value) = (option.into(), value.into());
        self.ask(|tx| Ask::Set(option, value, tx)).await?
    }

    pub async fn status(&self) -> Result<Status> {
        self.ask(Ask::Status).await
    }

    /// Ends the session for good: the agent stops, `send` and `resume` refuse it.
    pub async fn close(&self) -> Result<()> {
        self.ask(Ask::Close).await??;
        self.wait_finished().await;
        Ok(())
    }

    /// Events from now on. The log file has them all ([`crate::follow`]).
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Waits until the owner has stopped (closed, idle TTL, or the agent went away).
    pub async fn wait_finished(&self) {
        let mut finished = self.finished.clone();
        let _ = finished.wait_for(|done| *done).await;
    }
}

fn default_name(agent: &str) -> String {
    let ts = event::now();
    // 2026-11-13T22:45:12.815Z -> 20261113-224512
    let digits: String = ts.chars().take(19).filter(char::is_ascii_digit).collect();
    format!("{agent}-{}-{}", &digits[..8.min(digits.len())], &digits[8.min(digits.len())..])
}

async fn answer(asks: mpsc::UnboundedSender<Ask>, request: Request) -> Reply {
    respond(&asks, request).await.unwrap_or_else(Reply::stopping)
}

/// `None` when the owner dropped the request, as one that is stopping does.
async fn respond(asks: &mpsc::UnboundedSender<Ask>, request: Request) -> Option<Reply> {
    async fn ask<T>(asks: &mpsc::UnboundedSender<Ask>, make: impl FnOnce(oneshot::Sender<T>) -> Ask) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        asks.send(make(tx)).ok()?;
        rx.await.ok()
    }
    Some(match request {
        Request::Send { prompt } => Reply::from_result(ask(asks, |tx| Ask::Send(prompt, tx)).await?, |reply, turn| reply.turn = Some(turn)),
        Request::First { prompt } => Reply::from_result(ask(asks, |tx| Ask::First(prompt, tx)).await?, |reply, turn| reply.turn = Some(turn)),
        Request::Cancel => Reply::from_result(ask(asks, Ask::Cancel).await?, |_, ()| {}),
        Request::Answer { request, option } => Reply::from_result(ask(asks, |tx| Ask::Answer(request, option, tx)).await?, |_, ()| {}),
        Request::Set { option, value } => Reply::from_result(ask(asks, |tx| Ask::Set(option, value, tx)).await?, |_, ()| {}),
        Request::Status => Reply::from_result(Ok(ask(asks, Ask::Status).await?), |reply, status| reply.status = Some(status)),
        Request::Close => Reply::from_result(ask(asks, Ask::Close).await?, |_, ()| {}),
    })
}

/// How long a close, or giving up a start, waits for a driver that still starts to stop.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// How long prompts held during a start wait after it for the starter's own, when that isn't queued yet: a program that
/// starts a session itself sends it right after [`Session::start`].
const FIRST_PROMPT_WAIT: Duration = Duration::from_secs(1);

pub(crate) fn closed_while_starting(name: &str) -> Error {
    Error::Invalid(format!("session {name} was closed while its agent started"))
}

pub(crate) fn not_ready_in_time(name: &str, limit: Duration) -> Error {
    Error::Agent(format!("the agent of {name} was not ready within {} s", limit.as_secs()))
}

/// Waits until the start's deadline and returns its limit; without one, returns at once.
async fn passed(give_up: Option<(Duration, tokio::time::Instant)>) -> Option<Duration> {
    let (limit, deadline) = give_up?;
    tokio::time::sleep_until(deadline).await;
    Some(limit)
}

/// How long a stopped owner looks for clients that connected before its socket went.
const LAST_CLIENTS_WAIT: Duration = Duration::from_millis(50);

/// Drops an owner whose start failed once the clients it still holds have their answer.
async fn answered(owner: Owner, clients: tokio::task::JoinSet<()>) {
    drop(owner);
    all_answered(clients).await;
}

/// Waits a moment for the clients' answers: this process may exit next.
async fn all_answered(mut clients: tokio::task::JoinSet<()>) {
    let _ = tokio::time::timeout(Duration::from_secs(1), async { while clients.join_next().await.is_some() {} }).await;
}

/// Why a turn failed that was running when its owner was killed.
const OWNER_STOPPED: &str = "the session owner stopped before the turn ended";

/// The session's append-only JSONL log.
pub(crate) struct EventLog {
    file: std::fs::File,
    path: PathBuf,
    /// The log may end mid-line: not looked at yet, or the last write failed (a full disk).
    unsure: bool,
}

impl EventLog {
    pub(crate) fn open(registry: &Registry, record: &SessionRecord) -> Result<Self> {
        let path = registry.events_path(&record.name);
        let file = crate::registry::private_file()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(|error| Error::io(format!("opening {}", path.display()), error))?;
        Ok(Self { file, path, unsure: true })
    }

    /// A killed owner can leave the log ahead of the record, or accept a prompt before the driver logs its start.
    /// With `follow`, the interrupted T3 turn stays open and is returned: the first send takes its number once the driver
    /// has a thread to follow, else [`Report::NothingToFollow`] ends it.
    pub(crate) fn recover(&mut self, record: &mut SessionRecord, follow: bool) -> Result<Option<u64>> {
        let log = std::fs::read(&self.path).map_err(|error| Error::io(format!("reading {}", self.path.display()), error))?;
        let mut ended = HashSet::new();
        let mut queued = HashSet::new();
        for line in log.split(|byte| *byte == b'\n') {
            // The final line may be complete except for its newline, or cut anywhere.
            let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else { continue };
            record.events = record.events.max(event["seq"].as_u64().unwrap_or_default());
            let Some(turn) = event["turn"].as_u64() else { continue };
            record.turns = record.turns.max(turn);
            match event["type"].as_str() {
                Some("turn.finished" | "turn.failed") => {
                    ended.insert(turn);
                }
                Some("notice") if event["text"].as_str().is_some_and(|s| s.starts_with("queued behind turn ")) => {
                    queued.insert(turn);
                }
                Some("turn.started") => {
                    queued.remove(&turn);
                }
                _ => {}
            }
        }
        let unfinished = || (1..=record.turns).filter(|turn| !ended.contains(turn));
        let following = if follow { unfinished().rev().find(|turn| !queued.contains(turn)) } else { None };
        for turn in unfinished() {
            if Some(turn) == following {
                continue;
            }
            let error = if queued.contains(&turn) { "the session owner stopped; the queued prompt never ran" } else { OWNER_STOPPED };
            self.append(&record.next_event(Some(turn), Failure::new(error, FailureKind::Transport).into(), None))?;
        }
        Ok(following)
    }

    pub(crate) fn append(&mut self, event: &Event) -> Result<()> {
        let mut line = serde_json::to_string(event).map_err(|error| Error::Invalid(error.to_string()))? + "\n";
        self.write(&mut line).map_err(|error| Error::io(format!("writing {}", self.path.display()), error))
    }

    /// Writes `line` on a line of its own, also after one that was cut short.
    fn write(&mut self, line: &mut String) -> std::io::Result<()> {
        if self.unsure && self.ends_mid_line()? {
            line.insert(0, '\n');
        }
        self.unsure = true;
        self.file.write_all(line.as_bytes())?;
        self.unsure = false;
        Ok(())
    }

    fn ends_mid_line(&mut self) -> std::io::Result<bool> {
        if self.file.metadata()?.len() == 0 {
            return Ok(false);
        }
        let mut last = [0];
        self.file.seek(SeekFrom::End(-1))?;
        self.file.read_exact(&mut last)?;
        Ok(last != *b"\n")
    }
}

struct Owner {
    registry: Registry,
    record: SessionRecord,
    log: EventLog,
    events: broadcast::Sender<Event>,
    commands: mpsc::UnboundedSender<Command>,
    /// The interrupted turn a following resume keeps open for the first send.
    following: Option<u64>,
    /// The agent isn't ready: prompts wait in `queue` and `held`.
    starting: bool,
    /// Prompts of other processes that arrived during the start; they get their turns behind the starter's.
    held: Vec<(String, oneshot::Sender<Result<u64>>)>,
    running: Option<u64>,
    queue: VecDeque<(u64, String)>,
    /// Open permission requests.
    waiting: usize,
    options: Vec<ConfigOption>,
    idle_ttl: Option<Duration>,
    /// The idle TTL fired: the agent stops, so new prompts and option changes are dropped unanswered.
    stopping: bool,
    closing: Vec<oneshot::Sender<Result<()>>>,
}

impl Owner {
    async fn run(
        mut self,
        mut asks: mpsc::UnboundedReceiver<Ask>,
        mut reports: mpsc::UnboundedReceiver<Report>,
        mut driver: tokio::task::JoinHandle<Result<()>>,
    ) {
        let far = Duration::from_secs(365 * 24 * 3600);
        // The idle time counts from here: the last ask or report, but not a status request, which callers poll.
        let mut last_active = Instant::now();
        let release = last_active + FIRST_PROMPT_WAIT;
        let outcome: std::result::Result<(), String> = loop {
            if !self.held.is_empty() && (self.running.is_some() || Instant::now() >= release) {
                self.release_held();
            }
            let idle = self.held.is_empty() && self.running.is_none() && self.queue.is_empty() && self.waiting == 0 && self.closing.is_empty();
            let ttl = self.idle_ttl.filter(|_| idle).unwrap_or(far);
            tokio::select! {
                Some(ask) = asks.recv() => {
                    if !matches!(ask, Ask::Status(_)) {
                        last_active = Instant::now();
                    }
                    self.on_ask(ask);
                }
                Some(report) = reports.recv() => {
                    last_active = Instant::now();
                    self.on_report(report);
                }
                result = &mut driver => {
                    // Reports sent before the driver ended come first.
                    while let Ok(report) = reports.try_recv() {
                        self.on_report(report);
                    }
                    break match result {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(error) => Err(format!("the driver stopped: {error}")),
                    };
                }
                () = tokio::time::sleep_until(release.into()), if !self.held.is_empty() => {}
                () = tokio::time::sleep(ttl.saturating_sub(last_active.elapsed())), if self.idle_ttl.is_some() && idle => {
                    let _ = self.commands.send(Command::Close);
                    self.emit(None, EventBody::Notice { text: format!("idle for {}s; the agent stops and the session stays resumable", ttl.as_secs()) }, None);
                    self.idle_ttl = None;
                    self.stopping = true;
                }
            }
        };
        self.finish(&outcome);
    }

    /// The agent is ready: the prompts queued during its start run.
    fn ready(&mut self) {
        self.starting = false;
        if !self.queue.is_empty() {
            self.next_turn();
        }
    }

    /// Gives the prompts held during the start their turns, but not those whose sender has given up.
    fn release_held(&mut self) {
        for (text, reply) in std::mem::take(&mut self.held) {
            if !reply.is_closed() {
                self.on_ask(Ask::Send(text, reply));
            }
        }
    }

    /// Ends the session as [`Owner::finish`] does, but a turn to follow stays open, and the record running, for the next
    /// resume: its thread may still run.
    fn start_failed(&mut self, error: &Error) {
        if self.following.is_none() {
            self.finish(&Err(error.to_string()));
        } else {
            self.record.owner_pid = None;
            self.save();
        }
    }

    /// Ends every open turn and the session, in the log and the record, and answers who asked to close it.
    fn finish(&mut self, outcome: &std::result::Result<(), String>) {
        let closed = !self.closing.is_empty();
        for (_, reply) in self.held.drain(..) {
            let _ = reply.send(Err(Error::Invalid(format!("session {} has ended", self.record.name))));
        }
        // Every accepted turn ends before the session does. A close wins over the error of an agent it cut off.
        let failure = match (outcome, closed) {
            (_, true) => Failure::new("the session was closed before the turn ended", FailureKind::Other),
            (Err(error), false) => Failure::new(error.clone(), FailureKind::Transport),
            (Ok(()), false) => Failure::new("the agent stopped before the turn ended", FailureKind::Transport),
        };
        // Nobody followed the interrupted turn's run.
        self.record.agent_run_open |= self.following.is_some() && self.record.agent_session.is_some();
        let unended: Vec<u64> = self.running.take().into_iter().chain(self.following.take()).chain(self.queue.drain(..).map(|(turn, _)| turn)).collect();
        for turn in unended {
            self.emit(Some(turn), failure.clone().into(), None);
        }
        let reason = match (outcome, closed) {
            (_, true) => "closed".to_string(),
            (Ok(()), false) => "idle".to_string(),
            (Err(error), false) => error.clone(),
        };
        self.emit(None, EventBody::SessionEnded { reason }, None);
        self.record.state = if closed { SessionState::Ended } else { SessionState::Idle };
        self.record.owner_pid = None;
        self.save();
        self.registry.remove_own_socket(&self.record.name);
        for reply in self.closing.drain(..) {
            let _ = reply.send(Ok(()));
        }
    }

    fn save(&self) {
        if let Err(error) = self.registry.save(&self.record) {
            note_err(format_args!("harnessmux: {error}"));
        }
    }

    fn emit(&mut self, turn: Option<u64>, body: EventBody, raw: Option<serde_json::Value>) {
        let event = self.record.next_event(turn, body, raw);
        self.publish(event);
    }

    fn publish(&mut self, event: Event) {
        if let Err(error) = self.log.append(&event) {
            note_err(format_args!("harnessmux: {error}"));
        }
        let _ = self.events.send(event);
    }

    fn set_state(&mut self) {
        let state = if self.waiting > 0 {
            SessionState::Waiting
        } else if self.running.is_some() {
            SessionState::Running
        } else {
            SessionState::Idle
        };
        if state != self.record.state {
            self.record.state = state;
        }
        self.record.last_used = event::now();
        self.save();
    }

    fn next_turn(&mut self) {
        if self.starting || self.running.is_some() || !self.closing.is_empty() {
            return;
        }
        if let Some((turn, text)) = self.queue.pop_front() {
            self.running = Some(turn);
            let _ = self.commands.send(Command::Prompt { turn, text });
        }
        self.set_state();
    }

    /// Ends every queued turn as cancelled: each was told its turn number, and a caller may wait for its end.
    fn drop_queue(&mut self, why: &str) {
        for (turn, _) in std::mem::take(&mut self.queue) {
            self.emit(Some(turn), EventBody::Notice { text: why.into() }, None);
            self.emit(Some(turn), EventBody::TurnFinished { stop_reason: StopReason::Cancelled, usage: Usage::default() }, None);
        }
    }

    fn status(&self) -> Status {
        Status {
            name: self.record.name.clone(),
            agent: self.record.agent.clone(),
            state: self.record.state,
            starting: self.starting,
            stopping: self.stopping,
            cwd: self.record.cwd.clone(),
            project: self.record.project.clone(),
            agent_session: self.record.agent_session.clone(),
            adapter: self.record.adapter.clone(),
            turn: self.running,
            queued: self.queue.len(),
            owner_pid: self.record.owner_pid,
            options: self.options.clone(),
            events: self.registry.events_path(&self.record.name),
        }
    }

    fn on_ask(&mut self, ask: Ask) {
        let closed = || Err(Error::Invalid("the session is closing".into()));
        match ask {
            Ask::Send(text, reply) if self.starting => self.held.push((text, reply)),
            Ask::Send(text, reply) | Ask::First(text, reply) => {
                if !self.closing.is_empty() {
                    let _ = reply.send(closed());
                    return;
                }
                if self.stopping {
                    return;
                }
                let turn = self.following.take().unwrap_or_else(|| {
                    self.record.turns += 1;
                    self.record.turns
                });
                if let Some(running) = self.running {
                    self.emit(Some(turn), EventBody::Notice { text: format!("queued behind turn {running}") }, None);
                }
                self.queue.push_back((turn, text));
                self.next_turn();
                if self.running != Some(turn) {
                    self.save();
                }
                // Once the record counts the turn: a caller's next step may be to wait for the latest one.
                let _ = reply.send(Ok(turn));
            }
            Ask::Cancel(reply) => {
                self.drop_queue("cancelled before it ran");
                // Held prompts have no turn yet: their senders get an error instead of a cancelled turn.
                for (_, reply) in self.held.drain(..) {
                    let _ = reply.send(Err(Error::Invalid("the prompt was cancelled before it ran".into())));
                }
                let _ = self.commands.send(Command::Cancel);
                let _ = reply.send(Ok(()));
            }
            Ask::Answer(request, option, reply) => {
                let _ = self.commands.send(Command::Answer { request, option, reply });
            }
            Ask::Set(..) if self.stopping => {}
            Ask::Set(option, value, reply) => {
                let _ = self.commands.send(Command::Set { option, value, reply });
            }
            Ask::Status(reply) => {
                let _ = reply.send(self.status());
            }
            Ask::Close(reply) => {
                self.drop_queue("the session closed before it ran");
                if self.running.is_some() {
                    let _ = self.commands.send(Command::Cancel);
                }
                let _ = self.commands.send(Command::Close);
                self.closing.push(reply);
            }
        }
    }

    fn on_report(&mut self, report: Report) {
        match report {
            Report::Options(options) => self.options = options,
            Report::Set { option, value, reply } => {
                self.record.set_options.insert(option, value);
                let _ = reply.send(self.registry.save(&self.record));
            }
            Report::Ready => {}
            Report::NothingToFollow => {
                if let Some(turn) = self.following.take() {
                    self.emit(Some(turn), Failure::new(OWNER_STOPPED, FailureKind::Transport).into(), None);
                    self.set_state();
                }
            }
            Report::AgentSessionAsked { since, saved } => {
                self.record.agent_session_asked = Some(since);
                self.record.agent_session_refused = false;
                self.save();
                let _ = saved.send(());
            }
            Report::AgentSessionRefused => {
                self.record.agent_session_refused = true;
                self.save();
            }
            Report::NoAgentSession => {
                self.record.agent_session_asked = None;
                self.record.agent_session_refused = false;
                self.save();
            }
            Report::AgentRunOpen(open) => {
                self.record.agent_run_open = open;
                self.save();
            }
            Report::AgentSession { id, adapter } => {
                self.record.agent_session = Some(id);
                self.record.agent_session_asked = None;
                self.record.agent_session_refused = false;
                if adapter.is_some() {
                    self.record.adapter = adapter;
                }
                self.save();
            }
            Report::Event { turn, body, raw } => {
                let body = *body;
                match &body {
                    EventBody::PermissionRequested { .. } => self.waiting += 1,
                    EventBody::PermissionAnswered { .. } => self.waiting = self.waiting.saturating_sub(1),
                    _ => {}
                }
                let ends = body.ends_turn();
                let changes_state = ends || matches!(body, EventBody::PermissionRequested { .. } | EventBody::PermissionAnswered { .. });
                let event = self.record.next_event(turn, body, raw);
                // The record first: who reads the event may look at the session's state next.
                if ends && turn.is_some() && turn == self.running {
                    self.running = None;
                    self.next_turn();
                } else if changes_state {
                    self.set_state();
                }
                self.publish(event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_agent() -> AgentTable {
        AgentTable::parse("", Some(("test".into(), "[agents.fake]\nkind = \"acp\"\ncommand = [\"no-such-agent\"]\nlive = false\n"))).unwrap()
    }

    fn options(name: Option<&str>, cwd: PathBuf) -> StartOptions {
        StartOptions { name: name.map(str::to_string), agent: "fake".into(), cwd, profile: Profile::default(), idle_ttl: None }
    }

    #[test]
    fn sessions_prepared_at_once_in_one_process_without_a_name_each_get_their_own() {
        let home = tempfile::tempdir().unwrap();
        let (registry, table) = (Registry::new(home.path().join("state")), fake_agent());
        let mut records: Vec<SessionRecord> = std::thread::scope(|scope| {
            let starts: Vec<_> = (0..8).map(|_| scope.spawn(|| Session::prepare(&registry, &table, &options(None, home.path().into())).unwrap())).collect();
            starts.into_iter().map(|start| start.join().unwrap()).collect()
        });
        records.sort_by(|a, b| a.name.cmp(&b.name));
        records.dedup_by(|a, b| a.name == b.name);
        assert_eq!(records.len(), 8);
        assert_eq!(registry.list(None).unwrap().len(), 8);
    }

    #[test]
    fn prepare_refuses_an_output_schema_that_is_no_json_object() {
        let home = tempfile::tempdir().unwrap();
        let (registry, table) = (Registry::new(home.path().join("state")), AgentTable::parse(crate::agents::BUILTIN, None).unwrap());
        for (schema, holds) in [(serde_json::json!(5), "a number"), (serde_json::json!([]), "an array"), (serde_json::Value::Null, "null")] {
            let mut options = StartOptions { agent: "claude".into(), ..options(Some("s"), home.path().into()) };
            options.profile.output_schema = Some(schema);
            let error = Session::prepare(&registry, &table, &options).unwrap_err();
            assert!(matches!(&error, Error::Invalid(said) if *said == format!("output schema holds {holds}, not a JSON object")), "{error:?}");
        }
        assert!(registry.list(None).unwrap().is_empty());
    }

    #[test]
    fn prepare_refuses_an_empty_rule() {
        use crate::Rules;
        let home = tempfile::tempdir().unwrap();
        let (registry, table) = (Registry::new(home.path().join("state")), fake_agent());
        for blank in ["", " \t"] {
            for (flag, rules) in [
                ("--deny-command", Rules { deny_commands: vec!["git push".into(), blank.into()], ..Rules::default() }),
                ("--allow-tool", Rules { allow_tools: vec![blank.into()], ..Rules::default() }),
                ("--deny-tool", Rules { deny_tools: vec![blank.into()], ..Rules::default() }),
            ] {
                let mut options = options(Some("s"), home.path().into());
                options.profile.rules = rules;
                let error = Session::prepare(&registry, &table, &options).unwrap_err();
                assert!(matches!(&error, Error::Invalid(said) if said.starts_with(&format!("{flag} {blank:?} "))), "{error:?}");
            }
        }
        assert!(registry.list(None).unwrap().is_empty());
    }

    #[test]
    fn prepare_saves_a_relative_extra_directory_as_an_absolute_path() {
        let home = tempfile::tempdir().unwrap();
        let (registry, table) = (Registry::new(home.path().join("state")), fake_agent());
        let prepare = |name: &str, dirs: &[&str]| {
            let mut options = options(Some(name), home.path().into());
            options.profile.add_dirs = dirs.iter().map(PathBuf::from).collect();
            Session::prepare(&registry, &table, &options)
        };
        // Tests run in the package's directory, not in the session's.
        let here = std::env::current_dir().unwrap();
        prepare("s", &["src", here.join("tests").to_str().unwrap()]).unwrap();
        assert_eq!(registry.load("s").unwrap().profile.add_dirs, [here.join("src"), here.join("tests")]);
        for (dir, problem) in [("nope", "does not exist"), ("Cargo.toml", "is not a directory")] {
            let error = prepare("bad", &["src", dir]).unwrap_err();
            let expected = format!("extra directory (--add-dir) {} {problem}", here.join(dir).display());
            assert!(matches!(&error, Error::Invalid(said) if *said == expected), "{error:?}");
        }
        assert_eq!(registry.list(None).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn resume_refuses_a_working_directory_that_is_gone() {
        let home = tempfile::tempdir().unwrap();
        let (registry, table) = (Registry::new(home.path().join("state")), fake_agent());
        let work = home.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let record = Session::prepare(&registry, &table, &options(Some("s"), work.clone())).unwrap();
        std::fs::remove_dir(&work).unwrap();
        let error = Session::resume(registry.clone(), &table, "s", None).await.unwrap_err();
        assert!(matches!(&error, Error::Invalid(said) if said.contains("work does not exist")), "{error:?}");
        assert_eq!(registry.load("s").unwrap(), record);
    }

    #[tokio::test]
    async fn an_owner_refuses_a_name_that_went_to_another_session() {
        let home = tempfile::tempdir().unwrap();
        let (registry, table) = (Registry::new(home.path().join("state")), fake_agent());
        let first = Session::prepare(&registry, &table, &options(Some("s"), home.path().into())).unwrap();
        crate::client::close(&registry, "s").await.unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let second = Session::prepare(&registry, &table, &options(Some("s"), home.path().into())).unwrap();
        let error = Session::own(registry.clone(), &table, first, false, false, None, None).await.unwrap_err();
        assert!(error.to_string().contains("session s exists"), "{error}");
        assert_eq!(registry.load("s").unwrap(), second);
    }

    /// The log is a socket too small for the event, so its first byte is read while the owner still writes it.
    #[cfg(unix)]
    #[test]
    fn the_record_has_a_turns_end_before_the_log_does() {
        use std::io::Read;
        let home = tempfile::tempdir().unwrap();
        let registry = Registry::new(home.path().join("state"));
        let mut record = Session::prepare(&registry, &fake_agent(), &options(Some("s"), home.path().into())).unwrap();
        record.state = SessionState::Running;
        record.turns = 1;
        registry.save(&record).unwrap();
        let (mut log, written) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut owner = Owner {
            log: EventLog { file: std::os::fd::OwnedFd::from(written).into(), path: registry.events_path("s"), unsure: false },
            registry: registry.clone(),
            record,
            events: broadcast::channel(1).0,
            commands: mpsc::unbounded_channel().0,
            following: None,
            starting: false,
            held: Vec::new(),
            running: Some(1),
            queue: VecDeque::new(),
            waiting: 0,
            options: Vec::new(),
            idle_ttl: None,
            stopping: false,
            closing: Vec::new(),
        };
        let body = Box::new(Failure::new("x".repeat(8 << 20), FailureKind::Other).into());
        let writing = std::thread::spawn(move || owner.on_report(Report::Event { turn: Some(1), body, raw: None }));
        log.read_exact(&mut [0]).unwrap();
        let saved = registry.load("s").unwrap();
        std::io::copy(&mut log, &mut std::io::sink()).unwrap();
        writing.join().unwrap();
        assert_eq!((saved.state, saved.events), (SessionState::Idle, 1));
    }
}
