//! Working with sessions another process owns: start an owner when none runs, send to it, wait for a turn.

use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::agents::{AgentKind, AgentTable};
use crate::backend::RECORD_ENV;
use crate::error::{Error, Result};
use crate::event::{Event, EventBody};
use crate::follow::Follower;
use crate::ipc::{self, OwnerState, Reply, Request};
use crate::registry::{Registry, SessionRecord, SessionState, name_taken};
use crate::session::{EventLog, check_resume, closed_while_starting, not_ready_in_time};

/// How long `harnessmux serve` waits without a turn before it stops the agent (the session stays resumable), unless the
/// session was started with another time.
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(30 * 60);

/// How long a start may take: long enough for a first `npm install` of an adapter. The owner gives up then
/// ([`crate::Session::serve`]).
const START_LIMIT: Duration = Duration::from_secs(300);
/// Seconds in place of [`START_LIMIT`], for the tests; a release build doesn't read it.
#[cfg(debug_assertions)]
const START_LIMIT_ENV: &str = "HARNESSMUX_TEST_START_LIMIT";

pub(crate) fn start_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(seconds) = std::env::var(START_LIMIT_ENV).ok().and_then(|value| value.parse().ok()) {
        return Duration::from_secs(seconds);
    }
    START_LIMIT
}

/// How much longer a client waits for an owner that gives up its start, which takes it at most about 6 s: it stops the
/// agent and answers who waits.
const GIVE_UP_WAIT: Duration = Duration::from_secs(10);

/// Starts `harnessmux serve <name>` in the background, detached from this terminal, and waits until its agent is ready.
pub async fn spawn_owner(registry: &Registry, name: &str, new: bool, idle_ttl: Duration) -> Result<()> {
    spawn_owner_with(registry, name, new, idle_ttl, &[]).await
}

/// [`spawn_owner`] with extra environment for the owner ([`RECORD_ENV`]).
pub async fn spawn_owner_with(registry: &Registry, name: &str, new: bool, idle_ttl: Duration, env: &[(String, String)]) -> Result<()> {
    let flag = if new { Some("--new") } else { None };
    spawn(registry, name, flag, idle_ttl, env, None).await.map(drop)
}

/// [`spawn_owner_with`] for the session [`crate::Session::prepare`] just registered. Fails when another session has the
/// name by then (this one was closed meanwhile), as the owner that answers is that one's; a start that fails removes
/// this session only. One closed while it started stays, closed.
pub async fn spawn_prepared(registry: &Registry, record: &SessionRecord, idle_ttl: Duration, env: &[(String, String)]) -> Result<()> {
    start_prepared(registry, record, idle_ttl, env, None).await.map(drop)
}

/// [`spawn_prepared`] with the session's first prompt, which runs before any that others send during the start. Returns
/// its turn.
pub async fn spawn_prepared_with_prompt(
    registry: &Registry,
    record: &SessionRecord,
    idle_ttl: Duration,
    env: &[(String, String)],
    prompt: &str,
) -> Result<u64> {
    start_prepared(registry, record, idle_ttl, env, Some(prompt)).await?.ok_or_else(no_turn)
}

fn no_turn() -> Error {
    Error::Protocol("the owner accepted the prompt but named no turn".into())
}

fn own_record(registry: &Registry, record: &SessionRecord) -> Result<SessionRecord> {
    registry.load(&record.name).and_then(|now| if now.same_session(record) { Ok(now) } else { Err(name_taken(&record.name)) })
}

async fn start_prepared(
    registry: &Registry,
    record: &SessionRecord,
    idle_ttl: Duration,
    env: &[(String, String)],
    prompt: Option<&str>,
) -> Result<Option<u64>> {
    let started = async {
        // Open until the owner has it too: the reader of a named pipe sees no end in between.
        let _recording = open_recording(record, env)?;
        let turn = spawn(registry, &record.name, Some("--new"), idle_ttl, env, prompt.map(|prompt| (record, prompt))).await?;
        own_record(registry, record).map(|_| turn)
    }
    .await;
    if started.is_err() && !own_record(registry, record).is_ok_and(|now| now.state == SessionState::Ended) {
        let _ = registry.remove_own(record);
    }
    started
}

/// Opens the file `env` has the owner record to, so that one it can't write fails here as a file error, not as an agent
/// that doesn't start. The owner empties it. None for an agent that records nothing.
fn open_recording(record: &SessionRecord, env: &[(String, String)]) -> Result<Option<std::fs::File>> {
    let Some((_, path)) = env.iter().find(|(name, path)| name == RECORD_ENV && !path.is_empty()) else { return Ok(None) };
    if AgentTable::load()?.get(&record.agent)?.kind != AgentKind::Acp {
        return Ok(None);
    }
    let file = crate::registry::private_file().create(true).append(true).open(path);
    file.map(Some).map_err(|error| Error::io(format!("creating {path}"), error))
}

/// `harnessmux serve <name>` with `flag` (`--new`, `--follow`), until its agent is ready. `first` is handed to the owner
/// of that session as soon as it answers; returns its turn.
async fn spawn(
    registry: &Registry,
    name: &str,
    flag: Option<&str>,
    idle_ttl: Duration,
    env: &[(String, String)],
    first: Option<(&SessionRecord, &str)>,
) -> Result<Option<u64>> {
    let exe = std::env::current_exe().map_err(|error| Error::io("finding the harnessmux binary", error))?;
    let log_path = registry.owner_log_path(name);
    // Append: an owner that still runs may write to it.
    let log = crate::registry::private_file()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| Error::io(format!("opening {}", log_path.display()), error))?;
    // Earlier starts wrote what is before it.
    let log_start = log.metadata().map_err(|error| Error::io(format!("reading {}", log_path.display()), error))?.len();
    let mut command = std::process::Command::new(exe);
    command.arg("serve").arg(name).arg("--idle-ttl").arg(idle_ttl.as_secs().to_string());
    command.args(flag);
    // The owner and its agent work in the session's directory, not in the repository whose git hook started them.
    for name in crate::registry::GIT_HOOK_ENV {
        command.env_remove(name);
    }
    command.envs(env.iter().cloned());
    command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(log);
    detach(&mut command);
    // tokio's, as it reaps an owner that ends while this process (`harnessmux mcp`) still runs.
    let mut child = tokio::process::Command::from(command).spawn().map_err(|error| Error::io("starting harnessmux serve", error))?;
    let deadline = Instant::now() + start_limit() + GIVE_UP_WAIT;
    let mut turn = None;
    while Instant::now() < deadline {
        // Before the owner is asked: one that ended by then has nothing more to say.
        let exited = child.try_wait().ok().flatten();
        let Ok(owner) = tokio::time::timeout_at(deadline.into(), ipc::owner_state(registry, name)).await else { break };
        if let Some((record, prompt)) = first
            && turn.is_none()
            && matches!(owner, OwnerState::Starting | OwnerState::Ready)
        {
            own_record(registry, record)?;
            let request = Request::First { prompt: prompt.to_string() };
            let Ok(reply) = tokio::time::timeout_at(deadline.into(), ipc::offer(registry, name, &request)).await else { break };
            match reply.and_then(|reply| reply.map(Reply::into_result).transpose()) {
                Ok(Some(reply)) => turn = Some(reply.turn.ok_or_else(no_turn)?),
                // It stops or ended meanwhile: its exit says why.
                Ok(None) => continue,
                // Only the answer timeout: it hangs, and may have taken the prompt.
                Err(Error::Agent(_)) => break,
                Err(error) => match tokio::time::timeout_at(deadline.into(), ipc::owner_running(registry, name)).await {
                    Ok(true) => return Err(error),
                    Ok(false) => continue,
                    Err(_) => break,
                },
            }
        }
        // One that stops may be the owner of the closed session that had the name, unless it took the prompt.
        if owner == OwnerState::Ready || (owner == OwnerState::Stopping && turn.is_some()) {
            return Ok(turn);
        }
        if let Some(status) = exited.filter(|_| owner == OwnerState::None) {
            // An owner that got ready ends well, here before it was asked again: the log has how the turn went.
            if status.success() && turn.is_some() {
                return Ok(turn);
            }
            if registry.load(name).is_ok_and(|record| record.state == SessionState::Ended) {
                return Err(closed_while_starting(name));
            }
            // It got ready and its idle time passed.
            if status.success() && first.is_none() {
                return Ok(None);
            }
            let text = text_from(&log_path, log_start);
            return Err(Error::Agent(format!("the owner of {name} stopped ({status}): {text}")));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The owner should have given up or answered by now: it hangs. Without it nothing sends the agent a prompt.
    #[cfg(unix)]
    kill_groups(&child).await;
    let _ = child.kill().await;
    let text = text_from(&log_path, log_start);
    Err(Error::Agent(format!("the owner of {name} did not answer and was killed: {text}").trim_end_matches(": ").to_string()))
}

/// What the file holds from byte `start` on, without the space around it; empty when it can't be read.
fn text_from(path: &Path, start: u64) -> String {
    let mut bytes = Vec::new();
    let _ = std::fs::File::open(path).and_then(|mut file| {
        file.seek(SeekFrom::Start(start))?;
        file.read_to_end(&mut bytes)
    });
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Kills the owner's process group and those its children lead: the ACP library starts the agent in one of its own.
/// Does nothing once the owner's exit was seen: its id may be another's then.
#[cfg(unix)]
async fn kill_groups(owner: &tokio::process::Child) {
    use rustix::process::{Pid, Signal, getpgid, kill_process, kill_process_group};
    let Some(owner) = owner.id().and_then(|id| Pid::from_raw(id.cast_signed())) else { return };
    // Stopped, it starts no other child and reaps none, so the ids listed stay its children's.
    let _ = kill_process(owner, Signal::STOP);
    for child in children(owner).await {
        if getpgid(Some(child)) == Ok(child) {
            let _ = kill_process_group(child, Signal::KILL);
        }
    }
    let _ = kill_process_group(owner, Signal::KILL);
}

/// The processes `parent` started, asked of the kernel: `ps` seems to have taken over 20 s on a busy macOS (HARN-231).
#[cfg(target_os = "macos")]
async fn children(parent: rustix::process::Pid) -> Vec<rustix::process::Pid> {
    let mut pids = vec![0 as libc::pid_t; 64];
    loop {
        let size = libc::c_int::try_from(std::mem::size_of_val(pids.as_slice())).unwrap_or(libc::c_int::MAX);
        // SAFETY: `pids` is writable for `size` bytes, and the call writes no more than that.
        let listed = unsafe { libc::proc_listchildpids(parent.as_raw_nonzero().get(), pids.as_mut_ptr().cast(), size) };
        let listed = usize::try_from(listed).unwrap_or(0);
        // A full buffer may have left some out.
        if listed < pids.len() {
            return pids[..listed].iter().filter_map(|pid| rustix::process::Pid::from_raw(*pid)).collect();
        }
        pids.resize(pids.len() * 2, 0);
    }
}

/// The processes `parent` started; none when `ps` can't tell within 30 s.
#[cfg(all(unix, not(target_os = "macos")))]
async fn children(parent: rustix::process::Pid) -> Vec<rustix::process::Pid> {
    use rustix::process::Pid;
    let mut ps = tokio::process::Command::new("ps");
    ps.args(["-A", "-o", "pid=,ppid="]).stdin(std::process::Stdio::null()).kill_on_drop(true);
    // It takes milliseconds, but may take seconds under load: given up too early, the agent runs on.
    let Ok(Ok(listed)) = tokio::time::timeout(Duration::from_secs(30), ps.output()).await else { return Vec::new() };
    let listed = String::from_utf8_lossy(&listed.stdout);
    let ids = listed.lines().filter_map(|line| line.trim().split_once(char::is_whitespace));
    let ids = ids.filter_map(|(pid, of)| Some((Pid::from_raw(pid.parse().ok()?)?, Pid::from_raw(of.trim().parse().ok()?)?)));
    ids.filter(|(_, of)| *of == parent).map(|(pid, _)| pid).collect()
}

fn detach(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        // Windows hands every inheritable handle to a child. Inherited, this process's stdout and stderr pipes would
        // stay open while the owner runs, and a caller reading `harnessmux run`'s output would wait for the owner.
        for std_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: GetStdHandle and SetHandleInformation take no pointers; an invalid or null handle makes the
            // call fail, which leaves the flag as it was.
            unsafe {
                SetHandleInformation(GetStdHandle(std_handle), HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Makes sure an owner runs, resuming the session with the idle time it was started with when none does.
pub async fn ensure_owner(registry: &Registry, name: &str) -> Result<()> {
    ensure(registry, name, None).await
}

/// [`ensure_owner`], resuming the session as [`crate::Session::resume_following`] does: a t3 session whose owner
/// stopped during a turn follows the thread's run in its next turn instead of sending that turn's prompt. An owner that
/// already runs is left as it is.
pub async fn ensure_owner_following(registry: &Registry, name: &str) -> Result<()> {
    ensure(registry, name, Some("--follow")).await
}

async fn ensure(registry: &Registry, name: &str, flag: Option<&str>) -> Result<()> {
    let open = || match registry.load(name) {
        Ok(record) if record.state == SessionState::Ended => Err(Error::Invalid(format!("session {name} was closed; start a new one with `harnessmux run`"))),
        loaded => loaded,
    };
    let record = open()?;
    // A running owner may predate ban checks. A new owner's startup error would only report exit 69.
    let table = AgentTable::load()?;
    table.get(&record.agent)?.check_bans(&record.profile)?;
    let deadline = Instant::now() + start_limit() + GIVE_UP_WAIT;
    let mut starting = false;
    loop {
        match ipc::owner_state(registry, name).await {
            OwnerState::Ready => return Ok(()),
            OwnerState::Starting if Instant::now() >= deadline => {
                return Err(not_ready_in_time(name, start_limit()));
            }
            OwnerState::Stopping if Instant::now() >= deadline => {
                return Err(Error::Agent(format!("the owner of {name} did not stop within {} s", (start_limit() + GIVE_UP_WAIT).as_secs())));
            }
            OwnerState::Starting => starting = true,
            OwnerState::Stopping => starting = false,
            OwnerState::None if starting => {
                open()?;
                return Err(Error::Agent(format!("the owner of {name} stopped while its agent started; see {}", registry.owner_log_path(name).display())));
            }
            OwnerState::None => break,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The owner that just stopped may have been closed.
    let record = open()?;
    check_resume(table.get(&record.agent)?, &record)?;
    spawn(registry, name, flag, record.idle_ttl.map_or(DEFAULT_IDLE_TTL, Duration::from_secs), &[], None).await.map(drop)
}

pub async fn request(registry: &Registry, name: &str, request: &Request) -> Result<Reply> {
    ipc::request(registry, name, request).await?.into_result()
}

/// [`request`] for what only a running owner can do (cancel, answer, set): without one, says so.
pub async fn request_running(registry: &Registry, name: &str, request: &Request) -> Result<()> {
    registry.load(name)?;
    match ipc::request(registry, name, request).await {
        Ok(reply) if !reply.stopping => reply.into_result().map(drop),
        Ok(_) | Err(Error::Io(..)) => Err(Error::Invalid(format!("no process owns session {name}; nothing runs (`harnessmux resume {name}` starts one)"))),
        Err(error) => Err(error),
    }
}

/// Ends the session for good: its owner does, or without one the record and the log say so. Its owner can also when the
/// record doesn't parse; without one that is an error, and [`forget`] deletes the session.
pub async fn close(registry: &Registry, name: &str) -> Result<()> {
    let previous = if registry.unreadable(name).is_some() { None } else { Some(registry.load(name)?) };
    match ipc::request(registry, name, &Request::Close).await {
        // One that stopped before it saw the request has written its last event.
        Ok(reply) if reply.stopping => {}
        Ok(reply) => return reply.into_result().map(drop),
        // An owner that still answers (a slow reply, the answer timeout) keeps the session and its log.
        Err(error) if ipc::owner_running(registry, name).await => return Err(error),
        Err(_) => {}
    }
    // Serialize log recovery with other closes and takeovers. A new owner may have won the race.
    let _lock = registry.start_lock()?;
    if let Some(error) = registry.unreadable(name) {
        return Err(error);
    }
    let mut record = registry.load(name)?;
    let same = |previous: &SessionRecord| record.same_session(previous) && (record.owner_pid.is_none() || record.owner_pid == previous.owner_pid);
    if !previous.as_ref().is_some_and(same) {
        return Err(Error::Invalid(format!("session {name} changed while closing; try again")));
    }
    if record.state == SessionState::Ended {
        return Ok(());
    }
    let mut log = EventLog::open(registry, &record)?;
    log.recover(&mut record, false)?;
    let event = record.next_event(None, EventBody::SessionEnded { reason: "closed".into() }, None);
    log.append(&event)?;
    record.state = SessionState::Ended;
    record.owner_pid = None;
    registry.save(&record)
}

/// [`close`], then deletes the session's record and files; also a session whose record doesn't parse, unless its owner
/// can't be closed. An owner answers the close before it lets go of the session's lock: waits for that a moment, to
/// delete the lock file too. [`Registry::prune`] deletes one that is still held then.
pub async fn forget(registry: &Registry, name: &str) -> Result<()> {
    match close(registry, name).await {
        Err(_) if registry.unreadable(name).is_some() && !ipc::owner_running(registry, name).await => registry.remove_unreadable(name),
        closed => closed.and_then(|()| registry.remove(name)),
    }?;
    #[cfg(unix)]
    {
        let deadline = Instant::now() + ipc::HANDOVER_LIMIT;
        // With a record again, the name and its lock are a new session's.
        while registry.lock_path(name).exists() && !registry.exists(name) && !registry.remove_stray_lock(name, false)? && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    Ok(())
}

/// Sends a prompt, resuming the session first when no owner runs. Returns the turn.
pub async fn send(registry: &Registry, name: &str, prompt: &str) -> Result<u64> {
    request_resuming(registry, name, None, &Request::Send { prompt: prompt.to_string() }).await?.turn.ok_or_else(no_turn)
}

/// [`send`] to this session only: fails when another one has taken its name since `record` was read.
pub async fn send_to(registry: &Registry, record: &SessionRecord, prompt: &str) -> Result<u64> {
    request_resuming(registry, &record.name, Some(record), &Request::Send { prompt: prompt.to_string() }).await?.turn.ok_or_else(no_turn)
}

/// Sets one of the agent's config options, resuming the session first when no owner runs.
pub async fn set(registry: &Registry, name: &str, option: &str, value: &str) -> Result<()> {
    request_resuming(registry, name, None, &Request::Set { option: option.to_string(), value: value.to_string() }).await.map(drop)
}

/// How many owners [`request_resuming`] tries, each of which stopped before it took the request.
const OWNER_TRIES: usize = 5;

/// Asks the session's owner, starting one when none runs or the one that runs is stopping. Asks again only when an
/// owner surely did nothing with the request. With `only`, no other session that has the name by then is asked.
async fn request_resuming(registry: &Registry, name: &str, only: Option<&SessionRecord>, request: &Request) -> Result<Reply> {
    let check = || match only {
        Some(record) if !registry.load(name)?.same_session(record) => {
            Err(Error::Invalid(format!("session {name} was closed and a new one has its name; nothing was sent")))
        }
        _ => Ok(()),
    };
    for _ in 0..OWNER_TRIES {
        check()?;
        ensure_owner(registry, name).await?;
        // Again: the wait for a stopping owner may have ended at the new session's.
        check()?;
        if let Some(reply) = ipc::offer(registry, name, request).await? {
            return reply.into_result();
        }
    }
    Err(Error::Agent(format!("the owner of {name} stopped {OWNER_TRIES} times before it took the request; see {}", registry.owner_log_path(name).display())))
}

/// Every session (with a project, only its own), each with whether its owner is gone mid-turn.
pub async fn list(registry: &Registry, project: Option<&Path>) -> Result<Vec<(SessionRecord, bool)>> {
    let mut sessions = Vec::new();
    for record in registry.list(project)? {
        let gone = mid_turn(&record) && !ipc::owner_running(registry, &record.name).await;
        sessions.push((record, gone));
    }
    Ok(sessions)
}

/// A session's status from its owner, else its record ([`record_json`]), also when the owner is only slow to answer.
pub async fn status(registry: &Registry, name: &str) -> Result<serde_json::Value> {
    let record = registry.load(name)?;
    Ok(match ipc::request(registry, name, &Request::Status).await {
        Ok(Reply { status: Some(status), .. }) => serde_json::to_value(status).unwrap_or_default(),
        // An owner that refuses (it is stopping) still runs.
        Ok(_) => record_json(&record, false),
        Err(error) => record_json(&record, mid_turn(&record) && ipc::means_no_owner(&error)),
    })
}

/// Whether the record says a turn runs or waits. When no owner answers then, it was killed before it could save its
/// state (HARN-20). The record stays as it is, as `resume` needs it.
fn mid_turn(record: &SessionRecord) -> bool {
    matches!(record.state, SessionState::Running | SessionState::Waiting)
}

/// The record as JSON, with `"owner_alive": false` when its owner is gone.
pub fn record_json(record: &SessionRecord, gone: bool) -> serde_json::Value {
    let mut value = serde_json::to_value(record).unwrap_or_default();
    if let (true, Some(object)) = (gone, value.as_object_mut()) {
        object.insert("owner_alive".into(), false.into());
    }
    value
}

/// How long a wait goes without new events before it checks that the session's owner still answers.
const OWNER_CHECK: Duration = Duration::from_secs(2);

/// Calls `each` for every event of `turn` and every session-level `session.started` and `notice` (from `follower`'s
/// position) until the turn ends; returns the ending event.
/// Also ends when the session ends during the turn, and fails when the owner stops without ending either (killed). A
/// session's end before the turn's first event is an earlier owner's (its idle stop); it is returned only when nothing
/// follows it and no owner runs, so the turn never will.
/// A `timeout` past what the clock can hold is none.
pub async fn wait_turn(
    registry: &Registry,
    name: &str,
    follower: &mut Follower,
    turn: u64,
    timeout: Option<Duration>,
    mut each: impl FnMut(&Event),
) -> Result<Event> {
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
    let mut seen = false;
    // The session's end, while it is the last event.
    let mut ended = None;
    loop {
        let check = Instant::now() + OWNER_CHECK;
        let batch = match tokio::time::timeout_at(deadline.map_or(check, |deadline| deadline.min(check)).into(), follower.next()).await {
            Ok(batch) => batch?,
            Err(_) if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                return Err(Error::Invalid(format!("turn {turn} did not end in time")));
            }
            // An owner busy past the check still runs.
            Err(_) if tokio::time::timeout(OWNER_CHECK, ipc::owner_running(registry, name)).await.unwrap_or(true) => continue,
            // The owner may have written the turn's end just before it stopped.
            Err(_) => match follower.read_new()? {
                last if last.is_empty() => {
                    return ended.ok_or_else(|| {
                        Error::Agent(format!("the owner of {name} stopped during turn {turn} without ending it; `harnessmux send {name}` resumes the session"))
                    });
                }
                last => last,
            },
        };
        for event in batch {
            let mine = event.turn == Some(turn);
            seen |= mine;
            // Not all without a turn: what an agent says between turns is no part of this one's reply.
            if mine || (event.turn.is_none() && matches!(event.body, EventBody::SessionStarted { .. } | EventBody::Notice { .. })) {
                each(&event);
            }
            let ends = matches!(event.body, EventBody::SessionEnded { .. });
            if (mine && event.body.ends_turn()) || (seen && ends) {
                return Ok(event);
            }
            ended = ends.then_some(event);
        }
    }
}

/// The events log of a session.
pub fn events_path(registry: &Registry, name: &str) -> Result<std::path::PathBuf> {
    registry.load(name)?;
    Ok(registry.events_path(name))
}

/// The project a directory belongs to, for `--project`: the repository's main checkout, else the directory itself.
pub fn project_filter(dir: &Path) -> std::path::PathBuf {
    crate::registry::project_of(dir).unwrap_or_else(|| dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::StopReason;
    use crate::profile::Profile;

    /// Session `s` without an owner, whose log holds `bodies` and whose record counts none of them.
    fn logged(home: &Path, bodies: Vec<(Option<u64>, EventBody)>) -> Registry {
        let registry = Registry::new(home.to_path_buf());
        let record = SessionRecord::new("s", "fake", home, Profile::default()).unwrap();
        registry.save(&record).unwrap();
        let mut log = EventLog::open(&registry, &record).unwrap();
        let mut counted = record;
        for (turn, body) in bodies {
            log.append(&counted.next_event(turn, body, None)).unwrap();
        }
        registry
    }

    /// The owner answers for the old session, and the new one has the name before the prompt is sent.
    #[tokio::test]
    async fn send_to_sends_nothing_to_a_session_that_took_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let old = SessionRecord::new("s", "claude", dir.path(), Profile::default()).unwrap();
        registry.save(&old).unwrap();
        let mut new = old.clone();
        new.created = "2026-12-24T00:00:00.000Z".into();
        let mut listener = ipc::listen(&registry, "s").await.unwrap();
        let (tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let owner = registry.clone();
        let serving = tokio::spawn(async move {
            loop {
                let stream = listener.next_client().await;
                ipc::serve_one(stream, |request| async {
                    owner.save(&new).unwrap();
                    tx.send(request).unwrap();
                    Reply::ok()
                })
                .await;
            }
        });
        let error = send_to(&registry, &old, "hi").await.unwrap_err();
        assert!(error.to_string().contains("a new one has its name"), "{error}");
        serving.abort();
        assert_eq!(asked.recv().await, Some(Request::Status));
        assert!(asked.try_recv().is_err(), "the new session was asked for more");
    }

    fn started(turn: u64) -> (Option<u64>, EventBody) {
        (Some(turn), EventBody::TurnStarted { prompt: "hi".into() })
    }

    fn finished(turn: u64) -> (Option<u64>, EventBody) {
        (Some(turn), EventBody::TurnFinished { stop_reason: StopReason::EndTurn, usage: Default::default() })
    }

    fn ended(reason: &str) -> (Option<u64>, EventBody) {
        (None, EventBody::SessionEnded { reason: reason.into() })
    }

    async fn wait_for_turn_2(bodies: Vec<(Option<u64>, EventBody)>) -> Result<Event> {
        let home = tempfile::tempdir().unwrap();
        let registry = logged(home.path(), bodies);
        let mut follower = Follower::from_start(&registry.events_path("s"));
        wait_turn(&registry, "s", &mut follower, 2, Some(Duration::from_secs(20)), |_| {}).await
    }

    #[tokio::test]
    async fn a_wait_passes_over_a_session_end_before_its_turn() {
        let end = wait_for_turn_2(vec![started(1), finished(1), ended("idle"), started(2), finished(2), ended("closed")]).await.unwrap();
        assert_eq!((end.seq, end.turn), (5, Some(2)));
    }

    #[tokio::test]
    async fn a_wait_ends_with_the_session_during_its_turn_or_when_the_turn_never_ran() {
        let during = wait_for_turn_2(vec![ended("idle"), started(2), ended("crashed")]).await.unwrap();
        assert_eq!(during.seq, 3);
        let never = wait_for_turn_2(vec![started(1), finished(1), ended("closed")]).await.unwrap();
        assert_eq!(never.seq, 3);
    }

    #[tokio::test]
    async fn a_wait_fails_when_the_owner_after_an_idle_stop_was_killed() {
        for bodies in [vec![ended("idle"), started(2)], vec![ended("idle"), (None, EventBody::Notice { text: "resumed".into() })]] {
            let error = wait_for_turn_2(bodies).await.unwrap_err().to_string();
            assert!(error.contains("stopped during turn 2 without ending it"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_wait_takes_any_timeout() {
        let home = tempfile::tempdir().unwrap();
        let registry = logged(home.path(), vec![started(1), finished(1)]);
        for timeout in [Duration::from_secs(u64::MAX), Duration::MAX] {
            let mut follower = Follower::from_start(&registry.events_path("s"));
            let end = wait_turn(&registry, "s", &mut follower, 1, Some(timeout), |_| {}).await.unwrap();
            assert_eq!(end.seq, 2);
        }
    }

    /// An agent can send text between turns; it is no turn's reply (HARN-125).
    #[tokio::test]
    async fn a_wait_passes_on_its_turns_events_and_the_sessions_start_and_notices() {
        let home = tempfile::tempdir().unwrap();
        let notice = |text: &str| EventBody::Notice { text: text.into() };
        let stray = (None, EventBody::MessageDelta { text: "stray".into() });
        let start = EventBody::SessionStarted { agent: "fake".into(), cwd: "/".into(), agent_session: None, how: "new".into(), adapter: None, link: None };
        let bodies =
            vec![(None, start), (None, notice("a")), started(1), (Some(1), notice("b")), finished(1), stray, started(2), (None, notice("c")), finished(2)];
        let registry = logged(home.path(), bodies);
        let mut follower = Follower::from_start(&registry.events_path("s"));
        let mut passed = Vec::new();
        wait_turn(&registry, "s", &mut follower, 2, Some(Duration::from_secs(20)), |event| passed.push(event.seq)).await.unwrap();
        assert_eq!(passed, [1, 2, 7, 8, 9]);
    }

    #[tokio::test]
    async fn close_without_an_owner_leaves_the_session_open_when_the_log_cant_be_written() {
        let home = tempfile::tempdir().unwrap();
        let registry = logged(home.path(), Vec::new());
        std::fs::remove_file(registry.events_path("s")).unwrap();
        std::fs::create_dir(registry.events_path("s")).unwrap();
        assert!(close(&registry, "s").await.is_err());
        assert_eq!(registry.load("s").unwrap().state, SessionState::Idle);
    }

    /// A killed owner logged events it never saved the count of.
    #[tokio::test]
    async fn close_without_an_owner_numbers_its_event_after_the_logs_last() {
        let home = tempfile::tempdir().unwrap();
        let registry = logged(home.path(), vec![started(1), finished(1)]);
        close(&registry, "s").await.unwrap();
        let events = Follower::from_start(&registry.events_path("s")).read_new().unwrap();
        assert_eq!(events.iter().map(|event| event.seq).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(events[2].body, ended("closed").1);
        let record = registry.load("s").unwrap();
        assert_eq!((record.state, record.events), (SessionState::Ended, 3));
    }

    /// A full disk or a power loss can cut the log anywhere, also inside a character.
    #[tokio::test]
    async fn close_without_an_owner_starts_its_own_line_after_a_cut_one() {
        let line = r#"{"v":1,"ts":"t","session":"s","seq":3,"type":"notice","text":"é"}"#;
        let inside = line.find('é').unwrap() + 1;
        // Cut between characters, inside one, and just before the newline: that last line is whole.
        for (cut, seqs) in [(inside - 1, vec![1, 2, 3]), (inside, vec![1, 2, 3]), (line.len(), vec![1, 2, 3, 4])] {
            let home = tempfile::tempdir().unwrap();
            let registry = logged(home.path(), vec![started(1), finished(1)]);
            let path = registry.events_path("s");
            let mut before = std::fs::read(&path).unwrap();
            before.extend(&line.as_bytes()[..cut]);
            std::fs::write(&path, &before).unwrap();

            close(&registry, "s").await.unwrap();
            let events = Follower::from_start(&path).read_new().unwrap();
            assert_eq!(events.iter().map(|event| event.seq).collect::<Vec<_>>(), seqs, "cut at {cut}");
            assert_eq!(events.last().unwrap().body, ended("closed").1);
            assert!(std::fs::read(&path).unwrap().starts_with(&before), "the log is only appended to");
        }
    }

    #[tokio::test]
    async fn close_adds_no_empty_line_to_a_whole_log() {
        for bodies in [Vec::new(), vec![started(1), finished(1)]] {
            let home = tempfile::tempdir().unwrap();
            let lines = bodies.len() + 1;
            let registry = logged(home.path(), bodies);
            close(&registry, "s").await.unwrap();
            let log = std::fs::read_to_string(registry.events_path("s")).unwrap();
            assert_eq!(log.lines().filter(|line| !line.is_empty()).count(), lines);
            assert_eq!(log.lines().count(), lines, "{log}");
        }
    }
}
