//! Deleting installed adapter versions no agent needs any more (`harnessmux prune`).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::agents::AgentTable;
use crate::error::{Error, Result, note_err};
use crate::paths;
use crate::registry::{Pruned, Registry, SessionRecord, cutoff};

/// In an adapter's directory: when a session last started it.
const LAST_USED: &str = "last-used";

/// Notes that a session is about to start the adapter in `dir`. Does nothing while it isn't installed; a failed write
/// must not stop the session.
pub(crate) fn mark_used(dir: &Path) {
    let _ = std::fs::write(dir.join(LAST_USED), crate::event::now());
}

/// Deletes the adapter versions (`<data dir>/adapters/<bin>-<version>`) that `table` doesn't pin, that no session of
/// `registry` used and nobody installed within `older_than`, and that no running session uses; also what an unfinished
/// install or delete left (`<bin>-<version>.partial-…`). With `dry_run`, only says what it would delete. Calls `removed`
/// with each directory once it is gone, and stops at the first one it can't delete.
pub fn prune_adapters(table: &AgentTable, registry: &Registry, older_than: Duration, dry_run: bool, removed: impl FnMut(Pruned)) -> Result<()> {
    prune_in(&paths::data_dir().join("adapters"), table, registry, older_than, dry_run, removed)
}

fn prune_in(adapters: &Path, table: &AgentTable, registry: &Registry, older_than: Duration, dry_run: bool, mut removed: impl FnMut(Pruned)) -> Result<()> {
    let failed = |error| Error::io(format!("reading {}", adapters.display()), error);
    let entries = match std::fs::read_dir(adapters) {
        Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>().map_err(failed)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(failed(error)),
    };
    let (cutoff_time, cutoff) = cutoff(older_than);
    let pinned: Vec<String> = table.iter().filter_map(|spec| Some(spec.adapter_dir()?.file_name()?.to_string_lossy().to_string())).collect();
    // Not through a symlink: `file_type` is the link's own.
    let mut names: Vec<String> = entries
        .iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| unused_since(&adapters.join(name), cutoff_time))
        .collect();
    names.sort();
    let mut records = None;
    for name in names {
        let (install, partial) = match name.split_once(".partial-") {
            Some((install, _)) => (install, true),
            None => (name.as_str(), false),
        };
        let Some(version) = version_of(install) else { continue };
        if !partial {
            if pinned.contains(&name) {
                continue;
            }
            let records = match &mut records {
                Some(records) => records,
                none => none.insert(registry.list(None)?),
            };
            if records.iter().any(|record| needs(registry, table, record, version, &cutoff)) {
                continue;
            }
        }
        // Held by a start that installs this version.
        let Some(_lock) = lock(&adapters.join(format!("{install}.lock")), dry_run)? else { continue };
        // Read again for each one, right before the delete.
        match in_use(&name) {
            Ok(false) => {}
            Ok(true) => continue,
            Err(error) => {
                note_err(format_args!("harnessmux: keeping the old adapters, as it can't tell which ones run: listing the processes with ps: {error}"));
                return Ok(());
            }
        }
        let path = adapters.join(&name);
        // Again: a session may have started it since the listing, and `ps` may not show its process yet.
        if !unused_since(&path, cutoff_time) {
            continue;
        }
        if !dry_run && !delete(&path, adapters, install, partial)? {
            continue;
        }
        removed(Pruned::Adapter(path));
    }
    Ok(())
}

/// The version in an adapter directory's name, `<bin>-<version>`; `None` for any other name.
fn version_of(name: &str) -> Option<&str> {
    let is_version = |text: &str| {
        let core: Vec<&str> = text.split(['-', '+']).next().unwrap_or_default().split('.').collect();
        core.len() == 3 && core.iter().all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    };
    name.match_indices('-').filter(|(at, _)| *at > 0).map(|(at, _)| &name[at + 1..]).find(|rest| is_version(rest))
}

/// Whether the directory was installed, and last started by a session, no later than `cutoff`.
fn unused_since(dir: &Path, cutoff: SystemTime) -> bool {
    let modified = |path: &Path| std::fs::metadata(path).and_then(|meta| meta.modified());
    modified(dir).is_ok_and(|time| time <= cutoff) && modified(&dir.join(LAST_USED)).map_or(true, |time| time <= cutoff)
}

/// Whether the session used an adapter of this version since `cutoff`, or its owner runs and may use it. Records are all
/// that a harnessmux without [`mark_used`] leaves; they name the package (`<npm>@<version>`, or `<npm> <version>` as the agent calls itself),
/// not the binary, so the version alone counts.
fn needs(registry: &Registry, table: &AgentTable, record: &SessionRecord, version: &str, cutoff: &str) -> bool {
    match &record.adapter {
        Some(adapter) => adapter.rsplit(['@', ' ']).next() == Some(version) && (record.last_used.as_str() >= cutoff || registry.owned(record)),
        // Saved once the agent has made its session: until then this one may be starting any version.
        None => table.get(&record.agent).is_ok_and(|spec| spec.adapter.is_some()) && registry.owned(record),
    }
}

/// Takes the lock an install of this version holds; `None` while one runs. A dry run creates no lock file.
fn lock(path: &Path, dry_run: bool) -> Result<Option<Option<std::fs::File>>> {
    let failed = |error| Error::io(format!("locking {}", path.display()), error);
    let file = match std::fs::OpenOptions::new().create(!dry_run).truncate(false).write(true).open(path) {
        Ok(file) => file,
        Err(error) if dry_run && error.kind() == std::io::ErrorKind::NotFound => return Ok(Some(None)),
        Err(error) => return Err(failed(error)),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(Some(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(failed(error)),
    }
}

/// Whether a process has the adapter directory in its command line: the adapter itself, what it starts from there, or
/// an npm installing it. Finds sessions of every harnessmux version and state directory.
#[cfg(unix)]
fn in_use(name: &str) -> std::io::Result<bool> {
    let output = std::process::Command::new("ps").args(["-Aww", "-o", "args="]).stdin(std::process::Stdio::null()).output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(String::from_utf8_lossy(&output.stderr).trim().to_string()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).contains(&format!("adapters/{name}")))
}

/// Windows has no `ps`: there the session records tell, and a directory with a running program can't be renamed.
#[cfg(not(unix))]
fn in_use(_name: &str) -> std::io::Result<bool> {
    Ok(false)
}

/// Deletes an adapter directory; `false` when Windows refuses because it is in use. It gets a `.partial-` name first, so
/// a delete that stops halfway leaves nothing that looks installed, and the next prune finishes it.
fn delete(path: &Path, adapters: &Path, install: &str, partial: bool) -> Result<bool> {
    let failed = |error| Error::io(format!("removing {}", path.display()), error);
    let doomed: PathBuf = if partial {
        path.to_path_buf()
    } else {
        let random = getrandom::u32().map_err(|error| Error::Agent(format!("no random bytes for a directory name: {error}")))?;
        let doomed = adapters.join(format!("{install}.partial-{random:08x}"));
        match std::fs::rename(path, &doomed) {
            Ok(()) => doomed,
            Err(error) if cfg!(windows) && error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(false),
            Err(error) => return Err(failed(error)),
        }
    };
    std::fs::remove_dir_all(&doomed).map_err(failed)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event;
    use crate::profile::Profile;
    use crate::registry::SessionState;

    const DAY: Duration = Duration::from_secs(86_400);

    struct Fixture {
        home: tempfile::TempDir,
        registry: Registry,
        table: AgentTable,
    }

    impl Fixture {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let registry = Registry::new(home.path().join("state"));
            let table = "[agents.fake]\nkind = \"acp\"\ncommand = [\"fake\"]\nadapter = { npm = \"@fake/acp\", version = \"2.0.0\", bin = \"fake-acp\" }\n";
            Self { home, registry, table: AgentTable::parse("", Some(("test".into(), table))).unwrap() }
        }

        fn adapters(&self) -> PathBuf {
            self.home.path().join("adapters")
        }

        /// An adapter directory made 40 days ago.
        fn install(&self, name: &str) -> PathBuf {
            let dir = self.adapters().join(name);
            std::fs::create_dir_all(dir.join("node_modules/.bin")).unwrap();
            age(&dir);
            dir
        }

        fn session(&self, name: &str, adapter: Option<&str>, last_used: &str) -> SessionRecord {
            let mut record = SessionRecord::new(name, "fake", Path::new("/w"), Profile::default()).unwrap();
            record.adapter = adapter.map(str::to_string);
            record.last_used = last_used.to_string();
            record.state = SessionState::Idle;
            self.registry.save(&record).unwrap();
            record
        }

        /// The names `prune_in` reports; a dry run first must report the same and delete nothing.
        fn prune(&self) -> Vec<String> {
            let run = |dry_run| {
                let mut names = Vec::new();
                prune_in(&self.adapters(), &self.table, &self.registry, 30 * DAY, dry_run, |item| {
                    let Pruned::Adapter(path) = item else { panic!("{item:?}") };
                    assert_eq!(path.exists(), dry_run, "{}", path.display());
                    names.push(path.file_name().unwrap().to_string_lossy().to_string());
                })
                .unwrap();
                names
            };
            let dry = run(true);
            assert_eq!(run(false), dry);
            dry
        }
    }

    /// Sets a directory's time 40 days back. Windows opens a directory only with a flag.
    fn age(dir: &Path) {
        #[cfg(unix)]
        std::fs::File::open(dir).unwrap().set_modified(SystemTime::now() - 40 * DAY).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            let file = std::fs::OpenOptions::new().write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir).unwrap();
            file.set_modified(SystemTime::now() - 40 * DAY).unwrap();
        }
    }

    #[test]
    fn prune_deletes_only_old_unpinned_versions() {
        let home = Fixture::new();
        home.install("fake-acp-1.0.0");
        home.install("other-acp-1.0.0-beta.1");
        home.install("fake-acp-1.1.0.partial-0a1b2c3d");
        let kept = [
            home.install("fake-acp-2.0.0"),
            home.install("notes"),
            home.install("fake-acp-1.2"),
            home.install("1.0.0"),
            home.adapters().join("fake-acp-1.3.0"),
            home.adapters().join("fake-acp-1.4.0"),
        ];
        std::fs::create_dir(&kept[4]).unwrap();
        std::fs::write(&kept[5], "a file").unwrap();
        home.session("old", Some("@fake/acp@1.0.0"), &event::format_rfc3339(1_000_000_000, 0));

        assert_eq!(home.prune(), ["fake-acp-1.0.0", "fake-acp-1.1.0.partial-0a1b2c3d", "other-acp-1.0.0-beta.1"]);
        for path in kept {
            assert!(path.exists(), "{}", path.display());
        }
        let left = std::fs::read_dir(home.adapters()).unwrap().filter(|entry| entry.as_ref().unwrap().file_name().to_string_lossy().contains(".partial-"));
        assert_eq!(left.count(), 0);
    }

    #[test]
    fn prune_keeps_a_version_used_recently() {
        let home = Fixture::new();
        for name in ["fake-acp-1.0.0", "fake-acp-1.1.0", "fake-acp-1.2.0", "fake-acp-1.3.0"] {
            home.install(name);
        }
        home.session("a", Some("@fake/acp@1.0.0"), &event::now());
        // The name an agent gives itself, which older records hold.
        home.session("b", Some("@fake/acp 1.1.0"), &event::now());
        // By a session whose record is gone.
        let marked = home.adapters().join("fake-acp-1.2.0");
        mark_used(&marked);
        age(&marked);
        assert_eq!(home.prune(), ["fake-acp-1.3.0"]);
        mark_used(&home.adapters().join("fake-acp-1.3.0"));
        assert!(!home.adapters().join("fake-acp-1.3.0").exists(), "marking installs nothing");
    }

    /// The first delete reports after the listing and before the check of the next version.
    #[test]
    fn prune_keeps_a_version_a_session_starts_after_the_listing() {
        let home = Fixture::new();
        home.install("fake-acp-1.0.0");
        let started = home.install("fake-acp-1.1.0");
        let mut names = Vec::new();
        prune_in(&home.adapters(), &home.table, &home.registry, 30 * DAY, false, |item| {
            let Pruned::Adapter(path) = item else { panic!("{item:?}") };
            names.push(path.file_name().unwrap().to_string_lossy().to_string());
            mark_used(&started);
        })
        .unwrap();
        assert_eq!(names, ["fake-acp-1.0.0"]);
        assert!(started.exists());
    }

    /// A session last used long ago whose owner still runs, and one whose agent hasn't answered yet. The pid a killed
    /// owner left in the record keeps nothing (HARN-273).
    #[tokio::test]
    async fn prune_keeps_the_version_of_a_session_with_an_owner() {
        let home = Fixture::new();
        let dir = home.install("fake-acp-1.0.0");
        for adapter in [Some("@fake/acp@1.0.0"), None] {
            let mut record = home.session("s", adapter, &event::format_rfc3339(1_000_000_000, 0));
            record.owner_pid = Some(std::process::id());
            home.registry.save(&record).unwrap();
            let _owner = crate::ipc::listen(&home.registry, "s").await.unwrap();
            assert!(home.prune().is_empty(), "{adapter:?}");
        }
        assert!(dir.exists());
        assert_eq!(home.prune(), ["fake-acp-1.0.0"]);
    }

    /// Another harnessmux version, or one with another state directory: only its process shows.
    #[cfg(unix)]
    #[test]
    fn prune_keeps_a_version_a_process_runs_from() {
        let home = Fixture::new();
        // A name no other test uses: every process on the machine counts.
        let dir = home.install("fake-running-acp-1.0.0");
        let program = dir.join("node_modules/.bin/fake-running-acp");
        std::fs::write(&program, "read line\n").unwrap();
        let mut agent = std::process::Command::new("sh").arg(&program).stdin(std::process::Stdio::piped()).spawn().unwrap();
        let kept = home.prune();
        agent.kill().unwrap();
        agent.wait().unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(home.prune(), ["fake-running-acp-1.0.0"]);
    }

    #[test]
    fn prune_keeps_a_version_being_installed() {
        let home = Fixture::new();
        home.install("fake-acp-1.0.0");
        home.install("fake-acp-1.0.0.partial-0a1b2c3d");
        let lock = std::fs::File::create(home.adapters().join("fake-acp-1.0.0.lock")).unwrap();
        lock.lock().unwrap();
        assert!(home.prune().is_empty());
        drop(lock);
        assert_eq!(home.prune(), ["fake-acp-1.0.0", "fake-acp-1.0.0.partial-0a1b2c3d"]);
        assert!(home.adapters().join("fake-acp-1.0.0.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn prune_leaves_a_symlink_and_its_target() {
        let home = Fixture::new();
        let target = home.home.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        age(&target);
        std::fs::create_dir(home.adapters()).unwrap();
        std::os::unix::fs::symlink(&target, home.adapters().join("fake-acp-1.0.0")).unwrap();
        assert!(home.prune().is_empty());
        assert!(target.exists() && home.adapters().join("fake-acp-1.0.0").exists());
    }
}
