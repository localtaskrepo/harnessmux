//! Helpers the integration tests share.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The harnessmux binary under a name of its own. Each cargo run replaces `target/debug/harnessmux` (remove, then
/// copy), so a test that another cargo run in the same target dir overlapped found no binary (HARN-82). A hard link
/// in the test tmp dir, named by the build's mtime, stays put; links of older builds are removed. It keeps Windows'
/// `.exe`, without which cmd.exe starts no program.
pub fn cargo_bin(_: &str) -> PathBuf {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let exe = Path::new(env!("CARGO_BIN_EXE_harnessmux"));
        let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let deadline = Instant::now() + Duration::from_secs(10);
        let missing = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound && Instant::now() < deadline;
        loop {
            let built = match std::fs::metadata(exe).and_then(|meta| meta.modified()) {
                Ok(time) => time.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
                Err(error) if missing(&error) => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(error) => panic!("{}: {error}", exe.display()),
            };
            let name = format!("harnessmux-{built}{}", std::env::consts::EXE_SUFFIX);
            let link = tmp.join(&name);
            match std::fs::hard_link(exe, &link) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) if missing(&error) => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(error) => panic!("linking {}: {error}", link.display()),
            }
            for entry in std::fs::read_dir(tmp).into_iter().flatten().flatten() {
                let other = entry.file_name().to_string_lossy().to_string();
                if other.starts_with("harnessmux-") && other != name {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            return link;
        }
    })
    .clone()
}
