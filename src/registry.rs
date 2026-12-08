//! The session registry: one JSON file per session under `<state dir>/sessions`, next to its event log.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::event;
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
}

impl SessionRecord {
    pub fn new(name: &str, agent: &str, cwd: &Path, profile: Profile) -> Result<Self> {
        validate_name(name)?;
        let now = event::now();
        Ok(Self {
            name: name.to_string(),
            agent: agent.to_string(),
            cwd: cwd.to_path_buf(),
            project: project_of(cwd),
            agent_session: None,
            agent_session_asked: None,
            adapter: None,
            profile,
            created: now.clone(),
            last_used: now,
            state: SessionState::Idle,
            owner_pid: None,
            turns: 0,
            events: 0,
        })
    }

    pub fn project_name(&self) -> Option<String> {
        self.project.as_ref().map(|project| project.display().to_string())
    }
}

/// Session names are file names and socket names: letters, digits, `.`, `_` and `-`, at most 64, not starting with `.`.
pub fn validate_name(name: &str) -> Result<()> {
    let valid =
        !name.is_empty() && name.len() <= 64 && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid { Ok(()) } else { Err(Error::Invalid(format!("session name {name:?}: use 1 to 64 letters, digits, '.', '_' or '-', not starting with '.'"))) }
}

/// The git common directory of `cwd` (the repository's `.git` directory, also for a worktree).
pub fn git_common_dir(cwd: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// The main checkout of the git repository `cwd` is in, from git's common dir, so a worktree maps to its repository.
pub fn project_of(cwd: &Path) -> Option<PathBuf> {
    let common = git_common_dir(cwd)?;
    // A bare repository is its own project.
    Some(if common.file_name().is_some_and(|name| name == ".git") { common.parent()?.to_path_buf() } else { common })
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

    fn sessions_dir(&self) -> PathBuf {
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
        if create {
            match std::fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(Error::io(format!("creating {}", dir.display()), error)),
            }
        }
        let owner = std::fs::metadata(&self.root).map_err(|error| Error::io(format!("reading {}", self.root.display()), error))?.uid();
        let meta = match std::fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            // Nothing to connect through: the connect itself reports the missing socket.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => return Ok(()),
            Err(error) => return Err(Error::io(format!("reading {}", dir.display()), error)),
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

    pub fn exists(&self, name: &str) -> bool {
        self.record_path(name).exists()
    }

    pub fn load(&self, name: &str) -> Result<SessionRecord> {
        validate_name(name)?;
        let path = self.record_path(name);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Error::NoSession(name.to_string())),
            Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
        };
        serde_json::from_str(&text).map_err(|error| Error::Invalid(format!("{}: {error}", path.display())))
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

    /// Every session, oldest first; with a project, only that project's sessions.
    pub fn list(&self, project: Option<&Path>) -> Result<Vec<SessionRecord>> {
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
            if name.starts_with('.') {
                continue;
            }
            let record = self.load(name)?;
            if project.is_none_or(|project| record.project.as_deref() == Some(project)) {
                records.push(record);
            }
        }
        records.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.name.cmp(&b.name)));
        Ok(records)
    }

    /// Deletes the record, the event log, the owner's lock file and any per-session agent state directory.
    pub fn remove(&self, name: &str) -> Result<()> {
        for path in [self.record_path(name), self.events_path(name), self.lock_path(name)] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(Error::io(format!("removing {}", path.display()), error)),
            }
        }
        let dir = self.session_dir(name);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::io(format!("removing {}", dir.display()), error)),
        }
        Ok(())
    }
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
mod tests {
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
    fn a_worktree_belongs_to_its_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let git = |args: &[&str], cwd: &Path| {
            let status = std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
            assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
        };
        std::fs::create_dir(&repo).unwrap();
        git(&["init", "-q", "-b", "main"], &repo);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "x"], &repo);
        git(&["worktree", "add", "-q", "../wt", "-b", "wt"], &repo);
        let root = repo.canonicalize().unwrap();
        assert_eq!(project_of(&repo).map(|p| p.canonicalize().unwrap()), Some(root.clone()));
        assert_eq!(project_of(&dir.path().join("wt")).map(|p| p.canonicalize().unwrap()), Some(root));
        assert_eq!(project_of(dir.path()), None);
    }
}
