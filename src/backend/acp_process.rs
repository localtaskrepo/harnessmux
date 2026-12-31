//! An ACP agent's process: its stdin and stdout as the connection's lines, its stderr for the error when it dies, and
//! its end. The SDK's own (`AcpAgent`) can drop the stderr of an agent that exits with status 0 unread (HARN-260).

use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::{Client, ConnectTo, Lines};
use futures_util::{Sink, Stream, sink, stream};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

use crate::error::{Error, Result};
use crate::replay::Recorder;

/// How long the agent may take to exit once its stdin is closed, and how long its output is read after its exit: that
/// ends at once unless a process it left behind holds it open.
const GRACE: Duration = Duration::from_secs(1);
/// How long the agent may take to exit after a SIGTERM.
#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How much of the end of the agent's stderr is kept.
const STDERR_LIMIT: usize = 64 * 1024;

/// The end of what the agent wrote to stderr.
#[derive(Clone, Default)]
struct StderrTail(Arc<Mutex<VecDeque<u8>>>);

impl StderrTail {
    async fn read(self, mut stderr: ChildStderr) {
        let mut buffer = [0; 4096];
        while let Ok(size @ 1..) = stderr.read(&mut buffer).await {
            if let Ok(mut bytes) = self.0.lock() {
                bytes.extend(&buffer[..size]);
                let excess = bytes.len().saturating_sub(STDERR_LIMIT);
                bytes.drain(..excess);
            }
        }
    }

    fn text(&self) -> String {
        self.0.lock().map(|mut bytes| String::from_utf8_lossy(bytes.make_contiguous()).trim_end().to_string()).unwrap_or_default()
    }

    /// The last 20 lines.
    fn last_lines(&self) -> String {
        let text = self.text();
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(20)..].join("\n")
    }
}

/// When the connection's streams end although the pipes are still open.
type Cut = Arc<watch::Sender<Option<Instant>>>;

fn cut_soon(cut: &Cut) {
    cut.send_if_modified(|until| until.is_none() && until.replace(Instant::now() + GRACE).is_none());
}

/// Ends when the streams are to be cut, never while no time for it is set.
async fn cut_reached(cut: &Cut) {
    let until = cut.subscribe().wait_for(Option::is_some).await.ok().and_then(|until| *until);
    match until {
        Some(until) => tokio::time::sleep_until(until).await,
        None => std::future::pending().await,
    }
}

/// A running agent. Dropped before it exited, it is killed with the processes it started.
pub(super) struct AgentProcess {
    child: Child,
    /// The id of the process group the agent leads, until that is killed.
    #[cfg(unix)]
    group: Option<rustix::process::Pid>,
    stderr: StderrTail,
    /// Reads stderr to its end, whatever the connection does.
    reader: JoinHandle<()>,
    cut: Cut,
}

impl AgentProcess {
    /// Starts the agent, without the git hook variables this process has (a program that links the library may run in a
    /// hook) or [`super::RECORD_ENV`] (set for this owner, not for sessions the agent starts), except those `env` sets.
    /// Every line of the connection goes to `recorder`.
    pub(super) fn start(
        program: &Path,
        args: Vec<String>,
        env: Vec<(String, String)>,
        recorder: Option<Recorder>,
    ) -> Result<(Self, impl ConnectTo<Client> + 'static)> {
        let mut command = tokio::process::Command::new(program);
        for name in crate::registry::GIT_HOOK_ENV {
            command.env_remove(name);
        }
        command.env_remove(super::RECORD_ENV);
        command.args(args).envs(env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = crate::spawn::spawn(&mut command)
            .map_err(|error| Error::start(program.display().to_string(), error, |program, error| Error::Agent(format!("{program}: {error}"))))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err(Error::Agent(format!("{}: no stdin, stdout or stderr", program.display())));
        };
        let tail = StderrTail::default();
        let cut = Cut::default();
        let lines = Lines::new(Box::pin(written(stdin, recorder.clone(), cut.clone())), Box::pin(read(stdout, recorder, cut.clone())));
        let process = Self {
            #[cfg(unix)]
            group: child.id().and_then(|id| rustix::process::Pid::from_raw(id.cast_signed())),
            child,
            reader: tokio::spawn(tail.clone().read(stderr)),
            stderr: tail,
            cut,
        };
        Ok((process, lines))
    }

    /// Runs the connection over the agent's lines until it ends or the agent exits with an error ([`Self::failure`] says
    /// which). After an exit with status 0 the connection ends by itself, with what the agent wrote last.
    pub(super) async fn connected<T>(&mut self, connection: impl Future<Output = agent_client_protocol::Result<T>>) -> agent_client_protocol::Result<T> {
        let mut connection = std::pin::pin!(connection);
        let status = tokio::select! {
            biased;
            result = &mut connection => return result,
            status = self.child.wait() => status,
        };
        // A launcher can exit before the agent it started, which holds the pipes.
        self.kill();
        match status {
            Ok(status) if status.success() => {
                cut_soon(&self.cut);
                connection.await
            }
            Ok(status) => Err(agent_client_protocol::Error::internal_error().data(format!("Process exited with {status}"))),
            Err(error) => Err(agent_client_protocol::Error::internal_error().data(format!("Failed to wait for process: {error}"))),
        }
    }

    /// Waits for the agent's exit once the connection is gone and with it the agent's stdin; one that stays is ended.
    /// Returns the status of an exit of its own.
    pub(super) async fn end(&mut self) -> Option<ExitStatus> {
        let status = timeout(GRACE, self.child.wait()).await.ok().and_then(std::result::Result::ok);
        #[cfg(unix)]
        if status.is_none()
            && let Some(group) = self.group
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::TERM);
            let _ = timeout(TERM_GRACE, self.child.wait()).await;
        }
        self.kill();
        status
    }

    /// Why the connection failed: how the agent exited, else `error`, and what it wrote to stderr.
    pub(super) async fn failure(mut self, error: String) -> String {
        let status = self.end().await;
        let _ = timeout(GRACE, &mut self.reader).await;
        let text = match status.filter(|status| !status.success()) {
            Some(status) => format!("Process exited with {status}: {}", self.stderr.text()),
            None => format!("{}\n{}", error.trim_end(), self.stderr.last_lines()),
        };
        text.trim_end().trim_end_matches(':').to_string()
    }

    /// The last lines the agent has written to stderr so far.
    pub(super) fn stderr(&self) -> String {
        self.stderr.last_lines()
    }

    /// Kills what is left of the agent and, on Unix, its process group; only once, as the id may be another's later.
    fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.child.start_kill();
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        self.kill();
        self.reader.abort();
    }
}

/// The lines the agent writes. One that isn't UTF-8 is read with replacement characters, as the SDK does.
fn read(stdout: ChildStdout, recorder: Option<Recorder>, cut: Cut) -> impl Stream<Item = io::Result<String>> + Send + 'static {
    stream::try_unfold((BufReader::new(stdout), recorder, cut), async |(mut stdout, recorder, cut)| {
        let mut line = Vec::new();
        let size = tokio::select! {
            biased;
            size = stdout.read_until(b'\n', &mut line) => size?,
            () = cut_reached(&cut) => 0,
        };
        if size == 0 {
            // An agent that closed its stdout may not read either: a write must not wait for it.
            cut_soon(&cut);
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.strip_suffix('\n').map_or(&*text, |text| text.strip_suffix('\r').unwrap_or(text)).to_string();
        recorder.iter().for_each(|recorder| recorder.line(false, &text));
        Ok(Some((text, (stdout, recorder, cut))))
    })
}

/// Writes lines to the agent.
fn written(stdin: ChildStdin, recorder: Option<Recorder>, cut: Cut) -> impl Sink<String, Error = io::Error> + Send + 'static {
    sink::unfold((stdin, recorder, cut), async |(mut stdin, recorder, cut), mut line: String| {
        recorder.iter().for_each(|recorder| recorder.line(true, &line));
        line.push('\n');
        tokio::select! {
            biased;
            written = stdin.write_all(line.as_bytes()) => written?,
            () = cut_reached(&cut) => return Err(io::Error::new(io::ErrorKind::TimedOut, "the agent closed its output and reads no more")),
        }
        stdin.flush().await?;
        Ok((stdin, recorder, cut))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::AgentProcess;
    use std::io::Read as _;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    const SHORT_THREADS: usize = 4;
    const SHORT_CHILDREN: usize = 100;
    /// Pipes made beside each short child: starting one takes far longer than making its pipe, so that few agents would
    /// start at the moment that matters.
    const PIPES: usize = 100;

    /// Makes pipes and starts a short child as a program that links the crate does, and reads each to its end.
    #[expect(clippy::unwrap_used, reason = "a test helper outside #[test] fns")]
    fn run_short_child() {
        for _ in 0..PIPES {
            let (mut reader, writer) = {
                let _turn = crate::spawn::turn();
                std::io::pipe().unwrap()
            };
            drop(writer);
            reader.read_to_end(&mut Vec::new()).unwrap();
        }
        let mut command = Command::new("true");
        command.stdin(Stdio::null()).stdout(Stdio::piped());
        let mut child = {
            let _turn = crate::spawn::turn();
            command.spawn().unwrap()
        };
        child.stdout.take().unwrap().read_to_end(&mut Vec::new()).unwrap();
        child.wait().unwrap();
    }

    /// An agent that inherits a pipe the linking program is making holds it open until the agent ends.
    #[tokio::test]
    async fn an_agent_does_not_hold_the_output_of_the_programs_own_children_open() {
        let (sender, ended) = channel();
        for _ in 0..SHORT_THREADS {
            let sender = sender.clone();
            std::thread::spawn(move || {
                for _ in 0..SHORT_CHILDREN {
                    run_short_child();
                    let _ = sender.send(());
                }
            });
        }
        // The agents close their own pipes, so that hundreds don't use up this process's files.
        let script = "exec sleep 60 <&- >&- 2>&-";
        let mut agents = Vec::new();
        let (mut finished, mut last) = (0, Instant::now());
        // 10 s without another short child's end: a held pipe.
        while finished < SHORT_THREADS * SHORT_CHILDREN && last.elapsed() < Duration::from_secs(10) {
            if agents.len() < 300 {
                let (agent, _) = AgentProcess::start(Path::new("/bin/sh"), vec!["-c".into(), script.into()], Vec::new(), None).unwrap();
                agents.push(agent);
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let more = ended.try_iter().count();
            if more > 0 {
                (finished, last) = (finished + more, Instant::now());
            }
        }
        drop(agents);
        assert_eq!(finished, SHORT_THREADS * SHORT_CHILDREN, "a short child's output stayed open after it ended");
    }
}
