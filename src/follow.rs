//! Reading a session's event log from another process: from the start or from now, following it as it grows.

use std::io::{BufRead as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::event::Event;

const POLL: Duration = Duration::from_millis(100);

pub struct Follower {
    path: PathBuf,
    offset: u64,
    /// The start of a line whose end isn't written yet; it may stop inside a character.
    partial: Vec<u8>,
}

impl Follower {
    /// From the first event.
    pub fn from_start(path: &Path) -> Self {
        Self { path: path.to_path_buf(), offset: 0, partial: Vec::new() }
    }

    /// From the next event written.
    pub fn from_end(path: &Path) -> Self {
        let offset = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        Self { path: path.to_path_buf(), offset, partial: Vec::new() }
    }

    /// The events written since the last call. Lines that are not events (a newer format's, one cut short) are skipped.
    pub fn read_new(&mut self) -> Result<Vec<Event>> {
        match self.open()? {
            Some(file) => self.read_from(&file),
            None => Ok(Vec::new()),
        }
    }

    /// The log as it is now, for [`Follower::read_from`]; None when there is none.
    pub fn open(&self) -> Result<Option<std::fs::File>> {
        match std::fs::File::open(&self.path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(Error::io(format!("reading {}", self.path.display()), error)),
        }
    }

    /// [`Follower::read_new`] from an open log. One kept open can still be read after its session's files are removed.
    pub fn read_from(&mut self, mut file: &std::fs::File) -> Result<Vec<Event>> {
        file.seek(SeekFrom::Start(self.offset)).map_err(|error| Error::io(format!("reading {}", self.path.display()), error))?;
        let mut reader = std::io::BufReader::new(file);
        let mut events = Vec::new();
        loop {
            let read = reader.read_until(b'\n', &mut self.partial).map_err(|error| Error::io(format!("reading {}", self.path.display()), error))?;
            if read == 0 {
                break;
            }
            self.offset += read as u64;
            if !self.partial.ends_with(b"\n") {
                // The owner is still writing this line.
                break;
            }
            if let Some(event) = std::str::from_utf8(&self.partial).ok().and_then(|line| serde_json::from_str::<Event>(line).ok()) {
                events.push(event);
            }
            self.partial.clear();
        }
        Ok(events)
    }

    /// Waits for the next batch of events.
    pub async fn next(&mut self) -> Result<Vec<Event>> {
        loop {
            let events = self.read_new()?;
            if !events.is_empty() {
                return Ok(events);
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn partial_lines_wait_for_their_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.jsonl");
        let line = r#"{"v":1,"ts":"t","session":"s","seq":1,"type":"notice","text":"hi"}"#;
        let mut file = std::fs::File::create(&path).unwrap();
        write!(file, "{}", &line[..20]).unwrap();
        let mut follower = Follower::from_start(&path);
        assert!(follower.read_new().unwrap().is_empty());
        writeln!(file, "{}", &line[20..]).unwrap();
        writeln!(file, "not json").unwrap();
        let events = follower.read_new().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 1);
        assert!(Follower::from_end(&path).read_new().unwrap().is_empty());
    }

    fn notice(seq: u64, text: &str) -> String {
        format!(r#"{{"v":1,"ts":"t","session":"s","seq":{seq},"type":"notice","text":"{text}"}}"#)
    }

    #[test]
    fn a_line_that_is_not_utf8_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.jsonl");
        let mut log = (notice(1, "a") + "\n" + &notice(2, "é")).into_bytes();
        let cut = log.iter().rposition(|byte| *byte == 0xC3).unwrap();
        log.truncate(cut + 1);
        log.extend(format!("\n{}\n", notice(3, "b")).bytes());
        std::fs::write(&path, log).unwrap();
        let events = Follower::from_start(&path).read_new().unwrap();
        assert_eq!(events.iter().map(|event| event.seq).collect::<Vec<_>>(), [1, 3]);
    }

    #[test]
    fn a_read_that_ends_inside_a_character_waits_for_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.jsonl");
        let line = notice(1, "é") + "\n";
        let (start, end) = line.as_bytes().split_at(line.find('é').unwrap() + 1);
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(start).unwrap();
        let mut follower = Follower::from_start(&path);
        assert!(follower.read_new().unwrap().is_empty());
        file.write_all(end).unwrap();
        let events = follower.read_new().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].body, crate::event::EventBody::Notice { text: "é".into() });
    }
}
