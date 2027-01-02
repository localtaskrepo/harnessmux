//! T3 Code threads: the first turn is T3's MCP tool `t3_thread_launch` in the runtime mode of the profile's permissions
//! (`t3 thread start` takes none, so its thread would get the project's default mode; a provider that lacks the mode gets
//! the broadest it offers within them, [`offered_mode`]), where the project's default puts
//! it (on a linked environment its checkout, `root`), a new worktree (`--worktree`) or, in a session whose directory is a git worktree of its project, that worktree
//! (`existing_worktree`). Later turns are `t3_thread_send`. Both carry a `clientRequestId` from the session (and the turn), so a retry under the same sign-in never makes a second
//! thread or run ([`send`]); the MCP sign-in is in [`super::t3_mcp`]. The thread as `t3 thread show --json` shows it is polled to
//! follow the run, read with `t3_thread_read` and else with `t3 thread show` ([`show`]), and T3's thread activity
//! (`t3_thread_read`, view `activity`) gives the run's replies, thoughts and tool calls in order
//! ([`Activity`]); a turn whose activity can't be read streams the replies from `t3 thread show`. A run that ends neither
//! completed nor waiting fails the turn with the run's `error` items from the thread's activity (`t3_thread_read`), as
//! `t3 thread show` has no error.
//! The thread lives in T3 Code, so a session resumes by sending to it again; when the previous owner stopped during a
//! turn, the first turn after the resume waits for the thread's run to end before it sends ([`previous_run`]), or, resumed
//! with [`crate::Session::resume_following`], follows that run as the turn and doesn't send. The record notes
//! each `t3_thread_launch` until the new thread's id is saved; a session resumed without the id, or whose launch got no
//! answer, finds the thread by its title, skipping threads other sessions saved ([`thread_made_since`]), and when that lookup fails it starts no thread
//! and fails its turns until a later prompt finds it. A thread that
//! waits for an answer ends the turn with `waiting_for_answer`. A T3 Code server that doesn't answer doesn't end the
//! turn: it follows the thread's run, waiting for the server up to [`SERVER_WAIT`], and for a thread it can't read up to
//! [`READ_WAIT`]. The profile's effort and `options`
//! go to T3 as model options, which T3
//! takes only with a provider and model. T3's CLI has no child threads, no permission answers and no interrupt.
//! A turn ends on the thread's milestones from T3 Code's MCP events ([`Live`], [`follow_run`]), else on `t3 thread show`.
//! The profile's `output_schema` asks T3 Code for a typed result, read after a completed run ([`read_output`]).
//! A completed turn's token counts come from T3 Code's database ([`usage_of`]).
//! [`settle`] moves a finished thread to T3's Settled group.
//! A profile's `environment` runs the thread on a linked T3 Code environment ([`environment`]): every MCP call names it
//! (`environmentId`), and as T3's CLI and MCP events reach only this machine's server, the first turn is
//! `t3_thread_launch`, the thread is read with `t3_thread_read` ([`show`]) and a turn follows it by reading it every
//! [`POLL`]; a read T3 refuses waits for the environment only on `orchestration_error` ([`Shown`]).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::t3_mcp::{CallFailure, Cli, Environment, Events, Mcp, Signal, not_running, t3_home};
use super::t3_usage;
use super::{Command, Report, Reporter, Start, notice_not_applied, refuse};
use crate::acp_map::{cap_output, cap_output_start};
use crate::agents::AgentSpec;
use crate::error::{Error, Result};
use crate::event;
use crate::event::{EventBody, Failure, FailureKind, OUTPUT_LIMIT, PlanEntry, StopReason, Usage};
use crate::follow::Follower;
use crate::profile::Permissions;

const POLL: Duration = Duration::from_secs(2);
/// How long thread reads use `t3 thread show` after T3 Code's MCP sign-in failed, before they try it again ([`show`]).
const SIGN_IN_RETRY: Duration = Duration::from_secs(5 * 60);
/// Messages a thread read gets, as `t3 thread show --messages 20` does.
const MESSAGES: u64 = 20;
/// Pages a thread read takes at most to get its [`MESSAGES`]: each page holds at least one message.
const MESSAGE_PAGES: usize = MESSAGES as usize;
/// Failed `t3 thread show` reads in a row after which following a run says so, and thread list reads before a lookup
/// gives up.
const READ_ATTEMPTS: u32 = 3;
/// How long following a run goes on reading a thread it can't read before it gives up: a run goes on meanwhile (HARN-83).
const READ_WAIT: Duration = Duration::from_secs(10 * 60);
/// How long following a run waits for a T3 Code server that doesn't answer (lotar DEV-467).
const SERVER_WAIT: Duration = Duration::from_secs(60 * 60);
const SERVER_MINUTES: u64 = SERVER_WAIT.as_secs() / 60;
const READ_MINUTES: u64 = READ_WAIT.as_secs() / 60;
/// What T3's CLI prints when its server doesn't answer.
const UNREACHABLE: &str = "Could not reach the T3 Code server";
/// What T3's CLI prints once T3 Code stopped and removed its `server-runtime.json` (HARN-439).
const NOT_RUNNING: &str = "No running T3 Code server uses";
/// What T3's CLI prints when another T3 Code process owns its data directory: a server still running the version
/// before an app update, until T3 Code restarts (HARN-59).
const SERVER_OWNS_DATABASE: &str = "ServerOwnsDatabaseError";
/// The thread's MCP events that end a turn: its run settled, or it waits for an answer.
const MILESTONES: [&str; 2] = ["thread.run_settled", "thread.needs_input"];
/// How long a turn waits for T3 Code to start its event subscriptions before it follows the run by polling.
const EVENTS_WAIT: Duration = Duration::from_secs(5);
/// How long a resume that follows looks for the interrupted turn's thread before it takes prompts: well within the 5
/// minutes a new owner has to answer.
const FOLLOW_LOOKUP: Duration = Duration::from_secs(60);
/// How long a resumed session waits for its thread's link before it takes commands ([`adopt`]).
const LINK_WAIT: Duration = Duration::from_secs(5);
/// Seconds in place of [`FOLLOW_LOOKUP`], for the tests; a release build doesn't read it.
#[cfg(debug_assertions)]
const FOLLOW_LOOKUP_ENV: &str = "HARNESSMUX_TEST_FOLLOW_LOOKUP";
/// How long a completed turn waits for the result its output schema asks for, which a continuation run may submit.
const OUTPUT_WAIT: Duration = Duration::from_secs(10 * 60);
/// How long after T3 Code was last gone a cancelled run may still get the run that continues it: a restart cancels the
/// runs, and T3 Code starts their continuations a few seconds after it answers again (HARN-384).
const CONTINUATION_WAIT: Duration = Duration::from_secs(30);
/// `t3_thread_wait`'s longest wait per call.
const WAIT_MS: u64 = 45_000;
/// The wait for the result of a run the thread went on after: T3 Code has it by now, or never gets it.
const EARLIER_WAIT_MS: u64 = 1_000;
/// Why commands that answer or change settings are refused.
const NOT_IN_CLI: &str = "answer T3 Code's questions and change its settings in T3 Code; its CLI can't";

/// The run loop's state, passed to the functions that carry out its turns. The session's commands stay outside it, as
/// they are read while a turn holds the state ([`interrupted`]).
struct RunLoop<'a> {
    start: &'a Start,
    cli: &'a Cli,
    reporter: &'a Reporter,
    mcp: Option<Mcp>,
    live: Live,
    follow: Follow,
    /// The session's thread, once it has one.
    thread: Option<String>,
    /// The thread's run may still go on from the previous owner's turn or a launch or send without an answer, or ended without
    /// reporting; the next turn waits for it to end before it sends. Changed with [`RunLoop::set_interrupted`], which
    /// keeps it in the record for the next owner.
    interrupted: bool,
    /// When the thread was asked for, while it isn't known whether T3 made it (the launch got no answer, or T3 Code's
    /// thread list can't tell or doesn't show it): each prompt looks for it first and starts none while the list can't
    /// tell, as that could be a second one. When the list shows none, the launch is repeated without a prompt.
    unresolved: Option<String>,
    /// T3 Code refused the launch the record's `agent_session_asked` notes, before this owner: when the list shows no
    /// thread it made none, and the next prompt launches one.
    refused: bool,
    /// The session has said that a turn's token counts can't be read.
    usage_noted: bool,
}

impl RunLoop<'_> {
    fn set_interrupted(&mut self, interrupted: bool) {
        self.interrupted = interrupted;
        self.reporter.report(Report::AgentRunOpen(interrupted));
    }
}

pub async fn run(start: Start, mut commands: mpsc::UnboundedReceiver<Command>, reporter: Reporter) -> Result<()> {
    let worktree = check_profile(&start, &reporter).await?;
    let (program, base_args) = start.spec.launch_command().await?;
    let cli = cli_of(&start, &program, &base_args).await?;
    let thread = start.record.agent_session.clone();
    let mut state = RunLoop {
        start: &start,
        cli: &cli,
        reporter: &reporter,
        mcp: None,
        live: Live::default(),
        follow: Follow::default(),
        interrupted: (start.interrupted || start.record.agent_run_open) && thread.is_some(),
        thread,
        unresolved: None,
        refused: start.record.agent_session_refused,
        usage_noted: false,
    };
    // A thread on a linked environment needs its project there; without one the session doesn't start.
    if cli.environment.is_some() && state.thread.is_none() {
        project_id(&mut state.mcp, &cli, &project_of(&start)).await?;
    }
    // The next prompt takes the interrupted turn's number only when there is a thread to follow: looked up before `Ready`.
    let following = start.interrupted && start.follow_interrupted;
    if !following {
        reporter.report(Report::Ready);
    }
    // Records from before `agent_session_asked` only know that the owner died during a turn.
    let asked = start.record.agent_session_asked.clone().or_else(|| start.interrupted.then(|| start.record.last_used.clone()));
    if state.thread.is_none()
        && let Some(since) = asked
    {
        let limit = if following { follow_lookup() } else { Duration::MAX };
        let found = tokio::time::timeout(limit, find_thread(&mut state, &since)).await;
        if found.is_err() {
            // The call it cut off may have left the connection halfway.
            state.mcp = None;
        }
        match found {
            Ok(Ok(Some(found))) => {
                if following {
                    // The record stays running until the turn that follows the run ends.
                    state.interrupted = true;
                } else {
                    state.set_interrupted(true);
                }
                state.thread = Some(found);
            }
            Ok(Ok(None)) if state.refused => reporter.report(Report::NoAgentSession),
            // The next prompt looks again, and says why when that fails too.
            Ok(Ok(None) | Err(_)) | Err(_) => state.unresolved = Some(since),
        }
    }
    if following {
        if state.thread.is_none() {
            reporter.report(Report::NothingToFollow);
        }
        reporter.report(Report::Ready);
    }
    if let Some(id) = state.thread.clone() {
        adopt(&mut state, &id).await;
    }
    while let Some(command) = commands.recv().await {
        match command {
            Command::Close => break,
            Command::Prompt { turn, text } => {
                cli.starts.turn_begins();
                let open = noting_waits(run_turn(&mut state, turn, &text, worktree.as_deref(), &mut commands), &cli, turn, &reporter).await;
                cli.starts.turn_ends();
                if !open {
                    break;
                }
            }
            Command::Cancel => {}
            other => refuse(other, NOT_IN_CLI),
        }
    }
    Ok(())
}

/// Checks the profile before anything starts and says what of it doesn't apply. Returns the git worktree the session's
/// new thread runs in, when its directory is one.
async fn check_profile(start: &Start, reporter: &Reporter) -> Result<Option<PathBuf>> {
    let profile = &start.record.profile;
    if profile.provider.is_some() != profile.model.is_some() {
        let missing = if profile.provider.is_some() { "model" } else { "provider" };
        return Err(Error::Invalid(format!("the t3 agent takes a provider and a model together (T3: --provider with --model); set the {missing} too")));
    }
    // A thread the session's turns started already runs where it was made.
    let worktree = if start.record.agent_session.is_none() { worktree_of(&start.record.cwd, start.record.project.as_deref()).await } else { None };
    if let (Some(worktree), Some(base)) = (&worktree, &profile.worktree_base) {
        return Err(Error::Invalid(format!(
            "--worktree {base} starts the thread in a new worktree, but the session's directory {} is already a git worktree of {}; drop --worktree, or start the session in the main checkout",
            worktree.display(),
            start.record.project.as_deref().unwrap_or(Path::new("?")).display()
        )));
    }
    if profile.provider.is_none() && (profile.effort.is_some() || !profile.options.is_empty()) {
        reporter.notice(None, "T3 takes effort and model options only with a provider and model; they are not applied");
    }
    notice_not_applied(start, reporter);
    // A thread the session would launch gets this mode.
    if start.record.agent_session.is_none() {
        runtime_mode(&start.spec, profile.permissions)?;
    }
    Ok(worktree)
}

/// Carries out the prompt `text` as `turn`: sent to the session's thread, or to a new one (in `worktree`, if any), or,
/// after a previous owner stopped during a turn, following that turn's run. `false` when the session closes.
async fn run_turn(state: &mut RunLoop<'_>, turn: u64, text: &str, worktree: Option<&Path>, commands: &mut mpsc::UnboundedReceiver<Command>) -> bool {
    let (start, reporter) = (state.start, state.reporter);
    // Following the interrupted turn reuses its number and its original prompt.
    if turn > start.record.turns {
        reporter.event(Some(turn), EventBody::TurnStarted { prompt: text.to_string() }, None);
    }
    state.follow.activity = Activity::default();
    state.follow.runs.clear();
    state.follow.typed = false;
    let mut unlisted = None;
    if let Some(since) = state.unresolved.take() {
        let cli = state.cli;
        let (found, interrupt) = stoppable(find_thread(state, &since), cli, commands, reporter).await;
        if let Some(interrupt) = interrupt {
            state.unresolved = Some(since);
            return stopped(&interrupt, turn, reporter);
        }
        match found {
            Ok(Some(id)) => {
                state.set_interrupted(true);
                adopt(state, &id).await;
                state.thread = Some(id);
            }
            Ok(None) if state.refused => {}
            Ok(None) => unlisted = Some(since),
            Err(why) => {
                let down = not_running(&why);
                let error = format!(
                    "an earlier turn ended before it got the T3 Code thread's id, and T3 Code's thread list can't tell whether that turn made a thread ({why}); no thread is started, as it could be a second one. The next prompt looks again"
                );
                reporter.event(Some(turn), unsent(error, down), None);
                state.unresolved = Some(since);
                return true;
            }
        }
    }
    let id = if let Some(id) = state.thread.clone() {
        id
    } else {
        // An earlier launch may have made a thread the list doesn't show. Repeated under its request id and without a
        // prompt, the launch returns that thread, or makes an empty one; either way the prompt is sent to it below.
        let again = unlisted.is_some();
        // Saved before T3 makes the thread, so an owner that dies before it saves the id leaves a trace.
        let asked = unlisted.unwrap_or_else(event::now);
        note_asked(reporter, asked.clone()).await;
        state.refused = false;
        let cli = state.cli;
        let (launched, interrupt) = stoppable(launch(state, worktree, (!again).then_some(text), turn), cli, commands, reporter).await;
        match launched {
            Ok(launched) => {
                let id = launched.thread;
                state.thread = Some(id.clone());
                reporter.report(Report::AgentSession { id: id.clone(), adapter: None });
                state.follow.link = launched.link;
                reporter.event(None, started(start, &id, "new", state.follow.link.clone()), None);
                if !again {
                    return follow_run(state, &id, turn, launched.run.as_deref(), commands).await;
                }
                state.set_interrupted(true);
                id
            }
            Err(failure) => {
                let (error, unknown) = match failure {
                    LaunchFailure::NotMade(error) => (error, false),
                    LaunchFailure::Unknown(error) => (error, true),
                };
                // A repeated launch that is refused says nothing about the earlier one.
                if again || unknown {
                    state.unresolved = Some(asked);
                } else {
                    reporter.report(Report::AgentSessionRefused);
                }
                if let Some(interrupt) = interrupt {
                    return stopped(&interrupt, turn, reporter);
                }
                let error = error.to_string();
                let down = not_running(&error);
                reporter.event(Some(turn), unsent(error, down), None);
                return true;
            }
        }
    };
    if state.interrupted {
        // Only the interrupted turn itself, which keeps its number; a later prompt is a new one and is sent.
        if start.follow_interrupted && turn <= start.record.turns {
            reporter.notice(Some(turn), "The previous owner stopped during a turn; this turn follows the T3 Code thread's run and doesn't send the prompt");
            state.set_interrupted(false);
            return follow_run(state, &id, turn, None, commands).await;
        }
        reporter.notice(Some(turn), "An earlier turn ended without its run; this turn waits for the T3 Code thread's run to end, then sends the prompt");
        match previous_run(state, &id, turn, commands).await {
            Previous::Ended => state.set_interrupted(false),
            Previous::Failed => {
                state.set_interrupted(false);
                return true;
            }
            // That run may still go on: the next prompt waits for it too.
            Previous::Cancelled => return true,
            Previous::Closed => return false,
        }
    }
    let mut arguments = json!({"threadId": id, "message": text, "mode": "auto", "clientRequestId": request_id(start, &turn.to_string())});
    if let Some(schema) = &start.record.profile.output_schema {
        arguments["outputSchema"] = schema.clone();
    }
    let (cli, live, mcp) = (state.cli, &mut state.live, &mut state.mcp);
    let sending = async {
        // Open before the send, so a run that ends at once is seen.
        live.open(mcp, cli, json!({"threadIds": [id]}), turn, reporter).await;
        send(mcp, cli, arguments).await
    };
    let (sent, interrupt) = stoppable(sending, cli, commands, reporter).await;
    if let Some(interrupt) = interrupt {
        return stopped(&interrupt, turn, reporter);
    }
    match sent {
        Ok(sent) => follow_run(state, &id, turn, sent.get("runId").and_then(Value::as_str), commands).await,
        Err(SendFailure::NotSent(error)) => {
            let error = error.to_string();
            let down = not_running(&error);
            reporter.event(Some(turn), unsent(error, down), None);
            true
        }
        Err(SendFailure::Unknown(why)) => {
            // Before the turn's end, so that an owner that stops right after it leaves the note.
            state.set_interrupted(true);
            let link = state.follow.link_or(&id);
            let error = format!("T3 Code didn't confirm the prompt ({why}); the prompt may be running, so look at the thread before you send it again: {link}");
            // Not retryable, whatever `why` says: the same prompt could run twice.
            reporter.event(Some(turn), Failure::new(error, FailureKind::Other).into(), None);
            true
        }
    }
}

/// The end of a turn whose prompt T3 Code didn't take. When T3 Code was `down`, the same prompt works once it runs again.
/// Not for a prompt that may be running: it could run twice.
fn unsent(error: String, down: bool) -> EventBody {
    if down { Failure::new(error, FailureKind::Transport).into() } else { EventBody::failed(error) }
}

/// Runs all of `turn` and says in a notice when a sign-in in it waits for a free process, once per wait: its tries add
/// none, a later wait after a sign-in that worked does.
async fn noting_waits<T>(run: impl Future<Output = T>, cli: &Cli, turn: u64, reporter: &Reporter) -> T {
    let mut run = std::pin::pin!(run);
    let mut noted = None;
    loop {
        tokio::select! {
            biased;
            done = &mut run => return done,
            () = cli.starts.waiting(true) => {}
        }
        let since = cli.starts.refused_since();
        if since != noted {
            reporter.notice(Some(turn), crate::spawn::waits_notice("`t3 auth pairing create`"));
            noted = since;
        }
        tokio::select! {
            biased;
            done = &mut run => return done,
            () = cli.starts.waiting(false) => {}
        }
    }
}

/// Runs `work`, calls to T3 Code that a cancel or close must not cut off, as T3 Code may have run them. Only while its
/// sign-in waits for a free process ([`Cli::starts`]), when no call is under way, does one end it: the sign-in and each
/// later call fail, so `work` ends without having sent anything more. Returns what ended it so, if anything did.
async fn stoppable<T>(
    work: impl Future<Output = T>,
    cli: &Cli,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    reporter: &Reporter,
) -> (T, Option<Interrupt>) {
    let mut work = std::pin::pin!(work);
    loop {
        tokio::select! {
            biased;
            done = &mut work => return (done, None),
            () = cli.starts.waiting(true) => {}
        }
        tokio::select! {
            biased;
            done = &mut work => return (done, None),
            () = cli.starts.waiting(false) => {}
            interrupt = interrupted(commands, reporter) => {
                cli.starts.stop();
                return (work.await, Some(interrupt));
            }
        }
    }
}

/// Ends `turn` after [`stoppable`] was stopped. `false` when the session closes.
fn stopped(interrupt: &Interrupt, turn: u64, reporter: &Reporter) -> bool {
    match interrupt {
        Interrupt::Cancel => {
            reporter.event(Some(turn), finished(StopReason::Cancelled), None);
            true
        }
        Interrupt::Close => false,
    }
}

/// Why [`send`] started no run to follow.
enum SendFailure {
    /// T3 Code refused the prompt or never got it.
    NotSent(Error),
    /// The answers are lost, so the prompt may be running.
    Unknown(String),
}

/// Sends a prompt with `t3_thread_send`. When the answer is lost, the send is repeated once: under its
/// `clientRequestId` T3 Code returns the run the first one started, or starts it now.
async fn send(mcp: &mut Option<Mcp>, cli: &Cli, mut arguments: Value) -> std::result::Result<Value, SendFailure> {
    const TOOL: &str = "t3_thread_send";
    on_environment(cli, &mut arguments);
    let lost = match try_call(mcp, cli, TOOL, arguments.clone()).await {
        Err(CallFailure::Lost(error)) => error,
        sent => return sent.map_err(|failure| SendFailure::NotSent(call_error(TOOL, failure))),
    };
    // At another address T3 Code needs a new sign-in, under which the prompt would run again.
    match mcp.as_mut().filter(|mcp| !mcp.moved(cli)) {
        // A refused repeat says nothing about the first send.
        Some(mcp) => mcp.repeat(TOOL, arguments).await.map_err(|failure| SendFailure::Unknown(format!("{lost}; sent again: {}", call_error(TOOL, failure)))),
        None => Err(SendFailure::Unknown(lost.to_string())),
    }
}

fn follow_lookup() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(seconds) = std::env::var(FOLLOW_LOOKUP_ENV).ok().and_then(|value| value.parse().ok()) {
        return Duration::from_secs(seconds);
    }
    FOLLOW_LOOKUP
}

/// Take up the thread a previous owner left: its link into [`Follow`], and the session's `resumed` start. The session
/// takes no commands meanwhile, so a read that takes longer than [`LINK_WAIT`] is given up for the link an earlier start logged.
async fn adopt(state: &mut RunLoop<'_>, thread: &str) {
    let shown = tokio::time::timeout(LINK_WAIT, show(&mut state.mcp, state.cli, thread, Some(state.reporter))).await;
    let read = shown.ok().and_then(Shown::thread).and_then(|shown| link(&shown));
    state.follow.link = read.or_else(|| logged_link(state.start, thread));
    state.reporter.event(None, started(state.start, thread, "resumed", state.follow.link.clone()), None);
}

/// The link of `thread` in the newest start the session's event log has with one.
fn logged_link(start: &Start, thread: &str) -> Option<String> {
    let events = Follower::from_start(&start.registry.events_path(&start.record.name)).read_new().ok()?;
    events.into_iter().rev().find_map(|event| match event.body {
        EventBody::SessionStarted { agent_session: Some(id), link, .. } if id == thread => link,
        _ => None,
    })
}

/// What became of the run a previous owner left running ([`previous_run`]).
enum Previous {
    /// It ended without waiting for an answer: the turn sends its prompt.
    Ended,
    /// The turn failed without sending its prompt (the thread waits for an answer or can't be read).
    Failed,
    /// The turn was cancelled during the wait, without sending its prompt.
    Cancelled,
    /// The session closes.
    Closed,
}

/// Wait for the run of the thread a previous owner left running to end, without reporting it as `turn`: its replies
/// and reply belong to the earlier turn, so they are marked seen in [`Follow`]. A run that waits for an answer, or a
/// thread that can't be read (for [`READ_WAIT`], as in [`follow_run`]), ends `turn` as failed without sending its prompt.
async fn previous_run(state: &mut RunLoop<'_>, thread: &str, turn: u64, commands: &mut mpsc::UnboundedReceiver<Command>) -> Previous {
    let reporter = state.reporter;
    tokio::select! {
        previous = previous_run_end(state, thread, turn) => previous,
        interrupt = interrupted(commands, reporter) => match interrupt {
            Interrupt::Cancel => {
                reporter.event(Some(turn), finished(StopReason::Cancelled), None);
                Previous::Cancelled
            }
            Interrupt::Close => Previous::Closed,
        },
    }
}

/// [`previous_run`] without the session's commands.
async fn previous_run_end(state: &mut RunLoop<'_>, thread: &str, turn: u64) -> Previous {
    let RunLoop { cli, reporter, mcp, follow, .. } = state;
    let turn_over = |body: EventBody| {
        reporter.event(Some(turn), body, None);
        Previous::Failed
    };
    let not_sent = |why: String| turn_over(EventBody::failed(format!("{why}; the prompt wasn't sent")));
    let mut poll = tokio::time::interval(POLL);
    let mut wait = ReadWait::default();
    loop {
        poll.tick().await;
        match show(mcp, cli, thread, Some(reporter)).await {
            Shown::Thread(shown) => {
                wait.ok();
                follow.take_new(&shown);
                let state = RunState::of(&shown);
                let link = follow.link_or(thread);
                if state.waiting {
                    return not_sent(format!("the T3 Code thread's previous run waits for an answer; answer it in T3 Code: {link}"));
                }
                if !state.running {
                    // A thread made by a repeated launch has no run yet.
                    if state.run.is_some() {
                        reporter
                            .notice(Some(turn), format!("The T3 Code thread's previous run ended with status '{}'; sending the prompt: {link}", state.status));
                    }
                    return Previous::Ended;
                }
            }
            Shown::Unreachable => match wait.unreachable(Instant::now()) {
                Wait::Retry => {}
                Wait::Say => reporter.notice(
                    Some(turn),
                    format!(
                        "The {} doesn't answer; waiting up to {SERVER_MINUTES} minutes for the thread's previous run: {}",
                        server(cli),
                        follow.link_or(thread)
                    ),
                ),
                Wait::GiveUp => {
                    return turn_over(
                        Failure::new(
                            format!(
                                "the {} didn't answer for {SERVER_MINUTES} minutes; the thread may still run its previous run: {}; the prompt wasn't sent",
                                server(cli),
                                follow.link_or(thread)
                            ),
                            FailureKind::Transport,
                        )
                        .into(),
                    );
                }
            },
            Shown::Refused(message) => return not_sent(format!("T3 Code refused to read the thread ({message}): {}", follow.link_or(thread))),
            Shown::Unreadable(why) => match wait.unreadable(Instant::now()) {
                Wait::Retry => {}
                Wait::Say => reporter.notice(
                    Some(turn),
                    format!(
                        "could not read the T3 Code thread with {} ({why}); trying again for up to {READ_MINUTES} minutes: {}",
                        reader(cli),
                        follow.link_or(thread)
                    ),
                ),
                Wait::GiveUp => {
                    return not_sent(format!(
                        "could not read the T3 Code thread with {} for {READ_MINUTES} minutes ({why}): {}",
                        reader(cli),
                        follow.link_or(thread)
                    ));
                }
            },
        }
    }
}

/// How a run loop waits for a thread it can't read and a server that doesn't answer; a good read starts over.
#[derive(Default)]
struct ReadWait {
    failed_reads: u32,
    unreadable_since: Option<Instant>,
    unreachable_since: Option<Instant>,
}

/// What a run loop does after a failed read ([`ReadWait`]).
#[derive(Debug, PartialEq)]
enum Wait {
    /// Read again at the next poll.
    Retry,
    /// Say what it waits for, then read again.
    Say,
    /// Stop waiting: the turn ends as failed.
    GiveUp,
}

impl ReadWait {
    fn ok(&mut self) {
        *self = Self::default();
    }

    /// The server didn't answer at `now`: say so the first time, give up once it hasn't answered for [`SERVER_WAIT`].
    fn unreachable(&mut self, now: Instant) -> Wait {
        match self.unreachable_since {
            None => {
                self.unreachable_since = Some(now);
                Wait::Say
            }
            Some(since) if now.duration_since(since) >= SERVER_WAIT => Wait::GiveUp,
            Some(_) => Wait::Retry,
        }
    }

    /// The thread couldn't be read at `now`: say so after [`READ_ATTEMPTS`] failed reads in a row, give up once reads
    /// failed for [`READ_WAIT`] (and at least [`READ_ATTEMPTS`] times).
    fn unreadable(&mut self, now: Instant) -> Wait {
        self.failed_reads += 1;
        let since = *self.unreadable_since.get_or_insert(now);
        if now.duration_since(since) >= READ_WAIT && self.failed_reads >= READ_ATTEMPTS {
            Wait::GiveUp
        } else if self.failed_reads == READ_ATTEMPTS {
            Wait::Say
        } else {
            Wait::Retry
        }
    }
}

/// What ends a turn from outside ([`interrupted`]).
enum Interrupt {
    Cancel,
    Close,
}

/// Reads the session's commands until one ends the turn. Raced against all that follows a run, so that a cancel or a
/// close also ends a call to T3 Code that hasn't answered: dropping it kills its `t3` (HARN-156).
async fn interrupted(commands: &mut mpsc::UnboundedReceiver<Command>, reporter: &Reporter) -> Interrupt {
    loop {
        match commands.recv().await {
            Some(Command::Cancel) => return Interrupt::Cancel,
            Some(Command::Close) | None => return Interrupt::Close,
            Some(other) => during_run(other, reporter),
        }
    }
}

/// A command sent while a run is followed, other than cancel and close: a prompt is dropped, the rest refused.
fn during_run(command: Command, reporter: &Reporter) {
    match command {
        Command::Prompt { turn, text } => reporter.notice(Some(turn), format!("dropped a prompt sent during a running t3 turn: {text}")),
        other => refuse(other, NOT_IN_CLI),
    }
}

/// Follow the thread's latest run (or `run`, once T3 shows it) to its end as `turn`, without sending a prompt. `false`
/// when the session closes. With the thread's milestones ([`Live`]) the turn ends on their event, as `t3 thread show`
/// may be behind; without them, or when following a run it didn't send (`run` none, which may have ended before the
/// milestones were open), also on `t3 thread show`.
async fn follow_run(state: &mut RunLoop<'_>, thread: &str, turn: u64, run: Option<&str>, commands: &mut mpsc::UnboundedReceiver<Command>) -> bool {
    let reporter = state.reporter;
    let interrupt = tokio::select! {
        () = follow_to_end(state, thread, turn, run) => return true,
        interrupt = interrupted(commands, reporter) => interrupt,
    };
    if state.follow.activity.behind {
        reporter.notice(Some(turn), NOT_ALL_SHOWN);
    }
    match interrupt {
        Interrupt::Cancel => {
            let link = state.follow.link_or(thread);
            reporter.notice(Some(turn), format!("T3's CLI can't interrupt a thread; a run that hasn't ended goes on in T3 Code: {link}"));
            reporter.event(Some(turn), finished(StopReason::Cancelled), None);
            true
        }
        Interrupt::Close => false,
    }
}

/// [`follow_run`] without the session's commands. Nothing is awaited after the event that ends the turn, so an
/// interrupted turn ends once.
async fn follow_to_end(state: &mut RunLoop<'_>, thread: &str, turn: u64, run: Option<&str>) {
    let (cli, reporter) = (state.cli, state.reporter);
    if state.live.events.is_none() && run.is_none() {
        state.live.open(&mut state.mcp, cli, json!({"threadIds": [thread]}), turn, reporter).await;
    }
    let mut events = state.live.events.take();
    let end_turn = |body: EventBody| reporter.event(Some(turn), body, None);
    let mut poll = tokio::time::interval(POLL);
    let mut wait = ReadWait::default();
    // Once T3 shows `run`, a later run is its resumption (after a background task) and is followed too.
    let mut current = run.is_none();
    state.follow.ran(run.map(str::to_string));
    // The last milestone while the thread can't be read, kept until a read shows whether it ends the turn.
    let mut ended: Option<Milestone> = None;
    // When T3 Code last ended the milestones or couldn't be read, as while it restarts.
    let mut gone: Option<Instant> = None;
    let (shown, milestone) = loop {
        tokio::select! {
            _ = poll.tick() => match show(&mut state.mcp, cli, thread, Some(reporter)).await {
                Shown::Thread(shown) => {
                    wait.ok();
                    let run_state = RunState::of(&shown);
                    current = current || run_state.run.as_deref() == run;
                    stream(state, thread, &shown, current, turn).await;
                    if current && run_state.status == "cancelled" && gone.is_some_and(|at| at.elapsed() < CONTINUATION_WAIT) {
                        // The restart ended the milestones too: the reads show the run that continues this one.
                        (events, ended) = (None, None);
                        continue;
                    }
                    if let Some(milestone) = ended.take()
                        && milestone.ends_turn(run, &mut current, &run_state)
                    {
                        break (Some(shown), Some(milestone));
                    }
                    if current && (!run_state.running || run_state.waiting) && (events.is_none() || run.is_none()) {
                        break (Some(shown), None);
                    }
                }
                Shown::Unreachable => match wait.unreachable(*gone.insert(Instant::now())) {
                    Wait::Retry => {}
                    Wait::Say => reporter.notice(Some(turn), format!("The {} doesn't answer; waiting up to {SERVER_MINUTES} minutes for it to follow the thread: {}", server(cli), state.follow.link_or(thread))),
                    Wait::GiveUp => return end_turn(Failure::new(format!("the {} didn't answer for {SERVER_MINUTES} minutes; the thread {thread} may still run", server(cli)), FailureKind::Transport).into()),
                },
                Shown::Refused(message) => return end_turn(EventBody::failed(format!("T3 Code refused to read the thread {thread}: {message}"))),
                Shown::Unreadable(why) => match wait.unreadable(*gone.insert(Instant::now())) {
                    Wait::Retry => {}
                    Wait::Say => reporter.notice(Some(turn), format!("could not read the T3 Code thread {thread} with {} ({why}); trying again for up to {READ_MINUTES} minutes", reader(cli))),
                    Wait::GiveUp => return end_turn(EventBody::failed(format!("could not read the T3 Code thread {thread} with {} for {READ_MINUTES} minutes ({why}); the thread may still run", reader(cli)))),
                },
            },
            signal = next_signal(&mut events) => match signal {
                Signal::Event { name, data } if data.get("threadId").and_then(Value::as_str) == Some(thread) => {
                    let milestone = Milestone::of(&name, &data);
                    reporter.event(Some(turn), milestone.event(&name), Some(data));
                    // A milestone after that of `run` is a later run's: that one is followed now.
                    current |= ended.take().is_some_and(|earlier| earlier.run.as_deref() == run);
                    // What the run did up to its milestone.
                    let Some(shown) = show(&mut state.mcp, cli, thread, Some(reporter)).await.thread() else {
                        ended = Some(milestone);
                        continue;
                    };
                    let run_state = RunState::of(&shown);
                    current = current || run_state.run.as_deref() == run;
                    stream(state, thread, &shown, current, turn).await;
                    if milestone.ends_turn(run, &mut current, &run_state) {
                        break (Some(shown), Some(milestone));
                    }
                }
                Signal::Event { .. } | Signal::Active => {}
                Signal::Ended(why) => {
                    events = None;
                    gone = Some(Instant::now());
                    state.live.note(&why, turn, reporter);
                }
                Signal::Refused => {
                    events = None;
                    state.live.note("T3 Code refused harnessmux's sign-in", turn, reporter);
                }
            },
        }
    };
    drop(events);
    // The turn is over: read what the last poll left unread.
    while let Some(shown) = shown.as_ref().filter(|_| current && state.follow.activity.behind) {
        stream(state, thread, shown, current, turn).await;
    }
    let run_state = shown.as_ref().map(RunState::of);
    let link = state.follow.link_or(thread);
    if let Some(reply) = run_state.as_ref().and_then(|run_state| run_state.reply.clone()) {
        reporter.event(Some(turn), EventBody::Message { text: reply }, None);
    }
    let body = end_of_run(state, thread, turn, RunEnd::of(milestone.as_ref(), run_state.as_ref()), &link).await;
    end_turn(body);
}

/// How a followed run ended. The milestone wins over a `t3 thread show` that is behind it.
#[derive(Debug, PartialEq)]
struct RunEnd {
    waiting: bool,
    status: String,
    run: Option<String>,
}

impl RunEnd {
    fn of(milestone: Option<&Milestone>, state: Option<&RunState>) -> Self {
        match (milestone, state) {
            (Some(milestone), _) => Self { waiting: milestone.needs_input, status: milestone.outcome.clone().unwrap_or_default(), run: milestone.run.clone() },
            (None, Some(state)) => Self { waiting: state.waiting, status: state.status.clone(), run: state.run.clone() },
            (None, None) => Self { waiting: false, status: String::new(), run: None },
        }
    }
}

/// The event that ends a followed run's turn: waiting for an answer, completed (after the result its output schema asks
/// for), or failed with the error from the thread's activity.
async fn end_of_run(state: &mut RunLoop<'_>, thread: &str, turn: u64, end: RunEnd, link: &str) -> EventBody {
    let RunLoop { start, cli, reporter, mcp, follow, .. } = state;
    if end.waiting {
        return waiting_body(reporter, turn, link);
    }
    if end.status == "completed" {
        follow.ran(end.run.clone());
        if start.record.profile.output_schema.is_some() {
            read_output(mcp, cli, thread, end.run.as_deref(), turn, reporter, follow).await;
        }
        return EventBody::TurnFinished { stop_reason: StopReason::EndTurn, usage: usage_of(state, thread, turn).await };
    }
    let status = format!("the T3 Code thread's run ended with status '{}'", end.status);
    match run_errors(mcp, cli, thread, end.run.as_deref()).await {
        Ok((errors, resets_at)) if !errors.is_empty() => {
            let mut failure = Failure::from_text(format!("{status}: {errors} ({link})"));
            if failure.kind == FailureKind::RateLimited {
                failure.resets_at = resets_at;
            }
            failure.into()
        }
        Ok(_) => EventBody::failed(format!("{status}: {link}")),
        Err(error) => {
            reporter.notice(Some(turn), format!("could not read the T3 Code thread's activity for its error: {error}"));
            EventBody::failed(format!("{status}: {link}"))
        }
    }
}

/// The token counts of the runs the turn followed ([`t3_usage`]). When they can't be read, they stay empty and a notice
/// says why, once per session; a linked environment's database is on another machine.
async fn usage_of(state: &mut RunLoop<'_>, thread: &str, turn: u64) -> Usage {
    if state.cli.environment.is_some() {
        return Usage::default();
    }
    let read = match t3_home(state.cli) {
        Ok(home) => {
            let database = home.join(t3_usage::DATABASE);
            t3_usage::usage(database.clone(), thread, &state.follow.runs, state.follow.typed).await.map_err(|why| format!("{}: {why}", database.display()))
        }
        Err(error) => Err(error.to_string()),
    };
    read.unwrap_or_else(|why| {
        if !std::mem::replace(&mut state.usage_noted, true) {
            state.reporter.notice(Some(turn), format!("This turn has no token usage: it can't be read from T3 Code's database ({why})"));
        }
        Usage::default()
    })
}

/// The thread's milestone subscriptions for the next turn, and whether the session has said they can't be read.
#[derive(Default)]
struct Live {
    events: Option<Events>,
    noted: bool,
}

impl Live {
    /// Opens the milestones of `filter` (`threadIds`, or `projectIds` before the thread exists) and waits until T3 Code
    /// has them active, so a run that ends right after is seen. When they can't be read, the turn follows its run by
    /// polling ([`Live::note`]); the next turn tries again.
    /// T3's events don't reach a linked environment: there, turns always poll.
    async fn open(&mut self, mcp: &mut Option<Mcp>, cli: &Cli, filter: Value, turn: u64, reporter: &Reporter) {
        self.events = None;
        if cli.environment.is_some() {
            return;
        }
        let opened = async {
            let connected = connected(mcp, cli).await.map_err(|error| error.to_string())?;
            // A refused token signs in again once, as a tool call does.
            for renewed in [false, true] {
                let mut events = connected.events(&MILESTONES, &filter);
                let mut active = 0;
                while active < MILESTONES.len() {
                    match events.signals.recv().await {
                        Some(Signal::Active) => active += 1,
                        Some(Signal::Event { .. }) => {}
                        Some(Signal::Refused) if !renewed => break,
                        Some(Signal::Refused) => return Err("T3 Code refused harnessmux's new sign-in".to_string()),
                        Some(Signal::Ended(why)) => return Err(why),
                        None => return Err("the subscriptions ended".to_string()),
                    }
                }
                if active == MILESTONES.len() {
                    return Ok(events);
                }
                drop(events);
                connected.renew(cli).await.map_err(|error| error.to_string())?;
            }
            Err("T3 Code refused harnessmux's sign-in".to_string())
        };
        match tokio::time::timeout(EVENTS_WAIT, opened).await {
            Ok(Ok(events)) => self.events = Some(events),
            Ok(Err(_)) if cli.starts.stopped() => {}
            Ok(Err(why)) => self.note(&why, turn, reporter),
            Err(_) => self.note(&format!("T3 Code didn't start them in {} seconds", EVENTS_WAIT.as_secs()), turn, reporter),
        }
    }

    /// Says once per session that the milestones can't be read.
    fn note(&mut self, why: &str, turn: u64, reporter: &Reporter) {
        if !std::mem::replace(&mut self.noted, true) {
            reporter.notice(
                Some(turn),
                format!("T3 Code's MCP events can't be read ({why}); turns follow the thread's run by reading it every {} seconds", POLL.as_secs()),
            );
        }
    }
}

/// The next signal of the milestones; never while there are none.
async fn next_signal(events: &mut Option<Events>) -> Signal {
    match events {
        Some(events) => events.signals.recv().await.unwrap_or_else(|| Signal::Ended("the subscriptions ended".into())),
        None => std::future::pending().await,
    }
}

/// A `thread.run_settled` or `thread.needs_input` milestone of the thread.
struct Milestone {
    needs_input: bool,
    run: Option<String>,
    outcome: Option<String>,
    request: Option<String>,
    kind: Option<String>,
}

impl Milestone {
    fn of(name: &str, data: &Value) -> Self {
        let text = |key: &str| data.get(key).and_then(Value::as_str).map(str::to_string);
        Self { needs_input: name == "thread.needs_input", run: text("runId"), outcome: text("outcome"), request: text("requestId"), kind: text("kind") }
    }

    /// Whether it ends the turn that follows `run` (none: the thread's latest), as the thread read after it shows.
    /// `current`: T3 has shown `run`, so that a later run is its resumption; set when such a run is active already.
    fn ends_turn(&self, run: Option<&str>, current: &mut bool, shown: &RunState) -> bool {
        if self.needs_input {
            return true;
        }
        let theirs = self.run.as_deref();
        let ours = run.is_none() || theirs == run || (*current && theirs.is_some() && theirs == shown.run.as_deref());
        // A later run, or one T3 Code resumes on its own, goes on; a `t3 thread show` that still shows this run running
        // is behind the milestone.
        let goes_on = shown.resumes || (shown.running && shown.run.as_deref() != theirs);
        *current = *current || (ours && goes_on);
        ours && !goes_on
    }

    fn event(&self, name: &str) -> EventBody {
        EventBody::Milestone {
            name: name.to_string(),
            run: self.run.clone(),
            outcome: self.outcome.clone(),
            request: self.request.clone(),
            kind: self.kind.clone(),
        }
    }
}

/// Sends the result the turn submitted for the profile's output schema as `turn.output`: that of its last run `run`,
/// waiting for T3 Code's continuation run when the run ended without one (while the thread runs one), else that of the
/// latest earlier run that has one. T3 Code accepts a result for the run that was asked for it, also once the thread
/// went on with another (HARN-423). A notice when there is none. A call that doesn't get through, as while T3 Code
/// restarts, is made again until [`OUTPUT_WAIT`] is over; after a failed sign-in only once [`SIGN_IN_RETRY`] has passed
/// ([`backed_off`]). One T3 Code refuses ends the wait. `follow` gets the later runs T3 Code went on with.
async fn read_output(mcp: &mut Option<Mcp>, cli: &Cli, thread: &str, run: Option<&str>, turn: u64, reporter: &Reporter, follow: &mut Follow) {
    let deadline = Instant::now() + OUTPUT_WAIT;
    let minutes = OUTPUT_WAIT.as_secs() / 60;
    let mut noted = false;
    let mut run = run.map(str::to_string);
    // Once the last run has no result: the notice that says so, and the turn's other runs, still to be asked about.
    let mut missing: Option<(String, Vec<String>)> = None;
    loop {
        let timeout = if missing.is_some() { EARLIER_WAIT_MS } else { WAIT_MS };
        let mut arguments = json!({"threadId": thread, "untilOutput": true, "timeoutMs": timeout});
        if let Some(run) = &run {
            arguments["runId"] = json!(run);
        }
        let why = match try_call(mcp, cli, "t3_thread_wait", arguments).await {
            Ok(waited) => {
                let answered = waited.get("runId").and_then(Value::as_str).map(str::to_string);
                follow.ran(answered.clone());
                if let Some(output) = waited.get("output").filter(|output| !output.is_null()) {
                    reporter.event(Some(turn), EventBody::Output { output: output.clone() }, None);
                    follow.typed = true;
                    return;
                }
                if missing.is_none() {
                    let why = if waited.get("timedOut").and_then(Value::as_bool) != Some(true) {
                        ", also after T3 Code asked again".to_string()
                    } else {
                        // T3 Code times the wait out also when it started no continuation run (HARN-101).
                        let shown = show(mcp, cli, thread, Some(reporter)).await.thread().map(|shown| RunState::of(&shown));
                        if shown.as_ref().is_some_and(|shown| !shown.running) {
                            ", and T3 Code started no run that asks again".to_string()
                        } else {
                            follow.ran(shown.and_then(|shown| shown.run));
                            if Instant::now() < deadline {
                                continue;
                            }
                            format!(" in {minutes} minutes")
                        }
                    };
                    let others = follow.runs.iter().filter(|other| run.as_ref() != Some(other) && answered.as_ref() != Some(other)).cloned().collect();
                    missing = Some((format!("The T3 Code thread's run submitted no result for its output schema (t3_submit_output){why}"), others));
                }
                if let Some((notice, others)) = &mut missing {
                    run = others.pop();
                    if run.is_none() {
                        reporter.notice(Some(turn), std::mem::take(notice));
                        return;
                    }
                }
                continue;
            }
            Err(CallFailure::Lost(error) | CallFailure::Failed(error)) => error.to_string(),
            // The relay or the environment doesn't answer ([`show`]).
            Err(CallFailure::Refused { code: Some(code), message }) if cli.environment.is_some() && code == "orchestration_error" => message,
            Err(CallFailure::Refused { message, .. }) => {
                reporter
                    .notice(Some(turn), format!("could not read the T3 Code thread's result for its output schema: T3 Code refused t3_thread_wait: {message}"));
                return;
            }
        };
        if !noted {
            noted = true;
            reporter.notice(
                Some(turn),
                format!("could not read the T3 Code thread's result for its output schema ({why}); trying again for up to {minutes} minutes"),
            );
        }
        loop {
            if Instant::now() >= deadline {
                reporter.notice(Some(turn), format!("could not read the T3 Code thread's result for its output schema in {minutes} minutes: {why}"));
                return;
            }
            tokio::time::sleep(POLL).await;
            if !backed_off(cli) {
                break;
            }
        }
    }
}

/// The error items T3 Code's thread activity (`t3_thread_read`) holds for `run`, such as the provider's rate limit,
/// as one text, and when its usage-limit notice says the limit resets; `t3 thread show` has neither. The newest items:
/// without `beforePosition`, T3 gives a client outside a thread the oldest ones, which miss the error of a run that
/// did some work first.
async fn run_errors(mcp: &mut Option<Mcp>, cli: &Cli, thread: &str, run: Option<&str>) -> Result<(String, Option<String>)> {
    let arguments = json!({"threadId": thread, "view": "activity", "limit": 20, "maxCharsPerItem": 2000, "beforePosition": NEWEST});
    let read = call(mcp, cli, "t3_thread_read", arguments).await?;
    Ok((errors_of(&read, run), resets_of(&read, run)))
}

/// `run`'s activity items of `kind`.
fn items_of<'a>(read: &'a Value, run: Option<&'a str>, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    read.get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(move |item| item.get("type").and_then(Value::as_str) == Some(kind))
        .filter(move |item| run.is_none_or(|run| item.get("runId").and_then(Value::as_str) == Some(run)))
}

/// When the usage limit resets, from T3's own `system_notice` for it ("Claude usage limit reached. This turn is paused
/// until the 7-day limit resets in 31h 5m."): the Unix seconds its itemId ends in (`…usage-limit…:seven_day:1795536000`),
/// else the text's "resets in" from the notice's `updatedAt`.
fn resets_of(read: &Value, run: Option<&str>) -> Option<String> {
    let notice =
        items_of(read, run, "system_notice").filter(|item| item.get("itemId").and_then(Value::as_str).is_some_and(|id| id.contains("usage-limit"))).last()?;
    let from_id =
        notice.get("itemId").and_then(Value::as_str).and_then(|id| id.rsplit(':').next()).and_then(|secs| secs.parse::<u64>().ok()).filter(|secs| *secs > 0);
    let from_text = || {
        let text = notice.get("text").and_then(Value::as_str)?;
        let secs = crate::failure::parse_resets_in_secs(text)?;
        let since = event::parse_rfc3339(notice.get("updatedAt").and_then(Value::as_str)?)?;
        Some(since + secs)
    };
    from_id.or_else(from_text).map(|secs| event::format_rfc3339(secs, 0))
}

fn errors_of(read: &Value, run: Option<&str>) -> String {
    let errors: Vec<String> = items_of(read, run, "error")
        .filter_map(|item| {
            let field = |key: &str| item.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
            match (field("title"), field("text")) {
                (Some(title), Some(text)) if !text.starts_with(title) => Some(format!("{title}: {text}")),
                (_, Some(text)) => Some(text.to_string()),
                (title, None) => title.map(str::to_string),
            }
        })
        .collect();
    errors.join("; ")
}

fn finished(stop_reason: StopReason) -> EventBody {
    EventBody::TurnFinished { stop_reason, usage: Usage::default() }
}

fn waiting_body(reporter: &Reporter, turn: u64, link: &str) -> EventBody {
    reporter.notice(Some(turn), format!("The T3 Code thread waits for an answer; answer it in T3 Code: {link}"));
    finished(StopReason::WaitingForAnswer)
}

fn started(start: &Start, id: &str, how: &str, link: Option<String>) -> EventBody {
    EventBody::SessionStarted {
        agent: start.spec.name.clone(),
        cwd: start.record.cwd.display().to_string(),
        agent_session: Some(id.to_string()),
        how: how.into(),
        adapter: None,
        link,
    }
}

/// A `t3 thread show --json` read.
enum Shown {
    Thread(Value),
    /// The T3 Code server didn't answer; on a linked environment also the relay or the environment
    /// (`orchestration_error`).
    Unreachable,
    /// Not read, or the thread is gone (`thread_not_found`), with why.
    Unreadable(String),
    /// T3 Code refused the read for another reason (`capability_denied`, `invalid_request`, …), with its message;
    /// waiting doesn't change that.
    Refused(String),
}

impl Shown {
    fn thread(self) -> Option<Value> {
        match self {
            Self::Thread(shown) => Some(shown),
            Self::Unreachable | Self::Unreadable(_) | Self::Refused(_) => None,
        }
    }
}

/// The thread as `t3 thread show --json` shows it, from `t3_thread_read` ([`read_messages`], [`shown_of`]) over the
/// session's MCP sign-in, so a poll starts no `t3` and makes no T3 auth session (HARN-39). On this machine a read that
/// fails reads `t3 thread show` instead, and the first such fallback says why in a notice (`reporter`; none for
/// [`settle`]); after a failed sign-in or connection, also a sign-in again after T3 Code refused the session's token
/// ([`Mcp::call`]), reads skip MCP for [`SIGN_IN_RETRY`], as each sign-in starts `t3`.
async fn show(mcp: &mut Option<Mcp>, cli: &Cli, thread: &str, reporter: Option<&Reporter>) -> Shown {
    let skip_mcp = backed_off(cli);
    let read = if skip_mcp { Err(CallFailure::Failed(backed_off_error())) } else { read_messages(mcp, cli, thread).await };
    if mcp.is_none()
        && !skip_mcp
        && let Ok(mut failed) = cli.sign_in_failed.lock()
    {
        *failed = Some(Instant::now());
    }
    if cli.environment.is_some() {
        // A read past its caps is what T3 returned, cut off where they are, as before HARN-39: the environment answered.
        return match read {
            Ok((read, _)) => shown_of(&read).map_or_else(|| Shown::Unreadable("it names no thread".to_string()), Shown::Thread),
            Err(CallFailure::Refused { code: Some(code), message }) if code == "thread_not_found" => Shown::Unreadable(message),
            // The relay or the environment doesn't answer, as does a call that doesn't get through.
            Err(CallFailure::Refused { code: Some(code), .. }) if code == "orchestration_error" => Shown::Unreachable,
            Err(CallFailure::Lost(_) | CallFailure::Failed(_)) => Shown::Unreachable,
            Err(CallFailure::Refused { message, .. }) => Shown::Refused(message),
        };
    }
    let why = match read {
        Ok((_, Some(cut))) => cut,
        Ok((read, None)) => match shown_of(&read) {
            Some(shown) => return Shown::Thread(shown),
            None => "it names no thread".to_string(),
        },
        Err(failure) => failure_text(&failure),
    };
    if let Some(reporter) = reporter
        && !cli.read_fallback_noted.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        reporter.notice(None, format!("T3 Code's t3_thread_read failed ({why}); the thread is read with `t3 thread show` when it does"));
    }
    let output = match cli.output(&["thread", "show", thread, "--json", "--messages", "20"]).await {
        Ok(output) => output,
        Err(error) => return Shown::Unreadable(error.to_string()),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    // t3 0.1.15 prints its errors on stdout, and only Electron's note on stderr (HARN-88).
    let said = |text: &str| stderr.contains(text) || String::from_utf8_lossy(&output.stdout).contains(text);
    match serde_json::from_slice(&output.stdout) {
        Ok(shown) => Shown::Thread(shown),
        _ if said(UNREACHABLE) || said(NOT_RUNNING) => Shown::Unreachable,
        // The server still runs the version before an update and keeps running the thread; its CLI reads again once
        // T3 Code restarts.
        _ if said(SERVER_OWNS_DATABASE) => {
            if let Some(reporter) = reporter
                && !cli.restart_noted.swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                reporter.notice(None, "T3 Code needs a restart after its update: its `t3` CLI can't read the thread while the running server owns the database (ServerOwnsDatabaseError)".to_string());
            }
            Shown::Unreachable
        }
        Err(error) => Shown::Unreadable(match stderr.lines().rev().find(|line| !is_noise(line) && !line.trim().is_empty()).map(str::trim) {
            Some(line) => format!("{}: {line}", output.status),
            None => format!("{}, its output not JSON: {error}", output.status),
        }),
    }
}

/// Whether reads on this machine skip MCP, as its sign-in failed less than [`SIGN_IN_RETRY`] ago ([`show`]).
fn backed_off(cli: &Cli) -> bool {
    cli.environment.is_none() && cli.sign_in_failed.lock().ok().and_then(|failed| *failed).is_some_and(|at| at.elapsed() < SIGN_IN_RETRY)
}

fn backed_off_error() -> Error {
    Error::Agent(format!("its sign-in failed; harnessmux tries it again after {} minutes", SIGN_IN_RETRY.as_secs() / 60))
}

/// The thread's newest [`MESSAGES`] messages from `t3_thread_read` (view `messages`), as `t3 thread show --messages 20`
/// reads them: paged back while T3 Code's byte budget left some out, the newest [`MESSAGES`] kept, and each assistant
/// reply cut off at `maxCharsPerItem` read on by its id ([`full_text`]). A read that can't get them all in
/// [`MESSAGE_PAGES`] pages or a reply whole, or whose older pages or reply continuations fail after the first page
/// was read, says why with what it got, so that `t3 thread show` reads them on this machine and a linked environment
/// goes on from the first page's run state.
async fn read_messages(mcp: &mut Option<Mcp>, cli: &Cli, thread: &str) -> std::result::Result<(Value, Option<String>), CallFailure> {
    let is_message = |item: &Value| matches!(item.get("type").and_then(Value::as_str), Some("user_message" | "assistant_message"));
    let (mut shown, mut items, mut before, mut cut) = (Value::Null, Vec::new(), NEWEST, None);
    for page in 1.. {
        let arguments = json!({"threadId": thread, "view": "messages", "limit": MESSAGES, "maxCharsPerItem": 20_000, "beforePosition": before});
        let read = match try_call(mcp, cli, "t3_thread_read", arguments).await {
            Ok(read) => read,
            // The first page holds the thread and its runs: an older page that can't be read only leaves messages out.
            Err(failure) if page > 1 => {
                cut = Some(format!("an older page couldn't be read ({})", failure_text(&failure)));
                break;
            }
            Err(failure) => return Err(failure),
        };
        if shown.is_null() {
            shown = read.get("thread").cloned().unwrap_or(Value::Null);
        }
        items.extend(read.get("items").and_then(Value::as_array).into_iter().flatten().filter(|item| is_message(item)).cloned());
        match read.get("earlierPosition").and_then(Value::as_u64) {
            Some(earlier) if earlier < before && items.len() < MESSAGES as usize => {
                if page == MESSAGE_PAGES {
                    cut = Some(format!("its last {MESSAGES} messages took more than {MESSAGE_PAGES} pages"));
                    break;
                }
                before = earlier;
            }
            _ => break,
        }
    }
    items.sort_by_key(|item| position(item).unwrap_or(u64::MAX));
    let mut items = items.split_off(items.len().saturating_sub(MESSAGES as usize));
    for item in &mut items {
        if item.get("type").and_then(Value::as_str) == Some("assistant_message") && item.get("textTruncated").and_then(Value::as_bool) == Some(true) {
            match full_text(mcp, cli, thread, item).await {
                Ok((text, complete)) => {
                    if !complete && cut.is_none() {
                        cut = Some(format!("a reply's text goes on after {TEXT_READS} reads"));
                    }
                    item["text"] = json!(text);
                }
                // The reply as far as the page has it: the read's run state stands.
                Err(error) => {
                    cut.get_or_insert_with(|| format!("a reply's text couldn't be read on ({error})"));
                }
            }
        }
    }
    Ok((json!({"thread": shown, "items": items}), cut))
}

fn failure_text(failure: &CallFailure) -> String {
    match failure {
        CallFailure::Refused { message, .. } => message.clone(),
        CallFailure::Lost(error) | CallFailure::Failed(error) => error.to_string(),
    }
}

/// Look up the thread asked for at `since` and save its id. `None` when T3 Code's thread list doesn't show it, which
/// doesn't tell that T3 made none: it may not be listed yet, be renamed, or have a `createdAt` from a clock that is
/// behind. `Err` with the reason when the list can't be read.
async fn find_thread(state: &mut RunLoop<'_>, since: &str) -> std::result::Result<Option<String>, String> {
    let reporter = state.reporter;
    let found = started_thread(&mut state.mcp, state.cli, state.start, since).await?;
    if let Some(id) = &found {
        reporter.report(Report::AgentSession { id: id.clone(), adapter: None });
        reporter.notice(None, format!("The thread's id wasn't saved when it was asked for; T3 Code thread {id} has the session's title and was made then"));
    }
    Ok(found)
}

/// Note in the record when the agent was asked to make the session's thread, and wait until it is saved.
async fn note_asked(reporter: &Reporter, since: String) {
    let (saved, wait) = tokio::sync::oneshot::channel();
    reporter.report(Report::AgentSessionAsked { since, saved });
    let _ = wait.await;
}

/// The thread the session asked for after `since`, from `t3_thread_list` in the project `launch` starts it in (its
/// [`project_id`], not the deepest project folder `t3 thread list --project` would pick): one with the session's title
/// created since then that no other session took ([`thread_made_since`]); `Err` with the reason
/// when the list or the other sessions can't be read ([`READ_ATTEMPTS`] times in a row for the list), or the thread
/// can't be told from another session's.
async fn started_thread(mcp: &mut Option<Mcp>, cli: &Cli, start: &Start, since: &str) -> std::result::Result<Option<String>, String> {
    let title = title_of(&start.record);
    let others = Others::of(&start.registry, &start.record.name, title)?;
    let project = project_of(start);
    let mut why = String::new();
    for attempt in 0..READ_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(POLL).await;
        }
        let listed = match project_id(mcp, cli, &project).await {
            Ok(id) => call(mcp, cli, "t3_thread_list", json!({"projectId": id, "titleContains": title, "limit": 100})).await,
            Err(error) => Err(error),
        };
        match listed {
            Ok(page) => return page.get("threads").map_or(Ok(None), |threads| thread_made_since(threads, title, since, &others)),
            Err(error) => why = error.to_string(),
        }
    }
    Err(why)
}

/// What the other sessions with the same title in this harnessmux home tell about T3's threads: T3's thread list has no
/// `clientRequestId` to tell whose a thread is (HARN-77).
#[derive(Debug, Default)]
struct Others {
    /// Thread ids they saved.
    saved: Vec<String>,
    /// When they asked for a thread whose id they haven't saved yet.
    waiting: Vec<String>,
}

impl Others {
    /// `Err` when a record can't be read: it could be a same-title session's, whose thread would then be taken.
    fn of(registry: &crate::registry::Registry, me: &str, title: &str) -> std::result::Result<Self, String> {
        let records = registry.list_strict().map_err(|error| format!("reading the other sessions: {error}"))?;
        Ok(Self::from_records(records, me, title))
    }

    /// Ended sessions don't count as waiting: they never resume, and one whose launch failed keeps its ask.
    fn from_records(records: Vec<crate::registry::SessionRecord>, me: &str, title: &str) -> Self {
        let mut others = Self::default();
        for record in records.into_iter().filter(|r| r.name != me && title_of(r) == title) {
            if record.state == crate::registry::SessionState::Ended && record.agent_session.is_none() {
                continue;
            }
            match (record.agent_session, record.agent_session_asked) {
                (Some(id), _) => others.saved.push(id),
                (None, Some(asked)) => others.waiting.push(asked),
                (None, None) => {}
            }
        }
        others
    }
}

/// The thread with `title` that T3 made for the launch asked at `since`, of the threads no other session saved. With no
/// other session still waiting for its thread, the newest made since then. Otherwise the waiting sessions (this one too)
/// and the threads made since the earliest of their asks are paired in time order; `Err` naming the threads when their
/// counts differ, as any could then be another session's. Times are RFC 3339 UTC with milliseconds, so they order as
/// strings.
fn thread_made_since(threads: &Value, title: &str, since: &str, others: &Others) -> std::result::Result<Option<String>, String> {
    let Some(threads) = threads.as_array() else { return Ok(None) };
    let mut free: Vec<(&str, &str)> = threads
        .iter()
        .filter(|t| t.get("title").and_then(Value::as_str) == Some(title))
        .filter_map(|t| Some((t.get("createdAt")?.as_str()?, t.get("threadId")?.as_str()?)))
        .filter(|(_, id)| !others.saved.iter().any(|saved| saved == id))
        .collect();
    if others.waiting.is_empty() {
        return Ok(free.into_iter().filter(|(created, _)| *created >= since).max().map(|(_, id)| id.to_string()));
    }
    let mut asks: Vec<&str> = others.waiting.iter().map(String::as_str).chain([since]).collect();
    asks.sort_unstable();
    free.retain(|(created, _)| *created >= asks[0]);
    free.sort_unstable();
    if free.is_empty() {
        return Ok(None);
    }
    let mine = asks.iter().position(|ask| *ask == since).unwrap_or_default();
    if free.len() != asks.len() || asks.iter().filter(|ask| **ask == since).count() > 1 {
        let ids: Vec<&str> = free.iter().map(|(_, id)| *id).collect();
        return Err(format!(
            "{} other sessions titled {title:?} also wait for their thread's id, and T3 Code's threads with that title made since then ({}) can't be told apart",
            others.waiting.len(),
            ids.join(", ")
        ));
    }
    Ok(Some(free[mine].1.to_string()))
}

fn link(shown: &Value) -> Option<String> {
    shown.get("thread").and_then(|t| t.get("link")).and_then(Value::as_str).map(str::to_string)
}

/// What `t3_thread_read` (view `messages`) says of a thread, as `t3 thread show --json` shows it: the thread with its
/// web link, and its messages oldest first, with the `id` that command leaves out. None when it names no thread.
fn shown_of(read: &Value) -> Option<Value> {
    let mut thread = read.get("thread").filter(|thread| thread.is_object())?.clone();
    if let Some(link) = thread.get("link").and_then(Value::as_str).map(web_link) {
        thread["link"] = json!(link);
    }
    let mut items: Vec<&Value> = read.get("items").and_then(Value::as_array).into_iter().flatten().collect();
    items.sort_by_key(|item| position(item).unwrap_or(u64::MAX));
    let messages: Vec<Value> = items
        .into_iter()
        .filter_map(|item| {
            let role = match item.get("type").and_then(Value::as_str)? {
                "assistant_message" => "assistant",
                "user_message" => "user",
                _ => return None,
            };
            Some(json!({"role": role, "id": item.get("itemId"), "runId": item.get("runId"), "text": item.get("text")}))
        })
        .collect();
    Some(json!({"thread": thread, "messages": messages}))
}

/// A thread's web link, as `t3 thread show` gives it, for T3's MCP link (`[title](t3-thread://v2/<environment>/<thread>)`).
fn web_link(link: &str) -> String {
    let url = link.rsplit_once("](").map_or(link, |(_, url)| url.trim_end_matches(')'));
    let Some((environment, thread)) = url.strip_prefix("t3-thread://v2/").and_then(|rest| rest.split_once('/')) else { return url.to_string() };
    let thread: String = thread
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') { char::from(b).to_string() } else { format!("%{b:02X}") })
        .collect();
    format!("https://app.t3.codes/threads/{environment}/{thread}")
}

/// How the thread's latest run stands, from `t3 thread show --json`.
struct RunState {
    running: bool,
    /// T3 Code waits for an answer to one of the thread's questions.
    waiting: bool,
    /// The thread's status (running, completed, …).
    status: String,
    /// The run: the active one, else the latest.
    run: Option<String>,
    /// The run's last reply.
    reply: Option<String>,
    /// The run ended waiting on its own background task or on another thread: T3 Code resumes it on its own.
    resumes: bool,
}

impl RunState {
    fn of(shown: &Value) -> Self {
        let thread = shown.get("thread");
        let status = thread.and_then(|t| t.get("status")).and_then(Value::as_str).unwrap_or_default().to_string();
        let active = thread.and_then(|t| t.get("activeRunId")).is_some_and(|id| !id.is_null());
        let run = thread.and_then(|t| t.get("activeRunId").filter(|id| !id.is_null()).or_else(|| t.get("latestRunId"))).and_then(Value::as_str);
        let reply = shown
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .rev()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant") && (run.is_none() || m.get("runId").and_then(Value::as_str) == run))
            .and_then(|m| m.get("text").and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        let waiting = thread.and_then(|t| t.get("pendingRequestCount")).and_then(Value::as_u64).is_some_and(|count| count > 0);
        // A run that ended waiting on its own background task or on another thread: T3 Code resumes it on its own.
        let resumes = status == "waiting"
            && (thread.and_then(|t| t.get("pendingBackgroundTasks")).and_then(Value::as_array).is_some_and(|tasks| !tasks.is_empty())
                || thread.and_then(|t| t.get("blockedOnThreadWait")).and_then(Value::as_bool) == Some(true));
        Self { run: run.map(str::to_string), running: matches!(status.as_str(), "running" | "starting") || active || resumes, waiting, status, reply, resumes }
    }
}

/// A reply of the thread's run. `t3 thread show` gives no id.
struct Reply {
    id: Option<String>,
    text: String,
}

impl Reply {
    /// Whether `later`, from a later read, is this reply: by id, else by its text, which may have grown since or have
    /// been cut off in this read.
    fn is(&self, later: &Reply) -> bool {
        match (&self.id, &later.id) {
            (Some(id), Some(later)) => id == later,
            _ => later.text.starts_with(self.text.trim_end()),
        }
    }
}

/// New assistant messages of the thread's current run, from `t3 thread show --json`, and the turn's [`Activity`].
#[derive(Default)]
struct Follow {
    run: Option<String>,
    /// The replies of `run` taken so far, oldest first.
    seen: Vec<Reply>,
    /// The runs the turn followed, oldest first: their token counts are its usage, and one of them has its typed result.
    runs: Vec<String>,
    /// The turn got its typed result.
    typed: bool,
    link: Option<String>,
    activity: Activity,
}

impl Follow {
    /// Notes that the turn followed `run`.
    fn ran(&mut self, run: Option<String>) {
        self.runs.extend(run.filter(|run| !self.runs.contains(run)));
    }

    /// The thread's link in T3 Code, else its id.
    fn link_or(&self, thread: &str) -> String {
        self.link.clone().unwrap_or_else(|| thread.to_string())
    }

    fn take_new(&mut self, value: &Value) -> Vec<String> {
        let thread = value.get("thread");
        if let Some(link) = link(value) {
            self.link = Some(link);
        }
        let Some(run) = thread.and_then(|t| t.get("activeRunId").filter(|id| !id.is_null()).or_else(|| t.get("latestRunId"))).and_then(Value::as_str) else {
            return Vec::new();
        };
        if self.run.as_deref() != Some(run) {
            self.run = Some(run.to_string());
            self.seen.clear();
        }
        let mut replies: Vec<Reply> = value
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant") && m.get("runId").and_then(Value::as_str) == Some(run))
            .filter_map(|m| Some(Reply { id: m.get("id").and_then(Value::as_str).map(str::to_string), text: m.get("text")?.as_str()?.to_string() }))
            .filter(|reply| !reply.text.trim().is_empty())
            .collect();
        // A read holds the thread's newest messages only: it starts with the last replies seen, as many as match.
        let known = (0..=replies.len().min(self.seen.len()))
            .rev()
            .find(|known| self.seen[self.seen.len() - known..].iter().zip(&replies).all(|(seen, reply)| seen.is(reply)))
            .unwrap_or_default();
        let mut new = replies.split_off(known);
        let first = self.seen.len() - known;
        for (seen, reply) in self.seen[first..].iter_mut().zip(replies) {
            *seen = Reply { id: reply.id.or(seen.id.take()), text: reply.text };
        }
        new.retain(|reply| reply.id.is_none() || !self.seen.iter().any(|seen| seen.id == reply.id));
        let texts = new.iter().map(|reply| format!("{}\n\n", reply.text)).collect();
        self.seen.extend(new);
        texts
    }
}

/// JavaScript's largest safe integer: a read before it gets the newest items, as T3 Code needs a safe integer there.
const NEWEST: u64 = (1 << 53) - 1;
/// Items per activity read (T3 Code's most).
const PAGE: u64 = 100;
/// Pages of new items one poll reads at most; the rest come on the next poll, or when the turn ends.
const PAGES: usize = 10;
/// Pages the first read goes back from the newest item to the run's start at most. T3 Code's byte budget may end a page
/// after a few items.
const FIRST_PAGES: usize = 100;
/// Characters of an item's text per read; a reply or thought cut off here is read on by its id.
const ITEM_CHARS: u64 = 4000;
/// Said when a turn doesn't send all its run's items.
const NOT_ALL_SHOWN: &str =
    "The T3 Code thread's run did more than harnessmux could read at once; some of its earlier tool calls, thoughts and replies are not shown";
/// Reads one item's text takes at most; a tool's stops sooner, once it says [`enough`].
const TEXT_READS: usize = 20;

/// The turn's run, and those T3 Code resumed it as, as its thread activity (`t3_thread_read`, view `activity`) shows
/// them: their replies, thoughts and tool calls in T3's order, each sent once. When the activity can't be read, the rest of the turn streams replies from
/// `t3 thread show` ([`Follow`]).
#[derive(Default)]
struct Activity {
    run: Option<String>,
    /// The runs the turn followed before `run`: their open items may still end, and their last ones may be unread.
    earlier: HashSet<String>,
    /// The first item read of each run not followed (position and id): a later one's may show before the thread does.
    others: HashMap<String, (u64, String)>,
    /// The position and id of the last item read. The next read starts with it: another item there means that T3 Code
    /// moved the positions, as it does when it removes an earlier item. None: the next read gets the newest items.
    last: Option<(u64, String)>,
    /// The runs' items still running, by id, and their last known positions: each poll reads them again until they end.
    open: HashMap<String, u64>,
    /// Items are known that weren't sent: the last read stopped at [`PAGES`] with newer ones left, or it was dropped
    /// before it returned what it found.
    behind: bool,
    /// The runs' items sent so far, and whether each has ended.
    sent: HashMap<String, bool>,
    /// The replies of `run` that ended in the activity: a fallback to `t3 thread show` sends the others.
    replies: Vec<Reply>,
    /// Each to-do list's text as last sent: a list sends a `plan` each time it changes.
    plans: HashMap<String, String>,
    /// The activity couldn't be read in this turn.
    off: bool,
}

impl Activity {
    /// Follows `run`; after another run, on from what was read of that one.
    fn follow(&mut self, run: &str) {
        if self.run.as_deref() == Some(run) {
            return;
        }
        self.earlier.extend(self.run.replace(run.to_string()));
        self.replies.clear();
        if let Some(first) = self.others.remove(run)
            && self.last.as_ref().is_some_and(|last| first.0 < last.0)
        {
            self.last = Some(first);
        }
    }

    /// The new events since the last read, with T3's item as `raw`, and whether items were skipped: the run has more
    /// than the first read reaches.
    async fn read(&mut self, mcp: &mut Option<Mcp>, cli: &Cli, thread: &str, run: &str) -> Result<(Vec<(EventBody, Value)>, bool)> {
        let mut skipped = false;
        self.follow(run);
        let mut items = self.read_open(mcp, cli, thread).await?;
        let mut behind = false;
        if let Some((last, last_id)) = self.last.clone() {
            let mut after = before(last);
            for page in 1.. {
                let (read, more) = read_page(mcp, cli, thread, "afterPosition", json!(after), PAGE).await?;
                if page == 1 && !more.iter().any(|item| position(item) == Some(last) && item_id(item) == Some(&last_id)) {
                    items.extend(self.read_back(mcp, cli, thread, last).await?);
                }
                let last = more.iter().filter_map(position).max().and_then(|last| i64::try_from(last).ok());
                items.extend(more);
                match last {
                    Some(last) if read.get("hasMore").and_then(Value::as_bool) == Some(true) => after = last,
                    _ => break,
                }
                self.behind = true;
                if page == PAGES {
                    behind = true;
                    break;
                }
            }
        } else {
            // The first read pages back from the newest item to the run's start.
            let mut before = NEWEST;
            for page in 1.. {
                let (read, more) = read_page(mcp, cli, thread, "beforePosition", json!(before), PAGE).await?;
                let older_run = more.iter().any(|item| {
                    item.get("runId").and_then(Value::as_str).is_some_and(|id| id != run)
                        && item.get("sourceThreadId").and_then(Value::as_str).is_none_or(|source| source == thread)
                });
                items.extend(more);
                match read.get("earlierPosition").and_then(Value::as_u64) {
                    Some(earlier) if earlier < before && !older_run => before = earlier,
                    _ => break,
                }
                self.behind = true;
                if page == FIRST_PAGES {
                    skipped = true;
                    break;
                }
            }
        }
        let mut events = Vec::new();
        // An item's text cut off by the read is read on by its id, once per poll.
        let mut texts: HashMap<String, (String, bool)> = HashMap::new();
        let new = self.take(items, thread, run);
        self.behind |= !new.is_empty();
        for (body, item) in new {
            let body = match item.get("itemId").and_then(Value::as_str) {
                Some(id) if item.get("textTruncated").and_then(Value::as_bool) == Some(true) => {
                    if !texts.contains_key(id) {
                        let (text, complete) = full_text(mcp, cli, thread, &item).await?;
                        // A tool call is sent with what was read; a reply, thought or plan must be whole.
                        if !complete && !matches!(kind_of(&item), Kind::Tool { .. }) {
                            return Err(Error::Agent(format!("item {id}'s text goes on after {TEXT_READS} reads")));
                        }
                        texts.insert(id.to_string(), (text, complete));
                    }
                    let (text, complete) = &texts[id];
                    fill(body, &item, text, *complete)
                }
                _ => body,
            };
            events.push((body, item));
        }
        self.behind = behind;
        Ok((events, skipped))
    }

    /// The items before `position` back to the newest one sent before, [`PAGES`] pages at most: where new items are after
    /// T3 Code moved the positions down.
    async fn read_back(&self, mcp: &mut Option<Mcp>, cli: &Cli, thread: &str, mut position: u64) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        for _ in 0..PAGES {
            let (read, page) = read_page(mcp, cli, thread, "beforePosition", json!(position), PAGE).await?;
            let known = page.iter().filter_map(item_id).any(|id| self.sent.contains_key(id));
            items.extend(page);
            match read.get("earlierPosition").and_then(Value::as_u64) {
                Some(earlier) if earlier < position && !known => position = earlier,
                _ => break,
            }
        }
        Ok(items)
    }

    /// The items that were still running at the last read, as they are now. Those close together share a page; one no
    /// longer at its position is read by its id, and forgotten when T3 Code removed it.
    async fn read_open(&mut self, mcp: &mut Option<Mcp>, cli: &Cli, thread: &str) -> Result<Vec<Value>> {
        let mut open: Vec<(u64, String)> = self.open.iter().map(|(id, position)| (*position, id.clone())).collect();
        open.sort_unstable();
        let mut items: Vec<Value> = Vec::new();
        while let Some(first) = open.first().map(|(position, _)| *position) {
            let last = open.iter().map(|(position, _)| *position).take_while(|position| *position < first + PAGE).last().unwrap_or(first);
            let (_, page) = read_page(mcp, cli, thread, "afterPosition", json!(before(first)), last - first + 1).await?;
            let read_to = page.iter().filter_map(position).max().unwrap_or(first).max(first);
            items.extend(page);
            let rest = open.split_off(open.partition_point(|(position, _)| *position <= read_to));
            for (_, id) in std::mem::replace(&mut open, rest) {
                if items.iter().any(|item| item_id(item) == Some(&id)) {
                    continue;
                }
                let arguments = json!({"threadId": thread, "view": "activity", "itemId": id, "maxCharsPerItem": ITEM_CHARS});
                let mut read = call(mcp, cli, "t3_thread_read", arguments).await?;
                match read.pointer_mut("/items/0").map(Value::take) {
                    Some(item) => items.push(item),
                    None => {
                        self.open.remove(&id);
                    }
                }
            }
        }
        Ok(items)
    }

    /// The events of `items` (one read) not sent yet, each with its item; moves the next read's start and notes
    /// the items still running.
    fn take(&mut self, mut items: Vec<Value>, thread: &str, run: &str) -> Vec<(EventBody, Value)> {
        items.sort_by_key(|item| position(item).unwrap_or(u64::MAX));
        let mut events = Vec::new();
        for item in &items {
            if item.get("sourceThreadId").and_then(Value::as_str).is_some_and(|source| source != thread) {
                continue;
            }
            let Some(item_run) = item.get("runId").and_then(Value::as_str) else { continue };
            if item_run != run && !self.earlier.contains(item_run) {
                if let Some(at) = place(item) {
                    let first = self.others.entry(item_run.to_string()).or_insert_with(|| at.clone());
                    if at.0 < first.0 {
                        *first = at;
                    }
                }
                continue;
            }
            let Some(id) = item_id(item) else { continue };
            let item_text = item.get("text").and_then(Value::as_str).unwrap_or_default();
            let complete = item.get("textTruncated").and_then(Value::as_bool) != Some(true);
            let kind = kind_of(item);
            if matches!(kind, Kind::Skipped) {
                continue;
            }
            let ended = ended(item);
            let sent = self.sent.get(id).copied();
            if ended || sent == Some(true) {
                self.open.remove(id);
            } else if let Some(position) = position(item) {
                self.open.insert(id.to_string(), position);
            }
            if sent == Some(true) || (sent == Some(false) && !ended) {
                continue;
            }
            match kind {
                Kind::Skipped => {}
                Kind::Plan => {
                    if self.plans.get(id).map(String::as_str) != Some(item_text) {
                        events.push((fill(EventBody::Plan { entries: Vec::new() }, item, item_text, complete), item.clone()));
                        self.plans.insert(id.to_string(), item_text.to_string());
                    }
                }
                Kind::Text(text) => {
                    if ended {
                        if !item_text.trim().is_empty() {
                            if item_run == run && item.get("type").and_then(Value::as_str) == Some("assistant_message") {
                                self.replies.push(Reply { id: Some(id.to_string()), text: item_text.to_string() });
                            }
                            events.push((fill(text(String::new()), item, item_text, complete), item.clone()));
                        }
                        self.sent.insert(id.to_string(), true);
                    }
                }
                // Its start waits for the command, which a later read has: a start is sent once.
                Kind::Tool { .. } if !ended && item.get("type").and_then(Value::as_str) == Some("command_execution") && command_of(item).is_none() => {}
                Kind::Tool { title, kind } => {
                    if sent.is_none() {
                        let started = EventBody::ToolStarted { id: id.to_string(), title: title.clone(), kind, input: None, locations: Vec::new() };
                        events.push((fill(started, item, item_text, complete), item.clone()));
                    }
                    if ended {
                        let status = if item.get("status").and_then(Value::as_str) == Some("completed") { "completed" } else { "failed" };
                        let finished = EventBody::ToolFinished { id: id.to_string(), status: status.into(), title: Some(title), output: None };
                        events.push((fill(finished, item, item_text, complete), item.clone()));
                    }
                    self.sent.insert(id.to_string(), ended);
                }
            }
        }
        // Also a lower position than before, when the items moved down.
        self.last = items.iter().filter_map(place).max().or(self.last.take());
        events
    }
}

/// One activity read of at most `limit` items from `position` on (`from`: `afterPosition` or `beforePosition`), and its
/// items.
async fn read_page(mcp: &mut Option<Mcp>, cli: &Cli, thread: &str, from: &str, position: Value, limit: u64) -> Result<(Value, Vec<Value>)> {
    let mut arguments = json!({"threadId": thread, "view": "activity", "limit": limit, "maxCharsPerItem": ITEM_CHARS});
    arguments[from] = position;
    let mut read = call(mcp, cli, "t3_thread_read", arguments).await?;
    let items = match read.get_mut("items").map(Value::take) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    Ok((read, items))
}

fn position(item: &Value) -> Option<u64> {
    item.get("position").and_then(Value::as_u64)
}

fn item_id(item: &Value) -> Option<&str> {
    item.get("itemId").and_then(Value::as_str)
}

/// The item's position and id.
fn place(item: &Value) -> Option<(u64, String)> {
    Some((position(item)?, item_id(item)?.to_string()))
}

/// The `afterPosition` of a read that starts at `position`.
fn before(position: u64) -> i64 {
    i64::try_from(position).unwrap_or(i64::MAX) - 1
}

/// Whether the item is done: T3 Code marks one that still runs `running`.
fn ended(item: &Value) -> bool {
    !matches!(item.get("status").and_then(Value::as_str), Some("running" | "pending" | "in_progress" | "starting"))
}

enum Kind {
    /// The prompt, T3's own notes and checkpoints, errors (which end a failed turn, [`errors_of`]) and requests to the
    /// user (a thread that waits on one ends the turn waiting, [`waiting`]).
    Skipped,
    /// A reply, a proposed plan (markdown) or a thought: the event for its text.
    Text(fn(String) -> EventBody),
    /// A to-do list: a `plan` event each time it changes.
    Plan,
    Tool {
        title: String,
        kind: Option<String>,
    },
}

/// The first line of a command item's command, from its text `$ <command>`; `None` while T3 Code has only the `$ `.
fn command_of(item: &Value) -> Option<String> {
    let line = item.get("text")?.as_str()?.trim_start().lines().next()?;
    let command = line.strip_prefix('$').unwrap_or(line).trim();
    (!command.is_empty()).then(|| command.to_string())
}

fn kind_of(item: &Value) -> Kind {
    let field = |key: &str| item.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
    let first_line = || field("text").and_then(|text| text.lines().next()).map(|line| line.trim().to_string());
    let item_type = field("type").unwrap_or("tool");
    match item_type {
        "user_message" | "checkpoint" | "notification" | "error" => Kind::Skipped,
        "system_notice" | "run_interrupt_request" | "run_interrupt_result" | "compaction" | "handoff" | "fork" | "thread_created" => Kind::Skipped,
        "approval_request" | "user_input_request" | "secret_request" | "link_request" => Kind::Skipped,
        "assistant_message" | "proposed_plan" => Kind::Text(|text| EventBody::MessageDelta { text }),
        "todo_list" => Kind::Plan,
        "reasoning" => Kind::Text(|text| EventBody::ThoughtDelta { text }),
        "command_execution" => Kind::Tool { title: command_of(item).unwrap_or_else(|| item_type.into()), kind: Some("execute".into()) },
        "file_change" => {
            Kind::Tool { title: first_line().or_else(|| field("title").map(str::to_string)).unwrap_or_else(|| item_type.into()), kind: Some("edit".into()) }
        }
        _ => {
            // A tool's text is its call as JSON, maybe cut off; only its name is needed.
            let name = || {
                let text = field("text")?;
                let rest = &text[text.find("\"toolName\"")? + "\"toolName\"".len()..];
                let rest = rest.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
                Some(rest[..rest.find('"')?].to_string())
            };
            Kind::Tool { title: field("title").map(str::to_string).or_else(name).unwrap_or_else(|| item_type.into()), kind: None }
        }
    }
}

/// `body` with what `text`, the item's text, says (T3 Code's `turnItemText`): a reply's or thought's text; a tool's
/// input and paths when it starts, its output when it ends. A command's text is `$ <command>` and its output; a file
/// change's is its path, `+N -M` and the diff; a to-do list's is its explanation and a `[<status>] <step>` line per
/// step; another tool's is JSON with `toolName`, `input` and `output`. Without `complete`, `text` is only its start.
fn fill(body: EventBody, item: &Value, text: &str, complete: bool) -> EventBody {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
    match body {
        EventBody::MessageDelta { .. } => EventBody::MessageDelta { text: format!("{text}\n\n") },
        EventBody::ThoughtDelta { .. } => EventBody::ThoughtDelta { text: format!("{text}\n\n") },
        EventBody::Plan { .. } => EventBody::Plan { entries: text.lines().filter_map(plan_entry).collect() },
        EventBody::ToolStarted { id, title, kind, .. } => {
            let input = (item_type == "dynamic_tool").then(|| call_of(text).0).flatten();
            let path = (item_type == "file_change").then(|| text.lines().next().map(str::trim).filter(|path| !path.is_empty())).flatten();
            EventBody::ToolStarted { id, title, kind, input, locations: path.map(str::to_string).into_iter().collect() }
        }
        EventBody::ToolFinished { id, status, title, .. } => {
            let output = output_of(item_type, text, complete).filter(|(output, _)| !output.is_empty());
            let output = output.map(|(output, whole)| if whole { cap_output(&output, 0) } else { cap_output_start(&output) });
            EventBody::ToolFinished { id, status, title, output }
        }
        body => body,
    }
}

/// The output in a tool's `text`, and whether it is whole; `complete`: the text is.
fn output_of(item_type: &str, text: &str, complete: bool) -> Option<(String, bool)> {
    match item_type {
        "command_execution" => text.split_once('\n').map(|(_, output)| (output.to_string(), complete)),
        "dynamic_tool" => call_of(text).1,
        _ => None,
    }
}

/// The `input` and `output` (with whether it is whole) of a tool call's JSON, which may be cut off anywhere: an input
/// that isn't whole is left out, an output is given as far as it goes. Output that isn't text is its JSON.
fn call_of(text: &str) -> (Option<Value>, Option<(String, bool)>) {
    let (mut input, mut output) = (None, None);
    let mut rest = text.trim_start().strip_prefix('{');
    while let Some((Value::String(key), after)) = rest.and_then(first_json) {
        let Some(value) = after.trim_start().strip_prefix(':').map(str::trim_start) else { break };
        let Some((parsed, after)) = first_json(value) else {
            if key == "output" {
                output = cut_json(value).map(|output| (output, false));
            }
            break;
        };
        match (key.as_str(), parsed) {
            (_, Value::Null) => {}
            ("input", parsed) => input = Some(parsed),
            ("output", Value::String(text)) => output = Some((text, true)),
            ("output", parsed) => output = Some((parsed.to_string(), true)),
            _ => {}
        }
        rest = after.trim_start().strip_prefix(',');
    }
    (input, output)
}

/// The JSON value `text` starts with, and what follows it; `None` when the value is cut off.
fn first_json(text: &str) -> Option<(Value, &str)> {
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let value = values.next()?.ok()?;
    Some((value, &text[values.byte_offset()..]))
}

/// A cut-off JSON value as text: a string's characters, without an escape the cut split; other JSON as it is.
fn cut_json(text: &str) -> Option<String> {
    if !text.starts_with('"') {
        return (!text.is_empty()).then(|| text.to_string());
    }
    // The longest escape, `\u1234`, loses at most 5 characters.
    (0..=5).find_map(|cut| serde_json::from_str(&format!("{}\"", text.get(..text.len().checked_sub(cut)?)?)).ok())
}

/// Whether a tool's event needs no more than `text`, the start of its item's text: its input or path and
/// [`OUTPUT_LIMIT`] bytes of output. A reply, thought or plan is needed whole.
fn enough(item: &Value, text: &str) -> bool {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
    match item_type {
        "command_execution" | "dynamic_tool" => output_of(item_type, text, false).is_some_and(|(output, _)| output.len() > OUTPUT_LIMIT),
        "file_change" => text.contains('\n'),
        _ => matches!(kind_of(item), Kind::Tool { .. }),
    }
}

/// A to-do list's step from its `[<status>] <step>` line; T3's `running` is ACP's `in_progress`. The explanation line
/// has no status and gives none.
fn plan_entry(line: &str) -> Option<PlanEntry> {
    let (status, content) = line.strip_prefix('[')?.split_once("] ")?;
    let status = if status == "running" { "in_progress" } else { status };
    Some(PlanEntry { content: content.trim().to_string(), status: status.to_string(), priority: String::new() })
}

/// The item's text, read on by its id where the activity read cut it off, and whether it is whole: `false` when a tool's
/// has [`enough`], or it goes on after [`TEXT_READS`] reads. An item that took those isn't read on again in the session ([`Cli::too_long`]): its text
/// stays as the read cut it off.
async fn full_text(mcp: &mut Option<Mcp>, cli: &Cli, thread: &str, item: &Value) -> Result<(String, bool)> {
    let mut text = item.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
    let mut next = item.get("nextTextOffset").and_then(Value::as_u64).filter(|_| item.get("textTruncated").and_then(Value::as_bool) == Some(true));
    let id = item.get("itemId").and_then(Value::as_str).unwrap_or_default();
    let key = (thread.to_string(), id.to_string());
    if next.is_some() && cli.too_long.lock().is_ok_and(|too_long| too_long.contains(&key)) {
        return Ok((text, false));
    }
    let mut reads = 0;
    while reads < TEXT_READS && !enough(item, &text) {
        let Some(offset) = next else { break };
        reads += 1;
        let arguments = json!({"threadId": thread, "view": "activity", "itemId": id, "textOffset": offset, "maxCharsPerItem": 20_000});
        let read = call(mcp, cli, "t3_thread_read", arguments).await?;
        let Some(part) = read.get("items").and_then(Value::as_array).and_then(|items| items.first()) else { break };
        text.push_str(part.get("text").and_then(Value::as_str).unwrap_or_default());
        next = part.get("nextTextOffset").and_then(Value::as_u64).filter(|_| part.get("textTruncated").and_then(Value::as_bool) == Some(true));
    }
    if next.is_some()
        && reads == TEXT_READS
        && !enough(item, &text)
        && let Ok(mut too_long) = cli.too_long.lock()
    {
        too_long.insert(key);
    }
    Ok((text, next.is_none()))
}

/// Sends what the thread did since the last poll: from its activity, else its replies from `t3 thread show`. The
/// activity is read only once `current`, the turn's run, shows.
async fn stream(state: &mut RunLoop<'_>, thread: &str, shown: &Value, current: bool, turn: u64) {
    let RunLoop { cli, reporter, mcp, follow, .. } = state;
    let mut replies = follow.take_new(shown);
    if current {
        follow.ran(RunState::of(shown).run);
    }
    let activity = &mut follow.activity;
    if !activity.off
        && current
        && let Some(run) = follow.run.clone()
    {
        let followed = activity.run.as_deref() == Some(run.as_str());
        let ended = activity.replies.len();
        // Each sign-in starts `t3`, so the activity isn't read while they fail either.
        let read = if backed_off(cli) { Err(backed_off_error()) } else { activity.read(mcp, cli, thread, &run).await };
        match read {
            Ok((events, skipped)) => {
                if skipped {
                    reporter.notice(Some(turn), NOT_ALL_SHOWN);
                }
                for (body, raw) in events {
                    reporter.event(Some(turn), body, Some(raw));
                }
                return;
            }
            Err(error) => {
                activity.off = true;
                activity.behind = false;
                reporter.notice(
                    Some(turn),
                    format!("could not read the T3 Code thread's activity, so this turn shows its replies but not its tool calls: {error}"),
                );
                // The activity sent the replies that had ended in it before this read: the others are new, also those
                // it saw still running.
                if followed {
                    activity.replies.truncate(ended);
                    follow.seen = std::mem::take(&mut activity.replies);
                    replies = follow.take_new(shown);
                }
            }
        }
    }
    if follow.activity.off || follow.activity.run.is_none() {
        for text in replies {
            reporter.event(Some(turn), EventBody::MessageDelta { text }, None);
        }
    }
}

/// Electron's note that the t3 launcher runs Node with app defaults, printed on every run.
pub(super) fn is_noise(line: &str) -> bool {
    line.contains(":ERROR:electron/") && line.contains("Node.js environment variables are disabled")
}

/// How to reach the session's T3 Code: the CLI, and the profile's linked environment ([`environment`]).
async fn cli_of(start: &Start, program: &Path, args: &[String]) -> Result<Cli> {
    let env = start.spec.env.iter().chain(&start.record.profile.env).map(|(key, value)| (key.clone(), value.clone())).collect();
    let mut cli = Cli {
        program: program.to_path_buf(),
        args: args.to_vec(),
        env,
        // Only where the CLI is started: a thread goes on after the session's directory is gone.
        cwd: if start.record.cwd.is_dir() { start.record.cwd.clone() } else { project_of(start) },
        environment: None,
        read_fallback_noted: Default::default(),
        restart_noted: Default::default(),
        sign_in_failed: Default::default(),
        too_long: Default::default(),
        starts: Default::default(),
    };
    if let Some(wanted) = &start.record.profile.environment {
        cli.environment = Some(environment(&cli, wanted).await?);
    }
    Ok(cli)
}

/// The linked environment `wanted` names, by id or else by label, from `t3 environment list --json`. Unknown, or not
/// `reachable` there: an error naming it, as a session never runs on this machine instead.
async fn environment(cli: &Cli, wanted: &str) -> Result<Environment> {
    let output = cli.output(&["environment", "list", "--json"]).await?;
    let Ok(Value::Array(links)) = serde_json::from_slice::<Value>(&output.stdout) else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let line = stderr.lines().rev().find(|line| !is_noise(line) && !line.trim().is_empty()).unwrap_or("its output is not a JSON list").trim().to_string();
        return Err(Error::Agent(format!(
            "could not list T3 Code's linked environments for {wanted} (`t3 environment list` exited with {}): {line}",
            output.status
        )));
    };
    let field = |link: &Value, key: &str| link.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let found = links.iter().find(|link| field(link, "environmentId") == wanted).or_else(|| links.iter().find(|link| field(link, "label") == wanted));
    let Some(link) = found else {
        let labels: Vec<String> = links.iter().map(|link| field(link, "label")).collect();
        let known = if labels.is_empty() { "none".to_string() } else { labels.join(", ") };
        return Err(Error::Invalid(format!("T3 Code has no linked environment {wanted} (linked: {known}); link it with `t3 environment link`")));
    };
    let found = Environment { id: field(link, "environmentId"), label: field(link, "label") };
    let status = field(link, "status");
    if status != "reachable" {
        let error = link.get("lastError").and_then(Value::as_str).map(|error| format!(": {error}")).unwrap_or_default();
        return Err(Error::Agent(format!(
            "the T3 Code environment {} doesn't answer (status '{status}'{error}); the session doesn't start, and never on this machine instead",
            found.label
        )));
    }
    Ok(found)
}

/// "T3 Code server", or the linked environment the session runs on.
fn server(cli: &Cli) -> String {
    cli.environment.as_ref().map_or_else(|| "T3 Code server".to_string(), |environment| format!("T3 Code environment {}", environment.label))
}

/// How [`show`] reads the thread.
fn reader(cli: &Cli) -> &'static str {
    if cli.environment.is_some() { "t3_thread_read" } else { "`t3 thread show`" }
}

/// Calls a T3 Code MCP tool, signing in on the first call; on the session's linked environment, if it has one.
async fn call(mcp: &mut Option<Mcp>, cli: &Cli, tool: &str, arguments: Value) -> Result<Value> {
    try_call(mcp, cli, tool, arguments).await.map_err(|failure| call_error(tool, failure))
}

/// The error of a failed call of `tool`.
fn call_error(tool: &str, failure: CallFailure) -> Error {
    match failure {
        CallFailure::Refused { message, .. } => Error::Agent(format!("T3 Code refused {tool}: {message}")),
        CallFailure::Lost(error) | CallFailure::Failed(error) => error,
    }
}

/// Names the session's linked environment, if it has one, in a call's `arguments`.
fn on_environment(cli: &Cli, arguments: &mut Value) {
    if let Some(environment) = &cli.environment {
        arguments["environmentId"] = json!(environment.id);
    }
}

/// [`call`], telling apart a call T3 Code refused, one whose answer was lost and one that didn't get through.
async fn try_call(mcp: &mut Option<Mcp>, cli: &Cli, tool: &str, mut arguments: Value) -> std::result::Result<Value, CallFailure> {
    on_environment(cli, &mut arguments);
    connected(mcp, cli).await.map_err(CallFailure::Failed)?.call(cli, tool, arguments).await
}

/// The session's connection to T3 Code: made on first use, and anew once T3 Code runs at another address. Checked before
/// each call and subscription, so nothing goes to another program that took the old port, and not after a failed one: a
/// call that may have run is never repeated under a new sign-in, where T3 Code would run it again. Only a send is
/// repeated, under its own sign-in ([`send`]), so no prompt runs twice. After a restart on the same port, [`Mcp::call`]
/// starts a new MCP session.
async fn connected<'a>(mcp: &'a mut Option<Mcp>, cli: &Cli) -> Result<&'a mut Mcp> {
    if cli.starts.stopped() {
        return Err(Error::Agent("the turn was stopped".into()));
    }
    if mcp.as_ref().is_some_and(|connected| connected.moved(cli)) {
        *mcp = None;
    }
    match mcp {
        Some(connected) => Ok(connected),
        None => Ok(mcp.insert(Mcp::connect(cli).await?)),
    }
}

/// The repository the session's thread belongs to: its project, else its directory.
fn project_of(start: &Start) -> PathBuf {
    start.record.project.clone().unwrap_or_else(|| start.record.cwd.clone())
}

/// The title the session's thread is started with: the profile's, else the session's name.
fn title_of(record: &crate::registry::SessionRecord) -> &str {
    record.profile.title.as_deref().unwrap_or(&record.name)
}

/// A request id for T3 Code: the same for the same session (`created` tells apart sessions of one name) and `what`.
fn request_id(start: &Start, what: &str) -> String {
    format!("harnessmux:{}:{}:{what}", start.record.name, start.record.created)
}

/// The worktree `cwd` is in when that is a linked worktree of `project`, not its main checkout.
async fn worktree_of(cwd: &Path, project: Option<&Path>) -> Option<PathBuf> {
    let project = project?;
    let mut git = tokio::process::Command::from(crate::registry::git(cwd));
    git.args(["rev-parse", "--path-format=absolute", "--show-toplevel"]).kill_on_drop(true);
    let output = crate::spawn::output(&mut git).await.ok().filter(|output| output.status.success())?;
    let top = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    (!crate::registry::same_dir(&top, project)).then_some(top)
}

struct Launched {
    thread: String,
    link: Option<String>,
    run: Option<String>,
}

/// Why [`launch`] gave no thread.
enum LaunchFailure {
    /// T3 Code refused it or was never asked: a new launch may follow.
    NotMade(Error),
    /// T3 Code was asked and its answer is lost, so it may have made the thread. Another launch, under the same request
    /// id, would get that thread without its own prompt.
    Unknown(Error),
}

impl From<Error> for LaunchFailure {
    fn from(error: Error) -> Self {
        Self::NotMade(error)
    }
}

impl From<CallFailure> for LaunchFailure {
    fn from(failure: CallFailure) -> Self {
        match failure {
            CallFailure::Refused { message, .. } => Self::NotMade(Error::Agent(format!("T3 Code refused t3_thread_launch: {message}"))),
            CallFailure::Lost(error) | CallFailure::Failed(error) => Self::Unknown(error),
        }
    }
}

/// Starts the session's thread with `t3_thread_launch`, in the runtime mode of the profile's permissions, with the
/// project's milestones open (the thread has no id yet): in `worktree`; else in a new worktree from the profile's `worktree_base`; else
/// on a linked environment in the project's checkout, and on this machine where the project's default puts it (no
/// `workspaceStrategy`, as `t3 thread start` sends, so T3 Code's default worktree setting applies). Without `text` the
/// thread gets no run; T3 Code returns the thread an earlier launch of the session made, whatever its prompt was.
async fn launch(state: &mut RunLoop<'_>, worktree: Option<&Path>, text: Option<&str>, turn: u64) -> std::result::Result<Launched, LaunchFailure> {
    let RunLoop { start, cli, reporter, mcp, live, .. } = state;
    let project_id = project_id(mcp, cli, &project_of(start)).await?;
    live.open(mcp, cli, json!({"projectIds": [project_id]}), turn, reporter).await;
    let profile = &start.record.profile;
    let strategy = match (worktree, &profile.worktree_base) {
        (Some(worktree), _) => Some(json!({"type": "existing_worktree", "worktreePath": worktree.display().to_string()})),
        (None, Some(base)) => {
            let mut strategy = json!({"type": "worktree", "baseRef": base});
            if let Some(branch) = &profile.branch {
                strategy["branch"] = json!(branch);
            }
            Some(strategy)
        }
        (None, None) if cli.environment.is_some() => Some(json!({"type": "root"})),
        (None, None) => None,
    };
    let mut arguments = json!({
        "title": title_of(&start.record),
        "projectId": project_id,
        "clientRequestId": request_id(start, "launch"),
    });
    if let Some(text) = text {
        arguments["message"] = json!(text);
        // T3 Code takes a schema only with a message.
        if let Some(schema) = &profile.output_schema {
            arguments["outputSchema"] = schema.clone();
        }
    }
    if let Some(strategy) = strategy {
        arguments["workspaceStrategy"] = strategy;
    }
    let mode = runtime_mode(&start.spec, profile.permissions)?;
    arguments["runtimeMode"] = json!(mode);
    if let (Some(provider), Some(model)) = (&profile.provider, &profile.model) {
        arguments["modelSelection"] = json!({"instanceId": provider, "model": model});
        let options: Vec<Value> = model_options(profile)
            .into_iter()
            .map(|(id, value)| {
                // As T3's CLI sends `--option id=value`.
                let value = match value.as_str() {
                    "true" => json!(true),
                    "false" => json!(false),
                    _ => json!(value),
                };
                json!({"id": id, "value": value})
            })
            .collect();
        if !options.is_empty() {
            arguments["modelSelection"]["options"] = json!(options);
        }
    }
    let launched = match try_call(mcp, cli, "t3_thread_launch", arguments.clone()).await {
        Ok(launched) => launched,
        // The thread's provider (the profile's, else the project's default) lacks the mode: T3 Code made no thread.
        Err(CallFailure::Refused { code, message }) => match offered_mode(code.as_deref(), &message, mode, profile.permissions) {
            Some(offered) => {
                reporter.notice(Some(turn), format!("T3 Code's provider doesn't offer runtime mode {mode}; the thread runs in {offered}"));
                arguments["runtimeMode"] = json!(offered);
                arguments["clientRequestId"] = json!(request_id(start, &format!("launch:{offered}")));
                try_call(mcp, cli, "t3_thread_launch", arguments).await?
            }
            None => return Err(CallFailure::Refused { code, message }.into()),
        },
        Err(failure) => return Err(failure.into()),
    };
    let text = |key: &str| launched.get(key).and_then(Value::as_str).map(str::to_string);
    let thread = text("threadId").ok_or_else(|| LaunchFailure::Unknown(Error::Agent(format!("T3 Code's t3_thread_launch named no thread: {launched}"))))?;
    Ok(Launched { thread, link: text("link").map(|link| web_link(&link)), run: text("runId") })
}

/// T3 Code's runtime modes, from the most careful; a missing `runtimeMode` gets the caller's, full access for harnessmux.
const RUNTIME_MODES: [&str; 3] = ["approval-required", "auto-accept-edits", "full-access"];

/// The T3 runtime mode of `permissions` from the agent's `modes`: an error when it has none for them, or one T3 Code
/// doesn't know or that allows more than they do (read-only: `approval-required`; workspace: up to
/// `auto-accept-edits`; full: any).
fn runtime_mode(spec: &AgentSpec, permissions: Permissions) -> Result<&str> {
    let allowed = allowed_modes(permissions);
    let Some(mode) = spec.mode_value(permissions) else {
        return Err(Error::Invalid(format!(
            "agent {} has no T3 runtime mode for --permissions {} (`modes` in agents.toml); without one T3 Code would give its thread full access",
            spec.name,
            permissions.as_str()
        )));
    };
    match RUNTIME_MODES.iter().position(|known| *known == mode) {
        Some(at) if at < allowed => Ok(mode),
        Some(_) => Err(Error::Invalid(format!("agent {}: T3 runtime mode {mode} allows more than --permissions {}", spec.name, permissions.as_str()))),
        None => Err(Error::Invalid(format!("agent {}: {mode} is not a T3 runtime mode ({})", spec.name, RUNTIME_MODES.join(", ")))),
    }
}

/// How many of [`RUNTIME_MODES`], from the most careful, `permissions` allow.
fn allowed_modes(permissions: Permissions) -> usize {
    match permissions {
        Permissions::Sealed => 0,
        Permissions::ReadOnly => 1,
        Permissions::Workspace => 2,
        Permissions::Full => 3,
    }
}

/// The mode to launch in instead of `requested` when T3 Code refused it as one the provider doesn't offer
/// (`invalid_request`: "Provider … does not offer runtime mode …. Use one of: a, b."): the broadest of the offered
/// modes below `requested` that `permissions` allow; none for another refusal.
fn offered_mode(code: Option<&str>, message: &str, requested: &str, permissions: Permissions) -> Option<&'static str> {
    if code != Some("invalid_request") || !message.contains("does not offer runtime mode") {
        return None;
    }
    let offered = message.rsplit_once("Use one of: ")?.1.trim_end_matches('.');
    let below = RUNTIME_MODES.iter().position(|known| *known == requested)?.min(allowed_modes(permissions));
    RUNTIME_MODES[..below].iter().rev().find(|known| offered.split(", ").any(|mode| mode.trim() == **known)).copied()
}

/// The profile's model options for T3: its effort as `effort`, which wins over an `effort` in its
/// `options` (T3 refuses an id given twice), then the `options`.
fn model_options(profile: &crate::Profile) -> Vec<(String, String)> {
    let effort = profile.effort.map(|effort| ("effort".to_string(), effort.to_string()));
    let has_effort = effort.is_some();
    let others = profile.options.iter().filter(|(id, _)| !has_effort || id.as_str() != "effort").map(|(id, value)| (id.clone(), value.clone()));
    effort.into_iter().chain(others).collect()
}

/// The id of the T3 Code project for `project`. On this machine: when `project` is in a git repository, the project
/// rooted at one of its checkouts (T3 Code launches a worktree only in a project whose root has it in `git worktree
/// list`), the one holding `project` first, else the main checkout, else the deepest workspace containing `project`
/// that lies in the repository; outside git the deepest workspace containing it, resolved here, as `t3 thread start`
/// finds it. On a linked environment (whose paths this machine may not have) the workspace that is `project`,
/// resolved or as written.
async fn project_id(mcp: &mut Option<Mcp>, cli: &Cli, project: &Path) -> Result<String> {
    let mut listed = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let mut arguments = json!({"limit": 100});
        if !cursor.is_null() {
            arguments["cursor"] = cursor;
        }
        let page = call(mcp, cli, "t3_project_list", arguments).await?;
        for project in page.get("projects").and_then(Value::as_array).into_iter().flatten() {
            if let (Some(root), Some(id)) = (project.get("workspaceRoot").and_then(Value::as_str), project.get("id").and_then(Value::as_str)) {
                listed.push((root.to_string(), id.to_string()));
            }
        }
        cursor = page.get("nextCursor").cloned().unwrap_or(Value::Null);
        if cursor.is_null() {
            break;
        }
    }
    if let Some(environment) = &cli.environment {
        let wanted = project.canonicalize().unwrap_or_else(|_| project.to_path_buf());
        return listed
            .iter()
            .find(|(root, _)| {
                let written = Path::new(root.trim_end_matches('/'));
                written.canonicalize().ok().as_deref() == Some(wanted.as_path()) || written == project || written == wanted
            })
            .map(|(_, id)| id.clone())
            .ok_or_else(|| {
                Error::Agent(format!("the T3 Code environment {} has no project for {}; add it there first", environment.label, project.display()))
            });
    }
    local_project(&listed, project, &checkouts(project).await)
}

/// The id among the `listed` projects (workspace root, id) for `project` on this machine, whose git repository has
/// the `checkouts` (main checkout first; none outside git); see [`project_id`].
fn local_project(listed: &[(String, String)], project: &Path, checkouts: &[PathBuf]) -> Result<String> {
    let wanted = project.canonicalize().unwrap_or_else(|_| project.to_path_buf());
    let resolved: Vec<(PathBuf, &str)> =
        listed.iter().filter_map(|(root, id)| Some((Path::new(root.trim_end_matches('/')).canonicalize().ok()?, id.as_str()))).collect();
    // A project at a checkout: the checkout holding `project` first, then by the checkouts' order.
    let at_checkout = resolved
        .iter()
        .filter_map(|(root, id)| {
            let index = checkouts.iter().position(|checkout| checkout == root)?;
            Some((!wanted.starts_with(root), index, *id))
        })
        .min();
    if let Some((_, _, id)) = at_checkout {
        return Ok(id.to_string());
    }
    let deepest = resolved.iter().filter(|(root, _)| wanted.starts_with(root)).max_by_key(|(root, _)| root.components().count());
    match (deepest, checkouts.first()) {
        (Some((root, id)), _) if checkouts.is_empty() || checkouts.iter().any(|checkout| root.starts_with(checkout)) => Ok(id.to_string()),
        (Some((root, _)), Some(main)) => Err(Error::Agent(format!(
            "T3 Code has no project for the git repository of {}: its project {} is not that repository, so T3 Code refuses its worktrees; add a project rooted at {} in T3 Code first",
            project.display(),
            root.display(),
            main.display()
        ))),
        (None, Some(main)) => {
            Err(Error::Agent(format!("T3 Code has no project for {}; add a project rooted at {} in T3 Code first", project.display(), main.display())))
        }
        (_, None) => Err(Error::Agent(format!("T3 Code has no project for {}; add it in T3 Code first", project.display()))),
    }
}

/// The checkouts of the git repository holding `path`, resolved: its main checkout first, then its linked worktrees;
/// none outside git.
async fn checkouts(path: &Path) -> Vec<PathBuf> {
    let mut git = tokio::process::Command::from(crate::registry::git(path));
    let output = crate::spawn::output(git.args(["worktree", "list", "--porcelain"]).kill_on_drop(true)).await;
    let Some(output) = output.ok().filter(|output| output.status.success()) else { return Vec::new() };
    let listed = String::from_utf8_lossy(&output.stdout);
    let mut checkouts: Vec<PathBuf> = listed.lines().filter_map(|line| line.strip_prefix("worktree ")).map(PathBuf::from).collect();
    // For a submodule git lists its git directory in place of its checkout.
    if let (Some(main), Some(project)) = (checkouts.first_mut(), crate::registry::project_of(path)) {
        *main = project;
    }
    checkouts.into_iter().map(|checkout| checkout.canonicalize().unwrap_or(checkout)).collect()
}

/// Moves the session's thread to T3's Settled group (it stays reachable by its link), only when its last run finished
/// and it doesn't wait for an answer; a thread that runs, waits, failed or was interrupted stays active. Returns the
/// thread's link.
pub async fn settle(spec: &AgentSpec, record: &crate::registry::SessionRecord) -> Result<String> {
    if spec.kind != crate::agents::AgentKind::T3 {
        return Err(Error::Invalid(format!("session {} runs {}; only t3 sessions have a thread to settle", record.name, record.agent)));
    }
    let thread = record.agent_session.clone().ok_or_else(|| Error::Invalid(format!("session {} has no T3 Code thread to settle", record.name)))?;
    let (program, args) = spec.launch_command().await?;
    let start = Start {
        spec: spec.clone(),
        record: record.clone(),
        resume: true,
        interrupted: false,
        follow_interrupted: false,
        session_dir: PathBuf::new(),
        registry: crate::registry::Registry::default(),
    };
    let cli = cli_of(&start, &program, &args).await?;
    let mut mcp = None;
    let shown = match show(&mut mcp, &cli, &thread, None).await {
        Shown::Thread(shown) => shown,
        Shown::Refused(message) => return Err(Error::Agent(format!("T3 Code refused to read the thread {thread}: {message}; not settled"))),
        Shown::Unreachable => {
            return Err(Error::Agent(format!("could not read the T3 Code thread {thread} with {}: T3 Code doesn't answer; not settled", reader(&cli))));
        }
        Shown::Unreadable(why) => return Err(Error::Agent(format!("could not read the T3 Code thread {thread} with {} ({why}); not settled", reader(&cli)))),
    };
    let state = RunState::of(&shown);
    let link = link(&shown).unwrap_or_else(|| thread.clone());
    let refused = if state.waiting {
        Some("waits for an answer".to_string())
    } else if state.running {
        Some("still runs".to_string())
    } else if state.status != "completed" {
        Some(format!("ended its last run with status '{}'", state.status))
    } else {
        None
    };
    if let Some(why) = refused {
        return Err(Error::Invalid(format!("the T3 Code thread {why}, so it stays active: {link}")));
    }
    call(&mut mcp, &cli, "t3_thread_organize", json!({"threadId": thread, "action": "settle"})).await?;
    Ok(link)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_thread_read_shows_as_thread_show_does_with_its_web_link() {
        let read = json!({
            "thread": {"threadId": "t 1", "status": "completed", "link": "[Fix](t3-thread://v2/env-1/t 1)"},
            "items": [
                {"position": 3, "itemId": "i3", "runId": "r1", "type": "assistant_message", "text": "Done."},
                {"position": 1, "itemId": "i1", "runId": "r1", "type": "user_message", "text": "Fix it"},
                {"position": 2, "runId": "r1", "type": "command_execution", "text": "$ ls"},
            ],
        });
        let shown = shown_of(&read).unwrap();
        assert_eq!(shown["thread"]["link"], "https://app.t3.codes/threads/env-1/t%201");
        assert_eq!(
            shown["messages"],
            json!([{"role": "user", "id": "i1", "runId": "r1", "text": "Fix it"}, {"role": "assistant", "id": "i3", "runId": "r1", "text": "Done."}])
        );
        assert_eq!(shown_of(&json!({"items": []})), None);
        assert_eq!(web_link("https://t3/t1"), "https://t3/t1");
    }

    #[tokio::test]
    async fn a_worktree_outside_its_repos_folder_gets_the_repos_project_not_a_parent_folders() {
        // GLIT-101 (HARN-86): ~/x/.lotar-worktrees/app/W is a worktree of ~/x/app; the T3 project ~/x is no git repository.
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let (repo, worktree) = (parent.join("app"), parent.join(".lotar-worktrees/app/W"));
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "first"]);
        // Relative: git can't create a worktree at a Windows verbatim path (\\?\C:\...), which canonicalize gives.
        git(&["worktree", "add", "-q", "-b", "agent/W", "../.lotar-worktrees/app/W"]);
        let of_repo = checkouts(&worktree).await;
        assert_eq!(of_repo, [repo.clone(), worktree.clone()]);
        let root = |path: &Path| path.display().to_string();
        let parent_project = (root(&parent), "parent".to_string());
        let repo_project = (root(&repo), "app".to_string());
        assert_eq!(local_project(&[parent_project.clone(), repo_project.clone()], &worktree, &of_repo).unwrap(), "app");
        assert_eq!(local_project(&[repo_project, parent_project.clone()], &repo, &of_repo).unwrap(), "app");
        let refused = local_project(std::slice::from_ref(&parent_project), &worktree, &of_repo).unwrap_err().to_string();
        assert!(refused.contains(&format!("add a project rooted at {}", repo.display())), "{refused}");
        // Outside git the deepest workspace holding the folder is its project, as before.
        let plain = parent.join("notes");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(local_project(&[parent_project], &plain, &checkouts(&plain).await).unwrap(), "parent");
    }

    #[tokio::test]
    async fn a_submodule_gets_the_project_at_its_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let sub = crate::registry::tests::submodule_in(dir.path()).canonicalize().unwrap();
        let project = crate::registry::project_of(&sub);
        assert_eq!(worktree_of(&sub, project.as_deref()).await, None, "a submodule's checkout is no linked worktree");
        let of_sub = checkouts(&sub).await;
        assert_eq!(of_sub, std::slice::from_ref(&sub));
        let listed = [(sub.parent().unwrap().display().to_string(), "parent".to_string()), (sub.display().to_string(), "sub".to_string())];
        assert_eq!(local_project(&listed, &sub, &of_sub).unwrap(), "sub");
    }

    /// A t3 CLI run as `/bin/sh <script>` in `dir`, with MCP backed off (HARN-39), so reads go straight to `t3 thread show`.
    #[cfg(unix)]
    fn script_cli(script: &Path, dir: &Path) -> Cli {
        Cli {
            program: "/bin/sh".into(),
            args: vec![script.display().to_string()],
            env: Default::default(),
            cwd: dir.into(),
            environment: None,
            read_fallback_noted: Default::default(),
            restart_noted: Default::default(),
            sign_in_failed: std::sync::Mutex::new(Some(Instant::now())),
            too_long: Default::default(),
            starts: Default::default(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn thread_show_runs_the_t3_command_with_its_args() {
        // A t3 command with arguments, as `env t3` or a profile's `command: /bin/sh` with `args: [<t3>]` (HARN-43).
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("t3");
        std::fs::write(&script, "[ \"$*\" = 'thread show t1 --json --messages 20' ] && echo '{\"thread\": {\"id\": \"t1\"}}'\n").unwrap();
        let cli = script_cli(&script, dir.path());
        match show(&mut None, &cli, "t1", None).await {
            Shown::Thread(shown) => assert_eq!(shown["thread"]["id"], "t1"),
            _ => panic!("thread show didn't get the thread"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_thread_show_kills_its_t3() {
        // lotar drops `settle` after a time limit (HARN-48): the `t3 thread show` it waited on must not keep running.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("t3");
        let pid = dir.path().join("pid");
        std::fs::write(&script, format!("echo $$ > {:?}\nexec sleep 30\n", pid)).unwrap();
        let cli = script_cli(&script, dir.path());
        let mut mcp = None;
        let started = Instant::now();
        let mut read = Box::pin(show(&mut mcp, &cli, "t1", None));
        let pid = loop {
            assert!(tokio::time::timeout(Duration::from_millis(50), &mut read).await.is_err(), "thread show ended before the sleep");
            if let Ok(pid) = std::fs::read_to_string(&pid)
                && !pid.trim().is_empty()
            {
                break pid.trim().to_string();
            }
            assert!(started.elapsed() < Duration::from_secs(10), "the fake t3 didn't start");
        };
        drop(read);
        // Gone, or a zombie that tokio reaps later: either way it no longer runs.
        let running = || {
            let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", &pid]).output().unwrap();
            let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
            !stat.is_empty() && !stat.starts_with('Z')
        };
        let dropped = Instant::now();
        while running() {
            assert!(dropped.elapsed() < Duration::from_secs(5), "t3 {pid} still runs after its read was dropped");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[test]
    fn usage_limit_notice_gives_the_reset() {
        // The items of a run T3 Code paused on Claude's weekly limit (2026-11-23, lotar DEV-855), ids shortened.
        let notice = |id: &str| {
            json!({"runId": "r1", "type": "system_notice", "itemId": id, "updatedAt": "2026-11-23T08:55:39.479Z",
                "text": "Claude usage limit reached. This turn is paused until the 7-day limit resets in 31h 5m."})
        };
        let error = json!({"runId": "r1", "type": "error", "itemId": "turn-item:terminal-failure:r1", "title": "Usage limit reached",
            "text": "Claude API rate limit reached. Try again later."});
        let read = json!({"items": [notice("turn-item:provider:claudeAgent:native-item:usage-limit%3Aprovider-turn%3Ar1:seven_day:1795536000"), error]});
        assert_eq!(errors_of(&read, Some("r1")), "Usage limit reached: Claude API rate limit reached. Try again later.");
        assert_eq!(resets_of(&read, Some("r1")).as_deref(), Some("2026-11-24T16:00:00.000Z"));
        assert_eq!(resets_of(&read, Some("r2")), None);
        // Without the epoch in its id, the text's "resets in" counts from the notice.
        let read = json!({"items": [notice("turn-item:usage-limit:r1"), error]});
        assert_eq!(resets_of(&read, Some("r1")).as_deref(), Some("2026-11-24T16:00:39.000Z"));
        assert_eq!(resets_of(&json!({"items": [error]}), Some("r1")), None);
    }

    #[test]
    fn effort_and_options_become_t3_model_options_with_effort_winning() {
        let mut profile = crate::Profile { effort: Some(crate::profile::Effort::High), ..Default::default() };
        profile.options.insert("effort".into(), "low".into());
        profile.options.insert("fastMode".into(), "true".into());
        let pair = |id: &str, value: &str| (id.to_string(), value.to_string());
        assert_eq!(model_options(&profile), [pair("effort", "high"), pair("fastMode", "true")]);
        profile.effort = None;
        assert_eq!(model_options(&profile), [pair("effort", "low"), pair("fastMode", "true")]);
    }

    #[test]
    fn stderr_names_the_thread_and_electron_noise_is_dropped() {
        assert!(is_noise("[1111/090522.026791:ERROR:electron/shell/app/node_main.cc:154] Node.js environment variables are disabled because x"));
    }

    #[test]
    fn following_a_thread_reports_each_new_reply_of_the_run_once() {
        let mut follow = Follow::default();
        let show = |messages: Value| json!({"thread": {"activeRunId": "r1", "link": "https://t3/x"}, "messages": messages});
        let first = show(json!([{"role": "user", "runId": "r1", "text": "do it"}, {"role": "assistant", "runId": "r1", "text": "On it"}]));
        assert_eq!(follow.take_new(&first), ["On it\n\n"]);
        assert!(follow.take_new(&first).is_empty());
        let second = show(
            json!([{"role": "assistant", "runId": "r0", "text": "old"}, {"role": "assistant", "runId": "r1", "text": "On it"}, {"role": "assistant", "runId": "r1", "text": "Done"}]),
        );
        assert_eq!(follow.take_new(&second), ["Done\n\n"]);
        assert_eq!(follow.link.as_deref(), Some("https://t3/x"));
    }

    /// HARN-179: a read holds the newest [`MESSAGES`] messages only, with ids over MCP and without from `t3 thread show`.
    #[test]
    fn replies_past_the_newest_messages_a_read_holds_are_each_reported_once() {
        // The thread's messages up to `last`, as a read shows them: every fifth is the user's, every third reply "ok".
        let read = |last: usize, ids: bool| {
            let message = |n: usize| {
                let role = if n.is_multiple_of(5) { "user" } else { "assistant" };
                let mut message = json!({"role": role, "runId": "r1", "text": if n.is_multiple_of(3) { "ok".to_string() } else { format!("m{n}") }});
                if ids {
                    message["id"] = json!(format!("i{n}"));
                }
                message
            };
            let first = (last + 1).saturating_sub(MESSAGES as usize).max(1);
            json!({"thread": {"activeRunId": "r1"}, "messages": (first..=last).map(message).collect::<Vec<_>>()})
        };
        let replies: Vec<String> = (1..=60).filter(|n| n % 5 != 0).map(|n| if n % 3 == 0 { "ok\n\n".to_string() } else { format!("m{n}\n\n") }).collect();
        // Reads with ids, without, and by turns, as when single MCP reads fail.
        for with_ids in [|_| true, |_| false, |last: usize| last.is_multiple_of(2)] {
            let mut follow = Follow::default();
            let mut taken = Vec::new();
            for last in (1..=60).filter(|n| n % 7 != 0) {
                taken.extend(follow.take_new(&read(last, with_ids(last))));
                assert!(follow.take_new(&read(last, with_ids(last + 1))).is_empty());
            }
            assert_eq!(taken, replies);
        }
    }

    #[test]
    fn a_reply_that_grew_since_the_last_read_isnt_reported_again() {
        let mut follow = Follow::default();
        let show = |texts: &[&str]| json!({"thread": {"activeRunId": "r1"}, "messages": texts.iter().map(|text| json!({"role": "assistant", "runId": "r1", "text": text})).collect::<Vec<_>>()});
        assert_eq!(follow.take_new(&show(&["On it", "Work"])), ["On it\n\n", "Work\n\n"]);
        assert_eq!(follow.take_new(&show(&["Working", "Done"])), ["Done\n\n"]);
        assert!(follow.take_new(&show(&["Working", "Done"])).is_empty());
    }

    /// The position of the last item `activity` read.
    fn last(activity: &Activity) -> Option<u64> {
        activity.last.as_ref().map(|(position, _)| *position)
    }

    #[test]
    fn a_runs_activity_becomes_its_tool_calls_thoughts_and_replies_once_in_order() {
        let item = |position: u64, id: &str, kind: &str, status: &str, text: &str| json!({"position": position, "itemId": id, "runId": "r1", "type": kind, "status": status, "title": null, "text": text});
        let mut activity = Activity::default();
        let first = vec![
            item(3, "c1", "command_execution", "running", "$ cargo test\nrunning 3 tests"),
            item(1, "u1", "user_message", "completed", "Fix it"),
            item(2, "th1", "reasoning", "completed", "Looking at the tests."),
            json!({"position": 0, "itemId": "old", "runId": "r0", "type": "command_execution", "status": "completed", "text": "$ ls"}),
            json!({"position": 4, "itemId": "kid", "runId": "r1", "sourceThreadId": "child", "type": "command_execution", "status": "running", "text": "$ ls"}),
        ];
        let bodies = |events: Vec<(EventBody, Value)>| events.into_iter().map(|(body, _)| body).collect::<Vec<_>>();
        let started = |id: &str, title: &str, kind: Option<&str>, locations: &[&str]| EventBody::ToolStarted {
            id: id.into(),
            title: title.into(),
            kind: kind.map(str::to_string),
            input: None,
            locations: locations.iter().map(|path| path.to_string()).collect(),
        };
        let finished = |id: &str, status: &str, title: &str, output: Option<&str>| EventBody::ToolFinished {
            id: id.into(),
            status: status.into(),
            title: Some(title.into()),
            output: output.map(str::to_string),
        };
        assert_eq!(
            bodies(activity.take(first.clone(), "t1", "r1")),
            [EventBody::ThoughtDelta { text: "Looking at the tests.\n\n".into() }, started("c1", "cargo test", Some("execute"), &[])]
        );
        // The running command is read again until it ends; another thread's isn't.
        assert_eq!((last(&activity), activity.open.clone()), (Some(4), HashMap::from([("c1".to_string(), 3)])));
        assert!(activity.take(first, "t1", "r1").is_empty());
        let second = vec![
            item(3, "c1", "command_execution", "completed", "$ cargo test\nok"),
            item(5, "e1", "file_change", "failed", "/work/repo/src/lib.rs\n@@ -1 +1 @@"),
            json!({"position": 6, "itemId": "d1", "runId": "r1", "type": "dynamic_tool", "status": "completed", "title": null, "text": "{\n  \"toolName\": \"mcp__t3-code__t3_thread_read\",\n  \"input\": {\"thr"}),
            item(7, "m1", "assistant_message", "running", "Done"),
        ];
        assert_eq!(
            bodies(activity.take(second.clone(), "t1", "r1")),
            [
                finished("c1", "completed", "cargo test", Some("ok")),
                started("e1", "/work/repo/src/lib.rs", Some("edit"), &["/work/repo/src/lib.rs"]),
                finished("e1", "failed", "/work/repo/src/lib.rs", None),
                // A tool's JSON cut off by the read gives no input or output here; [`Activity::read`] reads it whole.
                started("d1", "mcp__t3-code__t3_thread_read", None, &[]),
                finished("d1", "completed", "mcp__t3-code__t3_thread_read", None),
            ]
        );
        // A reply is sent once it has ended, whole.
        assert_eq!((last(&activity), activity.open.clone()), (Some(7), HashMap::from([("m1".to_string(), 7)])));
        let mut third = second;
        third[3]["status"] = json!("completed");
        assert_eq!(bodies(activity.take(third, "t1", "r1")), [EventBody::MessageDelta { text: "Done\n\n".into() }]);
        assert!(activity.open.is_empty());
        assert!(activity.take(Vec::new(), "t1", "r1").is_empty());
        assert_eq!(last(&activity), Some(7));
    }

    /// HARN-159: a poll may read a later run's items before the thread shows that run.
    #[test]
    fn a_later_runs_items_read_before_it_shows_are_sent_once_it_does() {
        let item = |position: u64, run: &str, kind: &str, status: &str| json!({"position": position, "itemId": format!("i{position}"), "runId": run, "type": kind, "status": status, "text": "$ ls"});
        let ids = |events: Vec<(EventBody, Value)>| events.iter().map(|(_, item)| position(item).unwrap()).collect::<Vec<_>>();
        let mut activity = Activity::default();
        activity.follow("r1");
        let items = vec![
            item(1, "r1", "command_execution", "running"),
            item(2, "r1", "assistant_message", "completed"),
            item(3, "r2", "assistant_message", "completed"),
            item(4, "r2", "assistant_message", "completed"),
        ];
        assert_eq!(ids(activity.take(items.clone(), "t1", "r1")), [1, 2]);
        assert_eq!((last(&activity), activity.replies.len()), (Some(4), 1));
        activity.follow("r2");
        // The next read starts at r2's first item; r1's command is still open, and a fallback counts r2's replies only.
        assert_eq!((last(&activity), activity.replies.len(), activity.open.contains_key("i1")), (Some(3), 0, true));
        assert_eq!(ids(activity.take(items, "t1", "r2")), [3, 4]);
        assert_eq!((last(&activity), activity.replies.len()), (Some(4), 2));
    }

    /// HARN-447: T3 Code shows a command's item as `$ ` before the command is there.
    #[test]
    fn a_command_starts_once_its_text_is_there_or_it_ends() {
        let item = |position: u64, status: &str, text: &str| json!({"position": position, "itemId": format!("c{position}"), "runId": "r1", "type": "command_execution", "status": status, "title": null, "text": text});
        let sent = |events: Vec<(EventBody, Value)>| {
            let line = |body| match body {
                EventBody::ToolStarted { id, title, .. } => format!("{id} started {title}"),
                EventBody::ToolFinished { id, title, output, .. } => format!("{id} finished {} {output:?}", title.unwrap()),
                body => panic!("{body:?}"),
            };
            events.into_iter().map(|(body, _)| line(body)).collect::<Vec<_>>()
        };
        let mut activity = Activity::default();
        let waiting = vec![item(1, "running", "$ "), item(2, "running", "$ "), item(3, "running", ""), item(4, "running", "$ ls"), item(5, "running", "$ \n")];
        // The commands not there yet hold nothing else back, and are read again.
        assert_eq!(sent(activity.take(waiting.clone(), "t1", "r1")), ["c4 started ls"]);
        assert_eq!(activity.open.len(), 5);
        assert!(activity.take(waiting, "t1", "r1").is_empty());
        let next =
            vec![item(1, "running", "$ $HOME/bin/x"), item(2, "completed", "$ cargo test\nok"), item(3, "failed", "$ "), item(5, "failed", "$ \nno shell")];
        assert_eq!(
            sent(activity.take(next, "t1", "r1")),
            [
                "c1 started $HOME/bin/x",
                "c2 started cargo test",
                "c2 finished cargo test Some(\"ok\")",
                "c3 started command_execution",
                "c3 finished command_execution None",
                "c5 started command_execution",
                "c5 finished command_execution Some(\"no shell\")",
            ]
        );
        assert_eq!(sent(activity.take(vec![item(1, "completed", "$ $HOME/bin/x")], "t1", "r1")), ["c1 finished $HOME/bin/x None"]);
        assert_eq!(activity.open.len(), 1);
    }

    #[test]
    fn a_t3_tool_is_named_by_its_title_else_by_what_it_ran() {
        let title = |item: Value| match kind_of(&item) {
            Kind::Tool { title, .. } => title,
            _ => panic!("not a tool: {item}"),
        };
        assert_eq!(title(json!({"type": "dynamic_tool", "title": "Read /work/repo/a.rs", "text": "{\"toolName\": \"Read\"}"})), "Read /work/repo/a.rs");
        assert_eq!(title(json!({"type": "dynamic_tool", "title": null, "text": "{\"toolName\": \"Grep\", \"input\": {"})), "Grep");
        assert_eq!(title(json!({"type": "web_search", "title": null, "text": ""})), "web_search");
        // A file change is named by its path; some adapters (Pi) title it by the tool, `edit` or `write`.
        assert_eq!(title(json!({"type": "file_change", "title": "edit", "text": "/work/repo/a.rs\n+1 -0\n@@ -1 +1,2 @@"})), "/work/repo/a.rs");
        assert_eq!(title(json!({"type": "file_change", "title": "write", "text": null})), "write");
        assert!(matches!(kind_of(&json!({"type": "error", "text": "limit"})), Kind::Skipped));
    }

    #[test]
    fn t3s_notes_and_requests_send_nothing_and_its_searches_and_subagents_are_tools() {
        let notes = ["system_notice", "run_interrupt_request", "run_interrupt_result", "compaction", "handoff", "fork", "thread_created"];
        let requests = ["approval_request", "user_input_request", "secret_request", "link_request"];
        for item_type in notes.into_iter().chain(requests) {
            assert!(matches!(kind_of(&json!({"type": item_type, "text": "x"})), Kind::Skipped), "{item_type}");
        }
        for item_type in ["file_search", "web_search", "subagent", "dynamic_tool"] {
            assert!(matches!(kind_of(&json!({"type": item_type, "text": "x"})), Kind::Tool { .. }), "{item_type}");
        }
        let Kind::Text(text) = kind_of(&json!({"type": "proposed_plan", "text": "# Plan"})) else { panic!() };
        assert_eq!(text("# Plan".into()), EventBody::MessageDelta { text: "# Plan".into() });
        assert!(matches!(kind_of(&json!({"type": "todo_list", "text": "[pending] a"})), Kind::Plan));
    }

    #[test]
    fn a_t3_todo_list_is_a_plan_sent_each_time_it_changes() {
        let item = |status: &str, text: &str| json!({"position": 1, "itemId": "p1", "runId": "r1", "type": "todo_list", "status": status, "title": null, "text": text});
        let entry = |content: &str, status: &str| PlanEntry { content: content.into(), status: status.into(), priority: String::new() };
        let mut activity = Activity::default();
        let first = item("running", "Fix the tests first.\n[running] Run the tests\n[pending] Fix the failure");
        assert_eq!(
            activity.take(vec![first.clone()], "t1", "r1").into_iter().map(|(body, _)| body).collect::<Vec<_>>(),
            [EventBody::Plan { entries: vec![entry("Run the tests", "in_progress"), entry("Fix the failure", "pending")] }]
        );
        assert!(activity.take(vec![first], "t1", "r1").is_empty());
        let done = item("completed", "[completed] Run the tests\n[completed] Fix the failure");
        assert_eq!(
            activity.take(vec![done.clone()], "t1", "r1").into_iter().map(|(body, _)| body).collect::<Vec<_>>(),
            [EventBody::Plan { entries: vec![entry("Run the tests", "completed"), entry("Fix the failure", "completed")] }]
        );
        assert!(activity.take(vec![done], "t1", "r1").is_empty());
    }

    #[test]
    fn a_t3_tools_input_paths_and_output_come_from_its_text() {
        let started = EventBody::ToolStarted { id: "x".into(), title: "x".into(), kind: None, input: None, locations: Vec::new() };
        let finished = EventBody::ToolFinished { id: "x".into(), status: "completed".into(), title: None, output: None };
        let item = |kind: &str| json!({"type": kind});
        let call = json!({"toolName": "Read", "input": {"file_path": "/work/repo/a.rs"}, "output": "fn main() {}"}).to_string();
        let EventBody::ToolStarted { input, .. } = fill(started.clone(), &item("dynamic_tool"), &call, true) else { panic!() };
        assert_eq!(input, Some(json!({"file_path": "/work/repo/a.rs"})));
        let EventBody::ToolFinished { output, .. } = fill(finished.clone(), &item("dynamic_tool"), &call, true) else { panic!() };
        assert_eq!(output.as_deref(), Some("fn main() {}"));
        // Output that isn't text is its JSON.
        let call = json!({"toolName": "Grep", "input": {}, "output": {"matches": 2}}).to_string();
        let EventBody::ToolFinished { output, .. } = fill(finished.clone(), &item("dynamic_tool"), &call, true) else { panic!() };
        assert_eq!(output.as_deref(), Some(r#"{"matches":2}"#));
        let EventBody::ToolStarted { locations, input, .. } = fill(started, &item("file_change"), "/work/repo/a.rs\n+1 -0", true) else { panic!() };
        assert_eq!((locations, input), (vec!["/work/repo/a.rs".to_string()], None));
        // A command's output is what follows its `$ ` line, capped like any tool's.
        let EventBody::ToolFinished { output, .. } = fill(finished.clone(), &item("command_execution"), "$ ls", true) else { panic!() };
        assert_eq!(output, None);
        let long = format!("$ yes\n{}", "y\n".repeat(OUTPUT_LIMIT));
        let EventBody::ToolFinished { output, .. } = fill(finished.clone(), &item("command_execution"), &long, true) else { panic!() };
        assert!(output.unwrap().ends_with(&format!("… [{} more bytes]", OUTPUT_LIMIT)));
        // A call cut off anywhere gives its input once that is whole, and its output as far as it goes.
        let call = r#"{"toolName":"shot","input":{"output":1},"output":"a\"\u00e9b"}"#;
        let input = Some(json!({"output": 1}));
        assert_eq!(call_of(call), (input.clone(), Some(("a\"éb".into(), true))));
        assert_eq!(call_of(&call[..call.find("1}").unwrap()]), (None, None));
        let escape = call.find(r"\u00e9").unwrap();
        for cut in escape..escape + 6 {
            assert_eq!(call_of(&call[..cut]), (input.clone(), Some(("a\"".into(), false))), "{cut}");
        }
        assert_eq!(call_of(&call[..call.find(r#"\""#).unwrap() + 1]), (input, Some(("a".into(), false))));
        // Output that isn't text is its JSON so far; null is none.
        assert_eq!(call_of(r#"{"toolName":"x","input":null,"output":{"content":[{"da"#), (None, Some((r#"{"content":[{"da"#.into(), false))));
        assert_eq!(call_of(r#"{"toolName":"x","output":null}"#), (None, None));
        // The start of an output says that its length isn't known.
        let EventBody::ToolFinished { output, .. } = fill(finished, &item("command_execution"), &long, false) else { panic!() };
        assert!(output.unwrap().ends_with(&format!("… [at least {} more bytes]", OUTPUT_LIMIT)));
        // A file change needs only its path, a search nothing of its text.
        assert!(enough(&item("file_change"), "/work/repo/a.rs\n+1") && enough(&item("web_search"), "{"));
        assert!(!enough(&item("command_execution"), "$ ls\na") && !enough(&item("reasoning"), &long));
    }

    #[test]
    fn the_interrupted_turns_thread_is_the_newest_with_the_title_made_since_it_began() {
        let threads = json!([
            {"threadId": "old", "title": "DEV-1 Fix", "createdAt": "2026-11-14T09:00:00.000Z"},
            {"threadId": "other", "title": "DEV-2 Other", "createdAt": "2026-11-14T10:00:02.000Z"},
            {"threadId": "t1", "title": "DEV-1 Fix", "createdAt": "2026-11-14T10:00:01.000Z"}
        ]);
        let none = Others::default();
        assert_eq!(thread_made_since(&threads, "DEV-1 Fix", "2026-11-14T10:00:00.000Z", &none), Ok(Some("t1".into())));
        assert_eq!(thread_made_since(&threads, "DEV-1 Fix", "2026-11-14T11:00:00.000Z", &none), Ok(None));
    }

    #[test]
    fn a_thread_another_session_saved_or_waits_for_is_not_taken() {
        let threads = json!([
            {"threadId": "mine", "title": "DEV-1 Fix", "createdAt": "2026-11-14T10:00:01.000Z"},
            {"threadId": "theirs", "title": "DEV-1 Fix", "createdAt": "2026-11-14T10:00:03.000Z"}
        ]);
        let since = "2026-11-14T10:00:00.000Z";
        // Another session saved the newer thread.
        let saved = Others { saved: vec!["theirs".into()], waiting: vec![] };
        assert_eq!(thread_made_since(&threads, "DEV-1 Fix", since, &saved), Ok(Some("mine".into())));
        // Another session asked after this one and waits too: each gets the thread made in its turn.
        let later = Others { saved: vec![], waiting: vec!["2026-11-14T10:00:02.000Z".into()] };
        assert_eq!(thread_made_since(&threads, "DEV-1 Fix", since, &later), Ok(Some("mine".into())));
        assert_eq!(
            thread_made_since(&threads, "DEV-1 Fix", "2026-11-14T10:00:02.000Z", &Others { saved: vec![], waiting: vec![since.into()] }),
            Ok(Some("theirs".into()))
        );
        // Two waiting sessions and one thread: either could own it, so none is taken.
        let one = json!([{"threadId": "t1", "title": "DEV-1 Fix", "createdAt": "2026-11-14T10:00:03.000Z"}]);
        let why = thread_made_since(&one, "DEV-1 Fix", since, &later).unwrap_err();
        assert!(why.contains("t1"), "{why}");
        // Neither got a thread: T3 made none.
        assert_eq!(thread_made_since(&json!([]), "DEV-1 Fix", since, &later), Ok(None));
    }

    #[test]
    fn an_ended_session_with_a_stale_ask_does_not_wait() {
        let dir = tempfile::tempdir().unwrap();
        let profile = crate::profile::Profile { title: Some("DEV-1 Fix".into()), ..Default::default() };
        let record = |name: &str| crate::registry::SessionRecord::new(name, "t3", dir.path(), profile.clone()).unwrap();
        let mut ended = record("ended");
        ended.agent_session_asked = Some("2026-11-14T09:00:00.000Z".into());
        ended.state = crate::registry::SessionState::Ended;
        let mut done = record("done");
        done.agent_session = Some("theirs".into());
        done.state = crate::registry::SessionState::Ended;
        let mut waiting = record("waiting");
        waiting.agent_session_asked = Some("2026-11-14T10:00:02.000Z".into());
        let others = Others::from_records(vec![ended, done, waiting, record("me")], "me", "DEV-1 Fix");
        assert_eq!(others.saved, ["theirs"]);
        assert_eq!(others.waiting, ["2026-11-14T10:00:02.000Z"]);
    }

    #[test]
    fn a_session_record_that_cannot_be_read_fails_the_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(dir.path().to_path_buf());
        let profile = crate::profile::Profile { title: Some("DEV-1 Fix".into()), ..Default::default() };
        let mut theirs = crate::registry::SessionRecord::new("theirs", "t3", dir.path(), profile).unwrap();
        theirs.agent_session = Some("t1".into());
        registry.save(&theirs).unwrap();
        assert_eq!(Others::of(&registry, "me", "DEV-1 Fix").unwrap().saved, ["t1"]);
        std::fs::write(registry.record_path("theirs"), "{not json").unwrap();
        let why = Others::of(&registry, "me", "DEV-1 Fix").unwrap_err();
        assert!(why.contains("theirs.json"), "{why}");
    }

    #[test]
    fn an_unreachable_server_is_said_once_and_given_up_after_server_wait() {
        let start = Instant::now();
        let mut wait = ReadWait::default();
        assert_eq!(wait.unreachable(start), Wait::Say);
        assert_eq!(wait.unreachable(start + SERVER_WAIT - Duration::from_secs(1)), Wait::Retry);
        assert_eq!(wait.unreachable(start + SERVER_WAIT), Wait::GiveUp);
        wait.ok();
        assert_eq!(wait.unreachable(start + SERVER_WAIT), Wait::Say, "a good read starts the wait over");
    }

    #[test]
    fn an_unreadable_thread_is_said_at_read_attempts_and_given_up_after_read_wait() {
        let start = Instant::now();
        let mut wait = ReadWait::default();
        assert_eq!(wait.unreadable(start), Wait::Retry);
        assert_eq!(wait.unreadable(start + READ_WAIT), Wait::Retry, "fewer than READ_ATTEMPTS reads don't give up");
        let mut wait = ReadWait::default();
        assert_eq!(wait.unreadable(start), Wait::Retry);
        assert_eq!(wait.unreadable(start), Wait::Retry);
        assert_eq!(wait.unreadable(start), Wait::Say);
        assert_eq!(wait.unreadable(start + READ_WAIT - Duration::from_secs(1)), Wait::Retry);
        assert_eq!(wait.unreadable(start + READ_WAIT), Wait::GiveUp);
        wait.ok();
        assert_eq!(wait.unreadable(start + READ_WAIT), Wait::Retry, "a good read starts the count over");
    }

    #[test]
    fn unreachable_and_unreadable_waits_are_apart() {
        let start = Instant::now();
        let mut wait = ReadWait::default();
        assert_eq!(wait.unreachable(start), Wait::Say);
        assert_eq!(wait.unreadable(start + SERVER_WAIT), Wait::Retry);
        assert_eq!(wait.unreachable(start + SERVER_WAIT), Wait::GiveUp);
    }

    #[test]
    fn a_run_waits_for_an_answer_or_ends_with_its_last_reply() {
        let waiting = RunState::of(&json!({"thread": {"status": "running", "activeRunId": "r1", "pendingRequestCount": 1}, "messages": []}));
        assert!(waiting.running && waiting.waiting);
        let done = RunState::of(&json!({"thread": {"status": "completed", "activeRunId": null, "latestRunId": "r2", "pendingRequestCount": 0}, "messages": [
            {"role": "assistant", "runId": "r2", "text": "Done"}, {"role": "assistant", "runId": "r1", "text": "old"}
        ]}));
        assert!(!done.running && !done.waiting);
        assert_eq!((done.status.as_str(), done.reply.as_deref()), ("completed", Some("Done")));
        let background = |tasks: Value, blocked: bool| {
            RunState::of(&json!({"thread": {"status": "waiting", "activeRunId": null, "latestRunId": "r2", "pendingRequestCount": 0,
                "pendingBackgroundTasks": tasks, "blockedOnThreadWait": blocked}, "messages": []}))
        };
        assert!(background(json!([{"taskId": "b1"}]), false).running);
        assert!(background(json!([]), true).running);
        let stalled = background(json!([]), false);
        assert!(!stalled.running && !stalled.waiting);
    }

    #[test]
    fn a_runs_milestone_decides_its_end_over_a_thread_show_that_is_behind() {
        let behind = RunState::of(&json!({"thread": {"status": "running", "activeRunId": "r1", "pendingRequestCount": 0}, "messages": []}));
        let settled = Milestone::of("thread.run_settled", &json!({"runId": "r1", "outcome": "failed"}));
        assert_eq!(RunEnd::of(Some(&settled), Some(&behind)), RunEnd { waiting: false, status: "failed".into(), run: Some("r1".into()) });
        let asks = Milestone::of("thread.needs_input", &json!({"runId": "r1"}));
        assert!(RunEnd::of(Some(&asks), Some(&behind)).waiting);
        assert_eq!(RunEnd::of(None, Some(&behind)), RunEnd { waiting: false, status: "running".into(), run: Some("r1".into()) });
        assert_eq!(RunEnd::of(None, None), RunEnd { waiting: false, status: String::new(), run: None });
    }
}
