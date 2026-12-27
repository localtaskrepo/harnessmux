//! The session registry: one JSON file per session under `<state dir>/sessions`, next to its event log.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, note_err};
use crate::event::{self, Event, EventBody};
use crate::paths;
use crate::profile::Profile;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// No turn runs; the next `send` starts one (and an owner, when none runs).
    Idle,
    Running,
    /// A permission request waits for `answer`.
    Waiting,
    /// Closed: `send` and `resume` refuse it.
    Ended,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Ended => "ended",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub name: String,
    pub agent: String,
    pub cwd: PathBuf,
    /// The repository the session belongs to: the main checkout of `cwd`'s git repository, also for a worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    /// The agent's session id (ACP), thread id (T3, Amp); set once the agent created it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>,
    /// When the agent was last asked to make its session (`t3_thread_launch`) and the id isn't saved yet; a resume
    /// looks for a session made since then instead of making another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_asked: Option<String>,
    /// The agent refused what it was asked at `agent_session_asked`: once a resume's lookup finds no session made since
    /// then, there is none, and `agent_session_asked` is cleared.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_session_refused: bool,
    /// t3: the thread's run may still go on from a turn that ended without it (its owner stopped, or T3 Code didn't
    /// confirm the prompt); the next prompt waits for that run before it is sent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_run_open: bool,
    /// The adapter the session was created with (`@agentclientprotocol/codex-acp@2.6.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    #[serde(default)]
    pub profile: Profile,
    pub created: String,
    pub last_used: String,
    pub state: SessionState,
    /// The process holding the agent connection, while one runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    /// Turns started so far; the next turn gets `turns + 1`.
    #[serde(default)]
    pub turns: u64,
    /// Events written so far; the next event gets `events + 1`.
    #[serde(default)]
    pub events: u64,
    /// Seconds without a turn after which the agent stops, as the session was started (0: never); an owner that
    /// `send`, `set` or `resume` starts gets it. None in a record from before it was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ttl: Option<u64>,
    /// What `set` changed since the session started: option id to its latest value. A resume applies these instead of
    /// the profile's values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set_options: BTreeMap<String, String>,
}

impl SessionRecord {
    pub fn new(name: &str, agent: &str, cwd: &Path, profile: Profile) -> Result<Self> {
        validate_new_name(name)?;
        let now = event::now();
        Ok(Self {
            name: name.to_string(),
            agent: agent.to_string(),
            cwd: cwd.to_path_buf(),
            project: project_of(cwd),
            agent_session: None,
            agent_session_asked: None,
            agent_session_refused: false,
            agent_run_open: false,
            adapter: None,
            profile,
            created: now.clone(),
            last_used: now,
            state: SessionState::Idle,
            owner_pid: None,
            turns: 0,
            events: 0,
            idle_ttl: None,
            set_options: BTreeMap::new(),
        })
    }

    /// The session's next event, counted in the record.
    pub(crate) fn next_event(&mut self, turn: Option<u64>, body: EventBody, raw: Option<serde_json::Value>) -> Event {
        self.events += 1;
        Event { v: event::EVENT_VERSION, ts: event::now(), session: self.name.clone(), project: self.project_name(), seq: self.events, turn, body, raw }
    }

    /// Whether `other` is a record of the same session, not of another one that took its name after it was closed.
    pub fn same_session(&self, other: &Self) -> bool {
        self.name == other.name && self.created == other.created
    }

    /// Whether the session belongs to `project` ([`crate::client::project_filter`]): its repository, or the directory it
    /// was started in, which is all a session outside git has.
    pub fn in_project(&self, project: &Path) -> bool {
        self.project.as_deref() == Some(project) || same_dir(&self.cwd, project)
    }

    pub fn project_name(&self) -> Option<String> {
        self.project.as_ref().map(|project| project.display().to_string())
    }
}

pub(crate) fn name_taken(name: &str) -> Error {
    Error::Invalid(format!("session {name} exists; use `harnessmux send {name}`, or close it first"))
}

/// `error` is why session `name`'s record, which exists, doesn't load.
fn unreadable(name: &str, error: &Error) -> Error {
    let advice = match error {
        Error::Invalid(_) => format!("a newer harnessmux may have saved it. Use another name, or delete the session with `harnessmux close {name} --forget`"),
        _ => "use another name, or make the file readable".into(),
    };
    Error::Invalid(format!("session {name} exists, but its record can't be read: {error}; {advice}"))
}

/// Session names are file names and socket names: letters, digits, `.`, `_` and `-`, at most 64, not starting with `.`.
pub fn validate_name(name: &str) -> Result<()> {
    let valid =
        !name.is_empty() && name.len() <= 64 && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid { Ok(()) } else { Err(Error::Invalid(format!("session name {name:?}: use 1 to 64 letters, digits, '.', '_' or '-', not starting with '.'"))) }
}

/// What a session's files in `sessions/` add to its name (`Registry::record_path` and the three after it).
const FILE_ENDINGS: [&str; 4] = [".json", ".events.jsonl", ".owner.log", ".lock"];

/// [`validate_name`] for a new session, whose state directory `sessions/<name>` must not be the path of another
/// session's file. Compared as macOS and Windows compare file names: without case, on Windows also without trailing
/// dots. Sessions saved before under such a name still load.
fn validate_new_name(name: &str) -> Result<()> {
    validate_name(name)?;
    let lower = name.trim_end_matches('.').to_ascii_lowercase();
    match FILE_ENDINGS.iter().find(|ending| lower.ends_with(**ending)) {
        Some(ending) => Err(Error::Invalid(format!("session name {name:?} can't end in {ending:?}: another session's file could have that name"))),
        None => Ok(()),
    }
}

/// Whether two paths name the same directory, also through a symlink or `..`.
pub(crate) fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || a.canonicalize().ok().zip(b.canonicalize().ok()).is_some_and(|(a, b)| a == b)
}

/// What git sets for a hook to name the hook's repository. In a process that works elsewhere they win over its working
/// directory.
pub(crate) const GIT_HOOK_ENV: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_QUARANTINE_PATH",
    "GIT_PREFIX",
];

/// `git` for the repository `cwd` is in, whatever repository a git hook's environment names.
pub(crate) fn git(cwd: &Path) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(cwd).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    for name in GIT_HOOK_ENV {
        command.env_remove(name);
    }
    command
}

/// The absolute path `git rev-parse <option>` prints in `cwd`.
fn git_path(cwd: &Path, option: &str) -> Option<PathBuf> {
    let output = git(cwd).args(["rev-parse", "--path-format=absolute", option]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// The git common directory of `cwd` (the repository's `.git` directory, also for a worktree).
pub fn git_common_dir(cwd: &Path) -> Option<PathBuf> {
    git_path(cwd, "--git-common-dir")
}

/// The main checkout of the git repository `cwd` is in, from git's common dir, so a worktree maps to its repository.
pub fn project_of(cwd: &Path) -> Option<PathBuf> {
    let common = git_common_dir(cwd)?;
    if common.file_name().is_some_and(|name| name == ".git") {
        return common.parent().map(Path::to_path_buf);
    }
    // A submodule's (`<parent>/.git/modules/<name>`) names its checkout in `core.worktree`; a bare repository has none
    // and is its own project.
    Some(git_path(&common, "--show-toplevel").unwrap_or(common))
}

/// The registry under a state directory (normally [`paths::state_dir`]).
#[derive(Debug, Clone)]
pub struct Registry {
    root: PathBuf,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new(paths::state_dir())
    }
}

impl Registry {
    pub fn new(state_dir: PathBuf) -> Self {
        Self { root: state_dir }
    }

    pub(crate) fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    pub fn record_path(&self, name: &str) -> PathBuf {
        self.sessions_dir().join(format!("{name}.json"))
    }

    pub fn events_path(&self, name: &str) -> PathBuf {
        self.sessions_dir().join(format!("{name}.events.jsonl"))
    }

    /// The lock file a session's owner holds while it runs (Unix), so only one process owns a session.
    pub fn lock_path(&self, name: &str) -> PathBuf {
        self.sessions_dir().join(format!("{name}.lock"))
    }

    /// The stderr of the session's background owner (`harnessmux serve`).
    pub fn owner_log_path(&self, name: &str) -> PathBuf {
        self.sessions_dir().join(format!("{name}.owner.log"))
    }

    /// A session's own state directory under `<state dir>/sessions/<name>`, for per-session agent state (Antigravity's
    /// `--gemini-dir`). Created only by agents that use it, and removed with the session.
    pub fn session_dir(&self, name: &str) -> PathBuf {
        self.sessions_dir().join(name)
    }

    /// The owner's socket: a file in `<state dir>/sockets` on Unix, a named pipe on Windows. Unix socket paths hold
    /// about 100 bytes, so a deep state directory gets `/tmp/harnessmux-<hash>/` instead.
    pub fn socket_name(&self, name: &str) -> String {
        // The state directory keeps two homes (tests, users) apart where names are shared.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in self.root.to_string_lossy().bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
        if cfg!(windows) {
            return format!("harnessmux-{hash:016x}-{name}");
        }
        let path = self.root.join("sockets").join(format!("{name}.sock")).display().to_string();
        if path.len() <= 100 { path } else { format!("/tmp/harnessmux-{hash:016x}/{name}.sock") }
    }

    /// Makes the directory of a Unix socket path from [`Self::socket_name`] ready: under the state directory it is
    /// created or tightened to 0700. The `/tmp/harnessmux-<hash>/` fallback is shared, so another user could have made
    /// it first: it is created 0700 when missing and refused unless it is a directory of the state directory's owner
    /// that no one else can open.
    #[cfg(unix)]
    pub(crate) fn socket_dir(&self, dir: &Path, create: bool) -> Result<()> {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
        if create {
            private_dir(&self.root)?;
        }
        if dir.starts_with(&self.root) {
            return if create { private_dir(dir) } else { Ok(()) };
        }
        let owner = std::fs::metadata(&self.root).map_err(|error| Error::io(format!("reading {}", self.root.display()), error))?.uid();
        let meta = loop {
            if create {
                match std::fs::DirBuilder::new().mode(0o700).create(dir) {
                    Ok(()) => return Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(Error::io(format!("creating {}", dir.display()), error)),
                }
            }
            match std::fs::symlink_metadata(dir) {
                Ok(meta) => break meta,
                // Another session removed it since (`remove_empty_socket_dir`).
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {}
                // Nothing to connect through: the connect itself reports the missing socket.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(Error::io(format!("reading {}", dir.display()), error)),
            }
        };
        if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o077 != 0 {
            return Err(Error::Invalid(format!(
                "the socket directory {} is not private to this user (owner {}, mode {:o}); remove it or use a shorter HARNESSMUX_HOME",
                dir.display(),
                meta.uid(),
                meta.mode() & 0o7777
            )));
        }
        Ok(())
    }

    /// Deletes the socket of an owner that ends, and its directory as [`Self::remove_empty_socket_dir`] does. Nothing on
    /// Windows, where the pipe goes with its process.
    pub(crate) fn remove_own_socket(&self, name: &str) {
        #[cfg(unix)]
        {
            let socket = PathBuf::from(self.socket_name(name));
            let _ = std::fs::remove_file(&socket);
            self.remove_empty_socket_dir(&socket);
        }
        #[cfg(not(unix))]
        let _ = name;
    }

    /// Deletes the `/tmp/harnessmux-<hash>/` that `socket` is in once no socket is left in it: nothing finds it again
    /// after its state directory is gone. An owner about to bind there makes it again (`ipc::listen`). One that can't be
    /// deleted stays, as it does no harm.
    #[cfg(unix)]
    fn remove_empty_socket_dir(&self, socket: &Path) {
        if let Some(dir) = socket.parent().filter(|dir| !dir.starts_with(&self.root)) {
            let _ = std::fs::remove_dir(dir);
        }
    }

    pub fn exists(&self, name: &str) -> bool {
        self.record_path(name).exists()
    }

    pub fn load(&self, name: &str) -> Result<SessionRecord> {
        validate_name(name)?;
        let path = self.record_path(name);
        let text = match std::fs::read(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Error::NoSession(name.to_string())),
            Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
        };
        serde_json::from_slice(&text).map_err(|error| Error::Invalid(format!("{}: {error}", path.display())))
    }

    /// Why session `name`'s record doesn't parse, with what to do about it; `None` when it loads, is missing or can't be
    /// opened.
    pub(crate) fn unreadable(&self, name: &str) -> Option<Error> {
        validate_name(name).ok()?;
        self.load(name).err().filter(|error| matches!(error, Error::Invalid(_))).map(|error| unreadable(name, &error))
    }

    /// Warns on stderr that session `name`'s record is skipped, as [`Registry::load`] failed with `error`. The error
    /// names the file itself, unless `name` is no session name.
    pub(crate) fn warn_skipped(&self, name: &str, error: &Error) {
        if validate_name(name).is_ok() {
            note_err(format_args!("harnessmux: skipping a session record: {error}"));
        } else {
            note_err(format_args!("harnessmux: skipping {}: {error}", self.record_path(name).display()));
        }
    }

    pub fn save(&self, record: &SessionRecord) -> Result<()> {
        let dir = self.sessions_dir();
        private_dir(&self.root)?;
        private_dir(&dir)?;
        let path = self.record_path(&record.name);
        let tmp = dir.join(format!(".{}.{}.tmp", record.name, std::process::id()));
        let text = serde_json::to_string_pretty(record).map_err(|error| Error::Invalid(error.to_string()))?;
        private_file()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .and_then(|mut file| std::io::Write::write_all(&mut file, (text + "\n").as_bytes()))
            .map_err(|error| Error::io(format!("writing {}", tmp.display()), error))?;
        std::fs::rename(&tmp, &path).map_err(|error| Error::io(format!("writing {}", path.display()), error))
    }

    /// Waits for the lock that starts in every process take in turn (a file lock, also on Windows): held while a name
    /// is checked and its record replaced, never while an agent starts. The file is never deleted.
    pub(crate) fn start_lock(&self) -> Result<std::fs::File> {
        private_dir(&self.root)?;
        let path = self.root.join("start.lock");
        private_file()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .and_then(|file| file.lock().map(|()| file))
            .map_err(|error| Error::io(format!("locking {}", path.display()), error))
    }

    /// Refuses a name with a file path that is the state directory of a session saved before [`validate_new_name`].
    fn check_file_paths(&self, name: &str) -> Result<()> {
        match FILE_ENDINGS.iter().map(|ending| format!("{name}{ending}")).find(|file| self.session_dir(file).is_dir()) {
            Some(other) => Err(Error::Invalid(format!(
                "session name {name:?}: {} is the state directory of session {other}; use another name, or delete that session with `harnessmux close {other} --forget`",
                self.session_dir(&other).display()
            ))),
            None => Ok(()),
        }
    }

    /// Saves a new session's record under a name no other start can get. A `chosen` name must be free or a closed
    /// session's, whose files go, and one whose record can't be read is neither; a default one gets `-2`, `-3`, … until no session has it.
    pub(crate) fn claim(&self, record: &mut SessionRecord, chosen: bool) -> Result<()> {
        let _lock = self.start_lock()?;
        self.check_file_paths(&record.name)?;
        if chosen {
            match self.load(&record.name) {
                Err(Error::NoSession(_)) => {}
                Ok(existing) if existing.state == SessionState::Ended => {}
                Ok(_) => return Err(name_taken(&record.name)),
                // Its owner may be replacing the record right now.
                Err(Error::Io(..)) if cfg!(windows) => return Err(name_taken(&record.name)),
                Err(error) => return Err(unreadable(&record.name, &error)),
            }
        } else {
            let base = record.name.clone();
            let mut next = 2;
            while !matches!(self.load(&record.name), Err(Error::NoSession(_))) {
                record.name = format!("{base}-{next}");
                validate_name(&record.name)?;
                next += 1;
            }
        }
        // Set under the lock: it tells this session from an earlier one of the name (`same_session`).
        record.created = event::now();
        record.last_used = record.created.clone();
        self.remove(&record.name)?;
        self.save(record)
    }

    /// [`Registry::remove`], unless another session has the name by now.
    pub(crate) fn remove_own(&self, record: &SessionRecord) -> Result<()> {
        let _lock = self.start_lock()?;
        if self.load(&record.name)?.same_session(record) { self.remove(&record.name) } else { Ok(()) }
    }

    /// [`Registry::remove`] for a session whose record doesn't parse and whose owner doesn't answer; one that an owner
    /// holds, or whose record is another one by now, stays.
    pub(crate) fn remove_unreadable(&self, name: &str) -> Result<()> {
        let _start = self.start_lock()?;
        if self.unreadable(name).is_none() {
            return Err(Error::Invalid(format!("session {name} changed while closing; try again")));
        }
        #[cfg(unix)]
        let _lock = match self.lock_session(name, true)? {
            SessionLock::Busy => return Err(Error::Invalid(format!("a process owns session {name} but doesn't answer; try again, or end it first"))),
            lock => lock,
        };
        self.remove_locked(name)
    }

    /// Every session, oldest first; with a project, only that project's sessions. A record that can't be read is
    /// skipped with a warning on stderr.
    pub fn list(&self, project: Option<&Path>) -> Result<Vec<SessionRecord>> {
        self.read_all(project, false)
    }

    /// Every session, oldest first; `Err` naming the first record that can't be read, for a caller that must not miss
    /// one (t3's thread lookup, HARN-77). A record deleted while it reads is left out.
    pub fn list_strict(&self) -> Result<Vec<SessionRecord>> {
        self.read_all(None, true)
    }

    fn read_all(&self, project: Option<&Path>, strict: bool) -> Result<Vec<SessionRecord>> {
        let dir = self.sessions_dir();
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(Error::io(format!("reading {}", dir.display()), error)),
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().to_string();
            let Some(name) = file.strip_suffix(".json") else { continue };
            // A directory is the state directory of a session named `<name>.json` (`validate_new_name`).
            if name.starts_with('.') || entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let record = match self.load(name) {
                Ok(record) => record,
                Err(Error::NoSession(_)) => continue,
                Err(error) if strict => return Err(error),
                Err(error) => {
                    self.warn_skipped(name, &error);
                    continue;
                }
            };
            if project.is_none_or(|project| record.in_project(project)) {
                records.push(record);
            }
        }
        records.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.name.cmp(&b.name)));
        Ok(records)
    }

    /// Deletes the record, the event log, the owner log, any per-session agent state directory, and the owner's lock
    /// file and (Unix) socket unless an owner holds the lock or answers on the socket.
    pub fn remove(&self, name: &str) -> Result<()> {
        #[cfg(unix)]
        let _lock = match self.lock_session(name, true)? {
            SessionLock::Busy => return self.remove_files(name),
            lock => lock,
        };
        self.remove_locked(name)
    }

    /// [`Registry::remove`] for a caller that holds the session's lock (Unix).
    fn remove_locked(&self, name: &str) -> Result<()> {
        self.remove_files(name)?;
        #[cfg(unix)]
        {
            let socket = PathBuf::from(self.socket_name(name));
            self.delete_if_dead(name, &socket, false)?;
            self.remove_empty_socket_dir(&socket);
        }
        #[cfg(not(unix))]
        remove_file(&self.lock_path(name))?;
        Ok(())
    }

    /// Deletes the record, the event log, the owner log and any per-session agent state directory.
    fn remove_files(&self, name: &str) -> Result<()> {
        for path in [self.record_path(name), self.events_path(name), self.owner_log_path(name)] {
            remove_file(&path)?;
        }
        let dir = self.session_dir(name);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            // Not a directory: another session's file, which stays (`validate_new_name`).
            Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(()),
            Err(error) => Err(Error::io(format!("removing {}", dir.display()), error)),
        }
    }

    /// Takes the session's lock without waiting: `Busy` while another process (or another open file here) holds it.
    /// With `create`, makes the lock file if it is missing; without, a missing file is `Missing`. A process that
    /// unlinks the lock file holds it then (`delete_if_dead`); one that opened the old file before that and locked it
    /// after would guard nothing, so the lock counts only while the path still names the locked file, else it opens
    /// the path again.
    #[cfg(unix)]
    pub(crate) fn lock_session(&self, name: &str, create: bool) -> Result<SessionLock> {
        let path = self.lock_path(name);
        let fail = |error| Error::io(format!("locking {}", path.display()), error);
        if create {
            private_dir(&self.sessions_dir())?;
        }
        loop {
            let file = match if create { private_file().create(true).truncate(false).write(true).open(&path) } else { std::fs::File::open(&path) } {
                Ok(file) => file,
                Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(SessionLock::Missing),
                Err(error) => return Err(fail(error)),
            };
            if let Some(lock) = lock_opened(&path, file).map_err(fail)? {
                return Ok(lock);
            }
        }
    }

    /// Deletes the session's socket file if it exists, no owner answers on it and this process can take the session's
    /// lock; holding it keeps a new owner from binding a socket between the check and the delete (`ipc::listen`).
    /// Without a record, the lock file goes too. Returns whether the socket was (with `dry_run`: would be) deleted; a
    /// dry run creates no lock file, and a missing one counts as free.
    #[cfg(unix)]
    fn remove_dead_socket(&self, name: &str, socket: &Path, dry_run: bool) -> Result<bool> {
        let _lock = match self.lock_session(name, !dry_run)? {
            SessionLock::Busy => return Ok(false),
            lock => lock,
        };
        self.delete_if_dead(name, socket, dry_run)
    }

    /// [`Registry::remove_dead_socket`] for a caller that holds the session's lock.
    #[cfg(unix)]
    fn delete_if_dead(&self, name: &str, socket: &Path, dry_run: bool) -> Result<bool> {
        let dead = std::fs::symlink_metadata(socket).is_ok() && !socket_answers(socket);
        if !dry_run {
            if dead {
                remove_file(socket)?;
            }
            if !self.record_path(name).exists() {
                remove_file(&self.lock_path(name))?;
            }
        }
        Ok(dead)
    }

    /// Deletes the lock file of a session without a record, holding the lock, so a starting owner's stays. Returns whether
    /// it was (with `dry_run`: would be) deleted.
    #[cfg(unix)]
    pub(crate) fn remove_stray_lock(&self, name: &str, dry_run: bool) -> Result<bool> {
        let SessionLock::Held(_lock) = self.lock_session(name, false)? else { return Ok(false) };
        if self.record_path(name).exists() {
            return Ok(false);
        }
        if !dry_run {
            remove_file(&self.lock_path(name))?;
        }
        Ok(true)
    }

    /// Deletes ended and idle sessions last used more than `older_than` ago (not one whose owner still runs), event and
    /// owner logs without a record last changed before then, lock files (Unix) without a record and without an owner that
    /// are as old, files an unfinished [`Registry::save`] left that are as old and at least a minute, and socket
    /// files no owner answers on or holds the lock of.
    /// Running and waiting sessions stay, also when their owner is gone: `resume` needs them. With `dry_run`, only says
    /// what it would delete. An empty `/tmp/harnessmux-<hash>/` goes too, without being named.
    /// Calls `removed` with each item once it is deleted (or, with `dry_run`, would be), so a caller can report what went
    /// before an error. Stops at the first file it can't delete.
    pub fn prune(&self, older_than: std::time::Duration, dry_run: bool, mut removed: impl FnMut(Pruned)) -> Result<()> {
        let (cutoff_time, cutoff) = cutoff(older_than);
        let mut files = Vec::new();
        let dir = self.sessions_dir();
        match std::fs::read_dir(&dir) {
            Ok(entries) => files.extend(entries.flatten().map(|entry| entry.file_name().to_string_lossy().to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::io(format!("reading {}", dir.display()), error)),
        }
        files.sort();
        for file in &files {
            let Some(name) = file.strip_suffix(".json").filter(|name| !name.starts_with('.')) else { continue };
            // A record that doesn't load stays for a person to look at.
            let Ok(record) = self.load(name) else { continue };
            let done = matches!(record.state, SessionState::Ended | SessionState::Idle);
            if !done || record.last_used >= cutoff {
                continue;
            }
            // An owner starting a `resume` holds the lock before it binds its socket: its session stays.
            #[cfg(unix)]
            let _lock = match self.lock_session(name, !dry_run)? {
                SessionLock::Busy => continue,
                lock => lock,
            };
            if self.owner_answers(&record) {
                continue;
            }
            if !dry_run {
                self.remove_locked(name)?;
            }
            removed(Pruned::Session(record.name));
        }
        let changed_before = |path: &Path, time: std::time::SystemTime| {
            std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.modified().is_ok_and(|modified| modified <= time))
        };
        for file in &files {
            let Some(name) = file.strip_suffix(".events.jsonl").or_else(|| file.strip_suffix(".owner.log")) else { continue };
            let path = dir.join(file);
            if changed_before(&path, cutoff_time) && !self.record_path(name).exists() {
                if !dry_run {
                    remove_file(&path)?;
                }
                removed(Pruned::File(path));
            }
        }
        let unsaved_cutoff = self::cutoff(older_than.max(SAVE_LIMIT)).0;
        for file in &files {
            let path = dir.join(file);
            if is_unsaved_record(file) && changed_before(&path, unsaved_cutoff) {
                if !dry_run {
                    remove_file(&path)?;
                }
                removed(Pruned::File(path));
                continue;
            }
            #[cfg(unix)]
            if let Some(name) = file.strip_suffix(".lock").filter(|name| validate_name(name).is_ok())
                && changed_before(&path, cutoff_time)
                && self.remove_stray_lock(name, dry_run)?
            {
                removed(Pruned::File(path));
            }
        }
        #[cfg(unix)]
        {
            // Short names sit in `<state dir>/sockets`; long ones may spill to `/tmp/harnessmux-<hash>` (socket_name).
            let mut dirs: Vec<PathBuf> =
                ["x".to_string(), "x".repeat(64)].iter().filter_map(|name| PathBuf::from(self.socket_name(name)).parent().map(Path::to_path_buf)).collect();
            dirs.dedup();
            let mut paths: Vec<PathBuf> = dirs
                .iter()
                .filter_map(|dir| std::fs::read_dir(dir).ok())
                .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
                .filter(|path| path.extension().is_some_and(|ext| ext == "sock"))
                .collect();
            paths.sort();
            for path in paths {
                let Some(name) = path.file_stem().map(|stem| stem.to_string_lossy().to_string()) else { continue };
                if self.remove_dead_socket(&name, &path, dry_run)? {
                    removed(Pruned::File(path));
                }
            }
            if !dry_run {
                for dir in dirs {
                    self.remove_empty_socket_dir(&dir.join("x.sock"));
                }
            }
        }
        Ok(())
    }

    /// Whether an owner has the session, also one that is still starting: it holds the lock (Unix) or answers. A lock that
    /// can't be read counts as held.
    pub(crate) fn owned(&self, record: &SessionRecord) -> bool {
        #[cfg(unix)]
        if matches!(self.lock_session(&record.name, false), Ok(SessionLock::Busy) | Err(_)) {
            return true;
        }
        self.owner_answers(record)
    }

    /// Whether the session's owner still runs: it answers on its socket (Unix), or its pipe exists (Windows). The
    /// record's `owner_pid` doesn't say: a killed owner leaves it there.
    fn owner_answers(&self, record: &SessionRecord) -> bool {
        let socket = self.socket_name(&record.name);
        #[cfg(unix)]
        return socket_answers(Path::new(&socket));
        #[cfg(windows)]
        return pipe_exists(&socket);
    }
}

/// A session's lock as [`Registry::lock_session`] found it; the lock holds while `Held` lives.
#[cfg(unix)]
pub(crate) enum SessionLock {
    Held(std::fs::File),
    Busy,
    Missing,
}

/// Locks `file`, opened from `path`: `None` when the path no longer names it (unlinked or replaced), so the lock guards
/// nothing.
#[cfg(unix)]
fn lock_opened(path: &Path, file: std::fs::File) -> std::io::Result<Option<SessionLock>> {
    use std::os::unix::fs::MetadataExt as _;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(Some(SessionLock::Busy)),
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    let locked = file.metadata()?;
    match std::fs::metadata(path) {
        Ok(current) if current.dev() == locked.dev() && current.ino() == locked.ino() => Ok(Some(SessionLock::Held(file))),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Longer than any [`Registry::save`] takes: `prune` keeps a younger temporary file, which may be a record being saved.
const SAVE_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether `file` is named like the temporary file of [`Registry::save`]: `.<name>.<pid>.tmp`.
fn is_unsaved_record(file: &str) -> bool {
    let parts = file.strip_prefix('.').and_then(|file| file.strip_suffix(".tmp")).and_then(|file| file.rsplit_once('.'));
    parts.is_some_and(|(name, pid)| validate_name(name).is_ok() && pid.parse::<u32>().is_ok())
}

/// The time `older_than` ago, also as a record's `last_used` has it.
pub(crate) fn cutoff(older_than: std::time::Duration) -> (std::time::SystemTime, String) {
    let time = std::time::SystemTime::now().checked_sub(older_than).unwrap_or(std::time::UNIX_EPOCH);
    let since = time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (time, event::format_rfc3339(since.as_secs(), since.subsec_millis()))
}

/// One item [`Registry::prune`] or [`crate::prune_adapters`] deleted (or would delete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pruned {
    /// A session: its record and files.
    Session(String),
    /// A stray event log, owner log, lock file, unfinished record or socket file.
    File(PathBuf),
    /// The directory of an installed adapter version, or of an unfinished install.
    Adapter(PathBuf),
}

fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::io(format!("removing {}", path.display()), error)),
    }
}

/// Whether a process listens on the Unix socket at `path`.
#[cfg(unix)]
fn socket_answers(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

/// Whether a process has the named pipe `name`, which goes with its last process. Doesn't open the pipe, as that would
/// take the owner's only free instance. Any error but a missing pipe, such as no free instance, counts as existing.
#[cfg(windows)]
fn pipe_exists(name: &str) -> bool {
    use windows_sys::Win32::System::Pipes::{NMPWAIT_NOWAIT, WaitNamedPipeW};
    let path: Vec<u16> = format!(r"\\.\pipe\{name}").encode_utf16().chain([0]).collect();
    // SAFETY: `path` is a string that ends in a null and outlives the call.
    let free = unsafe { WaitNamedPipeW(path.as_ptr(), NMPWAIT_NOWAIT) } != 0;
    free || std::io::Error::last_os_error().kind() != std::io::ErrorKind::NotFound
}

/// Creates `dir` and its missing parents so only the user can open them (0700 on Unix), and tightens `dir` itself when
/// an older version made it open to others. Session files hold prompts, replies and the caller's environment.
pub(crate) fn private_dir(dir: &Path) -> Result<()> {
    let fail = |error| Error::io(format!("creating {}", dir.display()), error);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(fail)?;
        let mode = std::fs::metadata(dir).map_err(fail)?.permissions().mode();
        if mode & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & 0o700)).map_err(fail)?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).map_err(fail)
    }
}

/// Open options that create a session file only the user can read (0600 on Unix).
pub fn private_file() -> std::fs::OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut options = std::fs::OpenOptions::new();
        options.mode(0o600);
        options
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_list_by_project() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let mut a = SessionRecord::new("DEV-1", "claude", Path::new("/w/a"), Profile::default()).unwrap();
        a.project = Some(PathBuf::from("/repo/a"));
        let mut b = SessionRecord::new("b", "codex", Path::new("/w/b"), Profile::default()).unwrap();
        b.project = None;
        registry.save(&a).unwrap();
        registry.save(&b).unwrap();
        assert_eq!(registry.load("DEV-1").unwrap(), a);
        assert_eq!(registry.list(None).unwrap().len(), 2);
        let only_a = registry.list(Some(Path::new("/repo/a"))).unwrap();
        assert_eq!(only_a.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["DEV-1"]);
        registry.remove("DEV-1").unwrap();
        assert!(matches!(registry.load("DEV-1"), Err(Error::NoSession(_))));
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn session_files_are_private_and_old_dirs_are_tightened() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        let registry = Registry::new(root.clone());
        registry.save(&SessionRecord::new("a", "claude", Path::new("/w"), Profile::default()).unwrap()).unwrap();
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join("sessions")), 0o700);
        assert_eq!(mode(&registry.record_path("a")), 0o600);
        drop(private_file().create(true).append(true).open(registry.events_path("a")).unwrap());
        assert_eq!(mode(&registry.events_path("a")), 0o600);

        // A state directory an older version left open to others.
        for path in [&root, &root.join("sessions")] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        registry.save(&SessionRecord::new("b", "claude", Path::new("/w"), Profile::default()).unwrap()).unwrap();
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join("sessions")), 0o700);

        let sockets = root.join("sockets");
        registry.socket_dir(&sockets, true).unwrap();
        assert_eq!(mode(&sockets), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_socket_dir_must_be_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().join("state"));
        let shared = dir.path().join("harnessmux-shared");
        private_dir(&dir.path().join("state")).unwrap();
        registry.socket_dir(&shared, false).unwrap(); // missing: the connect reports it
        registry.socket_dir(&shared, true).unwrap();
        assert_eq!(mode(&shared), 0o700);
        registry.socket_dir(&shared, true).unwrap();
        registry.socket_dir(&shared, false).unwrap();

        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        for create in [true, false] {
            let error = registry.socket_dir(&shared, create).unwrap_err().to_string();
            assert!(error.contains("not private to this user") && error.contains("mode 755"), "{error}");
        }
        assert_eq!(mode(&shared), 0o755, "a dir that isn't ours to tighten stays as it is");

        let link = dir.path().join("harnessmux-link");
        let target = dir.path().join("private");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(registry.socket_dir(&link, true).is_err());
        assert!(registry.socket_dir(&link, false).is_err());
    }

    fn touch(path: &Path, age: std::time::Duration) {
        std::fs::write(path, "x").unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - age).unwrap();
    }

    #[test]
    fn remove_deletes_the_owner_log_and_a_dead_socket() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        registry.save(&SessionRecord::new("a", "claude", Path::new("/w"), Profile::default()).unwrap()).unwrap();
        std::fs::write(registry.events_path("a"), "").unwrap();
        std::fs::write(registry.owner_log_path("a"), "").unwrap();
        #[cfg(unix)]
        let socket = {
            let socket = PathBuf::from(registry.socket_name("a"));
            std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
            drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
            socket
        };
        registry.remove("a").unwrap();
        assert!(!registry.record_path("a").exists() && !registry.events_path("a").exists() && !registry.owner_log_path("a").exists());
        #[cfg(unix)]
        assert!(!socket.exists());
        // Nothing left to delete is no error.
        registry.remove("a").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_keeps_a_live_owners_socket() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let socket = PathBuf::from(registry.socket_name("a"));
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        registry.remove("a").unwrap();
        assert!(socket.exists());
    }

    /// The sockets of a state directory too deep for them are in a directory of their own under `/tmp`.
    #[cfg(unix)]
    #[test]
    fn the_last_session_of_a_deep_state_directory_takes_its_socket_directory_along() {
        let home = tempfile::tempdir().unwrap();
        let registry = Registry::new(home.path().join("d".repeat(100)));
        let sockets = PathBuf::from(registry.socket_name("a")).parent().unwrap().to_path_buf();
        assert!(sockets.starts_with("/tmp"), "{}", sockets.display());
        let dead_session = |name: &str| {
            let mut record = SessionRecord::new(name, "claude", Path::new("/w"), Profile::default()).unwrap();
            record.last_used = event::format_rfc3339(1_000_000_000, 0);
            registry.save(&record).unwrap();
            registry.socket_dir(&sockets, true).unwrap();
            drop(std::os::unix::net::UnixListener::bind(registry.socket_name(name)).unwrap());
        };
        let prune = |dry_run| registry.prune(std::time::Duration::from_secs(86_400), dry_run, |_| {}).unwrap();

        dead_session("a");
        dead_session("b");
        registry.remove("a").unwrap();
        assert!(Path::new(&registry.socket_name("b")).exists(), "a directory that holds a socket stays");
        registry.remove("b").unwrap();
        assert!(!sockets.exists(), "forgotten");

        dead_session("a");
        prune(true);
        assert!(sockets.exists(), "a dry run deletes nothing");
        prune(false);
        assert!(!sockets.exists(), "pruned");

        // Left empty by an older version.
        registry.socket_dir(&sockets, true).unwrap();
        prune(true);
        assert!(sockets.exists(), "a dry run deletes nothing");
        prune(false);
        assert!(!sockets.exists(), "pruned without a session");
    }

    /// An owner that took the lock and is about to bind (or just bound) a new socket keeps it, also when nothing
    /// answers on it yet.
    #[cfg(unix)]
    #[test]
    fn a_held_lock_keeps_a_dead_socket() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let day = std::time::Duration::from_secs(86_400);
        let mut sockets = Vec::new();
        let mut locks = Vec::new();
        for name in ["forgotten", "stray"] {
            let socket = PathBuf::from(registry.socket_name(name));
            std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
            drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
            std::fs::create_dir_all(registry.lock_path(name).parent().unwrap()).unwrap();
            let lock = std::fs::File::create(registry.lock_path(name)).unwrap();
            lock.try_lock().unwrap();
            sockets.push(socket);
            locks.push(lock);
        }
        registry.save(&SessionRecord::new("forgotten", "claude", Path::new("/w"), Profile::default()).unwrap()).unwrap();

        let prune = |dry_run| {
            let mut items = Vec::new();
            registry.prune(30 * day, dry_run, |item| items.push(item)).unwrap();
            items
        };
        let files = |paths: &[PathBuf]| paths.iter().cloned().map(Pruned::File).collect::<Vec<_>>();

        registry.remove("forgotten").unwrap();
        assert!(!registry.exists("forgotten"));
        assert!(prune(true).is_empty());
        assert!(prune(false).is_empty());
        for (name, socket) in ["forgotten", "stray"].iter().zip(&sockets) {
            assert!(socket.exists() && registry.lock_path(name).exists(), "{name}");
        }

        drop(locks);
        assert_eq!(prune(true), files(&sockets));
        registry.remove("forgotten").unwrap();
        assert!(!sockets[0].exists() && !registry.lock_path("forgotten").exists());
        assert_eq!(prune(false), files(&sockets[1..]));
        assert!(!sockets[1].exists() && !registry.lock_path("stray").exists());
    }

    /// An owner starting a `resume` holds the lock before it binds its socket: prune keeps the session's record.
    #[cfg(unix)]
    #[test]
    fn prune_keeps_a_session_whose_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let day = std::time::Duration::from_secs(86_400);
        let mut record = SessionRecord::new("resuming", "claude", Path::new("/w"), Profile::default()).unwrap();
        record.state = SessionState::Ended;
        record.last_used = event::format_rfc3339(1_000_000_000, 0);
        registry.save(&record).unwrap();
        let SessionLock::Held(lock) = registry.lock_session("resuming", true).unwrap() else { panic!("lock not taken") };

        let prune = |dry_run| {
            let mut items = Vec::new();
            registry.prune(30 * day, dry_run, |item| items.push(item)).unwrap();
            items
        };
        assert!(prune(true).is_empty());
        assert!(prune(false).is_empty());
        assert!(registry.exists("resuming") && registry.lock_path("resuming").exists());

        drop(lock);
        assert_eq!(prune(false), [Pruned::Session("resuming".into())]);
        assert!(!registry.exists("resuming") && !registry.lock_path("resuming").exists());
    }

    /// A killed owner leaves its pid in the record, also in one that was closed since (HARN-273).
    #[tokio::test]
    async fn prune_deletes_a_session_that_names_a_dead_owner_but_not_one_whose_owner_runs() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        for (name, state) in [("ended", SessionState::Ended), ("idle", SessionState::Idle), ("owned", SessionState::Idle)] {
            let mut record = SessionRecord::new(name, "claude", Path::new("/w"), Profile::default()).unwrap();
            record.state = state;
            record.last_used = event::format_rfc3339(1_000_000_000, 0);
            record.owner_pid = Some(std::process::id());
            registry.save(&record).unwrap();
        }
        let owner = crate::ipc::listen(&registry, "owned").await.unwrap();
        let prune = |dry_run| {
            let mut items = Vec::new();
            registry.prune(std::time::Duration::from_secs(86_400), dry_run, |item| items.push(item)).unwrap();
            items
        };
        let gone = ["ended", "idle"].map(|name| Pruned::Session(name.into()));
        assert_eq!(prune(true), gone);
        assert_eq!(prune(false), gone);
        assert!(registry.exists("owned"));
        drop(owner);
        assert!(prune(false).contains(&Pruned::Session("owned".into())));
    }

    /// An owner that opened the lock file before another process unlinked it (holding the lock) and locks it after
    /// doesn't count it as held: `lock_session` opens the path again, so only one of two such owners gets the lock.
    #[cfg(unix)]
    #[test]
    fn a_lock_on_an_unlinked_lock_file_does_not_count() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let path = registry.lock_path("a");
        let SessionLock::Held(remover) = registry.lock_session("a", true).unwrap() else { panic!("lock not taken") };
        let late = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        drop(remover);
        assert!(lock_opened(&path, late).unwrap().is_none(), "the unlinked file locked as held");

        let SessionLock::Held(_owner) = registry.lock_session("a", true).unwrap() else { panic!("lock not taken") };
        assert!(path.exists());
        assert!(matches!(registry.lock_session("a", true).unwrap(), SessionLock::Busy));
        // A file put in place of the locked one doesn't count either.
        let other = registry.lock_path("c");
        std::fs::write(&other, "").unwrap();
        let replaced = std::fs::File::open(&other).unwrap();
        std::fs::remove_file(&other).unwrap();
        std::fs::write(&other, "").unwrap();
        assert!(lock_opened(&other, replaced).unwrap().is_none());
        assert!(matches!(registry.lock_session("b", false).unwrap(), SessionLock::Missing));
    }

    #[test]
    fn prune_deletes_old_ended_and_idle_sessions_and_strays() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let day = std::time::Duration::from_secs(86_400);
        let old = event::format_rfc3339(1_000_000_000, 0);
        let save = |name: &str, state: SessionState, last_used: &str| {
            let mut record = SessionRecord::new(name, "claude", Path::new("/w"), Profile::default()).unwrap();
            record.state = state;
            record.last_used = last_used.to_string();
            registry.save(&record).unwrap();
            std::fs::write(registry.events_path(name), "").unwrap();
            std::fs::write(registry.owner_log_path(name), "").unwrap();
        };
        save("ended-old", SessionState::Ended, &old);
        save("idle-old", SessionState::Idle, &old);
        save("running-old", SessionState::Running, &old);
        save("waiting-old", SessionState::Waiting, &old);
        save("ended-new", SessionState::Ended, &event::now());
        touch(&registry.owner_log_path("gone-old"), 40 * day);
        touch(&registry.events_path("gone-old"), 40 * day);
        touch(&registry.owner_log_path("gone-new"), day);
        #[cfg(unix)]
        let (dead, live, _listener) = {
            let dead = PathBuf::from(registry.socket_name("dead"));
            std::fs::create_dir_all(dead.parent().unwrap()).unwrap();
            drop(std::os::unix::net::UnixListener::bind(&dead).unwrap());
            let live = PathBuf::from(registry.socket_name("live"));
            (dead, live.clone(), std::os::unix::net::UnixListener::bind(&live).unwrap())
        };

        let prune = |dry_run| {
            let mut items = Vec::new();
            registry.prune(30 * day, dry_run, |item| items.push(item)).unwrap();
            items
        };
        let dry = prune(true);
        let sessions: Vec<_> = dry.iter().filter_map(|item| if let Pruned::Session(name) = item { Some(name.as_str()) } else { None }).collect();
        assert_eq!(sessions, ["ended-old", "idle-old"]);
        assert!(registry.exists("ended-old") && registry.owner_log_path("gone-old").exists());
        let pruned = prune(false);
        assert_eq!(pruned, dry);
        let mut names: Vec<_> = registry.list(None).unwrap().into_iter().map(|record| record.name).collect();
        names.sort();
        assert_eq!(names, ["ended-new", "running-old", "waiting-old"]);
        assert!(!registry.owner_log_path("ended-old").exists() && !registry.events_path("idle-old").exists());
        assert!(!registry.owner_log_path("gone-old").exists() && !registry.events_path("gone-old").exists());
        assert!(registry.owner_log_path("gone-new").exists() && registry.owner_log_path("running-old").exists());
        assert!(pruned.contains(&Pruned::File(registry.owner_log_path("gone-old"))));
        #[cfg(unix)]
        {
            assert!(!dead.exists() && live.exists());
            assert!(pruned.contains(&Pruned::File(dead)));
        }
    }

    /// HARN-257: the lock file of a session deleted while its owner ended, and a record whose save was killed.
    #[test]
    fn prune_deletes_old_strays_of_a_lock_and_of_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let sessions = registry.sessions_dir();
        let day = std::time::Duration::from_secs(86_400);
        let mut saved = SessionRecord::new("saved", "claude", Path::new("/w"), Profile::default()).unwrap();
        saved.state = SessionState::Running;
        registry.save(&saved).unwrap();
        for (file, age) in [
            ("gone.lock", 40 * day),
            ("starting.lock", 40 * day),
            ("saved.lock", 40 * day),
            ("new.lock", day),
            (".a.b.123.tmp", 40 * day),
            (".new.123.tmp", day),
            (".other.tmp", 40 * day),
            ("other.123.tmp", 40 * day),
        ] {
            touch(&sessions.join(file), age);
        }
        std::fs::create_dir(sessions.join("state.lock")).unwrap();
        let starting = std::fs::File::open(sessions.join("starting.lock")).unwrap();
        starting.try_lock().unwrap();

        let prune = |older_than, dry_run| {
            let mut items = Vec::new();
            registry.prune(older_than, dry_run, |item| items.push(item)).unwrap();
            items
        };
        let files = |names: &[&str]| names.iter().map(|name| Pruned::File(sessions.join(name))).collect::<Vec<_>>();
        let old = if cfg!(unix) { files(&[".a.b.123.tmp", "gone.lock"]) } else { files(&[".a.b.123.tmp"]) };
        assert_eq!(prune(30 * day, true), old);
        assert!(sessions.join(".a.b.123.tmp").exists() && sessions.join("gone.lock").exists());
        assert_eq!(prune(30 * day, false), old);
        assert!(prune(30 * day, false).is_empty());

        // Written just now, a save may still be about to rename it, whatever the age asked for.
        touch(&sessions.join(".saving.123.tmp"), std::time::Duration::ZERO);
        let all = if cfg!(unix) { files(&[".new.123.tmp", "new.lock"]) } else { files(&[".new.123.tmp"]) };
        assert_eq!(prune(std::time::Duration::ZERO, false), all);
        for kept in ["starting.lock", "saved.lock", "saved.json", "state.lock", ".saving.123.tmp", ".other.tmp", "other.123.tmp"] {
            assert!(sessions.join(kept).exists(), "{kept}");
        }
    }

    #[test]
    fn list_skips_a_record_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        registry.save(&SessionRecord::new("good", "claude", Path::new("/w"), Profile::default()).unwrap()).unwrap();
        std::fs::write(registry.record_path("bad"), "{not json").unwrap();
        let names: Vec<_> = registry.list(None).unwrap().into_iter().map(|r| r.name).collect();
        assert_eq!(names, ["good"]);
        let error = registry.list_strict().unwrap_err().to_string();
        assert!(error.contains("bad.json"), "{error}");
    }

    #[test]
    fn a_failed_start_removes_only_its_own_session() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let mut first = SessionRecord::new("a", "claude", Path::new("/w/1"), Profile::default()).unwrap();
        registry.claim(&mut first, true).unwrap();
        let mut second = SessionRecord::new("a", "claude", Path::new("/w/2"), Profile::default()).unwrap();
        assert!(registry.claim(&mut second, true).is_err());
        registry.save(&SessionRecord { state: SessionState::Ended, ..first.clone() }).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        registry.claim(&mut second, true).unwrap();

        registry.remove_own(&first).unwrap();
        assert_eq!(registry.load("a").unwrap(), second);
        registry.remove_own(&second).unwrap();
        assert!(!registry.exists("a"));
    }

    #[test]
    fn a_record_that_is_not_text_keeps_its_name_and_goes_only_without_an_owner() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let mut record = SessionRecord::new("a", "claude", Path::new("/w"), Profile::default()).unwrap();
        registry.save(&record).unwrap();
        assert!(registry.remove_unreadable("a").is_err(), "a readable record stays");
        std::fs::write(registry.record_path("a"), b"\xff\xfe").unwrap();
        let error = registry.claim(&mut record, true).unwrap_err();
        assert!(matches!(&error, Error::Invalid(message) if message.contains("a.json") && message.contains("--forget")), "{error}");
        #[cfg(unix)]
        {
            let SessionLock::Held(owner) = registry.lock_session("a", true).unwrap() else { panic!("the lock is free") };
            let error = registry.remove_unreadable("a").unwrap_err().to_string();
            assert!(error.contains("a process owns session a"), "{error}");
            assert!(registry.exists("a"));
            drop(owner);
        }
        registry.remove_unreadable("a").unwrap();
        assert!(!registry.exists("a"));
    }

    #[cfg(unix)]
    #[test]
    fn a_record_that_cannot_be_opened_keeps_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        // A link to itself fails to open for root too.
        std::fs::create_dir_all(registry.sessions_dir()).unwrap();
        std::os::unix::fs::symlink("a.json", registry.record_path("a")).unwrap();
        let mut record = SessionRecord::new("a", "claude", Path::new("/w"), Profile::default()).unwrap();
        let error = registry.claim(&mut record, true).unwrap_err();
        assert!(matches!(&error, Error::Invalid(message) if message.contains("a.json") && !message.contains("--forget")), "{error}");
        assert!(std::fs::symlink_metadata(registry.record_path("a")).is_ok());
    }

    #[test]
    fn a_default_name_passes_over_every_session_that_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let record = SessionRecord::new("a", "claude", Path::new("/w"), Profile::default()).unwrap();
        registry.save(&SessionRecord { state: SessionState::Ended, ..record.clone() }).unwrap();
        for expected in ["a-2", "a-3"] {
            let mut next = record.clone();
            registry.claim(&mut next, false).unwrap();
            assert_eq!(next.name, expected);
        }
        assert_eq!(registry.load("a").unwrap().state, SessionState::Ended, "the closed session keeps its log");
    }

    #[test]
    fn names_are_safe_file_names() {
        for good in ["DEV-504", "a.b_c", "x"] {
            assert!(validate_name(good).is_ok(), "{good}");
        }
        for bad in ["", ".hidden", "a/b", "a b", &"x".repeat(65)] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn prune_passes_over_a_state_directory_named_like_a_stray_log() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let state = registry.session_dir("a.owner.log");
        std::fs::create_dir_all(&state).unwrap();
        registry.prune(std::time::Duration::ZERO, false, |item| panic!("{item:?}")).unwrap();
        assert!(state.is_dir());
    }

    fn git_in(cwd: &Path, args: &[&str]) {
        let config = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "protocol.file.allow=always"];
        let output = std::process::Command::new("git").args(config).args(args).current_dir(cwd).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }

    fn resolved_project(cwd: &Path) -> Option<PathBuf> {
        project_of(cwd).map(|project| project.canonicalize().unwrap())
    }

    #[test]
    fn a_worktree_belongs_to_its_repository_and_a_bare_one_to_itself() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git_in(&repo, &["worktree", "add", "-q", "../wt", "-b", "wt"]);
        git_in(dir.path(), &["clone", "-q", "--bare", "repo", "bare.git"]);
        git_in(&dir.path().join("bare.git"), &["worktree", "add", "-q", "../bare-wt", "-b", "bare-wt"]);
        let root = repo.canonicalize().unwrap();
        assert_eq!(resolved_project(&repo), Some(root.clone()));
        assert_eq!(resolved_project(&dir.path().join("wt")), Some(root));
        let bare = dir.path().join("bare.git").canonicalize().unwrap();
        assert_eq!(resolved_project(&bare), Some(bare.clone()));
        assert_eq!(resolved_project(&dir.path().join("bare-wt")), Some(bare));
        assert_eq!(project_of(dir.path()), None);
    }

    /// A repository `parent` in `dir` with a submodule; returns the submodule's checkout, `parent/sub`.
    pub(crate) fn submodule_in(dir: &Path) -> PathBuf {
        for repo in ["library", "parent"] {
            git_in(dir, &["init", "-q", "-b", "main", repo]);
            git_in(&dir.join(repo), &["commit", "-q", "--allow-empty", "-m", "x"]);
        }
        git_in(&dir.join("parent"), &["submodule", "--quiet", "add", "../library", "sub"]);
        dir.join("parent/sub")
    }

    #[test]
    fn a_submodule_and_its_worktree_belong_to_its_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let sub = submodule_in(dir.path());
        std::fs::create_dir(sub.join("src")).unwrap();
        git_in(&sub, &["worktree", "add", "-q", "../../sub-wt", "-b", "wt"]);
        let checkout = sub.canonicalize().unwrap();
        for cwd in [sub.clone(), sub.join("src"), dir.path().join("sub-wt")] {
            assert_eq!(resolved_project(&cwd), Some(checkout.clone()), "{}", cwd.display());
        }
        assert_eq!(resolved_project(&dir.path().join("parent")), Some(dir.path().join("parent").canonicalize().unwrap()));
    }
}
