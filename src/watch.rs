//! Finding a project's sessions again and again without reading every saved record each time (`attach --project`).

use std::collections::HashMap;
use std::fs::{DirEntry, Metadata};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::error::{Error, Result};
use crate::registry::{Registry, SessionRecord};

/// A file changed less than this ago can change again without a new modification time: some file systems count in steps
/// of up to 2 seconds.
const SETTLED: Duration = Duration::from_secs(2);

/// What tells a file from its earlier version: [`Registry::save`] replaces a record's file, so its inode differs too.
#[derive(Clone, Copy, PartialEq)]
struct Stamp {
    modified: SystemTime,
    len: u64,
    inode: u64,
}

impl Stamp {
    /// None when the file could change again and keep its stamp, or its time can't be read.
    fn settled(meta: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(meta);
        #[cfg(not(unix))]
        let inode = 0;
        let modified = meta.modified().ok()?;
        modified.elapsed().is_ok_and(|age| age > SETTLED).then_some(Self { modified, len: meta.len(), inode })
    }
}

/// The sessions of one project in a registry, read again only as their records change.
pub struct ProjectWatch {
    registry: Registry,
    project: PathBuf,
    /// The sessions directory at the last read. Saving or removing a record changes it, so while it is the same, so is
    /// every record.
    dir: Option<Stamp>,
    /// The records that needn't be read again until their stamp changes, by session name.
    read: HashMap<String, Stamp>,
}

impl ProjectWatch {
    /// `project` as for [`SessionRecord::in_project`].
    pub fn new(registry: Registry, project: PathBuf) -> Self {
        Self { registry, project, dir: None, read: HashMap::new() }
    }

    /// The project's sessions whose record is new or changed since the last call, in no order; the first call returns
    /// all. One that changed within the last seconds can come again. A record that can't be read is skipped with a
    /// warning on stderr. After an error partway through the listing, the next call lists again.
    pub fn changed(&mut self) -> Result<Vec<SessionRecord>> {
        let path = self.registry.sessions_dir();
        let fail = |error| Error::io(format!("reading {}", path.display()), error);
        // Every stamp is taken before what it stands for is read: a change in between shows at the next call.
        let dir = match std::fs::metadata(&path) {
            Ok(meta) => Stamp::settled(&meta),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(fail(error)),
        };
        if dir.is_some() && dir == self.dir {
            return Ok(Vec::new());
        }
        let entries = std::fs::read_dir(&path).map_err(fail)?;
        self.dir = dir;
        Ok(self.read_changed(entries))
    }

    /// The part of [`Self::changed`] that reads the listed records.
    fn read_changed(&mut self, entries: impl Iterator<Item = std::io::Result<DirEntry>>) -> Vec<SessionRecord> {
        let mut before = std::mem::take(&mut self.read);
        let mut records = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                // The listing may lack sessions: again at the next call.
                self.dir = None;
                continue;
            };
            let file = entry.file_name().to_string_lossy().to_string();
            let Some(name) = file.strip_suffix(".json").filter(|name| !name.starts_with('.')) else { continue };
            let meta = entry.metadata().ok();
            if meta.as_ref().is_some_and(Metadata::is_dir) {
                continue;
            }
            let stamp = meta.as_ref().and_then(Stamp::settled);
            if stamp.is_none() || before.remove(name) != stamp {
                match self.registry.load(name) {
                    Ok(record) if record.in_project(&self.project) => records.push(record),
                    Ok(_) | Err(Error::NoSession(_)) => {}
                    Err(error) => {
                        self.registry.warn_skipped(name, &error);
                        // Not what the file holds but the read failed: again at the next call.
                        if !matches!(error, Error::Invalid(_)) {
                            self.dir = None;
                            continue;
                        }
                    }
                }
            }
            if let Some(stamp) = stamp {
                self.read.insert(name.to_string(), stamp);
            }
        }
        records
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;
    use std::path::Path;

    fn save(registry: &Registry, name: &str, project: &str) {
        let mut record = SessionRecord::new(name, "claude", Path::new("/w"), Profile::default()).unwrap();
        record.project = Some(PathBuf::from(project));
        registry.save(&record).unwrap();
    }

    fn set_modified(registry: &Registry, name: &str, time: SystemTime) {
        std::fs::File::options().write(true).open(registry.record_path(name)).unwrap().set_modified(time).unwrap();
    }

    fn changed(watch: &mut ProjectWatch) -> Vec<String> {
        let mut names: Vec<_> = watch.changed().unwrap().into_iter().map(|record| record.name).collect();
        names.sort();
        names
    }

    /// Record `b` is changed behind the watch's back, with the same length and time: were it read again, it would show up
    /// as the project's.
    #[test]
    fn an_unchanged_record_of_another_project_is_not_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let mut watch = ProjectWatch::new(registry.clone(), PathBuf::from("/repo/a"));
        assert!(changed(&mut watch).is_empty(), "no sessions directory yet");
        save(&registry, "a", "/repo/a");
        save(&registry, "b", "/repo/b");
        let old = SystemTime::now() - Duration::from_secs(3600);
        set_modified(&registry, "a", old);
        set_modified(&registry, "b", old);
        assert_eq!(changed(&mut watch), ["a"]);

        let text = std::fs::read_to_string(registry.record_path("b")).unwrap();
        std::fs::write(registry.record_path("b"), text.replace("/repo/b", "/repo/a")).unwrap();
        set_modified(&registry, "b", old);
        assert!(changed(&mut watch).is_empty());
        // Another session's start changes the directory, not the other records.
        save(&registry, "c", "/repo/a");
        assert_eq!(changed(&mut watch), ["c"]);

        // A new session of the project takes the name.
        save(&registry, "b", "/repo/a");
        set_modified(&registry, "c", old);
        assert!(changed(&mut watch).contains(&"b".to_string()));
    }

    /// Unix only: Windows opens no directory as a file to set its time.
    #[cfg(unix)]
    #[test]
    fn a_listing_cut_short_by_an_error_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        save(&registry, "a", "/repo/a");
        save(&registry, "b", "/repo/a");
        let old = SystemTime::now() - Duration::from_secs(3600);
        set_modified(&registry, "a", old);
        set_modified(&registry, "b", old);
        let sessions = registry.sessions_dir();
        std::fs::File::open(&sessions).unwrap().set_modified(old).unwrap();

        let mut watch = ProjectWatch::new(registry.clone(), PathBuf::from("/repo/a"));
        watch.dir = Stamp::settled(&std::fs::metadata(&sessions).unwrap());
        assert!(watch.dir.is_some());
        let first = std::fs::read_dir(&sessions).unwrap().filter(|entry| entry.as_ref().unwrap().file_name() == "a.json");
        let read = watch.read_changed(first.chain([Err(std::io::Error::other("disk error"))]));
        assert_eq!(read.iter().map(|record| record.name.as_str()).collect::<Vec<_>>(), ["a"]);
        assert_eq!(changed(&mut watch), ["b"], "the directory's stamp is still the same");

        // A record written in place leaves the directory as it was: a complete listing isn't read again.
        set_modified(&registry, "a", old + Duration::from_secs(60));
        assert!(changed(&mut watch).is_empty());
    }
}
