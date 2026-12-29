//! Amp has no ACP server: each turn runs `amp --execute --stream-json` (later turns `amp threads continue <thread>
//! --execute --stream-json`) with the prompt on stdin, and its Claude-shaped JSON lines become events. Set up from Amp's
//! docs and, for the prompt of a later turn, from how Amp's SDK runs it; not run live.

use std::collections::VecDeque;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::{Command, Report, Reporter, Start, notice_not_applied, refuse};
use crate::error::{Error, Result};
use crate::event::{EventBody, StopReason, Usage};
use crate::profile::Permissions;

/// How long after amp's exit its output is still read. It ends at once unless a process amp started holds it open.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

/// A running amp. Dropped before amp exited, it kills amp and the processes amp started.
struct Amp(Child);

impl Amp {
    /// Kills amp and, on Unix, its process group. Does nothing once amp's exit was seen: its id may be another's then.
    fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.0.id().and_then(|id| rustix::process::Pid::from_raw(id.cast_signed())) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.0.start_kill();
    }
}

impl Drop for Amp {
    fn drop(&mut self) {
        self.kill();
    }
}

pub async fn run(start: Start, mut commands: mpsc::UnboundedReceiver<Command>, reporter: Reporter) -> Result<()> {
    let profile = &start.record.profile;
    if profile.permissions == Permissions::ReadOnly {
        return Err(Error::Invalid("amp has no read-only mode; use workspace or full permissions".into()));
    }
    if profile.model.is_some() || profile.effort.is_some() {
        reporter.notice(None, "amp picks its model through its own modes; model and effort are not applied");
    }
    notice_not_applied(&start, &reporter);
    let (program, base_args) = start.spec.launch_command().await?;
    reporter.report(Report::Ready);
    let mut thread = start.record.agent_session.clone();
    reporter.event(
        None,
        EventBody::SessionStarted {
            agent: start.spec.name.clone(),
            cwd: start.record.cwd.display().to_string(),
            agent_session: thread.clone(),
            how: if thread.is_some() { "resumed".into() } else { "new".into() },
            adapter: None,
            link: None,
        },
        None,
    );
    // Prompts that arrived while an amp process still ran: the owner sends the next prompt once a turn's result line
    // ended it, which can be before amp exits (HARN-69).
    let mut queued = VecDeque::new();
    loop {
        let command = match queued.pop_front() {
            Some((turn, text)) => Command::Prompt { turn, text },
            None => match commands.recv().await {
                Some(command) => command,
                None => return Ok(()),
            },
        };
        let (turn, text) = match command {
            Command::Close => return Ok(()),
            Command::Prompt { turn, text } => (turn, text),
            Command::Cancel => continue,
            other => {
                refuse(other, "amp takes no answers and has no options to set");
                continue;
            }
        };
        reporter.event(Some(turn), EventBody::TurnStarted { prompt: text.clone() }, None);
        let mut args = base_args.clone();
        if let Some(id) = &thread {
            args.extend(["threads".into(), "continue".into(), id.clone()]);
        }
        if profile.permissions == Permissions::Full {
            args.push("--dangerously-allow-all".into());
        }
        // The prompt goes to stdin: as an argument it could be read as an option (HARN-242) or be too long (HARN-325).
        args.extend(["--execute".into(), "--stream-json".into()]);
        let mut command = tokio::process::Command::new(&program);
        for name in crate::registry::GIT_HOOK_ENV {
            command.env_remove(name);
        }
        command.env_remove(super::RECORD_ENV);
        #[cfg(unix)]
        command.process_group(0);
        command
            .args(&args)
            .envs(start.spec.env.iter().chain(&profile.env))
            .current_dir(&start.record.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = crate::spawn::spawn(&mut command).map_err(|error| Error::io(format!("starting {}", program.display()), error))?;
        let mut amp = Amp(child);
        let stdin = amp.0.stdin.take().ok_or_else(|| Error::Agent("amp: no stdin".into()))?;
        let stdout = amp.0.stdout.take().ok_or_else(|| Error::Agent("amp: no stdout".into()))?;
        let mut stderr = amp.0.stderr.take().ok_or_else(|| Error::Agent("amp: no stderr".into()))?;
        let mut stdout = BufReader::new(stdout);
        let mut stdin = std::pin::pin!(give_prompt(stdin, &text));
        let (mut stdin_open, mut stdout_open, mut stderr_open) = (true, true, true);
        // Kept here, not in the readers, so that what was read of an unended last line counts when the time is over.
        let (mut line, mut errors) = (Vec::new(), Vec::new());
        // Amp's exit status, and until when its output is still read.
        let mut exited: Option<(ExitStatus, Instant)> = None;
        let mut time_over = false;
        let mut ended = false;
        let mut cancelled = false;
        // A system error line's text: it fails the turn if amp exits without a result line.
        let mut system_error = None;
        let status = loop {
            // Whether `line` is complete: at its newline, at the output's end, or because the time is over.
            let mut take_line = false;
            tokio::select! {
                () = &mut stdin, if stdin_open => stdin_open = false,
                read = stdout.read_until(b'\n', &mut line), if stdout_open => {
                    stdout_open = read.is_ok() && line.ends_with(b"\n");
                    take_line = true;
                }
                read = stderr.read_buf(&mut errors), if stderr_open => stderr_open = read.is_ok_and(|bytes| bytes > 0),
                status = amp.0.wait(), if exited.is_none() => {
                    let status = status.map_err(|error| Error::io("waiting for amp", error))?;
                    exited = Some((status, Instant::now() + OUTPUT_GRACE));
                }
                () = grace_over(exited) => {
                    time_over = true;
                    take_line = true;
                }
                command = commands.recv() => match command {
                    Some(Command::Cancel) if !ended => {
                        amp.kill();
                        cancelled = true;
                    }
                    // After the result line this turn has ended: the Cancel is for the prompt sent since, still queued.
                    Some(Command::Cancel) => {
                        if let Some((turn, text)) = queued.pop_front() {
                            reporter.event(Some(turn), EventBody::TurnStarted { prompt: text }, None);
                            reporter.event(Some(turn), cancelled_turn(), None);
                        }
                    }
                    Some(Command::Prompt { turn, text }) => queued.push_back((turn, text)),
                    Some(Command::Close) | None => return Ok(()),
                    Some(other) => refuse(other, "amp takes no answers and has no options to set"),
                },
            }
            if take_line {
                if let Ok(value) = serde_json::from_slice::<Value>(&line) {
                    if let Some(id) = value.get("session_id").and_then(Value::as_str).filter(|_| thread.is_none()) {
                        thread = Some(id.to_string());
                        reporter.report(Report::AgentSession { id: id.to_string(), adapter: None });
                    }
                    if value.get("type").and_then(Value::as_str) == Some("system") {
                        system_error = error_text(&value).or(system_error);
                    }
                    for body in map_line(&value) {
                        ended |= body.ends_turn();
                        reporter.event(Some(turn), body, Some(value.clone()));
                    }
                }
                line.clear();
            }
            if let Some((status, _)) = exited.filter(|_| time_over || !(stdout_open || stderr_open)) {
                break status;
            }
        };
        if time_over {
            drain(stdout);
            drain(stderr);
        }
        // A turn ends once: amp's result line ended it, else the Cancel did, else amp's exit fails it.
        if cancelled && !ended {
            reporter.event(Some(turn), cancelled_turn(), None);
        } else if !ended {
            let details = format!("{}\n{}", system_error.unwrap_or_default(), String::from_utf8_lossy(&errors));
            let error = format!("amp exited with {status} before finishing the turn: {}", details.trim());
            reporter.event(Some(turn), EventBody::failed(error), None);
        }
    }
}

/// Writes the prompt and closes amp's stdin. A failed write is no error of its own: amp stopped reading, and its result
/// line or exit says why.
async fn give_prompt(mut stdin: ChildStdin, prompt: &str) {
    if stdin.write_all(prompt.as_bytes()).await.is_ok() {
        let _ = stdin.flush().await;
    }
}

/// Ends once the time to read an exited amp's output is over, never while amp runs.
async fn grace_over(exited: Option<(ExitStatus, Instant)>) {
    match exited {
        Some((_, until)) => tokio::time::sleep_until(until).await,
        None => std::future::pending().await,
    }
}

/// Reads on without use: a process amp left behind, such as a dev server, would fail writing to a closed pipe.
fn drain(mut output: impl AsyncRead + Unpin + Send + 'static) {
    tokio::spawn(async move { tokio::io::copy(&mut output, &mut tokio::io::sink()).await });
}

fn cancelled_turn() -> EventBody {
    EventBody::TurnFinished { stop_reason: StopReason::Cancelled, usage: Usage::default() }
}

/// Amp's stream follows Claude Code's stream-json: system, assistant, user and result lines.
fn map_line(value: &Value) -> Vec<EventBody> {
    let blocks = || value.get("message").and_then(|m| m.get("content")).and_then(Value::as_array).cloned().unwrap_or_default();
    let field = |block: &Value, key: &str| block.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    match value.get("type").and_then(Value::as_str) {
        Some("assistant") => blocks()
            .iter()
            .filter_map(|block| match block.get("type").and_then(Value::as_str) {
                Some("text") => Some(EventBody::MessageDelta { text: field(block, "text") }),
                Some("tool_use") => Some(EventBody::ToolStarted {
                    id: field(block, "id"),
                    title: field(block, "name"),
                    kind: None,
                    input: block.get("input").filter(|input| input.as_object().is_none_or(|map| !map.is_empty())).cloned(),
                    locations: Vec::new(),
                }),
                _ => None,
            })
            .collect(),
        Some("user") => blocks()
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
            .map(|block| {
                let failed = block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                EventBody::ToolFinished {
                    id: field(block, "tool_use_id"),
                    status: if failed { "failed" } else { "completed" }.into(),
                    title: None,
                    output: tool_result_text(block).map(|text| crate::acp_map::cap_output(&text, 0)),
                }
            })
            .collect(),
        Some("result") => {
            let failed =
                value.get("is_error").and_then(Value::as_bool).unwrap_or(false) || value.get("subtype").and_then(Value::as_str).is_some_and(|s| s != "success");
            let reply = field(value, "result");
            let usage = value.get("usage");
            let count = |key: &str| usage.and_then(|u| u.get(key)).and_then(Value::as_u64);
            let mut events = Vec::new();
            if !reply.is_empty() {
                events.push(EventBody::Message { text: reply.clone() });
            }
            events.push(if failed {
                let error = error_text(value).or_else(|| (!reply.is_empty()).then_some(reply));
                EventBody::failed(error.unwrap_or_else(|| "amp reported an error".into()))
            } else {
                EventBody::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage {
                        input_tokens: count("input_tokens"),
                        output_tokens: count("output_tokens"),
                        cached_input_tokens: count("cache_read_input_tokens"),
                        cache_write_tokens: count("cache_creation_input_tokens"),
                        ..Usage::default()
                    },
                }
            });
            events
        }
        _ => Vec::new(),
    }
}

/// The `error` of a failed result line or a system error line.
fn error_text(value: &Value) -> Option<String> {
    value.get("error").and_then(Value::as_str).filter(|error| !error.trim().is_empty()).map(str::to_string)
}

/// A `tool_result` block's `content`: a string, or the text of its text blocks.
fn tool_result_text(block: &Value) -> Option<String> {
    let text = match block.get("content")? {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Amp's documented stream (ampcode.com manual, stream-json), as lotar replayed it before harnessmux.
    const DOCS_STREAM: &str = include_str!("../../tests/recordings/amp-docs.jsonl");

    #[test]
    fn the_documented_stream_becomes_events() {
        let events: Vec<EventBody> = DOCS_STREAM.lines().flat_map(|line| map_line(&serde_json::from_str(line).unwrap())).collect();
        assert!(events.contains(&EventBody::ToolStarted {
            id: "toolu_example_1".into(),
            title: "Read".into(),
            kind: None,
            input: Some(serde_json::json!({"path": "/work/repo/calc.py"})),
            locations: Vec::new(),
        }));
        assert!(events.contains(&EventBody::ToolFinished {
            id: "toolu_example_1".into(),
            status: "completed".into(),
            title: None,
            output: Some("def add(a, b):\n    return a - b\n".into()),
        }));
        assert!(events.contains(&EventBody::MessageDelta { text: "Fixed add() to return a + b.".into() }));
        let last = events.last().unwrap();
        assert!(matches!(last, EventBody::TurnFinished { stop_reason: StopReason::EndTurn, usage } if usage.input_tokens == Some(2700)), "{last:?}");
    }

    /// HARN-356: cache writes are passed on as sent, and left out when Amp doesn't send them.
    #[test]
    fn a_result_lines_token_counts_are_the_turns_usage() {
        let usage = |cache_write: &str| {
            let line =
                format!(r#"{{"type":"result","subtype":"success","usage":{{"input_tokens":10,{cache_write}"cache_read_input_tokens":5,"output_tokens":3}}}}"#);
            serde_json::to_value(map_line(&serde_json::from_str(&line).unwrap())).unwrap()[0]["usage"].take()
        };
        assert_eq!(
            usage(r#""cache_creation_input_tokens":16256,"#),
            serde_json::json!({"input_tokens": 10, "cached_input_tokens": 5, "cache_write_tokens": 16256, "output_tokens": 3})
        );
        assert_eq!(usage(""), serde_json::json!({"input_tokens": 10, "cached_input_tokens": 5, "output_tokens": 3}));
    }

    /// HARN-292: a failed result line has its text in `error`; `result` counts without one.
    #[test]
    fn a_failed_result_line_fails_with_its_error() {
        use crate::failure::FailureKind;

        let failed = |fields: &str| {
            let line = format!(r#"{{"type":"result","subtype":"error_during_execution","is_error":true{fields}}}"#);
            map_line(&serde_json::from_str(&line).unwrap())
        };
        let limit = failed(r#","error":"Usage limit reached""#);
        assert!(
            matches!(&limit[..], [EventBody::TurnFailed { error, kind: FailureKind::RateLimited, retryable: true, .. }] if error == "Usage limit reached"),
            "{limit:?}"
        );
        let reply = || EventBody::Message { text: "Half done.".into() };
        assert_eq!(failed(r#","error":"Tool crashed","result":"Half done.""#), [reply(), EventBody::failed("Tool crashed")]);
        assert_eq!(failed(r#","result":"Half done.""#), [reply(), EventBody::failed("Half done.")]);
        assert_eq!(failed(r#","error":"","result":"Half done.""#), [reply(), EventBody::failed("Half done.")]);
        assert_eq!(failed(""), [EventBody::failed("amp reported an error")]);
    }

    /// The driver with a shell script as amp, and the turn events it reported.
    #[cfg(unix)]
    struct FakeAmp {
        dir: tempfile::TempDir,
        commands: mpsc::UnboundedSender<Command>,
        reports: mpsc::UnboundedReceiver<Report>,
        events: Vec<(u64, EventBody)>,
        driver: tokio::task::JoinHandle<Result<()>>,
    }

    #[cfg(unix)]
    impl FakeAmp {
        /// Amp runs `script` with the prompt on stdin, in the directory `dir`.
        fn start(script: &str) -> Self {
            use std::os::unix::fs::PermissionsExt as _;

            use crate::agents::{AgentTable, BUILTIN};
            use crate::profile::Profile;
            use crate::registry::{Registry, SessionRecord};

            let dir = tempfile::tempdir().unwrap();
            let amp = dir.path().join("amp");
            std::fs::write(&amp, format!("#!/bin/sh\n{script}")).unwrap();
            std::fs::set_permissions(&amp, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut spec = AgentTable::parse(BUILTIN, None).unwrap().get("amp").unwrap().clone();
            spec.command = vec![amp.to_string_lossy().into_owned()];
            let profile = Profile { permissions: Permissions::Workspace, ..Profile::default() };
            let record = SessionRecord::new("a1", "amp", dir.path(), profile).unwrap();
            let start = Start {
                spec,
                record,
                resume: false,
                interrupted: false,
                follow_interrupted: false,
                session_dir: dir.path().join("state"),
                registry: Registry::new(dir.path().join("state")),
            };
            let (commands, command_rx) = mpsc::unbounded_channel();
            let (report_tx, reports) = mpsc::unbounded_channel();
            let driver = tokio::spawn(run(start, command_rx, Reporter::new(report_tx)));
            Self { dir, commands, reports, events: Vec::new(), driver }
        }

        fn prompt(&self, turn: u64, text: &str) {
            self.commands.send(Command::Prompt { turn, text: text.into() }).unwrap();
        }

        fn cancel(&self) {
            self.commands.send(Command::Cancel).unwrap();
        }

        async fn until_end(&mut self, turn: u64) {
            let wait = Duration::from_secs(10);
            while let Ok(Some(report)) = tokio::time::timeout(wait, self.reports.recv()).await {
                if let Report::Event { turn: Some(at), body, .. } = report {
                    let ends = body.ends_turn() && at == turn;
                    self.events.push((at, *body));
                    if ends {
                        return;
                    }
                }
            }
            panic!("turn {turn} did not end within 10 s: {:?}", self.events);
        }

        /// Closes the session and returns every turn event.
        async fn close(self) -> Vec<(u64, EventBody)> {
            self.commands.send(Command::Close).unwrap();
            tokio::time::timeout(Duration::from_secs(10), self.driver).await.unwrap().unwrap().unwrap();
            self.events
        }

        /// The id of the process the script left behind in `prompt`'s turn, once the script wrote it.
        async fn left_behind(&self, prompt: &str) -> String {
            let path = self.dir.path().join(format!("{prompt}.pid"));
            for _ in 0..200 {
                match std::fs::read_to_string(&path) {
                    Ok(pid) if pid.ends_with('\n') => return pid.trim().to_string(),
                    _ => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
            panic!("no {}", path.display());
        }
    }

    #[cfg(unix)]
    fn signal(signal: &str, pid: &str) -> bool {
        std::process::Command::new("/bin/kill").args([signal, pid]).stderr(Stdio::null()).status().unwrap().success()
    }

    #[cfg(unix)]
    fn ends(events: &[(u64, EventBody)]) -> Vec<(u64, &EventBody)> {
        events.iter().filter(|(_, body)| body.ends_turn()).map(|(turn, body)| (*turn, body)).collect()
    }

    /// HARN-69: the owner sends the next prompt at amp's result line, while amp may still run. That prompt runs once
    /// amp exits, a Cancel then goes to it (it never started amp), and every turn ends once.
    #[cfg(unix)]
    #[tokio::test]
    async fn prompts_and_cancels_between_the_result_line_and_amps_exit() {
        // Replies with the prompt, then stays alive a second, as amp does after its result line.
        let mut amp =
            FakeAmp::start("last=$(cat)\necho '{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"T1\",\"result\":\"'\"$last\"'\"}'\nsleep 1\n");
        amp.prompt(1, "one");
        amp.until_end(1).await;
        // amp still runs: a Cancel now is for no turn, and the next prompt waits for amp's exit.
        amp.cancel();
        amp.prompt(2, "two");
        amp.until_end(2).await;
        // A Cancel after the next prompt goes to that prompt, which never started amp.
        amp.prompt(3, "four");
        amp.cancel();
        amp.until_end(3).await;
        let events = amp.close().await;

        let ends = ends(&events);
        assert_eq!(ends.len(), 3, "{events:?}");
        assert!(matches!(ends[0], (1, EventBody::TurnFinished { stop_reason: StopReason::EndTurn, .. })), "{events:?}");
        assert!(matches!(ends[1], (2, EventBody::TurnFinished { stop_reason: StopReason::EndTurn, .. })), "{events:?}");
        assert!(events.contains(&(2, EventBody::Message { text: "two".into() })), "{events:?}");
        assert!(matches!(ends[2], (3, EventBody::TurnFinished { stop_reason: StopReason::Cancelled, .. })), "{events:?}");
        assert!(!events.iter().any(|(_, body)| matches!(body, EventBody::Notice { .. })), "{events:?}");
    }

    /// HARN-150: a process amp started holds amp's stdout and stderr open after amp is gone. A Cancel ends it with amp;
    /// after amp's own exit it runs on, and neither turn waits for it. What amp printed last counts, also without a
    /// newline.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_does_not_wait_for_the_processes_amp_started() {
        let mut amp = FakeAmp::start(
            r#"last=$(cat)
sleep 60 &
echo $! > "$last.pid"
case "$last" in
cancel) wait ;;
fail)
    echo '{"type":"assistant","message":{"content":[{"type":"text","text":"last words"}]}}'
    printf boom >&2
    exit 3 ;;
unended) printf '%s' '{"type":"result","subtype":"success","result":"No newline."}' ;;
*) echo '{"type":"result","subtype":"success","result":"Done."}' ;;
esac
"#,
        );
        amp.prompt(1, "cancel");
        let server = amp.left_behind("cancel").await;
        amp.cancel();
        amp.prompt(2, "fail");
        amp.until_end(1).await;
        amp.until_end(2).await;
        assert!(!signal("-0", &server), "the cancelled turn's process still runs");
        amp.prompt(3, "done");
        amp.until_end(3).await;
        amp.prompt(4, "unended");
        amp.until_end(4).await;
        for prompt in ["fail", "done", "unended"] {
            assert!(signal("-KILL", &amp.left_behind(prompt).await), "the process of {prompt} was stopped");
        }
        let events = amp.close().await;

        let ends = ends(&events);
        assert_eq!(ends.len(), 4, "{events:?}");
        assert!(matches!(ends[0], (1, EventBody::TurnFinished { stop_reason: StopReason::Cancelled, .. })), "{events:?}");
        assert!(events.contains(&(2, EventBody::MessageDelta { text: "last words".into() })), "{events:?}");
        assert!(matches!(ends[1], (2, EventBody::TurnFailed { .. })) && format!("{:?}", ends[1]).contains("boom"), "{events:?}");
        assert!(matches!(ends[2], (3, EventBody::TurnFinished { stop_reason: StopReason::EndTurn, .. })), "{events:?}");
        assert!(matches!(ends[3], (4, EventBody::TurnFinished { stop_reason: StopReason::EndTurn, .. })), "{events:?}");
        assert!(events.contains(&(4, EventBody::Message { text: "No newline.".into() })), "{events:?}");
    }

    /// HARN-242, HARN-325: the prompt reaches amp on stdin, unchanged, on the first turn and on later ones: one that starts
    /// with `-` isn't read as an option, and one longer than the system allows for arguments arrives whole.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_prompt_reaches_amp_unchanged_on_stdin() {
        // Copies the prompt to stderr while it reads, more than a pipe holds: neither side may wait for the other.
        let mut amp =
            FakeAmp::start("printf '%s\\0' \"$@\" > args\ntee prompt >&2\necho '{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"T1\"}'\n");
        let long = "+ a line of a pasted diff\n".repeat(50_000);
        assert!(long.len() > 1024 * 1024);
        let prompts = [&long, "- fix the typo", "---\ntitle: x\n---\nFix it\n", "--help", "a=b --c=d", "one\n\n  two = \"2\" $HOME\n", "Fix it", &long];
        for (turn, prompt) in (1..).zip(prompts) {
            amp.prompt(turn, prompt);
            amp.until_end(turn).await;
            let last = amp.events.last().unwrap();
            assert!(matches!(last.1, EventBody::TurnFinished { stop_reason: StopReason::EndTurn, .. }), "{last:?}");
            let read = |name: &str| std::fs::read_to_string(amp.dir.path().join(name)).unwrap();
            assert!(read("prompt") == prompt, "turn {turn}: the prompt changed");
            let args = read("args");
            let args: Vec<&str> = args.strip_suffix('\0').unwrap().split('\0').collect();
            let thread: &[&str] = if turn == 1 { &[] } else { &["threads", "continue", "T1"] };
            assert_eq!(args, [thread, &["--execute", "--stream-json"]].concat(), "turn {turn}");
        }
        amp.close().await;
    }

    /// HARN-325: an amp that doesn't read its prompt fails the turn with its own error, not the broken pipe's, and a
    /// Cancel ends its turn while the prompt is still being written.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_amp_that_does_not_read_its_prompt_ends_its_turn() {
        let mut amp = FakeAmp::start("[ -e started ] && exec sleep 60\ntouch started\necho 'not signed in' >&2\nexit 1\n");
        let long = "a line\n".repeat(200_000);
        amp.prompt(1, &long);
        amp.until_end(1).await;
        amp.prompt(2, &long);
        // Long enough for amp to start and its stdin to fill up.
        tokio::time::sleep(Duration::from_millis(500)).await;
        amp.cancel();
        amp.until_end(2).await;
        let events = amp.close().await;

        let ends = ends(&events);
        assert_eq!(ends.len(), 2, "{ends:?}");
        assert!(
            matches!(ends[0], (1, EventBody::TurnFailed { error, .. })
                if error.starts_with("amp exited with") && error.ends_with("before finishing the turn: not signed in")),
            "{ends:?}"
        );
        assert!(matches!(ends[1], (2, EventBody::TurnFinished { stop_reason: StopReason::Cancelled, .. })), "{ends:?}");
    }

    /// HARN-292: Amp's docs don't say whether a result line follows a system error line. Without one, the turn fails with
    /// the system line's text once amp exits; with one, the result line alone ends the turn.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_system_error_line_counts_when_no_result_line_follows() {
        use crate::failure::FailureKind;

        let mut amp = FakeAmp::start(
            r#"last=$(cat)
echo '{"type":"system","subtype":"error_during_execution","error":"Usage limit reached","session_id":"T1"}'
case "$last" in
alone) echo boom >&2; exit 1 ;;
failed) echo '{"type":"result","subtype":"error_during_execution","is_error":true,"error":"Gave up"}' ;;
*) echo '{"type":"result","subtype":"success","result":"Done."}' ;;
esac
"#,
        );
        for (turn, prompt) in (1..).zip(["alone", "failed", "done"]) {
            amp.prompt(turn, prompt);
            amp.until_end(turn).await;
        }
        let events = amp.close().await;

        let ends = ends(&events);
        assert_eq!(ends.len(), 3, "{events:?}");
        assert!(
            matches!(ends[0], (1, EventBody::TurnFailed { error, kind: FailureKind::RateLimited, .. })
                if error.starts_with("amp exited with") && error.ends_with("before finishing the turn: Usage limit reached\nboom")),
            "{events:?}"
        );
        assert_eq!(ends[1], (2, &EventBody::failed("Gave up")));
        assert!(matches!(ends[2], (3, EventBody::TurnFinished { stop_reason: StopReason::EndTurn, .. })), "{events:?}");
    }
}
