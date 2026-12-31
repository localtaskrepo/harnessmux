//! The one place harnessmux starts processes; clippy.toml refuses `Command::spawn`, `output` and `status` elsewhere.
//!
//! macOS can't make a pipe that is close-on-exec from the start: std makes the pipe, then marks it. A process another
//! thread starts in between inherits the pipe, and whoever reads it waits until that process ends too, an hour for an
//! agent. So on macOS one process starts at a time. Linux and Windows have no such gap and start without a lock.
//!
//! A program that links this crate starts its own processes under the same lock with [`turn`]:
//!
//! ```no_run
//! use std::process::{Command, Stdio};
//!
//! let mut git = Command::new("git");
//! git.arg("status").stdout(Stdio::piped());
//! let child = {
//!     let _turn = harnessmux::spawn::turn();
//!     git.spawn()?
//! };
//! let output = child.wait_with_output()?;
//! # Ok::<(), std::io::Error>(())
//! ```

use std::marker::PhantomData;
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::time::Instant;

/// The right to start a process, given up when dropped. It stays on its thread, so a task can't keep it over an
/// `.await`.
#[must_use = "dropped at once, it covers no start"]
pub struct Turn {
    #[cfg(target_vendor = "apple")]
    _held: Option<lock::Held<'static>>,
    _on_this_thread: PhantomData<*const ()>,
}

/// Waits for the turn to start a process. Hold it over `Command::spawn` and `std::io::pipe` only, not over `output` or
/// `status`: those also wait for the process to end. A start takes milliseconds, but can hang in a folder macOS holds behind a
/// permission prompt: after 5 seconds the wait ends and the caller starts its process without the lock. A second turn
/// on a thread that holds one waits that long too. Returns at once on Linux and Windows.
pub fn turn() -> Turn {
    Turn {
        #[cfg(target_vendor = "apple")]
        _held: lock::take(&lock::STARTING, lock::LIMIT),
        _on_this_thread: PhantomData,
    }
}

/// tokio's `Command::spawn` in its [`turn`].
pub(crate) fn spawn(command: &mut tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    #[cfg(all(debug_assertions, unix))]
    if refused_by_test(command.as_std()) {
        return Err(rustix::io::Errno::AGAIN.into());
    }
    let _turn = turn();
    #[expect(clippy::disallowed_methods, reason = "the place that starts processes")]
    command.spawn()
}

/// How long starts the system refuses for want of a free process ([`crate::Error::NoFreeProcess`]) are tried again
/// during a turn: as long as lotar waits for one.
const PATIENCE: Duration = Duration::from_secs(10 * 60);
/// The time between two tries.
const RETRY: Duration = Duration::from_secs(1);
/// Seconds in place of [`PATIENCE`], for the tests; a release build doesn't read it.
#[cfg(debug_assertions)]
const PATIENCE_ENV: &str = "HARNESSMUX_TEST_START_PATIENCE";
/// A file, for the tests: starts whose command line contains its text are refused as at the process limit.
#[cfg(all(debug_assertions, unix))]
const REFUSE_ENV: &str = "HARNESSMUX_TEST_REFUSE_STARTS";

/// The starts refused in a row; they share one [`PATIENCE`].
#[derive(Default)]
pub(crate) struct Refusals {
    pub(crate) since: Option<Instant>,
}

impl Refusals {
    /// When to try the start again that was just refused; `None` once the time is over.
    pub(crate) fn next_try(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let end = *self.since.get_or_insert(now) + patience();
        (now < end).then(|| end.min(now + RETRY))
    }
}

/// The notice of a turn that waits to try a refused start again.
pub(crate) fn waits_notice(what: &str) -> String {
    format!("the system has no free process to start {what} (the user's process limit is reached); trying again for up to {} seconds", patience().as_secs())
}

fn patience() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(seconds) = std::env::var(PATIENCE_ENV).ok().and_then(|value| value.parse().ok()) {
        return Duration::from_secs(seconds);
    }
    PATIENCE
}

#[cfg(all(debug_assertions, unix))]
fn refused_by_test(command: &std::process::Command) -> bool {
    let Some(refuse) = std::env::var_os(REFUSE_ENV).and_then(|file| std::fs::read_to_string(file).ok()) else { return false };
    let words: Vec<_> = std::iter::once(command.get_program()).chain(command.get_args()).map(std::ffi::OsStr::to_string_lossy).collect();
    words.join(" ").contains(refuse.trim())
}

/// tokio's `Command::output` through [`spawn`]. Stdin is empty; stdout and stderr are captured, whatever `command` set.
pub(crate) async fn output(command: &mut tokio::process::Command) -> std::io::Result<Output> {
    spawn(command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()))?.wait_with_output().await
}

/// [`output`] for std's `Command`: blocks until the process ends.
pub(crate) fn output_blocking(command: &mut std::process::Command) -> std::io::Result<Output> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = {
        let _turn = turn();
        #[expect(clippy::disallowed_methods, reason = "the place that starts processes")]
        command.spawn()?
    };
    child.wait_with_output()
}

#[cfg(target_vendor = "apple")]
mod lock {
    use std::sync::{Condvar, Mutex, PoisonError};
    use std::time::Duration;

    /// How long a start waits for another one.
    pub(super) const LIMIT: Duration = Duration::from_secs(5);

    pub(super) static STARTING: Starting = Starting::new();

    /// Whether a process is being started, and the wake-up for when it has.
    pub(super) struct Starting {
        busy: Mutex<bool>,
        done: Condvar,
    }

    impl Starting {
        pub(super) const fn new() -> Self {
            Self { busy: Mutex::new(false), done: Condvar::new() }
        }
    }

    pub(super) struct Held<'a>(&'a Starting);

    /// `None` when `starting` didn't get free within `limit`.
    pub(super) fn take(starting: &Starting, limit: Duration) -> Option<Held<'_>> {
        let busy = starting.busy.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut busy, waited) = starting.done.wait_timeout_while(busy, limit, |busy| *busy).unwrap_or_else(PoisonError::into_inner);
        if waited.timed_out() {
            return None;
        }
        *busy = true;
        Some(Held(starting))
    }

    impl Drop for Held<'_> {
        fn drop(&mut self) {
            *self.0.busy.lock().unwrap_or_else(PoisonError::into_inner) = false;
            self.0.done.notify_one();
        }
    }
}

#[cfg(all(test, target_vendor = "apple"))]
mod tests {
    use super::lock::{Starting, take};
    use std::time::Duration;

    #[test]
    fn a_start_that_hangs_does_not_block_the_others() {
        let starting = Starting::new();
        let hanging = take(&starting, Duration::ZERO).expect("a free turn");
        assert!(take(&starting, Duration::from_millis(10)).is_none(), "the wait ends without a turn");
        drop(hanging);
        assert!(take(&starting, Duration::ZERO).is_some(), "the turn is free again");
    }
}
