//! The drivers behind a session: ACP for most agents, and the legacy Amp and T3 adapters. Each one takes commands
//! from the session's owner and reports events back to it.

use std::path::PathBuf;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::acp_map::ConfigOption;
use crate::agents::{AgentKind, AgentSpec};
use crate::error::Result;
use crate::event::EventBody;
use crate::registry::{Registry, SessionRecord};

pub mod acp;
mod acp_process;
pub mod amp;
pub mod t3;
mod t3_mcp;
mod t3_usage;

/// What the owner asks a driver to do.
#[derive(Debug)]
pub enum Command {
    Prompt { turn: u64, text: String },
    Cancel,
    Answer { request: String, option: String, reply: oneshot::Sender<Result<()>> },
    Set { option: String, value: String, reply: oneshot::Sender<Result<()>> },
    Close,
}

/// What a driver tells the owner.
#[derive(Debug)]
pub enum Report {
    Event {
        turn: Option<u64>,
        /// Boxed: an event is much larger than the other reports.
        body: Box<EventBody>,
        raw: Option<Value>,
    },
    /// The agent's config options as they are now.
    Options(Vec<ConfigOption>),
    /// The agent took a `set`: `reply` answers it once the record holds the value.
    Set { option: String, value: String, reply: oneshot::Sender<Result<()>> },
    /// The driver takes prompts now: the agent runs and the profile is applied.
    Ready,
    /// t3, before `Ready`: no thread to follow was found for the interrupted turn, so the next prompt is a turn of its own.
    NothingToFollow,
    /// The agent's session id, once known.
    AgentSession { id: String, adapter: Option<String> },
    /// The agent was asked to make its session at `since`; `saved` answers once the record holds it.
    AgentSessionAsked { since: String, saved: oneshot::Sender<()> },
    /// The agent refused to make the session it was last asked for.
    AgentSessionRefused,
    /// The agent made no session when it was last asked.
    NoAgentSession,
    /// Whether the agent's run may still go on from an ended turn ([`SessionRecord::agent_run_open`]).
    AgentRunOpen(bool),
}

#[derive(Debug, Clone)]
pub struct Reporter(mpsc::UnboundedSender<Report>);

impl Reporter {
    pub fn new(tx: mpsc::UnboundedSender<Report>) -> Self {
        Self(tx)
    }

    pub fn event(&self, turn: Option<u64>, body: EventBody, raw: Option<Value>) {
        // The owner stops listening only when it shuts down, and then nothing reads events anyway.
        let _ = self.0.send(Report::Event { turn, body: Box::new(body), raw });
    }

    pub fn notice(&self, turn: Option<u64>, text: impl Into<String>) {
        self.event(turn, EventBody::Notice { text: text.into() }, None);
    }

    pub fn report(&self, report: Report) {
        let _ = self.0.send(report);
    }
}

/// How a driver starts: a new session, or the record's agent session again.
#[derive(Debug, Clone)]
pub struct Start {
    pub spec: AgentSpec,
    pub record: SessionRecord,
    pub resume: bool,
    /// The previous owner stopped during a turn (the record was left running or waiting).
    pub interrupted: bool,
    /// t3: the first turn after an interrupted resume follows the thread's run to its end and answers with that run's
    /// reply, without sending its prompt ([`crate::Session::resume_following`]); otherwise it sends the prompt once the
    /// run ended. Other agents ignore it.
    pub follow_interrupted: bool,
    /// Per-session state directory (`<state dir>/sessions/<name>`), for agents that keep sandbox or session state there.
    pub session_dir: PathBuf,
    /// The registry the session is in, for drivers that look at its other sessions (t3: whose thread is whose).
    pub registry: Registry,
}

/// Runs the driver until the session closes or the agent goes away.
pub async fn run(start: Start, commands: mpsc::UnboundedReceiver<Command>, reporter: Reporter) -> Result<()> {
    match start.spec.kind {
        AgentKind::Acp => acp::run(start, commands, reporter).await,
        AgentKind::Amp => amp::run(start, commands, reporter).await,
        AgentKind::T3 => t3::run(start, commands, reporter).await,
    }
}

/// The variable that passes the file `run --record` names to the session's first owner.
pub const RECORD_ENV: &str = "HARNESSMUX_RECORD";

/// The file in [`RECORD_ENV`].
fn record_path() -> Option<PathBuf> {
    std::env::var_os(RECORD_ENV).filter(|path| !path.is_empty()).map(PathBuf::from)
}

/// Says which of the session's settings the driver doesn't apply, by flag. Nothing set, no notice. The permission
/// policy, allowed tools, MCP servers, extra directories and recording are ACP's; a provider, worktree, branch and
/// environment are t3's, the branch only for a new worktree. t3 says itself when it can't use the options. A profile
/// that forbids something never gets here without an ACP agent ([`AgentSpec::check_bans`]). Whether an ACP agent takes
/// extra directories shows only once it has answered `initialize`: the ACP driver says that itself.
fn notice_not_applied(start: &Start, reporter: &Reporter) {
    let profile = &start.record.profile;
    let kind = start.spec.kind;
    let acp_only = [
        ("--on-permission", profile.on_permission.is_some()),
        ("--allow-tool", !profile.rules.allow_tools.is_empty()),
        ("--mcp", !profile.mcp_servers.is_empty()),
        ("--add-dir", !profile.add_dirs.is_empty()),
        ("--record", record_path().is_some()),
    ];
    let t3_only = [
        ("--provider", profile.provider.is_some()),
        ("--worktree", profile.worktree_base.is_some()),
        ("--branch", profile.branch.is_some()),
        ("--environment", profile.environment.is_some()),
    ];
    let flags: Vec<&str> = acp_only
        .into_iter()
        .filter(|_| kind != AgentKind::Acp)
        .chain([("--option", kind == AgentKind::Amp && !profile.options.is_empty())])
        .chain(t3_only.into_iter().filter(|(flag, _)| kind != AgentKind::T3 || (*flag == "--branch" && profile.worktree_base.is_none())))
        .filter_map(|(flag, set)| set.then_some(flag))
        .collect();
    if !flags.is_empty() {
        notice_runs_without(start, reporter, &flags);
    }
}

fn notice_runs_without(start: &Start, reporter: &Reporter, flags: &[&str]) {
    reporter.notice(None, format!("{} runs without {}; not applied", start.spec.name, flags.join(", ")));
}

/// A command a driver can't carry out right now: its reply gets this error, other commands are ignored.
pub fn refuse(command: Command, why: &str) {
    match command {
        Command::Answer { reply, .. } | Command::Set { reply, .. } => {
            let _ = reply.send(Err(crate::error::Error::Invalid(why.to_string())));
        }
        Command::Prompt { .. } | Command::Cancel | Command::Close => {}
    }
}
