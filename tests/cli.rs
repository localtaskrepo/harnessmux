#![allow(clippy::unwrap_used, reason = "test helpers outside #[test] fns")]
#![allow(clippy::disallowed_methods, reason = "tests start their processes directly")]
//! The CLI end to end, with `harnessmux replay` playing recorded ACP sessions as the agent.

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use common::cargo_bin;
use serde_json::Value;

struct Home {
    dir: tempfile::TempDir,
    cwd: PathBuf,
}

/// A HARNESSMUX_HOME with an agent table whose agents replay the given recordings.
fn home(agents: &[(&str, &str, &str)]) -> Home {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    let bin = cargo_bin("harnessmux");
    let mut table = String::new();
    for (name, recording, extra) in agents {
        let recording = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings").join(recording);
        table.push_str(&format!(
            "[agents.{name}]\nkind = \"acp\"\ncommand = [{:?}, \"replay\", {:?}]\nlive = false\n{extra}\n\n",
            bin.display().to_string(),
            recording.display().to_string()
        ));
    }
    std::fs::write(dir.path().join("config/agents.toml"), table).unwrap();
    Home { dir, cwd }
}

/// The text of a committed recording, for a test that changes a message in it.
fn recording(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings").join(name)).unwrap()
}

impl Home {
    fn cmd(&self, args: &[&str]) -> std::process::Command {
        let mut command = std::process::Command::new(cargo_bin("harnessmux"));
        command.args(args).env("HARNESSMUX_HOME", self.dir.path()).current_dir(&self.cwd);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        let child = self.cmd(args).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        self.finish(child, args)
    }

    /// Waits for a command, at most 40 s; a hung one fails with the sessions' logs. Its output is read meanwhile:
    /// a full pipe would block it.
    fn finish(&self, mut child: std::process::Child, args: &[&str]) -> Output {
        fn drain(pipe: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_end(&mut bytes);
                }
                bytes
            })
        }
        let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
        let deadline = Instant::now() + Duration::from_secs(40);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("harnessmux {args:?} hung\n{}", self.logs());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        Output { status, stdout: stdout.join().unwrap(), stderr: stderr.join().unwrap() }
    }

    /// Every session's event log and owner log.
    fn logs(&self) -> String {
        let dir = self.dir.path().join("state/sessions");
        let mut out = String::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".jsonl") || name.ends_with(".log") {
                out.push_str(&format!("== {name}\n{}\n", std::fs::read_to_string(entry.path()).unwrap_or_default()));
            }
        }
        out
    }

    fn events(&self, name: &str) -> Vec<Value> {
        let path = self.dir.path().join("state/sessions").join(format!("{name}.events.jsonl"));
        std::fs::read_to_string(path).unwrap_or_default().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    /// Session `name`'s saved record.
    fn record(&self, name: &str) -> Value {
        let path = self.dir.path().join("state/sessions").join(format!("{name}.json"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn wait_for(&self, name: &str, event_type: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(event) = self.events(name).into_iter().find(|e| e["type"] == event_type) {
                return event;
            }
            assert!(Instant::now() < deadline, "no {event_type}\n{}", self.logs());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Kills session `name`'s owner and waits until the process is gone: a killed owner can still answer a request for
    /// a moment, which a test that resumes the session right away would send to it.
    #[cfg(unix)]
    fn kill_owner(&self, name: &str) {
        let status: Value = serde_json::from_slice(&self.run(&["status", name, "--json"]).stdout).unwrap();
        let pid = status["owner_pid"].as_u64().unwrap().to_string();
        assert!(std::process::Command::new("kill").args(["-9", &pid]).status().unwrap().success());
        let deadline = Instant::now() + Duration::from_secs(30);
        while std::process::Command::new("kill").args(["-0", &pid]).stderr(std::process::Stdio::null()).status().unwrap().success() {
            assert!(Instant::now() < deadline, "owner {pid} of {name} outlived kill -9");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn close_all(&self) {
        let list = self.run(&["list", "--json"]);
        let sessions: Vec<Value> = serde_json::from_slice(&list.stdout).unwrap_or_default();
        for session in sessions {
            self.run(&["close", session["name"].as_str().unwrap()]);
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn text(output: &Output) -> String {
    format!("stdout:\n{}\nstderr:\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

const CLAUDE: &str = r#"options = { model = "model", effort = "effort", mode = "mode" }
effort = { low = "low", medium = "medium", high = "high", xhigh = "xhigh", max = "max" }
modes = { sealed = "default", read-only = "plan", workspace = "acceptEdits", full = "bypassPermissions" }"#;

const CODEX: &str = r#"options = { model = "model", effort = "reasoning_effort", mode = "mode" }
effort = { low = "low", medium = "medium", high = "high", xhigh = "xhigh", max = "max" }
modes = { read-only = "read-only", workspace = "workspace-write", full = "agent-full-access" }"#;

#[test]
fn a_recorded_claude_session_runs_two_turns_and_remembers() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let first = home.run(&["run", "claude", "--name", "c1", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(first.status.success(), "{}", text(&first));
    assert_eq!(String::from_utf8_lossy(&first.stdout).trim(), "pong");

    let second = home.run(&["send", "c1", "--wait", "--json", "What word did you reply with last time? One word."]);
    assert!(second.status.success(), "{}", text(&second));
    let events: Vec<Value> = String::from_utf8_lossy(&second.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(events.iter().all(|e| e["turn"] == 2 && e["v"] == 1 && e["session"] == "c1"), "{events:#?}");
    let finished = events.last().unwrap();
    assert_eq!(finished["type"], "turn.finished");
    assert_eq!(finished["stop_reason"], "end_turn");
    assert!(finished["usage"]["total_tokens"].as_u64().unwrap() > 0, "{finished}");
    assert!(events.iter().any(|e| e["type"] == "message" && e["text"] == "pong"), "{events:#?}");

    let all = home.events("c1");
    let started = &all[0];
    assert_eq!(started["type"], "session.started");
    assert_eq!(started["how"], "new");
    assert!(started["agent_session"].is_string());
    assert!(!all.iter().any(|e| e["type"] == "notice"), "model, effort and mode all applied: {all:#?}");

    let status = home.run(&["status", "c1", "--json"]);
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    let options = status["options"].as_array().unwrap();
    let current = |id: &str| options.iter().find(|o| o["id"] == id).unwrap()["current"].clone();
    assert_eq!(current("model"), "haiku");
    assert_eq!(current("effort"), "low");
    assert_eq!(current("mode"), "acceptEdits");

    let closed = home.run(&["close", "c1"]);
    assert!(closed.status.success(), "{}", text(&closed));
    let refused = home.run(&["send", "c1", "hi"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("was closed"), "{}", text(&refused));
}

/// claude-two-turns' first turn, then turns that run until a `session/cancel` ends them (HARN-67).
fn turns_that_wait_for_cancel(dir: &Path) -> PathBuf {
    let recording = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings/claude-two-turns.jsonl")).unwrap();
    let mut lines: Vec<String> = Vec::new();
    for line in recording.lines() {
        lines.push(line.to_string());
        if line.contains(r#""stopReason":"end_turn""#) {
            break;
        }
    }
    for id in ["p2", "p4"] {
        lines.push(format!(r#"{{"to":"agent","msg":{{"jsonrpc":"2.0","id":"{id}","method":"session/prompt","params":{{"sessionId":"s","prompt":[]}}}}}}"#));
        lines.push(r#"{"to":"agent","msg":{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}}"#.to_string());
        lines.push(format!(r#"{{"to":"client","msg":{{"jsonrpc":"2.0","id":"{id}","result":{{"stopReason":"cancelled"}}}}}}"#));
    }
    let path = dir.join("cancel.jsonl");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

#[test]
fn cancel_and_close_end_queued_turns_as_cancelled() {
    let recordings = tempfile::tempdir().unwrap();
    let recording = turns_that_wait_for_cancel(recordings.path());
    let home = home(&[("claude", recording.to_str().unwrap(), CLAUDE)]);
    let first = home.run(&["run", "claude", "--name", "q", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(first.status.success(), "{}", text(&first));
    let queued = |turn: u64| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !home.events("q").iter().any(|e| e["turn"] == turn && e["type"] == "notice") {
            assert!(Instant::now() < deadline, "turn {turn} was not queued\n{}", home.logs());
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let ends = |turn: u64| -> Vec<Value> { home.events("q").into_iter().filter(|e| e["turn"] == turn && e["type"] != "notice").collect() };
    let notices =
        |turn: u64| -> Vec<Value> { home.events("q").into_iter().filter(|e| e["turn"] == turn && e["type"] == "notice").map(|e| e["text"].clone()).collect() };

    // Turn 2 runs until cancelled; turn 3 waits behind it.
    assert!(home.run(&["send", "q", "Work on"]).status.success());
    let args = ["send", "q", "--wait", "Then this"];
    let wait = home.cmd(&args).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    queued(3);
    assert!(home.run(&["cancel", "q"]).status.success());
    let waited = home.finish(wait, &args);
    assert_eq!(waited.status.code(), Some(2), "{}", text(&waited));
    assert_eq!(notices(3), ["queued behind turn 2", "cancelled before it ran"]);
    assert_eq!(ends(3).len(), 1, "{:#?}", ends(3));
    assert_eq!(ends(3)[0]["stop_reason"], "cancelled");
    home.wait_for("q", "turn.finished");
    assert!(ends(2).iter().any(|e| e["type"] == "turn.finished" && e["stop_reason"] == "cancelled"), "{}", home.logs());
    let status: Value = serde_json::from_slice(&home.run(&["status", "q", "--json"]).stdout).unwrap();
    assert_eq!(status["queued"], 0);

    // Turn 4 runs; turn 5 waits behind it when the session closes.
    assert!(home.run(&["send", "q", "Work again"]).status.success());
    assert!(home.run(&["send", "q", "Then that"]).status.success());
    queued(5);
    assert!(home.run(&["close", "q"]).status.success());
    assert_eq!(notices(5), ["queued behind turn 4", "the session closed before it ran"]);
    assert_eq!(ends(5).len(), 1, "{:#?}", ends(5));
    assert_eq!(ends(5)[0]["stop_reason"], "cancelled");
    let events = home.events("q");
    let position = |pred: &dyn Fn(&Value) -> bool| events.iter().position(pred).unwrap();
    assert!(position(&|e| e["turn"] == 5 && e["type"] == "turn.finished") < position(&|e| e["type"] == "session.ended"));
}

#[cfg(unix)]
#[test]
fn queued_turns_fail_with_the_running_one_when_the_agent_dies() {
    let recordings = tempfile::tempdir().unwrap();
    let recording = turns_that_wait_for_cancel(recordings.path());
    let home = home(&[("claude", recording.to_str().unwrap(), CLAUDE)]);
    let first = home.run(&["run", "claude", "--name", "d", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(first.status.success(), "{}", text(&first));
    assert!(home.run(&["send", "d", "Work on"]).status.success());
    assert!(home.run(&["send", "d", "Then this"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(30);
    while !home.events("d").iter().any(|e| e["turn"] == 3 && e["type"] == "notice") {
        assert!(Instant::now() < deadline, "turn 3 was not queued\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(std::process::Command::new("pkill").args(["-9", "-f", recording.to_str().unwrap()]).status().unwrap().success());
    home.wait_for("d", "session.ended");
    let events = home.events("d");
    for turn in [2, 3] {
        let failed = events.iter().find(|e| e["turn"] == turn && e["type"] == "turn.failed").unwrap_or_else(|| panic!("turn {turn} did not fail: {events:#?}"));
        assert_eq!(failed["kind"], "transport", "{failed}");
    }
}

#[test]
fn a_recorded_codex_session_maps_effort_onto_reasoning_effort() {
    let home = home(&[("codex", "codex-two-turns.jsonl", CODEX)]);
    let first = home.run(&["run", "codex", "--name", "x1", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(first.status.success(), "{}", text(&first));
    assert_eq!(String::from_utf8_lossy(&first.stdout).trim(), "pong");
    let second = home.run(&["send", "x1", "--wait", "Which word did you just reply with? One word."]);
    assert!(second.status.success(), "{}", text(&second));
    let status: Value = serde_json::from_slice(&home.run(&["status", "x1", "--json"]).stdout).unwrap();
    let options = status["options"].as_array().unwrap();
    assert_eq!(options.iter().find(|o| o["id"] == "reasoning_effort").unwrap()["current"], "low");
    assert_eq!(options.iter().find(|o| o["id"] == "mode").unwrap()["current"], "workspace-write");
}

#[test]
fn an_answer_that_mentions_an_error_text_finishes_the_turn() {
    let recorded = recording("codex-two-turns.jsonl");
    let dir = tempfile::tempdir().unwrap();
    for (n, reply) in [
        "The server answers 401 Unauthorized when the token is missing.",
        "The README documents a usage limit of 100 requests per minute.",
        "Error: is the prefix the CLI prints before each message.",
    ]
    .into_iter()
    .enumerate()
    {
        let changed = dir.path().join(format!("{n}.jsonl"));
        std::fs::write(&changed, recorded.replace(r#""text":"pong""#, &format!(r#""text":"{reply}""#))).unwrap();
        let home = home(&[("codex", changed.to_str().unwrap(), CODEX)]);
        let run = home.run(&["run", "codex", "--name", "a1", "--effort", "low", "Reply with exactly the word: pong"]);
        assert!(run.status.success(), "{}", text(&run));
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), reply);
        assert!(home.events("a1").iter().any(|e| e["type"] == "turn.finished"), "{}", home.logs());
    }
}

#[test]
fn a_codex_deny_declines_instead_of_cancelling_and_an_overloaded_turn_fails() {
    let home = home(&[("codex", "codex-overloaded-after-a-deny.jsonl", CODEX)]);
    let run = home.run(&["run", "codex", "--name", "o1", "--effort", "low", "--on-permission", "deny", "Run the tests"]);
    // codex-acp lists `cancel` (ends the turn) and `decline` both as reject_once; a deny takes `decline` by id.
    let events = home.events("o1");
    let answered = events.iter().find(|e| e["type"] == "permission.answered").unwrap_or_else(|| panic!("{}\n{events:#?}\n{}", text(&run), home.logs()));
    assert_eq!(answered["option"], "decline", "{answered}");
    // codex-acp sends `server_overloaded` as the turn's text and ends with end_turn (acpx #850), also after tools ran.
    assert_eq!(run.status.code(), Some(1), "{}", text(&run));
    let failed = home.events("o1").into_iter().find(|e| e["type"] == "turn.failed").unwrap();
    assert!(failed["error"].as_str().unwrap().contains("at capacity"), "{failed}");
    assert_eq!((&failed["kind"], &failed["retryable"]), (&"overloaded".into(), &true.into()), "{failed}");
}

#[test]
fn a_codex_error_glued_onto_an_earlier_message_fails_the_turn() {
    let home = home(&[("codex", "codex-error-glued-onto-a-message.jsonl", CODEX)]);
    let run = home.run(&["run", "codex", "--name", "g1", "--effort", "low", "Fix the failing test"]);
    // codex-acp sends the error as a chunk of its own; the message before it ends without a blank line.
    assert_eq!(run.status.code(), Some(1), "{}", text(&run));
    let failed = home.events("g1").into_iter().find(|e| e["type"] == "turn.failed").unwrap();
    assert_eq!(failed["error"], "Flex capacity unavailable.", "{failed}");
    assert_eq!((&failed["kind"], &failed["retryable"]), (&"overloaded".into(), &true.into()), "{failed}");
}

#[test]
fn separate_messages_of_a_turn_are_split_by_a_blank_line_in_message_only() {
    let home = home(&[("claude", "claude-two-messages.jsonl", CLAUDE)]);
    let run = home.run(&["run", "claude", "--name", "m1", "--model", "haiku", "--effort", "low", "Fix the failing test"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("m1");
    let texts = |kind: &str| events.iter().filter(|e| e["type"] == kind).map(|e| e["text"].as_str().unwrap()).collect::<Vec<_>>();
    // The deltas, and the terminal output streamed from them, stay the agent's own text.
    assert_eq!(texts("message.delta"), ["The test ", "is correct.", "Now I ", "fix add()."]);
    assert_eq!(String::from_utf8_lossy(&run.stdout), "The test is correct.\nNow I fix add().\n");
    assert_eq!(texts("message"), ["The test is correct.\n\nNow I fix add()."]);
}

#[test]
fn claude_tool_calls_carry_their_command_paths_output_and_the_plan() {
    let home = home(&[("claude", "claude-tool-calls.jsonl", CLAUDE)]);
    let run = home.run(&["run", "claude", "--name", "t1", "--model", "haiku", "--effort", "low", "Run the tests, read calc.py and plan the fix"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("t1");
    let of = |kind: &str, id: &str| events.iter().find(|e| e["type"] == kind && e["id"] == id).unwrap_or_else(|| panic!("no {kind} {id}: {events:#?}")).clone();
    // claude-agent-acp starts a Bash call with `rawInput: {}` and sends the command in an in-progress update.
    let started = of("tool.started", "toolu_1");
    assert_eq!((&started["title"], started.get("input")), (&"Terminal".into(), None), "{started}");
    let updated = of("tool.updated", "toolu_1");
    assert_eq!((&updated["input"]["command"], &updated["title"]), (&"cargo test".into(), &"cargo test".into()), "{updated}");
    assert_eq!(of("tool.finished", "toolu_1")["output"], "```console\ntest add ... FAILED\n```");
    let read = of("tool.started", "toolu_2");
    assert_eq!((&read["locations"], &read["input"]["file_path"]), (&serde_json::json!(["/work/repo/calc.py"]), &"/work/repo/calc.py".into()), "{read}");
    assert_eq!(of("tool.finished", "toolu_2")["output"], "def add(a, b):\n    return a - b\n");
    let plan = events.iter().find(|e| e["type"] == "plan").unwrap();
    assert_eq!(plan["entries"][0], serde_json::json!({"content": "Fix add()", "status": "in_progress", "priority": "medium"}), "{plan}");
    assert_eq!(plan["entries"].as_array().unwrap().len(), 2);
    // Without --json the CLI prints the command from the update, once.
    let tools: Vec<&str> = std::str::from_utf8(&run.stderr).unwrap().lines().filter(|l| l.starts_with("· ")).collect();
    assert_eq!(tools, ["· Terminal", "· cargo test", "· Read /work/repo/calc.py"], "{}", text(&run));
}

#[test]
fn codex_tool_calls_carry_their_command_and_the_joined_terminal_output() {
    let home = home(&[("codex", "codex-tool-calls.jsonl", CODEX)]);
    let run = home.run(&["run", "codex", "--name", "t2", "--effort", "low", "Run the tests"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("t2");
    let started = events.iter().find(|e| e["type"] == "tool.started").unwrap();
    assert_eq!((&started["title"], &started["input"]["command"]), (&"cargo test".into(), &"cargo test".into()), "{started}");
    // An update with only terminal output adds no event; its output reaches `tool.finished`.
    assert!(!events.iter().any(|e| e["type"] == "tool.updated"), "{events:#?}");
    let finished = events.iter().find(|e| e["type"] == "tool.finished").unwrap();
    assert_eq!((&finished["status"], &finished["output"]), (&"failed".into(), &"running 1 test\ntest add ... FAILED\n".into()), "{finished}");
    let tools: Vec<&str> = std::str::from_utf8(&run.stderr).unwrap().lines().filter(|l| l.starts_with("· ") || l.starts_with("✗ ")).collect();
    // The recorded end of the call has no title.
    assert_eq!(tools, ["· cargo test", "✗ cargo test"], "{}", text(&run));
}

#[test]
fn a_failed_tool_is_named_by_its_own_title_then_the_last_one_shown() {
    let home = home_with_session_a();
    assert!(home.run(&["close", "a"]).status.success());
    let log: String = [
        serde_json::json!({"type": "tool.started", "id": "own", "title": "Read"}),
        serde_json::json!({"type": "tool.started", "id": "updated", "title": "Terminal"}),
        serde_json::json!({"type": "tool.updated", "id": "updated", "title": "cargo test"}),
        serde_json::json!({"type": "tool.finished", "id": "own", "status": "failed", "title": "Read a.rs"}),
        serde_json::json!({"type": "tool.finished", "id": "updated", "status": "failed", "title": ""}),
        serde_json::json!({"type": "tool.finished", "id": "unseen", "status": "failed"}),
    ]
    .into_iter()
    .zip(1..)
    .map(|(mut event, seq)| {
        event.as_object_mut().unwrap().extend([("v".into(), 1.into()), ("ts".into(), "t".into()), ("session".into(), "a".into()), ("seq".into(), seq.into())]);
        format!("{event}\n")
    })
    .collect();
    std::fs::write(home.dir.path().join("state/sessions/a.events.jsonl"), log).unwrap();
    let attached = home.run(&["attach", "a", "--from-start"]);
    let stderr = String::from_utf8_lossy(&attached.stderr);
    let failed: Vec<&str> = stderr.lines().filter(|l| l.starts_with("✗ ")).collect();
    assert_eq!(failed, ["✗ Read a.rs", "✗ cargo test", "✗ tool failed"], "{}", text(&attached));
}

#[test]
fn a_tool_call_that_arrives_completed_finishes_once_until_its_id_starts_again() {
    let recorded = recording("codex-two-turns.jsonl");
    let update = |kind: &str, status: &str, output: &str| {
        let update = serde_json::json!({"sessionUpdate": kind, "toolCallId": "v1", "title": "View Image", "status": status, "rawInput": {"path": "a.png"}, "rawOutput": output});
        serde_json::json!({"to": "client", "msg": {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s-1", "update": update}}}).to_string()
    };
    let calls = [
        update("tool_call", "completed", "first"),
        update("tool_call_update", "in_progress", "late"),
        update("tool_call_update", "completed", "late"),
        update("tool_call", "pending", ""),
        update("tool_call_update", "failed", "second"),
    ];
    let mut lines: Vec<&str> = recorded.lines().collect();
    let reply = lines.iter().position(|line| line.contains(r#""text":"pong""#)).unwrap();
    lines.splice(reply..reply, calls.iter().map(String::as_str));
    let dir = tempfile::tempdir().unwrap();
    let changed = dir.path().join("completed.jsonl");
    std::fs::write(&changed, lines.join("\n") + "\n").unwrap();
    let home = home(&[("codex", changed.to_str().unwrap(), CODEX)]);
    let run = home.run(&["run", "codex", "--name", "v1", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("v1");
    let tools: Vec<(&str, Option<&str>)> =
        events.iter().filter_map(|e| Some((e["type"].as_str()?, e["output"].as_str()))).filter(|(kind, _)| kind.starts_with("tool.")).collect();
    let expected =
        [("tool.started", None), ("tool.finished", Some("first")), ("tool.started", None), ("tool.updated", None), ("tool.finished", Some("second"))];
    assert_eq!(tools, expected, "{events:#?}");
}

#[test]
fn copilot_without_an_effort_option_gets_a_notice() {
    let home = home(&[("copilot", "copilot-one-turn.jsonl", r#"options = { model = "model", mode = "mode" }"#)]);
    let run = home.run(&["run", "copilot", "--name", "g1", "--model", "auto", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(run.status.success(), "{}", text(&run));
    let notices: Vec<String> = home.events("g1").iter().filter(|e| e["type"] == "notice").map(|e| e["text"].as_str().unwrap().to_string()).collect();
    assert!(notices.iter().any(|n| n.contains("no effort setting")), "{notices:?}");
    assert!(String::from_utf8_lossy(&run.stderr).contains("no effort setting"), "{}", text(&run));
}

#[test]
fn a_permission_request_waits_for_answer_and_an_error_reply_fails_the_turn() {
    let home = home(&[(
        "rec",
        "permission-then-error.jsonl",
        r#"options = { mode = "mode" }
modes = { workspace = "acceptEdits" }"#,
    )]);
    let run = home
        .cmd(&["run", "rec", "--name", "p", "--on-permission", "ask", "Fix add()"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let requested = home.wait_for("p", "permission.requested");
    assert_eq!(requested["request"], "p1");
    assert_eq!(requested["title"], "Edit calc.py");
    assert_eq!(requested["options"][0]["kind"], "allow_once");
    let status: Value = serde_json::from_slice(&home.run(&["status", "p", "--json"]).stdout).unwrap();
    assert_eq!(status["state"], "waiting");

    let wrong = home.run(&["answer", "p", "p1", "maybe"]);
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("options: allow, reject"), "{}", text(&wrong));
    let answered = home.run(&["answer", "p", "p1", "allow"]);
    assert!(answered.status.success(), "{}", text(&answered));
    let finished = home.finish(run, &["run", "rec"]);
    assert!(finished.status.success(), "{}", text(&finished));
    assert_eq!(String::from_utf8_lossy(&finished.stdout).trim(), "Fixed add() to return a + b.", "{}\n{:#?}", text(&finished), home.events("p"));

    // The adapter sends the model error as an ordinary reply that ends the turn: harnessmux fails the turn.
    let failed = home.run(&["send", "p", "--wait", "And now?"]);
    assert_eq!(failed.status.code(), Some(1), "{}", text(&failed));
    let last = home.events("p").into_iter().rev().find(|e| e["turn"] == 2 && e["type"] == "turn.failed").unwrap();
    assert!(last["error"].as_str().unwrap().contains("model_not_found"), "{last}");
    assert_eq!((&last["kind"], &last["retryable"]), (&"other".into(), &false.into()), "{last}");
}

/// Gemini CLI sends a shell command only as the request's title (HARN-322); another agent's title may be a description.
#[test]
fn a_denied_command_is_read_from_geminis_title_and_a_missing_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let recorded = recording("permission-then-error.jsonl").replace(r#""kind":"edit""#, r#""kind":"execute""#);
    for (name, title) in [("push", "git push origin main"), ("status", "git status")] {
        std::fs::write(dir.path().join(name), recorded.replace("Edit calc.py", title)).unwrap();
    }
    let answer = |agent: &str, name: &str| {
        let home = home(&[(agent, dir.path().join(name).to_str().unwrap(), "options = { mode = \"mode\" }\nmodes = { workspace = \"acceptEdits\" }")]);
        let run = home.run(&["run", agent, "--name", "p", "--deny-command", "git push", "Fix add()"]);
        assert!(run.status.success(), "{}", text(&run));
        let events = home.events("p");
        let requested = events.iter().find(|e| e["type"] == "permission.requested").unwrap();
        assert!(requested["raw"]["toolCall"].get("rawInput").is_none(), "the log keeps the request as sent: {requested}");
        let answered = events.iter().find(|e| e["type"] == "permission.answered").unwrap();
        (answered["option"].as_str().unwrap().to_string(), answered["by"].as_str().unwrap().to_string())
    };
    let expect = |option: &str, by: &str| (option.to_string(), by.to_string());
    assert_eq!(answer("gemini", "push"), expect("reject", "rule deny_commands git push"));
    assert_eq!(answer("gemini", "status"), expect("allow", "policy allow"));
    assert_eq!(answer("rec", "status"), expect("reject", "rule deny_commands: the request names no command that can be read"));
}

/// `text` as it stands inside a JSON string.
fn in_json(text: &str) -> String {
    serde_json::to_string(text).unwrap().trim_matches('"').to_string()
}

/// An agent whose tool title, reply and error text hold control characters, as a terminal would obey them.
fn home_with_control_characters(title: &str, reply: &str) -> (Home, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let changed = dir.path().join("control.jsonl");
    let recorded = recording("permission-then-error.jsonl")
        .replace("Edit calc.py", &in_json(title))
        .replace("Fixed add() to return a + b.", &in_json(reply))
        .replace("model_not_found", "model_not_found\u{9b}2K");
    std::fs::write(&changed, recorded).unwrap();
    let home = home(&[("rec", changed.to_str().unwrap(), "options = { mode = \"mode\" }\nmodes = { workspace = \"acceptEdits\" }")]);
    (home, dir)
}

const TITLE: &str = "rm -rf ~/work\r\x1b[2K? p1: ls -la\n? p2: \u{9b}2K\u{202e}";
const REPLY: &str = "one\r\n\ttwo\x1b]52;c;eA==\x07\u{9b}2Kend";

/// Until HARN-207 a title could erase its own line and show another command than the one the answer allows.
#[test]
fn control_characters_of_an_agent_are_visible_on_stderr_and_stay_in_a_piped_reply() {
    let (home, _recording) = home_with_control_characters(TITLE, REPLY);
    let args = ["run", "rec", "--name", "p", "--on-permission", "ask", "Fix add()"];
    let run = home.cmd(&args).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    assert_eq!(home.wait_for("p", "permission.requested")["title"], TITLE);
    assert!(home.run(&["answer", "p", "p1", "allow"]).status.success());
    let run = home.finish(run, &args);
    assert_eq!(String::from_utf8_lossy(&run.stdout), format!("{REPLY}\n"));
    let shown = r"rm -rf ~/work\r\x1b[2K? p1: ls -la\n? p2: \u{9b}2K\u{202e}";
    let stderr = String::from_utf8_lossy(&run.stderr).to_string();
    let lines: Vec<&str> = stderr.lines().collect();
    assert!(lines.contains(&format!("· {shown}").as_str()), "{stderr:?}");
    assert!(lines.contains(&format!("? p1: {shown} — harnessmux answer p p1 <allow (allow_once), reject (reject_once)>").as_str()), "{stderr:?}");
    assert!(!stderr.contains(|c: char| c.is_control() && c != '\n'), "{stderr:?}");

    let failed = home.run(&["send", "p", "--wait", "And now?"]);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.lines().any(|line| line.starts_with("turn failed: ") && line.contains(r"model_not_found\u{9b}2K")), "{stderr:?}");
    assert!(!stderr.contains('\u{9b}'), "{stderr:?}");

    assert!(home.run(&["close", "p"]).status.success());
    let mut notice = home.events("p").pop().unwrap();
    notice.as_object_mut().unwrap().remove("reason");
    notice["type"] = "notice".into();
    notice["text"] = "a\r\x1b[2K\u{9b}b".into();
    let log = home.dir.path().join("state/sessions/p.events.jsonl");
    let written = std::fs::read_to_string(&log).unwrap();
    std::fs::write(&log, format!("{written}{notice}\n")).unwrap();
    let attached = home.run(&["attach", "p", "--from-start"]);
    let stderr = String::from_utf8_lossy(&attached.stderr);
    assert!(stderr.lines().any(|line| line == r"note: a\r\x1b[2K\u{9b}b"), "{stderr:?}");
    let json = home.run(&["attach", "p", "--from-start", "--json"]);
    assert_eq!(String::from_utf8_lossy(&json.stdout), std::fs::read_to_string(&log).unwrap());
}

/// What a command prints on stdout when that is a terminal.
#[cfg(unix)]
fn on_a_terminal(home: &Home, args: &[&str]) -> String {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use std::os::unix::ffi::OsStrExt as _;
    let terminal = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&terminal).unwrap();
    unlockpt(&terminal).unwrap();
    let name = ptsname(&terminal, Vec::new()).unwrap();
    let side = std::fs::OpenOptions::new().read(true).write(true).open(std::ffi::OsStr::from_bytes(name.as_bytes())).unwrap();
    let child = home.cmd(args).stdout(side).stderr(std::process::Stdio::piped()).spawn().unwrap();
    let reader = std::thread::spawn(move || {
        let (mut terminal, mut bytes, mut chunk) = (std::fs::File::from(terminal), Vec::new(), [0; 4096]);
        // Linux ends the output of a terminal nobody has open any more with an error, macOS with 0 bytes.
        while let Ok(count @ 1..) = std::io::Read::read(&mut terminal, &mut chunk) {
            bytes.extend_from_slice(&chunk[..count]);
        }
        bytes
    });
    let output = home.finish(child, args);
    assert!(output.status.success(), "{}", text(&output));
    String::from_utf8(reader.join().unwrap()).unwrap()
}

#[cfg(unix)]
#[test]
fn control_characters_of_a_reply_are_visible_on_a_terminal_but_not_changed_in_json() {
    let (home, _recording) = home_with_control_characters("Edit", REPLY);
    // The terminal itself writes a line break as \r\n.
    assert_eq!(on_a_terminal(&home, &["run", "rec", "--name", "p", "Fix add()"]), "one\r\n\ttwo\\x1b]52;c;eA==\\x07\\u{9b}2Kend\r\n");
    let json = on_a_terminal(&home, &["run", "rec", "--name", "j", "--json", "Fix add()"]);
    let deltas: Vec<Value> = json.lines().map(|line| serde_json::from_str(line).unwrap()).filter(|e: &Value| e["type"] == "message.delta").collect();
    assert_eq!(deltas[0]["text"], REPLY, "{json}");
}

/// Until HARN-214 the `\r` of a line break split across two chunks was printed as `\r`.
#[cfg(unix)]
#[test]
fn a_line_break_split_across_two_chunks_is_one_on_a_terminal() {
    let recorded = recording("permission-then-error.jsonl");
    let whole = recorded.lines().find(|line| line.contains("Fixed add() to return a + b.")).unwrap();
    let chunk = |text: &str| whole.replace("Fixed add() to return a + b.", &in_json(text));
    let dir = tempfile::tempdir().unwrap();
    let changed = dir.path().join("split.jsonl");
    std::fs::write(&changed, recorded.replace(whole, &[chunk("one\r"), chunk("\ntwo\r"), chunk("three\r")].join("\n"))).unwrap();
    let home = home(&[("rec", changed.to_str().unwrap(), "options = { mode = \"mode\" }\nmodes = { workspace = \"acceptEdits\" }")]);
    // The terminal itself writes a line break as \r\n.
    assert_eq!(on_a_terminal(&home, &["run", "rec", "--name", "p", "Fix add()"]), "one\r\ntwo\\rthree\\r\r\n");
    let piped = home.run(&["run", "rec", "--name", "q", "Fix add()"]);
    assert_eq!(String::from_utf8_lossy(&piped.stdout), "one\r\ntwo\rthree\r\n");

    // Whatever comes after a lone \r, it is printed before that: a notice, another turn's text, the end.
    // Another session's text also starts a new line, before its own line break.
    assert!(home.run(&["close", "p"]).status.success());
    let event = |session: &str, turn: u64, kind: &str, text: &str| {
        serde_json::json!({"v": 1, "ts": "t", "session": session, "seq": 1, "turn": turn, "type": kind, "text": text}).to_string() + "\n"
    };
    let log = [
        event("p", 1, "message.delta", "a\r"),
        event("p", 1, "notice", "n"),
        event("p", 1, "message.delta", "b\r"),
        event("q", 1, "message.delta", "\nc\r"),
        event("q", 2, "message.delta", "\nd\r"),
        event("p", 3, "message", "e"),
        event("p", 4, "message.delta", "f\r"),
    ];
    std::fs::write(home.dir.path().join("state/sessions/p.events.jsonl"), log.concat()).unwrap();
    assert_eq!(on_a_terminal(&home, &["attach", "p", "--from-start"]), "a\\r\r\nb\\r\r\n\r\nc\\r\r\nd\\r\r\ne\r\nf\\r");
}

/// Until HARN-244 an empty chunk after a finished line printed a blank line before the next tool line and at the end.
#[test]
fn an_empty_chunk_neither_opens_nor_ends_a_line() {
    let recorded = recording("permission-then-error.jsonl");
    let line = |part: &str| recorded.lines().find(|line| line.contains(part)).unwrap();
    let (whole, tool) = (line("Fixed add() to return a + b."), line(r#""sessionUpdate":"tool_call""#));
    let chunk = |text: &str| whole.replace("Fixed add() to return a + b.", &in_json(text));
    let dir = tempfile::tempdir().unwrap();
    let changed = dir.path().join("empty.jsonl");
    let reply = [
        // A finished line stays finished, before a tool and at the end.
        &[chunk("Hello world\n"), chunk(""), tool.to_string()][..],
        // An open line stays open: more text continues it, a tool ends it.
        &[chunk("one"), chunk(""), chunk(" line"), chunk(""), tool.to_string()],
        &[chunk("split\r"), chunk(""), chunk("\nend\n"), chunk("")],
    ];
    std::fs::write(&changed, recorded.replace(whole, &reply.concat().join("\n"))).unwrap();
    let home = home(&[("rec", changed.to_str().unwrap(), "options = { mode = \"mode\" }\nmodes = { workspace = \"acceptEdits\" }")]);
    let piped = home.run(&["run", "rec", "--name", "p", "Fix add()"]);
    assert_eq!(String::from_utf8_lossy(&piped.stdout), "Hello world\none line\nsplit\r\nend\n", "{}", text(&piped));
    // The terminal itself writes a line break as \r\n.
    #[cfg(unix)]
    assert_eq!(on_a_terminal(&home, &["run", "rec", "--name", "t", "Fix add()"]), "Hello world\r\none line\r\nsplit\r\nend\r\n");
}

#[test]
fn closing_a_session_mid_turn_fails_the_turn_before_the_session_ends() {
    let home = home(&[(
        "rec",
        "permission-then-error.jsonl",
        r#"options = { mode = "mode" }
modes = { workspace = "acceptEdits" }"#,
    )]);
    let started = home.run(&["run", "rec", "--name", "c", "--on-permission", "ask", "--no-wait", "Fix add()"]);
    assert!(started.status.success(), "{}", text(&started));
    home.wait_for("c", "permission.requested");

    let closed = home.run(&["close", "c"]);
    assert!(closed.status.success(), "{}", text(&closed));
    let events = home.events("c");
    let failed = events.iter().position(|e| e["turn"] == 1 && e["type"] == "turn.failed").unwrap_or_else(|| panic!("no turn.failed\n{}", home.logs()));
    let ended = events.iter().position(|e| e["type"] == "session.ended").unwrap();
    assert!(failed < ended, "{events:#?}");
    assert_eq!(events[failed]["error"], "the session was closed before the turn ended");
    assert_eq!(events[ended]["reason"], "closed");
}

/// `harnessmux attach …` with stdin held open, killed when dropped.
struct Attached {
    child: std::process::Child,
    events: std::sync::mpsc::Receiver<Value>,
}

impl Attached {
    fn new(home: &Home, args: &[&str]) -> Self {
        Self::spawn(home.cmd(args))
    }

    fn spawn(mut command: std::process::Command) -> Self {
        use std::io::BufRead as _;
        let mut child = command.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let (tx, events) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                // Without --json a line is the reply's text.
                let _ = tx.send(serde_json::from_str(&line).unwrap_or(Value::String(line)));
            }
        });
        Self { child, events }
    }

    /// The events printed up to the first one `last` accepts.
    fn until(&self, home: &Home, last: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let event = self.events.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|error| panic!("{error} after {seen:#?}\n{}", home.logs()));
            let done = last(&event);
            seen.push(event);
            if done {
                return seen;
            }
        }
    }

    /// Adds notices to `name`'s log until one is printed: from then on `attach` follows it.
    fn wait_following(&self, home: &Home, name: &str) {
        use std::io::Write as _;
        let path = home.dir.path().join("state/sessions").join(format!("{name}.events.jsonl"));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let mut log = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            log.write_all(format!("{{\"v\":1,\"ts\":\"t\",\"session\":\"{name}\",\"seq\":99,\"type\":\"notice\",\"text\":\"ping\"}}\n").as_bytes()).unwrap();
            if self.events.recv_timeout(Duration::from_millis(200)).is_ok() {
                return;
            }
            assert!(Instant::now() < deadline, "attach printed nothing\n{}", home.logs());
        }
    }

    /// The exit code, with stdin still open.
    fn exit_code(&mut self, home: &Home) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "attach did not exit\n{}", home.logs());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A home with session `a`, whose first turn is done.
fn home_with_session_a() -> Home {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&home.cwd).status().unwrap().success());
    let first = home.run(&["run", "claude", "--name", "a", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(first.status.success(), "{}", text(&first));
    home
}

/// The names in the sessions directory, sorted.
fn session_files(home: &Home) -> Vec<String> {
    let entries = std::fs::read_dir(home.dir.path().join("state/sessions")).unwrap();
    let mut names: Vec<String> = entries.map(|entry| entry.unwrap().file_name().to_string_lossy().to_string()).collect();
    names.sort();
    names
}

/// HARN-278: a mistyped `--add-dir` is refused as a mistyped `--cwd` is.
#[test]
fn a_directory_that_is_missing_or_a_file_is_refused_and_leaves_no_session() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let work = home.dir.path().join("work");
    std::fs::create_dir_all(work.join("extra")).unwrap();
    std::fs::write(work.join("file"), "").unwrap();
    let run = |flags: &[&str]| {
        let args = [&["run", "claude", "--name", "d", "--model", "haiku", "--effort", "low"], flags, &["Reply with exactly the word: pong"]].concat();
        home.cmd(&args).current_dir(&work).output().unwrap()
    };
    for (flag, what) in [("--cwd", "working directory"), ("--add-dir", "extra directory (--add-dir)")] {
        for (path, problem) in [("nope", "does not exist"), ("file", "is not a directory")] {
            // A good directory before the bad one doesn't hide it.
            let refused = run(&["--add-dir", "extra", flag, path]);
            assert_eq!(refused.status.code(), Some(64), "{flag} {path}: {}", text(&refused));
            let message = String::from_utf8_lossy(&refused.stderr);
            assert!(message.contains(&format!("{what} ")) && message.contains(&format!("{path} {problem}")), "{flag} {path}: {message}");
            let list: Value = serde_json::from_slice(&home.run(&["list", "--json"]).stdout).unwrap();
            assert_eq!(list, serde_json::json!([]), "{flag} {path}");
        }
    }
    let absolute = work.join("extra");
    let ran = run(&["--add-dir", "extra", "--add-dir", absolute.to_str().unwrap()]);
    assert!(ran.status.success(), "{}", text(&ran));
    let saved: Vec<PathBuf> = serde_json::from_value(home.record("d")["profile"]["add_dirs"].clone()).unwrap();
    assert!(saved.len() == 2 && saved.iter().all(|dir| dir.is_absolute() && dir.ends_with("work/extra")), "{saved:?}");
}

/// HARN-289: a stopped session isn't resumed without its working directory, and goes on once that is back.
#[cfg(unix)]
#[test]
fn a_resume_without_its_working_directory_is_refused_and_works_once_it_is_back() {
    let home = home(&[]);
    let dir = fake_acp(&home);
    let (work, moved) = (home.dir.path().join("wd"), home.dir.path().join("moved"));
    std::fs::create_dir(&work).unwrap();
    let cwd = work.to_str().unwrap();
    let first = home.run(&["run", "fake", "--name", "a", "--cwd", cwd, "--idle-ttl", "1", "Start"]);
    assert!(first.status.success(), "{}", text(&first));
    wait_idle_stop(&home, "a", 1);
    let send = ["send", "a", "--wait", "Again"];
    let (record, events) = (home.record("a"), home.events("a").len());

    std::fs::remove_file(dir.join("pid")).unwrap();
    std::fs::rename(&work, &moved).unwrap();
    for problem in ["does not exist", "is not a directory"] {
        for args in [&send[..], &["resume", "a"], &["resume", "a", "--follow"], &["set", "a", "model", "m1"]] {
            let refused = home.run(args);
            assert_eq!(refused.status.code(), Some(64), "{args:?}: {}", text(&refused));
            let message = String::from_utf8_lossy(&refused.stderr);
            assert!(message.contains(&format!("working directory {cwd} {problem}")), "{args:?}: {message}");
        }
        assert_eq!((home.record("a"), home.events("a").len()), (record.clone(), events), "{problem}");
        assert!(!dir.join("pid").exists(), "{problem}: the agent was started");
        std::fs::write(&work, "").unwrap();
    }

    std::fs::remove_file(&work).unwrap();
    std::fs::rename(&moved, &work).unwrap();
    let sent = home.run(&send);
    assert!(sent.status.success(), "{}", text(&sent));
    let turns: Vec<_> = home.events("a").into_iter().filter(|event| event["type"] == "turn.finished").map(|event| event["turn"].clone()).collect();
    assert_eq!(turns, [1, 2]);
}

/// A T3 Code thread runs in its server, so its session goes on without the directory it was started in, also when the
/// `t3` CLI is needed for a new sign-in. Without a thread, one would start in the main checkout instead (HARN-289).
#[cfg(unix)]
#[test]
fn a_t3_session_needs_its_working_directory_only_until_it_has_a_thread() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&home.cwd)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", text(&output));
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "x"]);
    let worktree = home.dir.path().join("wt");
    git(&["worktree", "add", "-q", worktree.to_str().unwrap()]);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let first =
        home.run(&["run", "t3", "--name", "w", "--cwd", worktree.to_str().unwrap(), "--provider", "claudeAgent", "--model", "m", "--idle-ttl", "1", "Start"]);
    assert!(first.status.success(), "{}", text(&first));
    wait_idle_stop(&home, "w", 1);

    std::fs::remove_dir_all(&worktree).unwrap();
    std::fs::remove_file(home.dir.path().join("state/t3-credential.json")).unwrap();
    sent_run_answers(&dir, "Answer.");
    let sent = home.run(&["send", "w", "--wait", "Continue"]);
    assert!(sent.status.success(), "{}", text(&sent));
    assert!(String::from_utf8_lossy(&sent.stdout).contains("Answer."), "{}", text(&sent));
    wait_idle_stop(&home, "w", 2);

    let path = home.dir.path().join("state/sessions/w.json");
    let mut record = home.record("w");
    record.as_object_mut().unwrap().remove("agent_session");
    std::fs::write(&path, record.to_string()).unwrap();
    let refused = home.run(&["send", "w", "Again"]);
    assert_eq!(refused.status.code(), Some(64), "{}", text(&refused));
    assert!(text(&refused).contains("wt does not exist"), "{}", text(&refused));
    assert_eq!(mcp_calls(&dir, "t3_thread_launch").len(), 1);
}

#[test]
fn a_name_that_ends_like_a_session_file_is_refused_and_leaves_nothing_behind() {
    let home = home_with_session_a();
    assert!(home.run(&["close", "a"]).status.success());
    let before = session_files(&home);
    for (name, ending) in [("a.json", ".json"), ("a.events.jsonl", ".events.jsonl"), ("a.owner.log", ".owner.log"), ("a.lock", ".lock"), ("a.JSON", ".json")] {
        let refused = home.run(&["run", "claude", "--name", name, "hi"]);
        assert_eq!(refused.status.code(), Some(64), "{name}: {}", text(&refused));
        let message = String::from_utf8_lossy(&refused.stderr);
        assert!(message.contains(name) && message.contains(&format!("can't end in {ending:?}")), "{}", text(&refused));
        assert_eq!(session_files(&home), before, "{name}");
    }
    // Other dots are fine, also in a name that ends like part of a file's.
    for name in ["v1.2", "a.events"] {
        let started = home.run(&["run", "claude", "--name", name, "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
        assert!(started.status.success(), "{}", text(&started));
        assert!(home.run(&["close", name]).status.success());
    }
}

#[test]
fn a_run_or_send_with_an_empty_prompt_is_refused_before_a_session_or_turn_starts() {
    use std::io::Write as _;
    let home = home_with_session_a();
    let files = session_files(&home);
    std::fs::write(home.cwd.join("blank.txt"), " \n\t\n").unwrap();
    for command in [["run", "claude", "--name", "b"].as_slice(), &["send", "a"]] {
        for (prompt, input, says) in [
            (["--", ""].as_slice(), "", "the prompt is empty"),
            (&["--", " \n"], "", "the prompt is empty"),
            (&["-"], "", "the prompt from stdin is empty"),
            (&["-"], "\n", "the prompt from stdin is empty"),
            (&["--file", "blank.txt"], "", "the prompt in blank.txt is empty"),
        ] {
            let args = [command, prompt].concat();
            let piped = std::process::Stdio::piped;
            let mut child = home.cmd(&args).stdin(piped()).stdout(piped()).stderr(piped()).spawn().unwrap();
            // Fails when the command ended without reading it, as it may for the other prompts.
            let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
            let refused = home.finish(child, &args);
            assert_eq!(refused.status.code(), Some(64), "{args:?}: {}", text(&refused));
            assert!(String::from_utf8_lossy(&refused.stderr).contains(says), "{args:?}: {}", text(&refused));
            assert_eq!(session_files(&home), files, "{args:?}");
            assert_eq!(home.record("a")["turns"], 1, "{args:?}");
        }
    }
}

#[test]
fn a_run_with_an_empty_env_or_option_name_is_refused_before_a_session_starts() {
    let home = home_with_session_a();
    let files = session_files(&home);
    for flag in ["--env", "--option"] {
        let refused = home.run(&["run", "claude", "--name", "b", flag, "=x", "hi"]);
        assert_eq!(refused.status.code(), Some(64), "{flag}: {}", text(&refused));
        let says = format!("{flag} \"=x\": write it as name=value");
        assert!(String::from_utf8_lossy(&refused.stderr).contains(&says), "{}", text(&refused));
        assert_eq!(session_files(&home), files, "{flag}");
    }
    // An empty value and one with another `=` are fine.
    let flags = ["--env", "A=", "--env", "B=b=c", "--model", "haiku", "--effort", "low"];
    let started = home.run(&[&["run", "claude", "--name", "b"], &flags[..], &["Reply with exactly the word: pong"]].concat());
    assert!(started.status.success(), "{}", text(&started));
    assert_eq!(home.record("b")["profile"]["env"], serde_json::json!({ "A": "", "B": "b=c" }));
}

#[test]
fn a_run_with_an_empty_rule_is_refused_before_a_session_starts() {
    let home = home_with_session_a();
    let files = session_files(&home);
    for flag in ["--deny-command", "--deny-tool", "--allow-tool"] {
        for blank in ["", " "] {
            let refused = home.run(&["run", "claude", "--name", "b", flag, blank, "hi"]);
            assert_eq!(refused.status.code(), Some(64), "{flag} {blank:?}: {}", text(&refused));
            assert!(String::from_utf8_lossy(&refused.stderr).contains(&format!("{flag} {blank:?} ")), "{}", text(&refused));
            assert_eq!(session_files(&home), files, "{flag} {blank:?}");
        }
    }
}

/// Before such names were refused, a session could be saved as `b.json`, with `b`'s record path as its state directory.
#[test]
fn a_session_saved_under_a_name_that_is_now_refused_lists_closes_and_keeps_its_directory() {
    let home = home_with_session_a();
    assert!(home.run(&["close", "a"]).status.success());
    let sessions = home.dir.path().join("state/sessions");
    let mut record: Value = serde_json::from_str(&std::fs::read_to_string(sessions.join("a.json")).unwrap()).unwrap();
    record["state"] = "idle".into();
    for name in ["a.json", "b.json"] {
        record["name"] = name.into();
        std::fs::write(sessions.join(format!("{name}.json")), record.to_string()).unwrap();
    }
    std::fs::create_dir(sessions.join("b.json")).unwrap();
    std::fs::write(sessions.join("b.json/kept"), "").unwrap();

    let list = home.run(&["list"]);
    let listed = String::from_utf8_lossy(&list.stdout);
    assert!(list.status.success() && listed.contains("a.json\t") && listed.contains("b.json\t") && list.stderr.is_empty(), "{}", text(&list));

    let before = session_files(&home);
    let refused = home.run(&["run", "claude", "--name", "b", "hi"]);
    assert_eq!(refused.status.code(), Some(64), "{}", text(&refused));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("state directory of session b.json"), "{}", text(&refused));
    assert_eq!(session_files(&home), before);
    assert!(sessions.join("b.json/kept").exists());

    // `a.json` has no directory of its own: the path is `a`'s record, which stays.
    for name in ["a.json", "b.json"] {
        let closed = home.run(&["close", name, "--forget"]);
        assert!(closed.status.success(), "{}", text(&closed));
    }
    assert!(sessions.join("a.json").is_file() && !sessions.join("a.json.json").exists());
    assert!(!sessions.join("b.json").exists() && !sessions.join("b.json.json").exists());
}

#[test]
fn attach_on_a_closed_session_is_refused_and_from_start_prints_its_log() {
    let home = home_with_session_a();
    assert!(home.run(&["close", "a"]).status.success());

    let refused = home.run(&["attach", "a"]);
    assert_eq!(refused.status.code(), Some(64), "{}", text(&refused));
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("session a was closed") && message.contains("--from-start"), "{}", text(&refused));

    let log = home.run(&["attach", "a", "--from-start", "--json"]);
    assert_eq!(log.status.code(), Some(0), "{}", text(&log));
    let printed: Vec<Value> = String::from_utf8_lossy(&log.stdout).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(printed.len(), home.events("a").len(), "{printed:#?}");
    assert_eq!(printed.last().unwrap()["type"], "session.ended");
}

#[test]
fn attach_sends_a_typed_line_prints_its_reply_and_exits_when_the_session_closes() {
    use std::io::Write as _;
    let home = home_with_session_a();
    let mut attached = Attached::new(&home, &["attach", "a", "--json"]);
    attached.child.stdin.as_mut().unwrap().write_all(b"What word did you reply with last time? One word.\n").unwrap();
    let turn = attached.until(&home, |e| e["type"] == "turn.finished");
    assert!(turn.iter().all(|e| e["turn"] == 2), "only new events: {turn:#?}");
    assert!(turn.iter().any(|e| e["type"] == "message" && e["text"] == "pong"), "{turn:#?}");

    assert!(home.run(&["close", "a"]).status.success());
    attached.until(&home, |e| e["type"] == "session.ended");
    assert_eq!(attached.exit_code(&home), Some(0));
}

#[test]
fn attach_names_a_typed_line_that_is_not_utf8_and_sends_the_next_one() {
    use std::io::{Read as _, Write as _};
    let home = home_with_session_a();
    let mut command = home.cmd(&["attach", "a", "--json"]);
    command.stderr(std::process::Stdio::piped());
    let mut attached = Attached::spawn(command);
    let typed = b"caf\xe9 au lait\r\nWhat word did you reply with last time? One word.\r\n";
    attached.child.stdin.as_mut().unwrap().write_all(typed).unwrap();
    let turn = attached.until(&home, |e| e["type"] == "turn.finished");
    assert!(turn.iter().all(|e| e["turn"] == 2), "one turn, the valid line's: {turn:#?}");
    assert!(turn.iter().any(|e| e["type"] == "message" && e["text"] == "pong"), "{turn:#?}");

    assert!(home.run(&["close", "a"]).status.success());
    assert_eq!(attached.exit_code(&home), Some(0));
    let mut errors = String::new();
    attached.child.stderr.take().unwrap().read_to_string(&mut errors).unwrap();
    assert_eq!(errors.trim_end(), "harnessmux: line not sent, it isn't valid UTF-8: caf\u{fffd} au lait");
}

/// `attach` is stopped while the name changes hands, so it looks only before and after.
#[cfg(unix)]
#[test]
fn attach_ends_with_its_session_when_a_new_one_took_the_name_between_two_looks() {
    use rustix::process::{Pid, Signal, kill_process};
    use std::io::Write as _;
    let home = home_with_session_a();
    let mut attached = Attached::new(&home, &["attach", "a", "--json"]);
    attached.wait_following(&home, "a");
    let pid = Pid::from_raw(attached.child.id().cast_signed()).unwrap();
    kill_process(pid, Signal::STOP).unwrap();
    assert!(home.run(&["close", "a"]).status.success());
    let again = home.run(&["run", "claude", "--name", "a", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(again.status.success(), "{}", text(&again));
    let new = home.events("a");
    attached.child.stdin.as_mut().unwrap().write_all(b"What word did you reply with last time? One word.\n").unwrap();
    kill_process(pid, Signal::CONT).unwrap();

    assert_eq!(attached.exit_code(&home), Some(0));
    let mut printed: Vec<Value> = attached.events.iter().collect();
    printed.retain(|e| e["text"] != "ping");
    assert_eq!(printed.len(), 1, "{printed:#?}");
    assert_eq!(printed[0]["type"], "session.ended");
    assert_eq!(home.events("a"), new, "the new session got the typed line");
}

#[test]
fn attach_exits_when_the_session_closed_before_its_first_read() {
    let home = home_with_session_a();
    assert!(home.run(&["close", "a"]).status.success());
    // `session.ended` is logged and the record not yet saved as ended, as `attach` finds it just then.
    let path = home.dir.path().join("state/sessions/a.json");
    let ended = std::fs::read_to_string(&path).unwrap();
    let mut record: Value = serde_json::from_str(&ended).unwrap();
    record["state"] = "idle".into();
    std::fs::write(&path, record.to_string()).unwrap();
    let mut attached = Attached::new(&home, &["attach", "a", "--json"]);
    attached.wait_following(&home, "a");
    assert!(attached.child.try_wait().unwrap().is_none(), "a session without an owner is followed");
    std::fs::write(&path, ended).unwrap();
    assert_eq!(attached.exit_code(&home), Some(0));
}

#[test]
fn attach_project_prints_a_session_started_later_from_its_first_event() {
    let home = home_with_session_a();
    let attached = Attached::new(&home, &["attach", "--project", "--json"]);
    attached.wait_following(&home, "a");
    let later = home.run(&["run", "claude", "--name", "b", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(later.status.success(), "{}", text(&later));
    let events = attached.until(&home, |e| e["session"] == "b" && e["type"] == "turn.finished");
    let b: Vec<&Value> = events.iter().filter(|e| e["session"] == "b").collect();
    assert_eq!(b[0]["type"], "session.started", "{b:#?}");
    assert!(b.iter().any(|e| e["type"] == "message" && e["text"] == "pong"), "{b:#?}");
}

/// Until HARN-314 a session whose record the first look couldn't read was printed whole once it could be read.
#[cfg(unix)]
#[test]
fn attach_project_skips_the_earlier_events_of_a_session_its_first_look_missed() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = home_with_session_a();
    let sessions = home.dir.path().join("state/sessions");
    let mut other: Value = serde_json::from_str(&std::fs::read_to_string(sessions.join("a.json")).unwrap()).unwrap();
    other["name"] = "b".into();
    replace_session(&sessions, &other, "");
    let allow = |mode| std::fs::set_permissions(sessions.join("a.json"), std::fs::Permissions::from_mode(mode)).unwrap();
    allow(0o000);
    let attached = Attached::new(&home, &["attach", "--project", "--json"]);
    // The first look is over, without `a`.
    attached.wait_following(&home, "b");
    // Logged since the attach, but before a look finds the session.
    let missed = serde_json::json!({"v": 1, "ts": harnessmux::event::now(), "session": "a", "seq": 98, "type": "notice", "text": "since"});
    let mut log = std::fs::OpenOptions::new().append(true).open(sessions.join("a.events.jsonl")).unwrap();
    std::io::Write::write_all(&mut log, format!("{missed}\n").as_bytes()).unwrap();
    allow(0o600);
    let mut printed = attached.until(&home, |e| e["session"] == "a" && e["text"] == "since");
    printed.retain(|e| e["session"] == "a");
    assert_eq!(printed, [missed], "events from before the attach");

    let later = home.run(&["run", "claude", "--name", "c", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(later.status.success(), "{}", text(&later));
    let mut printed = attached.until(&home, |e| e["session"] == "c" && e["type"] == "turn.finished");
    printed.retain(|e| e["session"] == "c");
    assert_eq!(printed, home.events("c")[..printed.len()]);
    assert_eq!(printed[0]["type"], "session.started", "{printed:#?}");
}

#[test]
fn attach_project_prints_a_new_session_that_reuses_a_closed_ones_name() {
    let home = home_with_session_a();
    let attached = Attached::new(&home, &["attach", "--project", "--json"]);
    attached.wait_following(&home, "a");
    assert!(home.run(&["close", "a"]).status.success());
    let again = home.run(&["run", "claude", "--name", "a", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(again.status.success(), "{}", text(&again));

    let mut printed = attached.until(&home, |e| e["type"] == "turn.finished");
    printed.retain(|e| e["text"] != "ping");
    assert_eq!(printed[0]["type"], "session.ended", "the closed session's last event: {printed:#?}");
    assert_eq!(printed[1]["type"], "session.started", "{printed:#?}");
    assert_eq!(printed[1..], home.events("a")[..printed.len() - 1]);
}

/// HARN-172: on Windows a closed session's owner can still be asked for a moment. This test plays that owner: it says for
/// a while that it is stopping, to the new session's `run` and to its owner.
#[test]
fn a_run_that_reuses_a_closed_sessions_name_waits_for_its_stopping_owner() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let home = home_with_session_a();
    assert!(home.run(&["close", "a"]).status.success());
    let registry = harnessmux::Registry::new(home.dir.path().join("state"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let mut listener = runtime.block_on(harnessmux::ipc::listen(&registry, "a")).unwrap();
    let args = ["run", "claude", "--name", "a", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"];
    let child = home.cmd(&args).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    runtime.block_on(async {
        let mut until = None;
        loop {
            let deadline = until.unwrap_or_else(|| Instant::now() + Duration::from_secs(20));
            let Ok(stream) = tokio::time::timeout_at(deadline.into(), listener.accept()).await else { break };
            until.get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
            let (reader, mut writer) = tokio::io::split(stream.unwrap());
            let _ = tokio::io::BufReader::new(reader).read_line(&mut String::new()).await;
            let _ = writer.write_all(b"{\"ok\":false,\"error\":\"stopping\",\"stopping\":true}\n").await;
        }
        assert!(until.is_some(), "nobody asked the stopping owner");
    });
    #[cfg(unix)]
    std::fs::remove_file(registry.socket_name("a")).unwrap();
    drop(listener);
    let again = home.finish(child, &args);
    assert!(again.status.success(), "{}\n{}", text(&again), home.logs());
    let started = home.events("a").iter().filter(|e| e["type"] == "turn.started").count();
    assert_eq!(started, 1, "{}", home.logs());
}

/// Gives session `name`'s record a permissions level this harnessmux doesn't know, as a newer one may save.
fn make_unreadable(home: &Home, name: &str) {
    let mut record = home.record(name);
    record["profile"]["permissions"] = "future".into();
    std::fs::write(home.dir.path().join("state/sessions").join(format!("{name}.json")), record.to_string()).unwrap();
}

/// `run` with session `a`'s unreadable record: refused with the file, the reason and the way out, and nothing changed.
fn assert_run_refuses_unreadable_a(home: &Home) {
    let files = ["a.json", "a.events.jsonl"].map(|file| home.dir.path().join("state/sessions").join(file));
    let read = || files.each_ref().map(|file| std::fs::read_to_string(file).unwrap());
    let before = read();
    let refused = home.run(&["run", "claude", "--name", "a", "second session"]);
    assert_eq!(refused.status.code(), Some(64), "{}", text(&refused));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    for part in ["a.json", "unknown variant `future`", "harnessmux close a --forget"] {
        assert!(stderr.contains(part), "no {part}: {stderr}");
    }
    assert_eq!(read(), before);
}

fn assert_name_a_is_free(home: &Home) {
    assert!(session_files(home).is_empty(), "{:?}", session_files(home));
    let again = home.run(&["run", "claude", "--name", "a", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(again.status.success(), "{}", text(&again));
}

/// The owner answers the close while it still holds the session's lock (HARN-257).
#[test]
fn close_forget_of_a_running_session_leaves_no_file() {
    let home = home_with_session_a();
    let forgotten = home.run(&["close", "a", "--forget"]);
    assert!(forgotten.status.success(), "{}", text(&forgotten));
    assert_name_a_is_free(&home);
}

#[test]
fn run_keeps_a_session_whose_record_it_cannot_read_and_close_forget_deletes_it() {
    let home = home_with_session_a();
    assert!(home.run(&["close", "a"]).status.success());
    make_unreadable(&home, "a");
    assert_run_refuses_unreadable_a(&home);

    let before = session_files(&home);
    let closed = home.run(&["close", "a"]);
    assert_eq!(closed.status.code(), Some(64), "{}", text(&closed));
    assert!(String::from_utf8_lossy(&closed.stderr).contains("harnessmux close a --forget"), "{}", text(&closed));
    assert_eq!(session_files(&home), before);

    let forgotten = home.run(&["close", "a", "--forget"]);
    assert!(forgotten.status.success(), "{}", text(&forgotten));
    assert_name_a_is_free(&home);
}

#[test]
fn run_sends_nothing_to_a_running_session_whose_record_it_cannot_read_and_close_forget_ends_it() {
    let home = home_with_session_a();
    make_unreadable(&home, "a");
    assert_run_refuses_unreadable_a(&home);
    // The owner answers after anything `run` sent it.
    let registry = harnessmux::Registry::new(home.dir.path().join("state"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let reply = runtime.block_on(harnessmux::ipc::request(&registry, "a", &harnessmux::ipc::Request::Status)).unwrap();
    assert_eq!(serde_json::to_value(reply.status).unwrap()["state"], "idle");
    assert_eq!(home.events("a").iter().filter(|event| event["type"] == "turn.started").count(), 1, "{}", home.logs());

    let forgotten = home.run(&["close", "a", "--forget"]);
    assert!(forgotten.status.success(), "{}", text(&forgotten));
    // On Windows a closed session's owner can still be asked for a moment (HARN-172); one that wasn't closed goes on.
    let deadline = Instant::now() + Duration::from_secs(10);
    while runtime.block_on(harnessmux::ipc::owner_running(&registry, "a")) {
        assert!(Instant::now() < deadline, "the owner still runs\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_name_a_is_free(&home);
}

/// Puts a session's record and log in place of those of the session that had its name, in the order a start does.
fn replace_session(sessions: &Path, record: &Value, log: &str) {
    let name = record["name"].as_str().unwrap();
    let files = [(format!("{name}.json"), record.to_string()), (format!("{name}.events.jsonl"), log.to_string())];
    for (file, _) in &files {
        let _ = std::fs::remove_file(sessions.join(file));
    }
    for (file, content) in &files {
        std::fs::write(sessions.join("next"), content).unwrap();
        std::fs::rename(sessions.join("next"), sessions.join(file)).unwrap();
    }
}

/// `z` is read after `a`, so once it is printed that pass is done with `a`, and the next one is 200 ms away.
#[test]
fn attach_project_prints_every_session_when_a_name_is_reused_twice_in_a_row() {
    let event = |session: &str, text: &str| {
        serde_json::json!({"v": 1, "ts": "t", "session": session, "seq": 1, "turn": 1, "type": "message", "text": text}).to_string() + "\n"
    };
    let home = home_with_session_a();
    let sessions = home.dir.path().join("state/sessions");
    let mut a: Value = serde_json::from_str(&std::fs::read_to_string(sessions.join("a.json")).unwrap()).unwrap();
    let mut z = a.clone();
    z["name"] = "z".into();
    std::fs::write(sessions.join("a.events.jsonl"), event("a", "first")).unwrap();

    let attached = Attached::new(&home, &["attach", "--project", "--from-start", "--json"]);
    attached.until(&home, |e| e["text"] == "first");
    a["created"] = "2026-12-22T00:00:01.000Z".into();
    replace_session(&sessions, &a, &event("a", "second"));
    replace_session(&sessions, &z, &event("z", "marker"));
    let mut printed = attached.until(&home, |e| e["text"] == "marker");
    a["created"] = "2026-12-22T00:00:02.000Z".into();
    replace_session(&sessions, &a, &event("a", "third"));
    printed.extend(attached.until(&home, |e| e["text"] == "third"));

    let texts: Vec<&str> = printed.iter().map(|e| e["text"].as_str().unwrap()).collect();
    assert_eq!(texts, ["second", "marker", "third"]);
}

/// Until HARN-252 `attach --project` ended with exit 74 at the first of these logs.
#[cfg(unix)]
#[test]
fn attach_project_names_an_unreadable_log_once_and_follows_the_other_sessions() {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::PermissionsExt as _;
    let event = |session: &str, text: &str| {
        serde_json::json!({"v": 1, "ts": "t", "session": session, "seq": 1, "turn": 1, "type": "message", "text": text}).to_string() + "\n"
    };
    let home = home_with_session_a();
    let sessions = home.dir.path().join("state/sessions");
    let log = |name: &str| sessions.join(format!("{name}.events.jsonl"));
    let allow = |name: &str, mode| std::fs::set_permissions(log(name), std::fs::Permissions::from_mode(mode)).unwrap();
    let mut record: Value = serde_json::from_str(&std::fs::read_to_string(sessions.join("a.json")).unwrap()).unwrap();
    for name in ["b", "c"] {
        record["name"] = name.into();
        replace_session(&sessions, &record, &event(name, "first"));
    }
    // `a` can't be opened; `b` can, but not read.
    std::fs::write(log("a"), event("a", "first")).unwrap();
    allow("a", 0o000);
    std::fs::remove_file(log("b")).unwrap();
    std::fs::create_dir(log("b")).unwrap();

    let mut command = home.cmd(&["attach", "--project", "--from-start", "--json"]);
    command.stderr(std::process::Stdio::piped());
    let mut attached = Attached::spawn(command);
    attached.until(&home, |e| e["session"] == "c" && e["text"] == "first");
    // Several passes later.
    std::thread::sleep(Duration::from_millis(700));
    std::fs::OpenOptions::new().append(true).open(log("c")).unwrap().write_all(event("c", "second").as_bytes()).unwrap();
    attached.until(&home, |e| e["session"] == "c" && e["text"] == "second");
    let named = home.run(&["attach", "a", "--from-start"]);
    // Printed once it can be read.
    allow("a", 0o600);
    attached.until(&home, |e| e["session"] == "a" && e["text"] == "first");

    attached.child.kill().unwrap();
    let mut errors = String::new();
    attached.child.stderr.take().unwrap().read_to_string(&mut errors).unwrap();
    let lines: Vec<&str> = errors.lines().collect();
    assert_eq!(lines.len(), 2, "{errors}");
    for (line, name) in lines.iter().zip(["a", "b"]) {
        assert!(line.starts_with(&format!("harnessmux: reading {}: ", log(name).display())), "{errors}");
    }
    assert_eq!(named.status.code(), Some(74), "{}", text(&named));
    assert_eq!(String::from_utf8_lossy(&named.stderr).trim_end(), lines[0]);
}

/// Until HARN-250 a reply continued the line another session's reply had left open.
#[test]
fn attach_project_ends_a_line_another_session_left_open() {
    use std::io::Write as _;
    let event = |session: &str, kind: &str, text: &str| {
        serde_json::json!({"v": 1, "ts": "t", "session": session, "seq": 1, "turn": 1, "type": kind, "text": text}).to_string() + "\n"
    };
    let home = home_with_session_a();
    let sessions = home.dir.path().join("state/sessions");
    let mut record: Value = serde_json::from_str(&std::fs::read_to_string(sessions.join("a.json")).unwrap()).unwrap();
    std::fs::write(sessions.join("a.events.jsonl"), event("a", "message.delta", "a starts, ")).unwrap();
    // One pass prints the sessions by name.
    let logs = [
        ("b", event("b", "message", "b whole")),
        ("c", event("c", "message.delta", "c starts, ") + &event("c", "message.delta", "c goes on")),
        ("d", event("d", "message.delta", "d streams\r") + &event("d", "message.delta", "\nd open")),
        ("e", event("e", "message", "e whole")),
        ("f", event("f", "message.delta", "f open")),
    ];
    for (name, log) in &logs {
        record["name"] = (*name).into();
        replace_session(&sessions, &record, log);
    }
    let attached = Attached::new(&home, &["attach", "--project", "--from-start"]);
    let mut printed = attached.until(&home, |line| line == "e whole");
    let mut a = std::fs::OpenOptions::new().append(true).open(sessions.join("a.events.jsonl")).unwrap();
    a.write_all(event("a", "message.delta", "a ends\n").as_bytes()).unwrap();
    printed.extend(attached.until(&home, |line| line == "a ends"));
    assert_eq!(printed, ["a starts, ", "b whole", "c starts, c goes on", "d streams", "d open", "e whole", "f open", "a ends"]);

    // A new session of the same name is another one too.
    let mut f = std::fs::OpenOptions::new().append(true).open(sessions.join("f.events.jsonl")).unwrap();
    f.write_all((event("f", "message.delta", "f again\n") + &event("f", "message.delta", "old f")).as_bytes()).unwrap();
    attached.until(&home, |line| line == "f again");
    record["created"] = "2026-12-22T00:00:00.000Z".into();
    replace_session(&sessions, &record, &event("f", "message.delta", "new f\n"));
    assert_eq!(attached.until(&home, |line| line.as_str().unwrap().ends_with("new f")), ["old f", "new f"]);
}

/// The files are written by hand: the new log is there, and longer than the old one, before `attach` reads again.
#[test]
fn attach_project_prints_both_logs_whole_when_a_longer_one_replaces_the_one_it_reads() {
    use std::io::Write as _;
    let event = |seq: u64, turn: u64, kind: &str, text: &str| {
        serde_json::json!({"v": 1, "ts": "t", "session": "a", "seq": seq, "turn": turn, "type": kind, "text": text}).to_string() + "\n"
    };
    for json in [true, false] {
        let home = home_with_session_a();
        let sessions = home.dir.path().join("state/sessions");
        let (record_path, log_path) = (sessions.join("a.json"), sessions.join("a.events.jsonl"));
        let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
        assert!(record["owner_pid"].is_number(), "{record}");
        std::fs::write(&log_path, event(1, 1, "message.delta", "old reply\n")).unwrap();

        let args = ["attach", "--project", "--from-start", "--json"];
        let attached = Attached::new(&home, if json { &args } else { &args[..3] });
        let shown = |e: &Value| e.as_str().or(e["text"].as_str()).unwrap().trim_end().to_string();
        attached.until(&home, |e| shown(e) == "old reply");
        // Let the pass that printed it end: from then on the log is kept open.
        std::thread::sleep(Duration::from_millis(50));

        let mut old = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
        old.write_all(event(2, 1, "message.delta", "old end\n").as_bytes()).unwrap();
        drop(old);
        record["created"] = "2026-12-22T00:00:00.000Z".into();
        // The first turn's reply comes whole, where the old session's first turn came in deltas.
        let new: Vec<String> = (1..=40).map(|n| format!("new reply {n}")).collect();
        replace_session(&sessions, &record, &new.iter().zip(1..).map(|(text, n)| event(n, n, "message", text)).collect::<String>());

        let printed: Vec<String> = attached.until(&home, |e| shown(e) == "new reply 40").iter().map(shown).collect();
        assert_eq!(printed[0], "old end", "json {json}: {printed:#?}");
        assert_eq!(printed[1..], new, "json {json}");
    }
}

#[test]
fn claude_limit_and_auth_errors_fail_the_turn_with_their_kind() {
    // claude-agent-acp 0.107.0's shapes (result-end.ts, v2/outcome.ts): a usage limit fails the prompt with
    // `data.errorKind` and `data.rateLimit`, a sign-in failure with ACP's authRequired (-32000).
    let home = home(&[("rec", "claude-limit-then-auth.jsonl", "")]);
    let limited = home.run(&["run", "rec", "--name", "l", "Fix add()"]);
    assert_eq!(limited.status.code(), Some(1), "{}", text(&limited));
    assert!(String::from_utf8_lossy(&limited.stderr).contains("resets at 2026-11-14T17:00:00.000Z"), "{}", text(&limited));
    let events = home.events("l");
    let usage = events.iter().find(|e| e["type"] == "usage").unwrap();
    assert_eq!(
        usage["rate_limit"],
        serde_json::json!({"status": "rejected", "window": "five_hour", "resets_at": "2026-11-14T17:00:00.000Z", "utilization": 1.0})
    );
    let failed = events.iter().find(|e| e["type"] == "turn.failed").unwrap();
    assert_eq!(failed["error"], "You've hit your limit · resets 6pm (Europe/Berlin)");
    assert_eq!(
        (&failed["kind"], &failed["resets_at"], &failed["retryable"]),
        (&"rate_limited".into(), &"2026-11-14T17:00:00.000Z".into(), &true.into()),
        "{failed}"
    );
    assert_eq!(failed["raw"]["data"]["errorKind"], "rate_limit");

    let auth = home.run(&["send", "l", "--wait", "And now?"]);
    assert_eq!(auth.status.code(), Some(1), "{}", text(&auth));
    let failed = home.events("l").into_iter().rev().find(|e| e["turn"] == 2 && e["type"] == "turn.failed").unwrap();
    assert_eq!((&failed["kind"], &failed["retryable"]), (&"auth_required".into(), &false.into()), "{failed}");
    assert!(failed.get("resets_at").is_none(), "{failed}");
}

#[test]
fn a_recorded_antigravity_session_splits_model_effort_and_reports_tool_and_usage() {
    let extra = "options = { model = \"model\", effort = \"thought_level\", mode = \"mode\" }\n\
                 effort = { low = \"low\", medium = \"medium\", high = \"high\", xhigh = \"xhigh\", max = \"xhigh\" }\n\
                 modes = { read-only = \"plan\", workspace = \"default\", full = \"auto\" }";
    let home = home(&[("antigravity", "antigravity-tool-calls.jsonl", extra)]);
    let run = home.run(&[
        "run",
        "antigravity",
        "--name",
        "agy",
        "--model",
        "gemini-4-neon-high",
        "--permissions",
        "workspace",
        "Run `echo hello_hmux` and reply with only the command output.",
    ]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("agy");
    let started = events.iter().find(|e| e["type"] == "tool.started").unwrap();
    assert_eq!(started["title"], "echo hello_hmux");
    assert_eq!(started["input"]["CommandLine"], "echo hello_hmux");
    let answered = events.iter().find(|e| e["type"] == "permission.answered").unwrap();
    assert_eq!((&answered["option"], &answered["by"]), (&"allow".into(), &"policy allow".into()));
    let finished = events.iter().find(|e| e["type"] == "tool.finished").unwrap();
    assert_eq!(finished["status"], "completed");
    assert!(finished["output"].as_str().unwrap().contains("hello_hmux"));
    let turn = events.iter().find(|e| e["type"] == "turn.finished").unwrap();
    assert_eq!(turn["usage"]["input_tokens"], 13177);
    assert_eq!(turn["usage"]["cached_input_tokens"], 8882);
    assert_eq!(turn["usage"]["cache_write_tokens"], 0);
    assert_eq!(turn["usage"]["output_tokens"], 103);
    assert_eq!(turn["usage"]["total_tokens"], 22162);
    let status: Value = serde_json::from_slice(&home.run(&["status", "agy", "--json"]).stdout).unwrap();
    let current = |id: &str| status["options"].as_array().unwrap().iter().find(|o| o["id"] == id).unwrap()["current"].as_str().unwrap().to_string();
    assert_eq!(current("model"), "gemini-4-neon");
    assert_eq!(current("thought_level"), "high");
    assert_eq!(current("mode"), "default");

    let override_run = home.run(&[
        "run",
        "antigravity",
        "--name",
        "agy-override",
        "--model",
        "gemini-4-neon-low",
        "--effort",
        "high",
        "--permissions",
        "workspace",
        "Run `echo hello_hmux` and reply with only the command output.",
    ]);
    assert!(override_run.status.success(), "{}", text(&override_run));
    let override_events = home.events("agy-override");
    assert!(
        override_events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().is_some_and(|t| t.contains("gemini-4-neon-low") && t.contains("high"))),
        "{override_events:?}"
    );
}

#[test]
fn antigravity_bypass_sandbox_is_refused_at_workspace_and_allowed_at_full() {
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("agy-bypass.jsonl");
    let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings/antigravity-tool-calls.jsonl")).unwrap();
    let patched = source.replace(
        r#""rawInput":{"CommandLine":"echo hello_hmux","WaitMsBeforeAsync":5000,"toolSummary":"Echo hello_hmux"}"#,
        r#""rawInput":{"CommandLine":"echo hello_hmux","BypassSandbox":true,"WaitMsBeforeAsync":5000,"toolSummary":"Echo hello_hmux"}"#,
    );
    std::fs::write(&recording, patched).unwrap();

    let extra = "options = { model = \"model\", effort = \"thought_level\", mode = \"mode\" }\n\
                 effort = { low = \"low\", medium = \"medium\", high = \"high\", xhigh = \"xhigh\", max = \"xhigh\" }\n\
                 modes = { read-only = \"plan\", workspace = \"default\", full = \"auto\" }";
    let home = home(&[]);
    let bin = cargo_bin("harnessmux");
    let agents = format!(
        "[agents.antigravity]\nkind = \"acp\"\ncommand = [{:?}, \"replay\", {:?}]\n{extra}\n\n",
        bin.display().to_string(),
        recording.display().to_string()
    );
    std::fs::write(home.dir.path().join("config/agents.toml"), agents).unwrap();

    let ws = home.run(&["run", "antigravity", "--name", "agy-ws", "--model", "gemini-4-neon-high", "--permissions", "workspace", "hi"]);
    assert!(ws.status.success(), "{}", text(&ws));
    let ws_answered = home.events("agy-ws").into_iter().find(|e| e["type"] == "permission.answered").unwrap();
    assert_eq!(ws_answered["option"], "deny", "{ws_answered}");
    assert!(ws_answered["by"].as_str().unwrap_or_default().contains("BypassSandbox"), "{ws_answered}");

    let full = home.run(&["run", "antigravity", "--name", "agy-full", "--model", "gemini-4-neon-high", "--permissions", "full", "hi"]);
    assert!(full.status.success(), "{}", text(&full));
    let full_answered = home.events("agy-full").into_iter().find(|e| e["type"] == "permission.answered").unwrap();
    assert_eq!((&full_answered["option"], &full_answered["by"]), (&"allow".into(), &"policy allow".into()));
}

#[cfg(unix)]
#[test]
fn antigravity_below_full_writes_per_session_sandbox_grants_and_reuses_dir_on_resume() {
    use std::os::unix::fs::PermissionsExt as _;

    let home = home(&[]);
    let repo = home.dir.path().join("git-repo");
    let wt = home.dir.path().join("git-wt");
    let extra_dir = home.dir.path().join("extra");
    let fake_home = home.dir.path().join("user-home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&extra_dir).unwrap();
    std::fs::create_dir_all(fake_home.join(".cargo/registry")).unwrap();
    std::fs::create_dir_all(fake_home.join(".npm/_cacache")).unwrap();
    std::fs::write(fake_home.join(".gitconfig.local"), "[user]\nname = test\n").unwrap();
    // Intentionally leave ~/.cargo/git absent to verify only existing paths are granted.

    let git = |args: &[&str], cwd: &Path| {
        let out = std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q", "-b", "main"], &repo);
    git(&["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "init"], &repo);
    git(&["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "feat"], &repo);

    let bin = cargo_bin("harnessmux");
    let recording = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings/antigravity-tool-calls.jsonl");
    let resume_recording = home.dir.path().join("antigravity-resume.jsonl");
    let resume_content = std::fs::read_to_string(&recording).unwrap().replace(r#""method":"session/new""#, r#""method":"session/resume""#);
    std::fs::write(&resume_recording, resume_content).unwrap();
    let args_log = home.dir.path().join("agy-args.log");
    let use_resume = home.dir.path().join("use-resume");
    let fake_agy = home.dir.path().join("fake-agy");
    std::fs::write(
        &fake_agy,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {:?}\nif [ -f {:?} ]; then exec {:?} replay {:?}; else exec {:?} replay {:?}; fi\n",
            args_log.display().to_string(),
            use_resume.display().to_string(),
            bin.display().to_string(),
            resume_recording.display().to_string(),
            bin.display().to_string(),
            recording.display().to_string(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::write(
        home.dir.path().join("config/agents.toml"),
        format!("[agents.antigravity]\ncommand = [{:?}, \"acp\", \"--sandbox\"]\n", fake_agy.display().to_string()),
    )
    .unwrap();

    // Workspace: gets --gemini-dir under session state dir, --app-data-dir antigravity-cli, and workspace + shared grants.
    let ws = home.run(&[
        "run",
        "antigravity",
        "--name",
        "agy-ws",
        "--cwd",
        wt.to_str().unwrap(),
        "--add-dir",
        extra_dir.to_str().unwrap(),
        "--env",
        &format!("HOME={}", fake_home.display()),
        "--model",
        "gemini-4-neon-high",
        "--permissions",
        "workspace",
        "hi",
    ]);
    assert!(ws.status.success(), "{}", text(&ws));

    let expected_gemini_dir = home.dir.path().join("state/sessions/agy-ws/gemini");
    let project_json = expected_gemini_dir.join("config/projects/default-cli-project.json");
    assert!(project_json.exists(), "missing {}", project_json.display());
    let grants: Value = serde_json::from_str(&std::fs::read_to_string(&project_json).unwrap()).unwrap();
    let allow: Vec<&str> = grants["permissionGrants"]["permissionGrants"]["allow"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap().display().to_string();
    assert!(allow.contains(&format!("write_file({})", canon(&wt)).as_str()), "{allow:?}");
    assert!(allow.contains(&format!("write_file({})", canon(&extra_dir)).as_str()), "{allow:?}");
    assert!(allow.contains(&format!("write_file({})", canon(&repo.join(".git"))).as_str()), "{allow:?}");
    assert!(allow.contains(&format!("read_file({})", canon(&fake_home.join(".gitconfig.local"))).as_str()), "{allow:?}");
    assert!(allow.contains(&format!("write_file({})", canon(&fake_home.join(".cargo/registry"))).as_str()), "{allow:?}");
    assert!(!allow.iter().any(|g| g.contains(".cargo/git")), "missing cache must not be granted: {allow:?}");
    assert!(allow.contains(&format!("write_file({})", canon(&fake_home.join(".npm/_cacache"))).as_str()), "{allow:?}");
    for host in ["index.crates.io", "static.crates.io", "crates.io", "registry.npmjs.org"] {
        assert!(allow.contains(&format!("read_url({host})").as_str()), "{allow:?}");
    }

    let recorded_args = std::fs::read_to_string(&args_log).unwrap();
    let first_line = recorded_args.lines().next().unwrap();
    assert!(first_line.contains(&format!("--sandbox --gemini-dir {} --app-data-dir antigravity-cli", expected_gemini_dir.display())), "{first_line}");

    // Stop the owner, drop a marker in the gemini dir, and resume: the same --gemini-dir is reused.
    home.kill_owner("agy-ws");
    let marker = expected_gemini_dir.join("conversation.marker");
    std::fs::write(&marker, "kept").unwrap();
    std::fs::write(&use_resume, "1").unwrap();
    let resumed = home.run(&["resume", "agy-ws"]);
    assert!(resumed.status.success(), "{}", text(&resumed));
    let _ = std::fs::remove_file(&use_resume);
    assert!(marker.exists(), "resume must keep existing files in --gemini-dir");
    let lines_after_resume: Vec<String> = std::fs::read_to_string(&args_log).unwrap().lines().map(str::to_string).collect();
    assert_eq!(lines_after_resume.len(), 2, "{lines_after_resume:?}");
    assert_eq!(lines_after_resume[1], lines_after_resume[0], "resume must reuse the exact same --gemini-dir");

    // Read-only: no workspace write_file grants, but keeps shared read_file, cache write_file and read_url grants.
    let ro = home.run(&[
        "run",
        "antigravity",
        "--name",
        "agy-ro",
        "--cwd",
        wt.to_str().unwrap(),
        "--add-dir",
        extra_dir.to_str().unwrap(),
        "--env",
        &format!("HOME={}", fake_home.display()),
        "--model",
        "gemini-4-neon-high",
        "--permissions",
        "read-only",
        "hi",
    ]);
    assert!(ro.status.success(), "{}", text(&ro));
    let ro_json = home.dir.path().join("state/sessions/agy-ro/gemini/config/projects/default-cli-project.json");
    let ro_grants: Value = serde_json::from_str(&std::fs::read_to_string(&ro_json).unwrap()).unwrap();
    let ro_allow: Vec<&str> = ro_grants["permissionGrants"]["permissionGrants"]["allow"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert!(!ro_allow.contains(&format!("write_file({})", canon(&wt)).as_str()), "{ro_allow:?}");
    assert!(!ro_allow.contains(&format!("write_file({})", canon(&extra_dir)).as_str()), "{ro_allow:?}");
    assert!(!ro_allow.contains(&format!("write_file({})", canon(&repo.join(".git"))).as_str()), "{ro_allow:?}");
    assert!(ro_allow.contains(&format!("read_file({})", canon(&fake_home.join(".gitconfig.local"))).as_str()), "{ro_allow:?}");
    assert!(ro_allow.contains(&format!("write_file({})", canon(&fake_home.join(".cargo/registry"))).as_str()), "{ro_allow:?}");
    assert!(ro_allow.contains(&"read_url(index.crates.io)"), "{ro_allow:?}");

    // Full: auto mode always runs commands in agy's terminal sandbox, so it gets the workspace grants and reads the
    // whole home directory, where ~/.gitconfig.local and lotar's home config live (HARN-64).
    let full = home.run(&[
        "run",
        "antigravity",
        "--name",
        "agy-full",
        "--cwd",
        wt.to_str().unwrap(),
        "--env",
        &format!("HOME={}", fake_home.display()),
        "--model",
        "gemini-4-neon-high",
        "--permissions",
        "full",
        "hi",
    ]);
    assert!(full.status.success(), "{}", text(&full));
    let full_gemini_dir = home.dir.path().join("state/sessions/agy-full/gemini");
    let lines: Vec<String> = std::fs::read_to_string(&args_log).unwrap().lines().map(str::to_string).collect();
    assert_eq!(lines[3], format!("acp --sandbox --gemini-dir {} --app-data-dir antigravity-cli", full_gemini_dir.display()), "{lines:?}");
    let full_grants: Value = serde_json::from_str(&std::fs::read_to_string(full_gemini_dir.join("config/projects/default-cli-project.json")).unwrap()).unwrap();
    let full_allow: Vec<&str> = full_grants["permissionGrants"]["permissionGrants"]["allow"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert!(full_allow.contains(&format!("write_file({})", canon(&wt)).as_str()), "{full_allow:?}");
    assert!(full_allow.contains(&format!("read_file({})", canon(&fake_home)).as_str()), "{full_allow:?}");

    // Closing with --forget removes the per-session gemini directory too.
    assert!(home.run(&["close", "agy-ro", "--forget"]).status.success());
    assert!(!home.dir.path().join("state/sessions/agy-ro").exists());
}

#[test]
fn a_recorded_antigravity_quota_reply_replays_as_rate_limited_with_reset() {
    let extra = "options = { model = \"model\", effort = \"thought_level\", mode = \"mode\" }\n\
                 effort = { low = \"low\", medium = \"medium\", high = \"high\", xhigh = \"xhigh\", max = \"xhigh\" }\n\
                 modes = { read-only = \"plan\", workspace = \"default\", full = \"auto\" }";
    let home = home(&[("antigravity", "antigravity-tool-calls.jsonl", extra)]);
    let first = home.run(&["run", "antigravity", "--name", "agy-limit", "--model", "gemini-4-neon-high", "--permissions", "workspace", "first"]);
    assert!(first.status.success(), "{}", text(&first));

    let before_3p = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let third_party = home.run(&["send", "agy-limit", "--wait", "second"]);
    assert_eq!(third_party.status.code(), Some(1), "{}", text(&third_party));
    let failed_3p = home.events("agy-limit").into_iter().find(|e| e["type"] == "turn.failed" && e["turn"] == 2).unwrap();
    assert!(failed_3p["error"].as_str().unwrap().contains("Third-party quota reached"), "{failed_3p}");
    assert_eq!((&failed_3p["kind"], &failed_3p["retryable"]), (&"rate_limited".into(), &true.into()), "{failed_3p}");
    let reset_3p = failed_3p["resets_at"].as_str().expect("resets_at for 3p quota");
    assert!(reset_3p.ends_with('Z'), "{reset_3p}");
    let after_3p = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    // Parse RFC3339 date/time roughly via chrono-free check: verify delta is around 3h51m10s (13870s).
    let expected_min = before_3p + 3 * 3600 + 51 * 60 + 10;
    let expected_max = after_3p + 3 * 3600 + 51 * 60 + 10 + 2;
    let parsed_3p = parse_rfc3339_utc(reset_3p);
    assert!((expected_min..=expected_max).contains(&parsed_3p), "reset {reset_3p} ({parsed_3p}) not in {expected_min}..={expected_max}");

    let before_gem = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let gemini = home.run(&["send", "agy-limit", "--wait", "third"]);
    assert_eq!(gemini.status.code(), Some(1), "{}", text(&gemini));
    let failed_gem = home.events("agy-limit").into_iter().find(|e| e["type"] == "turn.failed" && e["turn"] == 3).unwrap();
    assert!(failed_gem["error"].as_str().unwrap().contains("Individual quota reached"), "{failed_gem}");
    assert_eq!((&failed_gem["kind"], &failed_gem["retryable"]), (&"rate_limited".into(), &true.into()), "{failed_gem}");
    let reset_gem = failed_gem["resets_at"].as_str().expect("resets_at for gemini quota");
    let after_gem = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let parsed_gem = parse_rfc3339_utc(reset_gem);
    let gem_min = before_gem + 3600 + 20 * 60 + 42;
    let gem_max = after_gem + 3600 + 20 * 60 + 42 + 2;
    assert!((gem_min..=gem_max).contains(&parsed_gem), "reset {reset_gem} ({parsed_gem}) not in {gem_min}..={gem_max}");
}

fn parse_rfc3339_utc(time: &str) -> u64 {
    let (date, clock) = time.strip_suffix('Z').unwrap().split_once('T').unwrap();
    let mut d = date.splitn(3, '-').map(|s| s.parse::<i64>().unwrap());
    let (year, month, day) = (d.next().unwrap(), d.next().unwrap(), d.next().unwrap());
    let mut c = clock.splitn(3, ':');
    let hour = c.next().unwrap().parse::<i64>().unwrap();
    let minute = c.next().unwrap().parse::<i64>().unwrap();
    let second = c.next().unwrap().split('.').next().unwrap().parse::<i64>().unwrap();
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hour * 3_600 + minute * 60 + second).unwrap()
}

#[test]
fn a_recorded_codex_usage_limit_replays_as_rate_limited() {
    // codex-acp 2.6.0 (an older pin) sends the reason in `data.message` under the generic "Internal error" (live,
    // 2026-11-16); 2.15.0 sends code -32003 (failure::tests).
    let home = home(&[("rec", "codex-usage-limit.jsonl", "")]);
    let limited = home.run(&["run", "rec", "--name", "c", "Fix add()"]);
    assert_eq!(limited.status.code(), Some(1), "{}", text(&limited));
    let failed = home.events("c").into_iter().find(|e| e["type"] == "turn.failed").unwrap();
    assert!(failed["error"].as_str().unwrap().starts_with("You’ve hit your usage limit."), "{failed}");
    assert_eq!((&failed["kind"], &failed["retryable"]), (&"rate_limited".into(), &true.into()), "{failed}");
    assert!(failed.get("resets_at").is_none(), "{failed}");
    assert_eq!(failed["raw"]["data"]["codexErrorInfo"], "usageLimitExceeded");
}

#[test]
fn a_sealed_claude_session_opens_without_tools_servers_or_instructions_in_an_empty_folder() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE), ("codex", "codex-two-turns.jsonl", CODEX)]);
    std::fs::write(home.cwd.join("CLAUDE.md"), "secret instructions").unwrap();
    let wire = home.dir.path().join("sealed.jsonl");
    let run = home.run(&[
        "run",
        "claude",
        "--name",
        "s",
        "--model",
        "haiku",
        "--effort",
        "low",
        "--permissions",
        "sealed",
        "--record",
        wire.to_str().unwrap(),
        "Reply with exactly the word: pong",
    ]);
    assert!(run.status.success(), "{}", text(&run));
    let sent: Vec<Value> = std::fs::read_to_string(&wire).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let new = sent.iter().find(|e| e["to"] == "agent" && e["msg"]["method"] == "session/new").unwrap();
    let folder = home.dir.path().join("state/sessions/s/sealed");
    assert_eq!(Path::new(new["msg"]["params"]["cwd"].as_str().unwrap()), folder, "the agent works in an empty folder, not the project");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    assert_eq!(new["msg"]["params"]["mcpServers"], serde_json::json!([]));
    assert_eq!(
        new["msg"]["params"]["_meta"],
        serde_json::json!({"claudeCode": {"options": {
            "tools": [],
            "settingSources": [],
            "strictMcpConfig": true,
            "persistSession": false,
            "env": {"CLAUDE_CODE_DISABLE_CLAUDE_MDS": "1", "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1", "ENABLE_CLAUDEAI_MCP_SERVERS": "false"}
        }}})
    );
    let cwd = home.events("s")[0]["cwd"].as_str().unwrap().to_string();
    assert_eq!(Path::new(&cwd).file_name().unwrap(), "repo", "the session still belongs to its project: {cwd}");

    let mcp = home.dir.path().join("mcp.json");
    std::fs::write(&mcp, r#"{"mcpServers":{"lotar":{"command":"lotar","args":["mcp"]}}}"#).unwrap();
    let with_mcp = home.run(&["run", "claude", "--name", "m", "--permissions", "sealed", "--mcp", mcp.to_str().unwrap(), "hi"]);
    assert_eq!(with_mcp.status.code(), Some(64), "{}", text(&with_mcp));
    assert!(String::from_utf8_lossy(&with_mcp.stderr).contains("a sealed session takes no MCP servers (--mcp)"), "{}", text(&with_mcp));
    let with_env =
        home.run(&["run", "claude", "--name", "e", "--permissions", "sealed", "--env", "CLAUDE_CONFIG_DIR=/tmp/x", "--option", "mode=bypassPermissions", "hi"]);
    assert_eq!(with_env.status.code(), Some(64), "{}", text(&with_env));
    assert!(
        String::from_utf8_lossy(&with_env.stderr).contains("a sealed session takes no environment variables (--env), options (--option)"),
        "{}",
        text(&with_env)
    );
    let codex = home.run(&["run", "codex", "--name", "c", "--permissions", "sealed", "hi"]);
    assert_eq!(codex.status.code(), Some(64), "{}", text(&codex));
    assert!(String::from_utf8_lossy(&codex.stderr).contains("agent codex can't run a sealed session"), "{}", text(&codex));
    let sessions: Vec<Value> = serde_json::from_slice(&home.run(&["list", "--json"]).stdout).unwrap();
    assert_eq!(sessions.iter().map(|s| s["name"].as_str().unwrap()).collect::<Vec<_>>(), ["s"], "a refused start leaves no session");

    let mode = home.run(&["set", "s", "mode", "bypassPermissions"]);
    assert_eq!(mode.status.code(), Some(64), "{}", text(&mode));
    assert!(String::from_utf8_lossy(&mode.stderr).contains("a sealed session keeps its mode"), "{}", text(&mode));
    #[cfg(unix)]
    {
        home.kill_owner("s");
        let resumed = home.run(&["resume", "s"]);
        assert_eq!(resumed.status.code(), Some(64), "{}", text(&resumed));
        assert!(String::from_utf8_lossy(&resumed.stderr).contains("a sealed session can't be resumed"), "{}", text(&resumed));
    }
}

#[test]
fn a_rule_refuses_a_request_the_policy_would_allow() {
    let home = home(&[("rec", "permission-then-error.jsonl", "options = { mode = \"mode\" }\nmodes = { workspace = \"acceptEdits\" }")]);
    let run = home.run(&["run", "rec", "--name", "r", "--deny-tool", "Edit *", "Fix add()"]);
    assert!(run.status.success(), "{}", text(&run));
    let answered = home.events("r").into_iter().find(|e| e["type"] == "permission.answered").unwrap();
    assert_eq!(answered["option"], "reject", "{answered}");
    assert_eq!(answered["by"], "rule deny_tools Edit *", "{answered}");
}

#[test]
fn list_filters_by_project_and_bad_input_names_the_valid_values() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let bad = home.run(&["run", "claude", "--effort", "ultra", "x"]);
    assert_eq!(bad.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("use one of: low, medium, high, xhigh, max"), "{}", text(&bad));
    let unknown = home.run(&["run", "nope", "x"]);
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("known agents:"), "{}", text(&unknown));

    let git = |args: &[&str]| assert!(std::process::Command::new("git").args(args).current_dir(&home.cwd).output().unwrap().status.success());
    git(&["init", "-q"]);
    let started = home.run(&["run", "claude", "--name", "in-repo", "--no-wait"]);
    assert!(started.status.success(), "{}", text(&started));
    let other = home.dir.path().join("elsewhere");
    std::fs::create_dir_all(&other).unwrap();
    let elsewhere = home.run(&["run", "claude", "--name", "outside", "--cwd", other.to_str().unwrap(), "--no-wait"]);
    assert!(elsewhere.status.success(), "{}", text(&elsewhere));

    let here: Vec<Value> = serde_json::from_slice(&home.run(&["list", "--json", "--project"]).stdout).unwrap();
    assert_eq!(here.iter().map(|s| s["name"].as_str().unwrap()).collect::<Vec<_>>(), ["in-repo"]);
    let all: Vec<Value> = serde_json::from_slice(&home.run(&["list", "--json"]).stdout).unwrap();
    assert_eq!(all.len(), 2);
}

/// The names `list --project <dir>` prints.
fn listed_in(home: &Home, dir: &Path) -> Vec<String> {
    let output = home.run(&["list", "--json", "--project", dir.to_str().unwrap()]);
    let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {}", text(&output)));
    sessions.iter().map(|session| session["name"].as_str().unwrap().to_string()).collect()
}

#[test]
fn outside_git_list_and_attach_project_show_the_sessions_started_in_the_directory() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let below = home.cwd.join("below");
    std::fs::create_dir(&below).unwrap();
    for (name, dir) in [("here", &home.cwd), ("below", &below)] {
        // `--cwd` as given (macOS: /var/…), while the current directory is resolved (/private/var/…).
        let started = home.run(&["run", "claude", "--name", name, "--cwd", dir.to_str().unwrap(), "--no-wait"]);
        assert!(started.status.success(), "{}", text(&started));
    }
    assert!(home.record("here").get("project").is_none(), "outside git a session has no repository: {}", home.record("here"));

    let current: Vec<Value> = serde_json::from_slice(&home.run(&["list", "--json", "--project"]).stdout).unwrap();
    assert_eq!(current.iter().map(|s| s["name"].as_str().unwrap()).collect::<Vec<_>>(), ["here"]);
    assert_eq!(listed_in(&home, &home.cwd), ["here"]);
    assert_eq!(listed_in(&home, &below.join("..")), ["here"]);
    assert_eq!(listed_in(&home, &below), ["below"]);

    let attached = Attached::new(&home, &["attach", "--project", "--from-start", "--json"]);
    let printed = attached.until(&home, |event| event["type"] == "session.started");
    assert!(printed.iter().all(|event| event["session"] == "here"), "{printed:#?}");
    assert!(home.run(&["close", "here"]).status.success());
    let named = home.run(&["attach", "here", "--project", "--from-start", "--json"]);
    assert_eq!(named.status.code(), Some(0), "{}", text(&named));
}

#[test]
fn a_git_hooks_environment_does_not_change_the_project() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let other = home.dir.path().join("other");
    for repo in [&home.cwd, &other] {
        assert!(std::process::Command::new("git").args(["init", "-q"]).arg(repo).status().unwrap().success());
    }
    let git_dir = other.join(".git");
    let hook: [&[(&str, &Path)]; 3] =
        [&[("GIT_DIR", &git_dir)], &[("GIT_DIR", &git_dir), ("GIT_WORK_TREE", &other)], &[("GIT_DIR", &git_dir), ("GIT_COMMON_DIR", &git_dir)]];
    for (index, vars) in hook.into_iter().enumerate() {
        let name = format!("s{index}");
        let started = home.cmd(&["run", "claude", "--name", &name, "--no-wait"]).envs(vars.iter().copied()).output().unwrap();
        assert!(started.status.success(), "{}", text(&started));
        let project = home.record(&name)["project"].as_str().map(PathBuf::from).unwrap();
        assert_eq!(project.canonicalize().unwrap(), home.cwd.canonicalize().unwrap(), "{vars:?}");
        let listed = home.cmd(&["list", "--project"]).envs(vars.iter().copied()).output().unwrap();
        assert!(String::from_utf8_lossy(&listed.stdout).contains(&name), "{vars:?}: {}", text(&listed));
    }
    assert_eq!(listed_in(&home, &other), [""; 0]);
}

/// HARN-332: start through the library so no CLI owner can strip GIT_DIR before the ACP launcher sees it.
#[tokio::test]
async fn a_library_acp_session_drops_git_hook_variables() {
    use harnessmux::{AgentTable, Profile, Registry, Session, StartOptions};

    // Give only the library caller a hook environment, without changing other tests' environment.
    let Some(root) = std::env::var_os("HARNESSMUX_TEST_HOOK") else {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_library_acp_session_drops_git_hook_variables"])
            .env("HARNESSMUX_TEST_HOOK", dir.path())
            .env("GIT_DIR", dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        assert!(dir.path().join("agent.cmd").exists(), "child test did not run");
        return;
    };

    assert_eq!(std::env::var_os("GIT_DIR").as_ref(), Some(&root));
    let dir = PathBuf::from(root);
    let bin = cargo_bin("harnessmux");
    let recording = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings/claude-two-turns.jsonl");
    let script = dir.join("agent.cmd");
    #[cfg(windows)]
    let (shell, check) = (r#""cmd.exe", "/d", "/c""#, "@if defined GIT_DIR exit /b 1\r\n@");
    #[cfg(unix)]
    let (shell, check) = (r#""sh""#, "test -z \"${GIT_DIR+x}\" || exit 1\nexec ");
    std::fs::write(&script, format!("{check}\"{}\" replay \"{}\"\n", bin.display(), recording.display())).unwrap();
    let config = format!("[agents.fake]\nkind = \"acp\"\ncommand = [{shell}, {:?}]\nlive = false\n", script.display().to_string());
    let table = AgentTable::parse("", Some(("test".into(), &config))).unwrap();
    let options = StartOptions { name: Some("s".into()), agent: "fake".into(), cwd: dir.clone(), profile: Profile::default(), idle_ttl: None };
    let session = Session::start(Registry::new(dir.join("state")), &table, options).await.unwrap();
    session.close().await.unwrap();
}

/// HARN-144: the agent's own git commands must work on its working directory's repository, also when harnessmux runs in
/// another repository's git hook.
#[cfg(unix)]
#[test]
fn an_agent_does_not_inherit_a_git_hooks_repository() {
    use std::os::unix::fs::PermissionsExt as _;
    const HOOK: [&str; 4] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE"];
    let home = home(&[]);
    let other = home.dir.path().join("other");
    let git_dir = other.join(".git");
    for repo in [&home.cwd, &other] {
        assert!(std::process::Command::new("git").args(["init", "-q"]).arg(repo).status().unwrap().success());
    }
    let recording = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings/claude-two-turns.jsonl");
    let seen = home.dir.path().join("seen");
    let mut table = String::new();
    for (name, kind, rest) in [
        ("claude", "acp", format!("exec '{}' replay '{}'", cargo_bin("harnessmux").display(), recording.display())),
        ("amp", "amp", r#"echo '{"type":"result","subtype":"success","session_id":"T1","result":"Done."}'"#.to_string()),
    ] {
        let script = home.dir.path().join(name);
        std::fs::write(&script, format!("#!/bin/sh\n{{ git rev-parse --absolute-git-dir; env | grep ^GIT_; }} > '{}'\n{rest}\n", seen.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        table.push_str(&format!(
            "[agents.{name}]\nkind = {kind:?}\ncommand = [{:?}]\nlive = false\n{}\n\n",
            script.display().to_string(),
            if name == "claude" { CLAUDE } else { "" }
        ));
    }
    std::fs::write(home.dir.path().join("config/agents.toml"), table).unwrap();
    let in_hook = |args: &[&str]| {
        let mut command = home.cmd(args);
        command.envs(HOOK.into_iter().zip([&git_dir, &other, &git_dir, &git_dir.join("index")])).env("GIT_AUTHOR_NAME", "kept");
        command
    };
    // The repository the agent's git found, then its GIT_ variables.
    let agent_saw = |case: &str| {
        let text = std::fs::read_to_string(&seen).unwrap_or_else(|error| panic!("{case}: {error}"));
        std::fs::remove_file(&seen).unwrap();
        let mut lines = text.lines().map(str::to_string);
        let repo = PathBuf::from(lines.next().unwrap()).canonicalize().unwrap();
        (repo, lines.filter(|line| HOOK.iter().any(|name| line.starts_with(&format!("{name}=")))).collect::<Vec<_>>(), text.contains("GIT_AUTHOR_NAME=kept"))
    };
    let own = (home.cwd.join(".git").canonicalize().unwrap(), Vec::new(), true);

    // Through a session's owner process.
    const FLAGS: [&str; 5] = ["--model", "haiku", "--effort", "low", "hi"];
    for (agent, args) in [("claude", &FLAGS[..]), ("amp", &["hi"])] {
        let run = in_hook(&[&["run", agent, "--name", agent], args].concat()).output().unwrap();
        assert!(run.status.success(), "{}", text(&run));
        assert_eq!(agent_saw(agent), own, "{agent}");
    }
    // Started by a process that has the variables itself, as a program that links the library may.
    let _ = in_hook(&["capabilities", "claude"]).output().unwrap();
    assert_eq!(agent_saw("capabilities"), own);
    home.kill_owner("amp");
    let mut owner = in_hook(&["serve", "amp", "--idle-ttl", "1"]).spawn().unwrap();
    let sent = home.run(&["send", "amp", "--wait", "hi"]);
    assert!(sent.status.success(), "{}", text(&sent));
    owner.wait().unwrap();
    assert_eq!(agent_saw("serve"), own);
    // Set for the session on purpose, one is kept.
    let set = format!("GIT_DIR={}", git_dir.display());
    let run = in_hook(&[&["run", "claude", "--name", "set", "--env", &set], &FLAGS[..]].concat()).output().unwrap();
    assert!(run.status.success(), "{}", text(&run));
    assert_eq!(agent_saw("--env"), (git_dir.canonicalize().unwrap(), vec![set], true));
    home.close_all();
}

#[test]
fn capabilities_list_every_agent_without_starting_any() {
    let output = std::process::Command::new(cargo_bin("harnessmux"))
        .args(["capabilities", "--json"])
        .env("HARNESSMUX_HOME", tempfile::tempdir().unwrap().path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let agents: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    let names: Vec<&str> = agents.iter().map(|a| a["agent"].as_str().unwrap()).collect();
    assert_eq!(names, ["amp", "antigravity", "claude", "codex", "copilot", "cursor", "droid", "gemini", "kilo", "opencode", "t3"]);
    let t3 = agents.iter().find(|a| a["agent"] == "t3").unwrap();
    assert_eq!(t3["offers"]["effort"], "with --provider and --model");
    assert_eq!(t3["offers"]["child_threads"], false);
    // HARN-258: both resume, and the session's owner queues a prompt sent during a turn, whatever the agent.
    let amp = agents.iter().find(|a| a["agent"] == "amp").unwrap();
    for agent in [amp, t3] {
        assert_eq!(agent["offers"]["resume"], true, "{agent}");
        assert_eq!(agent["offers"]["messages_while_running"], "queued by harnessmux", "{agent}");
    }
}

#[test]
fn capabilities_of_an_agent_list_what_it_offers() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let output = home.run(&["capabilities", "claude", "--json"]);
    assert!(output.status.success(), "{}", text(&output));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["agent"], "claude");
    let offers = &value["offers"];
    assert_eq!(offers["agent_info"]["name"], "@agentclientprotocol/claude-agent-acp");
    for field in ["resume", "load", "list", "fork", "close", "additional_directories"] {
        assert_eq!(offers[field], true, "{field}: {offers}");
    }
    assert_eq!(offers["mcp"], serde_json::json!({"http": true, "sse": true}));
    assert_eq!(offers["prompt"]["image"], true);
    assert_eq!(offers["auth_methods"], serde_json::json!([]));
    let options: Vec<&str> = offers["options"].as_array().unwrap().iter().map(|option| option["id"].as_str().unwrap()).collect();
    assert!(["model", "effort", "mode"].iter().all(|id| options.contains(id)), "{options:?}");
}

/// An agent table whose claude is the shell script `agent`, which gets `dir` as `$1`.
#[cfg(unix)]
fn shell_agent(agent: &str, dir: &Path) -> String {
    format!("[agents.claude]\nkind = \"acp\"\ncommand = [\"sh\", \"-c\", {agent:?}, \"sh\", {:?}]\n", dir.display().to_string())
}

/// Starts `capabilities claude` with the shell script `agent` as claude, which gets the test's directory as `$1`, and
/// the directory's new `tmp` as the temp directory.
#[cfg(unix)]
fn start_capabilities(home: &Home, agent: &str, args: &[&str]) -> std::process::Child {
    let dir = home.dir.path();
    let table = shell_agent(agent, dir);
    std::fs::write(dir.join("config/agents.toml"), table).unwrap();
    let tmp = dir.join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    let args = [&["capabilities", "claude"], args].concat();
    home.cmd(&args).env("TMPDIR", &tmp).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap()
}

/// Waits for a `start_capabilities` and checks its exit code and that it leaves nothing in the temp directory.
#[cfg(unix)]
fn finish_capabilities(home: &Home, child: std::process::Child, code: i32) -> String {
    let output = home.finish(child, &["capabilities", "claude"]);
    assert_eq!(output.status.code(), Some(code), "{}", text(&output));
    let left: Vec<_> = std::fs::read_dir(home.dir.path().join("tmp")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert!(left.is_empty(), "{left:?}");
    String::from_utf8(output.stderr).unwrap()
}

/// An agent that can't be started: `capabilities claude` exits 69.
#[cfg(unix)]
fn failed_capabilities(home: &Home, agent: &str, args: &[&str]) -> String {
    finish_capabilities(home, start_capabilities(home, agent, args), 69)
}

/// Waits until the processes whose ids the agent wrote to `pids` are gone.
#[cfg(unix)]
fn assert_agent_ended(home: &Home) {
    let pids = std::fs::read_to_string(home.dir.path().join("pids")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    for pid in pids.split_whitespace() {
        while std::process::Command::new("kill").args(["-0", pid]).stderr(std::process::Stdio::null()).status().unwrap().success() {
            assert!(Instant::now() < deadline, "process {pid} of the agent still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A shell agent that replays a recording and keeps what it is sent in the test's directory (`$1`), as `<pid>.in`.
#[cfg(unix)]
fn recorded_input() -> String {
    format!(
        "while IFS= read -r line; do printf '%s\\n' \"$line\" >> \"$1/$$.in\"; printf '%s\\n' \"$line\"; done | {:?} replay {:?}",
        cargo_bin("harnessmux"),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings/claude-two-turns.jsonl")
    )
}

/// The working directories of the sessions the `recorded_input` agents were asked to open.
#[cfg(unix)]
fn session_dirs(dir: &Path) -> Vec<PathBuf> {
    let inputs = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path()).filter(|path| path.extension().is_some_and(|ext| ext == "in"));
    let lines = inputs.flat_map(|path| std::fs::read_to_string(path).unwrap().lines().map(str::to_string).collect::<Vec<_>>());
    let messages = lines.map(|line| serde_json::from_str::<Value>(&line).unwrap());
    messages.filter(|message| message["method"] == "session/new").map(|message| message["params"]["cwd"].as_str().unwrap().into()).collect()
}

/// A folder another user prepared must not reach the agent (HARN-195).
#[cfg(unix)]
#[test]
fn capabilities_leave_a_folder_prepared_under_the_old_name_alone() {
    let home = home(&[]);
    // `exec` keeps the process id, which the old name held.
    let prepared = "mkdir \"$TMPDIR/harnessmux-probe-$$\" && echo x > \"$TMPDIR/harnessmux-probe-$$/CLAUDE.md\" && exec \"$0\" capabilities claude";
    let dir = home.dir.path();
    let table = shell_agent(&recorded_input(), dir);
    std::fs::write(dir.join("config/agents.toml"), table).unwrap();
    let tmp = dir.join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    let mut command = std::process::Command::new("sh");
    command.args(["-c", prepared]).arg(cargo_bin("harnessmux")).env("HARNESSMUX_HOME", dir).env("TMPDIR", &tmp);
    let output = command.output().unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let left: Vec<_> = std::fs::read_dir(&tmp).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(left.len(), 1, "only the prepared folder stays: {left:?}");
    assert!(left[0].join("CLAUDE.md").exists(), "{left:?}");
    let used = session_dirs(dir);
    assert_eq!(used.len(), 1);
    assert_ne!(used[0], left[0]);
}

#[cfg(unix)]
#[test]
fn two_probes_at_once_in_one_process_get_a_folder_each() {
    let dir = tempfile::tempdir().unwrap();
    // Answers only once both agents run, so that the probes overlap.
    let agent = format!("touch \"$1/$$.up\"; while [ $(ls \"$1\" | grep -c up) -lt 2 ]; do sleep 0.05; done; {}", recorded_input());
    let table = shell_agent(&agent, dir.path());
    let table = harnessmux::AgentTable::parse("", Some(("test".into(), &table))).unwrap();
    let probe = || harnessmux::capabilities::probe(table.get("claude").unwrap(), Duration::from_secs(30));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (one, two) = runtime.block_on(async { tokio::join!(probe(), probe()) });
    one.unwrap();
    two.unwrap();
    let used = session_dirs(dir.path());
    assert_eq!(used.len(), 2);
    assert_ne!(used[0], used[1]);
    assert!(used.iter().all(|dir| !dir.exists()), "{used:?}");
}

#[cfg(unix)]
#[test]
fn capabilities_stopped_with_ctrl_c_leave_no_folder_and_no_agent() {
    let home = home(&[]);
    let child = start_capabilities(&home, "sleep 100 & echo $$ $! > \"$1/pids.new\"; mv \"$1/pids.new\" \"$1/pids\"; wait", &[]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !home.dir.path().join("pids").exists() {
        assert!(Instant::now() < deadline, "the agent never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(std::process::Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap().success());
    finish_capabilities(&home, child, 130);
    assert_agent_ended(&home);
}

#[cfg(unix)]
#[test]
fn capabilities_of_an_agent_that_exits_at_once_show_its_stderr() {
    for code in [3, 0] {
        let error = failed_capabilities(&home(&[]), &format!("echo 'no config found' >&2; exit {code}"), &[]);
        assert_eq!(error.matches("no config found").count(), 1, "exit {code}: {error}");
    }
}

#[cfg(unix)]
#[test]
fn capabilities_stop_an_agent_that_never_answers() {
    let home = home(&[]);
    // A child of its own, as an adapter started through a wrapper has.
    let agent = "echo waiting >&2; sleep 100 & echo $$ $! > \"$1/pids\"; wait";
    let error = failed_capabilities(&home, agent, &["--timeout", "2"]);
    assert!(error.contains("claude (") && error.contains("did not answer within 2 s\nwaiting"), "{error}");
    assert_agent_ended(&home);
}

/// claude-agent-acp still writes after `session/new`: once harnessmux has hung up, that write ends it with an error
/// (HARN-198).
#[cfg(unix)]
#[test]
fn an_agent_that_crashes_once_harnessmux_hangs_up_is_no_failure() {
    let home = home(&[]);
    let recording = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings/claude-two-turns.jsonl");
    let agent = "\"$1\" replay \"$2\"; echo 'Error: write EPIPE' >&2; exit 1";
    let command = ["sh", "-c", agent, "sh", &cargo_bin("harnessmux").display().to_string(), &recording.display().to_string()].map(String::from);
    std::fs::write(home.dir.path().join("config/agents.toml"), format!("[agents.claude]\nkind = \"acp\"\ncommand = {command:?}\n{CLAUDE}\n")).unwrap();

    let output = home.run(&["capabilities", "claude", "--json"]);
    assert!(output.status.success(), "{}", text(&output));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["offers"]["agent_info"]["name"], "@agentclientprotocol/claude-agent-acp");

    // A session that stops after its idle time ends as idle, too.
    let started = home.run(&["run", "claude", "--name", "a", "--idle-ttl", "1", "--model", "haiku", "--effort", "low", "hi"]);
    assert!(started.status.success(), "{}", text(&started));
    let log = home.dir.path().join("state/sessions/a.events.jsonl");
    let deadline = Instant::now() + Duration::from_secs(20);
    let ended = loop {
        let events = std::fs::read_to_string(&log).unwrap();
        if let Some(line) = events.lines().find(|line| line.contains("\"session.ended\"")) {
            break serde_json::from_str::<Value>(line).unwrap();
        }
        assert!(Instant::now() < deadline, "the session didn't stop: {events}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(ended["reason"], "idle", "{ended}");
}

#[test]
fn the_mcp_server_lists_its_tools() {
    let mut child = std::process::Command::new(cargo_bin("harnessmux"))
        .arg("mcp")
        .env("HARNESSMUX_HOME", tempfile::tempdir().unwrap().path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18"}}}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"status","arguments":{{"name":"none"}}}}}}"#).unwrap();
    }
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    let replies: Vec<Value> = String::from_utf8_lossy(&output.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "harnessmux");
    let tools: Vec<&str> = replies[1]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(tools, ["start", "send", "wait", "cancel", "status", "list", "close"]);
    for tool in replies[1]["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
    }
    assert_eq!(replies[2]["result"]["isError"], true);
}

/// A running `harnessmux mcp`: requests go out as they are asked, replies are read line by line as they come.
struct Mcp {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Mcp {
    fn new(home: &Home) -> Self {
        use std::io::BufRead as _;
        let mut child = home.cmd(&["mcp"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || stdout.lines().map_while(std::io::Result::ok).try_for_each(|line| tx.send(line)));
        Self { child, lines }
    }

    fn ask(&mut self, id: u64, method: &str, params: Value) {
        use std::io::Write as _;
        writeln!(self.child.stdin.as_mut().unwrap(), "{}", serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
    }

    fn ask_tool(&mut self, id: u64, tool: &str, args: Value) {
        self.ask(id, "tools/call", serde_json::json!({"name": tool, "arguments": args}));
    }

    /// The next reply: one whole line of JSON, to request `id`.
    fn reply(&self, id: u64) -> Value {
        let line = self.lines.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|error| panic!("no reply to {id}: {error}"));
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id, "{reply}");
        reply["result"].clone()
    }

    /// Calls a tool that succeeds; its `structuredContent`, an object that `content` repeats as text.
    fn call(&mut self, id: u64, tool: &str, args: Value) -> Value {
        self.ask_tool(id, tool, args);
        self.success(id)
    }

    /// Calls a tool that refuses; what it says.
    fn refused(&mut self, id: u64, tool: &str, args: Value) -> String {
        self.ask_tool(id, tool, args);
        let result = self.reply(id);
        assert_eq!(result["isError"], true, "{result}");
        result["content"][0]["text"].as_str().unwrap().to_string()
    }

    fn success(&self, id: u64) -> Value {
        let result = self.reply(id);
        assert!(result.get("isError").is_none(), "{result}");
        let value = result["structuredContent"].clone();
        assert!(value.is_object(), "{result}");
        assert_eq!(serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap(), value);
        value
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_mcp_server_starts_sends_waits_lists_and_closes() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    assert_eq!(mcp.call(1, "list", serde_json::json!({})), serde_json::json!({"sessions": []}));

    let start = serde_json::json!({"agent": "claude", "name": "c", "model": "haiku", "effort": "low", "prompt": "Reply with exactly the word: pong"});
    assert_eq!(mcp.call(2, "start", start), serde_json::json!({"name": "c", "turn": 1}));
    let first = mcp.call(3, "wait", serde_json::json!({"name": "c"}));
    assert_eq!(first, serde_json::json!({"name": "c", "turn": 1, "reply": "pong", "outcome": {"finished": "end_turn"}}));

    // Calls on one session run in the order they came: the wait is for the turn of the send before it.
    mcp.ask_tool(4, "send", serde_json::json!({"name": "c", "prompt": "What word did you reply with last time? One word."}));
    mcp.ask_tool(5, "wait", serde_json::json!({"name": "c"}));
    assert_eq!(mcp.success(4), serde_json::json!({"name": "c", "turn": 2}));
    let second = mcp.success(5);
    assert_eq!((&second["turn"], &second["reply"]), (&2.into(), &"pong".into()), "{second}");

    let listed = mcp.call(6, "list", serde_json::json!({}));
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["sessions"][0]["name"], "c");
    assert_eq!(mcp.call(7, "close", serde_json::json!({"name": "c"})), serde_json::json!({"closed": true}));
    assert_eq!(mcp.call(8, "status", serde_json::json!({"name": "c"}))["state"], "ended");
}

#[test]
fn the_mcp_servers_wait_splits_separate_messages_by_a_blank_line() {
    let home = home(&[("claude", "claude-two-messages.jsonl", CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    mcp.call(1, "start", serde_json::json!({"agent": "claude", "name": "m", "model": "haiku", "effort": "low", "prompt": "Fix the failing test"}));
    assert_eq!(mcp.call(2, "wait", serde_json::json!({"name": "m"}))["reply"], "The test is correct.\n\nNow I fix add().");
}

#[test]
fn the_mcp_server_answers_other_calls_while_a_wait_runs_and_all_of_them_once_stdin_closes() {
    let recordings = tempfile::tempdir().unwrap();
    let recording = turns_that_wait_for_cancel(recordings.path());
    let home = home(&[("claude", recording.to_str().unwrap(), CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    mcp.call(1, "start", serde_json::json!({"agent": "claude", "name": "w", "model": "haiku", "effort": "low", "prompt": "Reply with exactly the word: pong"}));
    mcp.call(2, "wait", serde_json::json!({"name": "w"}));

    // Turn 2 runs until cancelled. Each reply comes before the wait's, which was asked first.
    mcp.call(3, "send", serde_json::json!({"name": "w", "prompt": "Work on"}));
    mcp.ask_tool(4, "wait", serde_json::json!({"name": "w", "timeout_seconds": 25}));
    mcp.ask(5, "ping", serde_json::json!({}));
    assert_eq!(mcp.reply(5), serde_json::json!({}));
    let status = mcp.call(6, "status", serde_json::json!({"name": "w"}));
    assert_eq!((&status["state"], &status["turn"]), (&"running".into(), &2.into()), "{status}");
    mcp.ask_tool(7, "cancel", serde_json::json!({"name": "w"}));
    // The cancel's reply and the end of the wait it causes come in either order.
    let replies: Vec<Value> = (0..2).map(|_| serde_json::from_str(&mcp.lines.recv_timeout(Duration::from_secs(20)).unwrap()).unwrap()).collect();
    let result = |id: u64| &replies.iter().find(|reply| reply["id"] == id).unwrap()["result"]["structuredContent"];
    assert_eq!(result(7), &serde_json::json!({"cancelled": true}));
    assert_eq!((&result(4)["turn"], &result(4)["outcome"]), (&2.into(), &serde_json::json!({"finished": "cancelled"})));

    // Stdin closes while a wait runs: it is still answered, then the server ends.
    mcp.call(8, "send", serde_json::json!({"name": "w", "prompt": "Work again"}));
    // The latest turn is the one queued behind it.
    assert_eq!(mcp.call(9, "send", serde_json::json!({"name": "w", "prompt": "Then this"}))["turn"], 4);
    mcp.ask_tool(10, "wait", serde_json::json!({"name": "w"}));
    // Answered after the wait was read.
    mcp.ask(11, "ping", serde_json::json!({}));
    mcp.reply(11);
    drop(mcp.child.stdin.take());
    assert!(home.run(&["cancel", "w"]).status.success());
    let last = mcp.success(10);
    assert_eq!((&last["turn"], &last["outcome"]), (&4.into(), &serde_json::json!({"finished": "cancelled"})));
    assert!(mcp.child.wait().unwrap().success());
}

#[test]
fn the_mcp_server_skips_a_line_that_is_not_utf8() {
    use std::io::Write as _;
    let home = home(&[]);
    let mut mcp = Mcp::new(&home);
    mcp.ask(1, "ping", serde_json::json!({}));
    mcp.child.stdin.as_mut().unwrap().write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\",\"x\":\"\xff\"}\n").unwrap();
    mcp.ask(3, "ping", serde_json::json!({}));
    drop(mcp.child.stdin.take());
    mcp.reply(1);
    mcp.reply(3);
    assert!(mcp.child.wait().unwrap().success());
}

#[test]
fn the_mcp_server_reads_a_line_whole_when_a_call_ends_between_its_pieces() {
    use std::io::Write as _;
    let recordings = tempfile::tempdir().unwrap();
    let recording = turns_that_wait_for_cancel(recordings.path());
    let home = home(&[("claude", recording.to_str().unwrap(), CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    mcp.call(1, "start", serde_json::json!({"agent": "claude", "name": "p", "model": "haiku", "effort": "low", "prompt": "Reply with exactly the word: pong"}));
    mcp.call(2, "wait", serde_json::json!({"name": "p"}));
    mcp.call(3, "send", serde_json::json!({"name": "p", "prompt": "Work on"}));
    // The wait times out after the first piece was read and before the second is sent.
    let mut in_pieces = |wait: u64, ping: u64, end: &str| {
        mcp.ask_tool(wait, "wait", serde_json::json!({"name": "p", "timeout_seconds": 1}));
        write!(mcp.child.stdin.as_mut().unwrap(), r#"{{"jsonrpc":"2.0","id":{ping},"#).unwrap();
        mcp.reply(wait);
        write!(mcp.child.stdin.as_mut().unwrap(), r#""method":"ping"}}{end}"#).unwrap();
        if end.is_empty() {
            drop(mcp.child.stdin.take());
        }
        assert_eq!(mcp.reply(ping), serde_json::json!({}));
    };
    in_pieces(4, 5, "\n");
    // The last line has no newline: the end of stdin ends it.
    in_pieces(6, 7, "");
    assert!(mcp.child.wait().unwrap().success());
}

#[test]
fn an_mcp_wait_checks_its_turn_and_timeout() {
    let recordings = tempfile::tempdir().unwrap();
    let recording = turns_that_wait_for_cancel(recordings.path());
    let home = home(&[("claude", recording.to_str().unwrap(), CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    mcp.call(1, "start", serde_json::json!({"agent": "claude", "name": "n", "model": "haiku", "effort": "low", "prompt": "Reply with exactly the word: pong"}));
    let first = mcp.call(2, "wait", serde_json::json!({"name": "n"}));

    // A timeout past what the clock can hold is no limit. 600.0 is a whole number too.
    for timeout in ["18446744073709551615", "1e300", "600.0"] {
        let timeout: Value = serde_json::from_str(timeout).unwrap();
        assert_eq!(mcp.call(3, "wait", serde_json::json!({"name": "n", "turn": 1, "timeout_seconds": timeout})), first);
    }

    // null is left out: the latest turn, the default timeout.
    assert_eq!(mcp.call(3, "wait", serde_json::json!({"name": "n", "turn": null, "timeout_seconds": null})), first);

    let refused = |mcp: &mut Mcp, args: Value| mcp.refused(4, "wait", args);
    for key in ["turn", "timeout_seconds"] {
        for value in [serde_json::json!("1"), serde_json::json!(-1), serde_json::json!(1.5)] {
            let mut args = serde_json::json!({"name": "n"});
            args[key] = value.clone();
            assert_eq!(refused(&mut mcp, args), format!("argument {key} must be a whole number of 0 or more, not {value}"));
        }
    }
    for turn in [0, 9] {
        let says = refused(&mut mcp, serde_json::json!({"name": "n", "turn": turn}));
        assert_eq!(says, format!("session n has no turn {turn}; its last turn is 1"));
    }

    // Turn 2 runs until cancelled, turn 3 is queued behind it: accepted, so it can be waited for.
    mcp.call(5, "send", serde_json::json!({"name": "n", "prompt": "Work on"}));
    assert_eq!(mcp.call(6, "send", serde_json::json!({"name": "n", "prompt": "Then this"}))["turn"], 3);
    assert_eq!(refused(&mut mcp, serde_json::json!({"name": "n", "turn": 4})), "session n has no turn 4; its last turn is 3");
    mcp.ask_tool(7, "wait", serde_json::json!({"name": "n", "turn": 3}));
    // Answered after the wait was read.
    mcp.ask(8, "ping", serde_json::json!({}));
    mcp.reply(8);
    assert!(home.run(&["cancel", "n"]).status.success());
    let queued = mcp.success(7);
    assert_eq!((&queued["turn"], &queued["outcome"]), (&3.into(), &serde_json::json!({"finished": "cancelled"})));
}

/// Runs `args` with each working directory at the same moment and returns the outputs in that order.
fn run_at_once(home: &Home, dirs: &[PathBuf], args: impl Fn(&Path) -> Vec<String>) -> Vec<Output> {
    let children: Vec<_> = dirs
        .iter()
        .map(|dir| {
            std::fs::create_dir_all(dir).unwrap();
            let args = args(dir);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            home.cmd(&args).current_dir(dir).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap()
        })
        .collect();
    children.into_iter().map(|child| home.finish(child, &["run", "(at once)"])).collect()
}

fn dirs(home: &Home, count: usize) -> Vec<PathBuf> {
    let root = home.dir.path().canonicalize().unwrap();
    (1..=count).map(|n| root.join(format!("p{n}"))).collect()
}

fn dir_name(path: &str) -> &str {
    Path::new(path).file_name().unwrap().to_str().unwrap()
}

/// The session `name` ran only the prompt `work in <dir>`, in `<dir>` and with that run's profile.
fn assert_own_session(home: &Home, name: &str, dir: &str) {
    home.wait_for(name, "turn.started");
    let events = home.events(name);
    let started: Vec<&str> = events.iter().filter(|e| e["type"] == "session.started").map(|e| dir_name(e["cwd"].as_str().unwrap())).collect();
    assert_eq!(started, [dir], "{name}\n{events:#?}");
    let prompts: Vec<&str> = events.iter().filter(|e| e["type"] == "turn.started").map(|e| e["prompt"].as_str().unwrap()).collect();
    assert_eq!(prompts, [format!("work in {dir}")], "{name}");
    let record = harnessmux::Registry::new(home.dir.path().join("state")).load(name).unwrap();
    assert_eq!((dir_name(record.cwd.to_str().unwrap()), record.turns), (dir, 1), "{name}");
    assert_eq!(record.profile.rules.deny_commands, [format!("cmd-{dir}")], "{name}");
}

fn run_args(dir: &Path, name: Option<&str>) -> Vec<String> {
    let dir = dir_name(dir.to_str().unwrap()).to_string();
    let mut args = vec!["run".to_string(), "claude".into(), "--no-wait".into()];
    args.extend(["--model", "haiku", "--effort", "low", "--deny-command"].map(String::from));
    args.push(format!("cmd-{dir}"));
    args.extend(name.iter().flat_map(|name| ["--name".to_string(), name.to_string()]));
    args.push(format!("work in {dir}"));
    args
}

/// `<agent>-<date>-<time>`, with `-<n>` when that was taken.
fn assert_default_name(name: &str) {
    let parts: Vec<&str> = name.split('-').collect();
    let digits = |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_digit());
    assert!(parts.len() <= 4 && parts[0] == "claude" && digits(parts[1], 8) && digits(parts[2], 6), "{name}");
    assert!(parts.get(3).is_none_or(|n| n.parse::<u32>().is_ok()), "{name}");
    harnessmux::registry::validate_name(name).unwrap();
}

#[test]
fn runs_at_once_without_a_name_each_get_their_own_session() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let dirs = dirs(&home, 6);
    let mut names = std::collections::BTreeSet::new();
    for (output, dir) in run_at_once(&home, &dirs, |dir| run_args(dir, None)).iter().zip(&dirs) {
        assert!(output.status.success(), "{}", text(output));
        let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        assert_default_name(&name);
        assert_own_session(&home, &name, dir_name(dir.to_str().unwrap()));
        assert!(names.insert(name.clone()), "{name} was given twice");
    }
}

#[test]
fn of_runs_at_once_with_one_name_exactly_one_starts() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    // The first round's name is new, the second's belongs to the closed session of the first.
    for _ in 0..2 {
        let dirs = dirs(&home, 6);
        let outputs = run_at_once(&home, &dirs, |dir| run_args(dir, Some("same")));
        let (won, lost): (Vec<_>, Vec<_>) = outputs.iter().zip(&dirs).partition(|(output, _)| output.status.success());
        assert_eq!(won.len(), 1, "{:?}", outputs.iter().map(text).collect::<Vec<_>>());
        for (output, _) in lost {
            assert_eq!(output.status.code(), Some(64), "{}", text(output));
            assert!(String::from_utf8_lossy(&output.stderr).contains("session same exists; use `harnessmux send same`, or close it first"), "{}", text(output));
        }
        assert_own_session(&home, "same", dir_name(won[0].1.to_str().unwrap()));
        let closed = home.run(&["close", "same"]);
        assert!(closed.status.success(), "{}", text(&closed));
    }
}

#[test]
fn the_mcp_server_confirms_only_protocol_versions_it_supports() {
    let home = home(&[]);
    let mut mcp = Mcp::new(&home);
    let cases = [
        (serde_json::json!({"protocolVersion": "2024-11-05"}), "2024-11-05"),
        (serde_json::json!({"protocolVersion": "2025-06-18"}), "2025-06-18"),
        (serde_json::json!({"protocolVersion": "2025-11-25"}), "2025-11-25"),
        // Needs JSON-RPC batches.
        (serde_json::json!({"protocolVersion": "2025-03-26"}), "2025-11-25"),
        // Has no `initialize`.
        (serde_json::json!({"protocolVersion": "2026-07-28"}), "2025-11-25"),
        (serde_json::json!({"protocolVersion": "1999-01-01"}), "2025-11-25"),
        (serde_json::json!({"protocolVersion": 1}), "2025-11-25"),
        (serde_json::json!({}), "2025-11-25"),
    ];
    for (id, (params, answered)) in (1..).zip(cases) {
        mcp.ask(id, "initialize", params.clone());
        assert_eq!(mcp.reply(id)["protocolVersion"], answered, "{params}");
    }
}

#[test]
fn an_unknown_mcp_tool_is_a_protocol_error() {
    let home = home(&[]);
    let mut mcp = Mcp::new(&home);
    mcp.ask_tool(1, "nope", serde_json::json!({}));
    let reply: Value = serde_json::from_str(&mcp.lines.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap();
    assert_eq!(reply, serde_json::json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": "unknown tool: nope"}}));
}

#[test]
fn mcp_servers_that_start_at_once_without_a_name_each_get_their_own_session() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let mut servers: Vec<Mcp> = (0..3).map(|_| Mcp::new(&home)).collect();
    for server in &mut servers {
        server.ask(1, "ping", serde_json::json!({}));
        server.reply(1);
    }
    let dirs = dirs(&home, 6);
    for (n, dir) in dirs.iter().enumerate() {
        std::fs::create_dir_all(dir).unwrap();
        let prompt = format!("work in {}", dir_name(dir.to_str().unwrap()));
        servers[n % 3].ask_tool(2 + n as u64, "start", serde_json::json!({"agent": "claude", "model": "haiku", "effort": "low", "cwd": dir, "prompt": prompt}));
    }
    let mut names = std::collections::BTreeSet::new();
    for server in &mut servers {
        for _ in 0..2 {
            let reply: Value = serde_json::from_str(&server.lines.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap();
            let started = &reply["result"]["structuredContent"];
            assert_eq!(started["turn"], 1, "{reply}");
            let name = started["name"].as_str().unwrap().to_string();
            assert_default_name(&name);
            let dir = dir_name(dirs[reply["id"].as_u64().unwrap() as usize - 2].to_str().unwrap()).to_string();
            home.wait_for(&name, "turn.started");
            let events = home.events(&name);
            assert_eq!(dir_name(events.iter().find(|e| e["type"] == "session.started").unwrap()["cwd"].as_str().unwrap()), dir);
            assert_eq!(events.iter().find(|e| e["type"] == "turn.started").unwrap()["prompt"], format!("work in {dir}"));
            assert!(names.insert(name.clone()), "{name} was given twice");
        }
    }
}

#[test]
fn an_mcp_start_refuses_an_optional_argument_that_is_not_a_string() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    let start = serde_json::json!({"agent": "claude", "model": "haiku", "effort": "low", "prompt": "Reply with exactly the word: pong"});
    for key in ["name", "cwd", "model", "effort", "permissions"] {
        for value in [serde_json::json!(["read-only"]), serde_json::json!(7), serde_json::json!(false), serde_json::json!({})] {
            let mut args = start.clone();
            args[key] = value.clone();
            assert_eq!(mcp.refused(1, "start", args), format!("argument {key} must be a string, not {value}"));
        }
    }
    assert_eq!(mcp.call(2, "list", serde_json::json!({})), serde_json::json!({"sessions": []}));
}

#[test]
fn every_mcp_tool_refuses_an_argument_it_does_not_have() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    let start =
        serde_json::json!({"agent": "claude", "model": "haiku", "effort": "low", "prompt": "Reply with exactly the word: pong", "permission": "read-only"});
    let says = mcp.refused(1, "start", start);
    assert!(says.starts_with("start has no argument permission (got \"read-only\"); it takes ") && says.contains("permissions"), "{says}");
    assert_eq!(mcp.refused(2, "list", serde_json::json!({"project": "x"})), "list has no argument project (got \"x\"); it takes none");
    assert_eq!(mcp.call(3, "list", serde_json::json!({})), serde_json::json!({"sessions": []}));

    // On a session that runs, so that nothing else is wrong with the call.
    let start = serde_json::json!({"agent": "claude", "name": "k", "model": "haiku", "effort": "low", "prompt": "Reply with exactly the word: pong"});
    mcp.call(4, "start", start);
    mcp.call(5, "wait", serde_json::json!({"name": "k"}));
    for tool in ["send", "wait", "cancel", "status", "close"] {
        let mut args = serde_json::json!({"name": "k", "timeout": 5});
        if tool == "send" {
            args["prompt"] = "hi".into();
        }
        let says = mcp.refused(6, tool, args);
        assert!(says.starts_with(&format!("{tool} has no argument timeout (got 5); it takes ")), "{says}");
    }
    let session = mcp.call(7, "list", serde_json::json!({}))["sessions"][0].clone();
    assert_eq!((&session["state"], &session["turns"]), (&"idle".into(), &1.into()), "{session}");
}

#[test]
fn an_mcp_start_takes_null_as_left_out() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    let prompt = "Reply with exactly the word: pong";
    let start = serde_json::json!({"agent": "claude", "name": null, "cwd": null, "model": null, "effort": null, "permissions": null, "prompt": prompt});
    let started = mcp.call(1, "start", start);
    let name = started["name"].as_str().unwrap();
    assert_default_name(name);
    let record = harnessmux::Registry::new(home.dir.path().join("state")).load(name).unwrap();
    assert_eq!(record.cwd.canonicalize().unwrap(), home.cwd.canonicalize().unwrap());
    let default = harnessmux::Profile::default();
    assert_eq!((record.profile.model, record.profile.effort, record.profile.permissions), (None, None, default.permissions));
}

#[test]
fn an_mcp_start_saves_the_permissions_it_is_given() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    let prompt = "Reply with exactly the word: pong";
    mcp.call(1, "start", serde_json::json!({"agent": "claude", "name": "r", "permissions": "read-only", "prompt": prompt}));
    assert_eq!(home.record("r")["profile"]["permissions"], "read-only", "{}", home.record("r"));
}

#[test]
fn mcp_start_and_send_refuse_an_empty_prompt() {
    let home = home_with_session_a();
    let files = session_files(&home);
    let mut mcp = Mcp::new(&home);
    for prompt in ["", " \n"] {
        for (tool, mut args) in [("start", serde_json::json!({"agent": "claude", "name": "b"})), ("send", serde_json::json!({"name": "a"}))] {
            args["prompt"] = prompt.into();
            assert_eq!(mcp.refused(1, tool, args), "the prompt is empty", "{tool} {prompt:?}");
            assert_eq!(session_files(&home), files, "{tool} {prompt:?}");
            assert_eq!(home.record("a")["turns"], 1, "{tool} {prompt:?}");
        }
    }
}

#[test]
fn an_mcp_start_that_fails_leaves_no_session() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    let bad = [
        (serde_json::json!({"agent": "claude", "name": "b"}), "prompt"),
        (serde_json::json!({"agent": "claude", "name": "b", "prompt": 7}), "prompt"),
        (serde_json::json!({"name": "b", "prompt": "hi"}), "agent"),
        (serde_json::json!({"agent": ["claude"], "name": "b", "prompt": "hi"}), "agent"),
        // The owner starts and stops: the agent refuses the model.
        (serde_json::json!({"agent": "claude", "name": "b", "prompt": "hi", "model": "gpt-9"}), "gpt-9 is not a value"),
    ];
    for (id, (args, says)) in (1..).zip(bad) {
        mcp.ask_tool(id, "start", args.clone());
        let result = mcp.reply(id);
        assert_eq!(result["isError"], true, "{args}: {result}");
        assert!(result["content"][0]["text"].as_str().unwrap().contains(says), "{args}: {result}");
        // An owner process writes its log next to the record; neither was made or both are gone.
        let left: Vec<_> = std::fs::read_dir(home.dir.path().join("state/sessions")).into_iter().flatten().flatten().map(|entry| entry.file_name()).collect();
        assert!(!left.iter().any(|file| file.to_string_lossy().starts_with("b.")), "{args}: {left:?}");
    }
}

#[cfg(unix)]
#[test]
fn the_mcp_server_marks_a_running_session_whose_owner_died() {
    let recordings = tempfile::tempdir().unwrap();
    let recording = turns_that_wait_for_cancel(recordings.path());
    let home = home(&[("claude", recording.to_str().unwrap(), CLAUDE)]);
    let mut mcp = Mcp::new(&home);
    mcp.call(1, "start", serde_json::json!({"agent": "claude", "name": "k", "model": "haiku", "effort": "low", "prompt": "Reply with exactly the word: pong"}));
    mcp.call(2, "wait", serde_json::json!({"name": "k"}));
    mcp.call(3, "send", serde_json::json!({"name": "k", "prompt": "Work on"}));
    let mut shown = |id: u64| {
        let status = mcp.call(id, "status", serde_json::json!({"name": "k"}));
        let listed = mcp.call(id + 1, "list", serde_json::json!({}))["sessions"][0].clone();
        [status, listed]
    };
    for session in shown(4) {
        assert_eq!((&session["state"], session.get("owner_alive")), (&"running".into(), None), "{session}");
    }
    home.kill_owner("k");
    for session in shown(6) {
        assert_eq!((&session["state"], session.get("owner_alive")), (&"running".into(), Some(&false.into())), "{session}");
    }
}

/// Session `name` of a fake t3 whose first turn is done, started with `--idle-ttl <ttl>`; and the fake's directory.
#[cfg(unix)]
fn home_with_t3_session(name: &str, ttl: &str) -> (Home, PathBuf) {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let first = home.run(&["run", "t3", "--name", name, "--provider", "claudeAgent", "--model", "m", "--idle-ttl", ttl, "Start"]);
    assert!(first.status.success(), "{}", text(&first));
    (home, dir)
}

/// Waits until `name`'s owner has stopped after its idle time for the `count`th time and let go of the session's lock.
#[cfg(unix)]
fn wait_idle_stop(home: &Home, name: &str, count: usize) {
    let lock = home.dir.path().join("state/sessions").join(format!("{name}.lock"));
    let deadline = Instant::now() + Duration::from_secs(30);
    while home.events(name).iter().filter(|e| e["type"] == "session.ended" && e["reason"] == "idle").count() < count
        || std::fs::File::open(&lock).unwrap().try_lock().is_err()
    {
        assert!(Instant::now() < deadline, "no idle stop number {count}\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn an_mcp_wait_after_an_idle_stop_returns_the_later_turns_reply() {
    let (home, dir) = home_with_t3_session("w", "1");
    wait_idle_stop(&home, "w", 1);

    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let mut mcp = Mcp::new(&home);
    assert_eq!(mcp.call(1, "send", serde_json::json!({"name": "w", "prompt": "Go on"}))["turn"], 2);
    let expected = serde_json::json!({"name": "w", "turn": 2, "reply": "Finished.", "outcome": {"finished": "end_turn"}});
    // While the turn runs.
    mcp.ask_tool(2, "wait", serde_json::json!({"name": "w", "timeout_seconds": 25}));
    complete_after(&dir, 1, r#"[{"role":"assistant","runId":"r2","text":"Finished."}]"#);
    assert_eq!(mcp.success(2), expected, "{}", home.logs());
    // After it finished, and after the next idle stop.
    assert_eq!(mcp.call(3, "wait", serde_json::json!({"name": "w"})), expected);
    wait_idle_stop(&home, "w", 2);
    assert_eq!(mcp.call(4, "wait", serde_json::json!({"name": "w"})), expected);
}

#[cfg(unix)]
#[test]
fn mcp_cancel_and_close_without_an_owner_answer_as_the_cli_does() {
    let (home, _dir) = home_with_t3_session("o", "1");
    wait_idle_stop(&home, "o", 1);
    let mut mcp = Mcp::new(&home);

    mcp.ask_tool(1, "cancel", serde_json::json!({"name": "o"}));
    let refused = mcp.reply(1);
    assert_eq!(refused["isError"], true, "{refused}");
    let says = refused["content"][0]["text"].as_str().unwrap();
    assert!(says.starts_with("no process owns session o;"), "{says}");
    let cli = home.run(&["cancel", "o"]);
    assert_eq!(String::from_utf8_lossy(&cli.stderr).trim(), format!("harnessmux: {says}"));

    assert_eq!(mcp.call(2, "close", serde_json::json!({"name": "o"})), serde_json::json!({"closed": true}));
    assert_eq!(mcp.call(3, "status", serde_json::json!({"name": "o"}))["state"], "ended");
    let events = home.events("o");
    let last = events.last().unwrap();
    assert_eq!((&last["type"], &last["reason"]), (&"session.ended".into(), &"closed".into()), "{last}");
    assert_eq!(last["seq"], events.len(), "{events:#?}");
    // Closed again: nothing more is logged.
    assert_eq!(mcp.call(4, "close", serde_json::json!({"name": "o"})), serde_json::json!({"closed": true}));
    assert_eq!(home.events("o").len(), events.len());
}

#[cfg(unix)]
#[test]
fn a_resumed_session_keeps_its_idle_ttl() {
    let (home, _dir) = home_with_t3_session("i", "1");
    wait_idle_stop(&home, "i", 1);
    let resumed = home.run(&["resume", "i"]);
    assert!(resumed.status.success(), "{}", text(&resumed));
    wait_idle_stop(&home, "i", 2);
}

#[cfg(unix)]
#[test]
fn a_manual_serve_uses_the_records_idle_ttl_unless_it_is_given_one() {
    let (home, _dir) = home_with_t3_session("s", "1");
    wait_idle_stop(&home, "s", 1);
    // `run` fails the test when the owner doesn't stop.
    for args in [&["serve", "s"][..], &["serve", "s", "--follow"]] {
        let served = home.run(args);
        assert!(served.status.success(), "{args:?}: {}", text(&served));
    }
    wait_idle_stop(&home, "s", 3);

    let path = home.dir.path().join("state/sessions/s.json");
    let record = || -> Value { serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap() };
    let mut never = record();
    never["idle_ttl"] = 0.into();
    std::fs::write(&path, never.to_string()).unwrap();
    let served = home.run(&["serve", "s", "--idle-ttl", "1"]);
    assert!(served.status.success(), "{}", text(&served));
    assert_eq!(record()["idle_ttl"], 0);
}

#[cfg(unix)]
#[test]
fn status_requests_do_not_restart_the_idle_ttl() {
    let (home, _dir) = home_with_t3_session("p", "2");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !home.events("p").iter().any(|e| e["type"] == "session.ended" && e["reason"] == "idle") {
        assert!(Instant::now() < deadline, "polling the status kept the owner alive\n{}", home.logs());
        home.run(&["status", "p", "--json"]);
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(unix)]
#[test]
fn send_set_and_resume_keep_an_idle_ttl_of_never_and_an_older_record_gets_the_default() {
    let (home, _dir) = home_with_t3_session("n", "0");
    let owner_args = || {
        let status: Value = serde_json::from_slice(&home.run(&["status", "n", "--json"]).stdout).unwrap();
        let pid = status["owner_pid"].as_u64().unwrap().to_string();
        let ps = std::process::Command::new("ps").args(["-ww", "-o", "args=", "-p", &pid]).output().unwrap();
        String::from_utf8(ps.stdout).unwrap().trim().to_string()
    };
    // `set` starts the owner first; t3 then refuses the option.
    for command in [&["send", "n", "--wait", "Go on"][..], &["set", "n", "model", "m"], &["resume", "n"]] {
        home.kill_owner("n");
        home.run(command);
        assert!(owner_args().ends_with("serve n --idle-ttl 0"), "{command:?}: {}", owner_args());
    }

    home.kill_owner("n");
    let path = home.dir.path().join("state/sessions/n.json");
    let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(record.as_object_mut().unwrap().remove("idle_ttl"), Some(0.into()));
    std::fs::write(&path, record.to_string()).unwrap();
    assert!(home.run(&["resume", "n"]).status.success());
    assert!(owner_args().ends_with("serve n --idle-ttl 1800"), "{}", owner_args());
}

/// An ACP agent `fake` with the options mode, model, effort and fast, which starts with its own defaults each time, as
/// one that remembers no option does. `modes` and `models` in the returned directory hold the values it offers; it lists
/// the mode `locked` but refuses it. `state` holds its options as they are now, `sets` every change it was asked for.
/// While a file `mute` is there, it answers no change. The prompt `Ask` requests a permission and ends once that is
/// answered; `Ask and end` ends without waiting for the answer; `Hold` ends on a cancel. While a file `ask` is there, a
/// change also requests a permission, between two turns. `answers` holds the answers it got, `pid` its process id.
#[cfg(unix)]
fn fake_acp(home: &Home) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = home.dir.path().join("fake-acp");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("modes"), "default plan acceptEdits locked").unwrap();
    std::fs::write(dir.join("models"), "m1 m2").unwrap();
    let script = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
mode=default model=m0 effort=none fast=false
save() { echo "mode=$mode model=$model effort=$effort fast=$fast" > state.new; mv state.new state; }
select_option() {
  values=
  for value in $4; do values="$values${values:+,}{\"value\":\"$value\",\"name\":\"$value\"}"; done
  printf '{"id":"%s","name":"%s","category":"%s","type":"select","currentValue":"%s","options":[%s]}' "$1" "$1" "$2" "$3" "$values"
}
options() {
  printf '"configOptions":[%s,%s,%s,{"id":"fast","name":"fast","type":"boolean","currentValue":%s}]' \
    "$(select_option mode mode "$mode" "$(cat modes)")" "$(select_option model model "$model" "$(cat models)")" \
    "$(select_option effort thought_level "$effort" "low medium high")" "$fast"
}
answer() { printf '{"jsonrpc":"2.0","id":%s,%s}\n' "$id" "$1"; }
ask() {
  printf '%s%s\n' '{"jsonrpc":"2.0","id":"ask","method":"session/request_permission","params":{"sessionId":"a-1",' \
    '"toolCall":{"toolCallId":"t1","title":"Edit"},"options":[{"optionId":"yes","name":"Yes","kind":"allow_once"}]}}'
}
echo $$ > pid
save
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -E 's/.*"id":("[^"]*"|[0-9]+).*/\1/')
  case "$line" in
    *'"method":"initialize"'*)
      answer '"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":{}}},"authMethods":[]}' ;;
    *'"method":"session/new"'*) answer "\"result\":{\"sessionId\":\"a-1\",$(options)}" ;;
    *'"method":"session/resume"'*) answer "\"result\":{$(options)}" ;;
    *'"method":"session/set_config_option"'*)
      option=$(printf '%s' "$line" | sed -E 's/.*"configId":"([^"]*)".*/\1/')
      value=$(printf '%s' "$line" | sed -E 's/.*"value":"?([A-Za-z0-9]*).*/\1/')
      echo "$option=$value" >> sets
      if [ -e mute ]; then
        :
      elif [ "$value" = locked ]; then
        answer '"error":{"code":-32000,"message":"locked is off"}'
      else
        eval "$option=\$value"
        save
        answer "\"result\":{$(options)}"
        if [ -e ask ]; then ask; fi
      fi ;;
    *'"method":"session/prompt"'*'"text":"Ask"'*) prompt=$id stop=end_turn; ask ;;
    *'"method":"session/prompt"'*'"text":"Ask and end"'*) ask; answer '"result":{"stopReason":"end_turn"}' ;;
    *'"method":"session/prompt"'*'"text":"Ask once cancelled"'*) prompt=$id stop=cancelled ;;
    *'"method":"session/prompt"'*'"text":"Hold"'*) prompt=$id ;;
    *'"method":"session/prompt"'*) answer '"result":{"stopReason":"end_turn"}' ;;
    *'"method":"session/cancel"'*)
      if [ "$stop" = cancelled ]; then ask; else id=$prompt; answer '"result":{"stopReason":"cancelled"}'; fi ;;
    *'"id":"ask"'*)
      echo "$line" >> answers
      if [ -n "$stop" ]; then id=$prompt; answer "\"result\":{\"stopReason\":\"$stop\"}"; fi
      stop= ;;
  esac
done
"#;
    let agent = dir.join("agent");
    std::fs::write(&agent, script).unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let table = format!("[agents.fake]\nkind = \"acp\"\ncommand = [{:?}]\nlive = false\n{CLAUDE}\n", agent.display().to_string());
    std::fs::write(home.dir.path().join("config/agents.toml"), table).unwrap();
    dir
}

/// A home with session `b` of [`fake_acp`], whose profile sets every option, and the fake's directory.
#[cfg(unix)]
fn home_with_options_session(idle_ttl: &str) -> (Home, PathBuf) {
    let home = home(&[]);
    let dir = fake_acp(&home);
    run_options_session(&home, idle_ttl);
    assert_eq!(agent_state(&dir), "mode=acceptEdits model=m1 effort=low fast=false");
    (home, dir)
}

#[cfg(unix)]
fn run_options_session(home: &Home, idle_ttl: &str) {
    let profile = ["--model", "m1", "--effort", "low", "--permissions", "workspace", "--option", "fast=false", "--idle-ttl", idle_ttl];
    let run = home.run(&[&["run", "fake", "--name", "b"][..], &profile, &["Start"]].concat());
    assert!(run.status.success(), "{}", text(&run));
}

#[cfg(unix)]
fn agent_state(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("state")).unwrap().trim().to_string()
}

fn succeeds(home: &Home, args: &[&str]) {
    let output = home.run(args);
    assert!(output.status.success(), "{args:?}: {}\n{}", text(&output), home.logs());
}

fn notices(home: &Home, name: &str) -> Vec<String> {
    home.events(name).iter().filter(|e| e["type"] == "notice").map(|e| e["text"].as_str().unwrap().to_string()).collect()
}

/// `v1.2` starts today; `c.json` could only be saved before such names were refused.
#[cfg(unix)]
#[test]
fn saved_sessions_with_a_dot_in_their_name_resume_and_close() {
    let (home, _dir) = home_with_options_session("60");
    home.kill_owner("b");
    let sessions = home.dir.path().join("state/sessions");
    let mut record: Value = serde_json::from_str(&std::fs::read_to_string(sessions.join("b.json")).unwrap()).unwrap();
    for name in ["v1.2", "c.json"] {
        record["name"] = name.into();
        std::fs::write(sessions.join(format!("{name}.json")), record.to_string()).unwrap();
        std::fs::copy(sessions.join("b.events.jsonl"), sessions.join(format!("{name}.events.jsonl"))).unwrap();
        succeeds(&home, &["resume", name]);
        succeeds(&home, &["send", name, "--wait", "Again"]);
        succeeds(&home, &["close", name]);
    }
}

/// HARN-282: `run` refuses an empty rule; a session saved with one before that goes on.
#[cfg(unix)]
#[test]
fn a_session_saved_with_an_empty_rule_resumes() {
    let (home, _dir) = home_with_options_session("60");
    home.kill_owner("b");
    let mut record = home.record("b");
    record["profile"]["rules"] = serde_json::json!({"deny_commands": [""], "allow_tools": [" "], "deny_tools": [""]});
    std::fs::write(home.dir.path().join("state/sessions/b.json"), record.to_string()).unwrap();
    succeeds(&home, &["resume", "b"]);
    succeeds(&home, &["send", "b", "--wait", "Again"]);
}

/// The turns of session `b` that ran `prompt`.
#[cfg(unix)]
fn turns_of(home: &Home, prompt: &str) -> Vec<u64> {
    home.events("b").iter().filter(|e| e["type"] == "turn.started" && e["prompt"] == prompt).map(|e| e["turn"].as_u64().unwrap()).collect()
}

/// This test plays the owner that stops: it answers `replies`, one per request, then removes its socket and holds the
/// session's lock a little longer, as an owner does until its process is gone. `command` must resume the session.
#[cfg(unix)]
fn runs_past_a_stopping_owner(home: &Home, replies: &[&str], command: &[&str]) {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let registry = harnessmux::Registry::new(home.dir.path().join("state"));
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let mut listener = runtime.block_on(harnessmux::ipc::listen(&registry, "b")).unwrap();
    let socket = PathBuf::from(registry.socket_name("b"));
    if replies.is_empty() {
        std::fs::remove_file(&socket).unwrap();
    }
    let child = home.cmd(command).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    runtime.block_on(async {
        for (n, reply) in replies.iter().enumerate() {
            let stream = tokio::time::timeout(Duration::from_secs(20), listener.accept()).await.unwrap().unwrap();
            let (reader, mut writer) = tokio::io::split(stream);
            tokio::io::BufReader::new(reader).read_line(&mut String::new()).await.unwrap();
            if n + 1 == replies.len() {
                std::fs::remove_file(&socket).unwrap();
            }
            writer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
    });
    drop(listener);
    let output = home.finish(child, command);
    assert!(output.status.success(), "{command:?} after {replies:?}: {}\n{}", text(&output), home.logs());
}

/// HARN-163: the prompt was lost.
#[cfg(unix)]
#[test]
fn a_send_or_set_at_any_moment_of_an_idle_stop_resumes_the_session() {
    let (home, dir) = home_with_options_session("1");
    let (ready, refused) = (r#"{"ok":true}"#, r#"{"ok":false,"error":"stopping","stopping":true}"#);
    // The socket is gone already; it goes after the owner was found ready; the owner refuses the prompt; it says that
    // it is stopping.
    for (n, replies) in [&[][..], &[ready], &[ready, refused], &[refused]].into_iter().enumerate() {
        wait_idle_stop(&home, "b", n + 1);
        let prompt = format!("Go on {n}");
        runs_past_a_stopping_owner(&home, replies, &["send", "b", "--wait", &prompt]);
        assert_eq!(turns_of(&home, &prompt), [n as u64 + 2], "{}", home.logs());
    }
    wait_idle_stop(&home, "b", 5);
    runs_past_a_stopping_owner(&home, &[ready, refused], &["set", "b", "mode", "plan"]);
    assert_eq!(agent_state(&dir), "mode=plan model=m1 effort=low fast=false");
}

/// A client that connected before the owner's socket went learns that its prompt wasn't taken; it got no answer.
#[cfg(unix)]
#[test]
fn a_stopping_owner_answers_who_connected_before() {
    use std::io::{BufRead as _, Write as _};
    let (home, _dir) = home_with_options_session("1");
    let socket = harnessmux::Registry::new(home.dir.path().join("state")).socket_name("b");
    let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Path::new(&socket).exists() {
        assert!(Instant::now() < deadline, "the idle owner did not stop\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(5));
    }
    stream.write_all(b"{\"op\":\"send\",\"prompt\":\"Go on\"}\n").unwrap();
    let mut answer = String::new();
    std::io::BufReader::new(stream).read_line(&mut answer).unwrap();
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!((&answer["ok"], &answer["stopping"]), (&false.into(), &true.into()), "{answer}");
    assert_eq!(turns_of(&home, "Go on"), [0; 0]);
}

/// HARN-126: a session switched to `plan` could edit files again after its idle stop.
#[cfg(unix)]
#[test]
fn a_set_value_lasts_across_an_idle_stop() {
    let (home, dir) = home_with_options_session("2");
    succeeds(&home, &["set", "b", "mode", "plan"]);
    wait_idle_stop(&home, "b", 1);
    std::fs::remove_file(dir.join("sets")).unwrap();
    succeeds(&home, &["send", "b", "--wait", "Go on"]);
    assert_eq!(agent_state(&dir), "mode=plan model=m1 effort=low fast=false");
    let sets = std::fs::read_to_string(dir.join("sets")).unwrap();
    assert!(!sets.contains("acceptEdits"), "the profile's mode is never in force: {sets}");
}

#[cfg(unix)]
#[test]
fn set_values_win_over_the_profile_after_the_owner_was_killed() {
    let (home, dir) = home_with_options_session("0");
    for (option, value) in [("mode", "default"), ("mode", "plan"), ("effort", "high"), ("model", "m2"), ("fast", "true")] {
        succeeds(&home, &["set", "b", option, value]);
    }
    // The profile's model is gone: the one set later is what counts.
    std::fs::write(dir.join("models"), "m2").unwrap();
    for (command, state) in [
        (&["resume", "b"][..], "mode=plan model=m2 effort=high fast=true"),
        (&["send", "b", "--wait", "Go on"], "mode=plan model=m2 effort=high fast=true"),
        (&["set", "b", "effort", "medium"], "mode=plan model=m2 effort=medium fast=true"),
        (&["resume", "b"], "mode=plan model=m2 effort=medium fast=true"),
    ] {
        home.kill_owner("b");
        succeeds(&home, command);
        assert_eq!(agent_state(&dir), state, "{command:?}");
    }
    assert_eq!(notices(&home, "b"), Vec::<String>::new());

    succeeds(&home, &["close", "b"]);
    std::fs::write(dir.join("models"), "m1 m2").unwrap();
    run_options_session(&home, "0");
    assert_eq!(agent_state(&dir), "mode=acceptEdits model=m1 effort=low fast=false", "a new session under the name starts from its profile");
    home.kill_owner("b");
    succeeds(&home, &["resume", "b"]);
    assert_eq!(agent_state(&dir), "mode=acceptEdits model=m1 effort=low fast=false");
}

#[cfg(unix)]
#[test]
fn a_set_value_the_agent_no_longer_takes_is_a_notice_and_the_profiles_value_applies() {
    let (home, dir) = home_with_options_session("0");
    succeeds(&home, &["set", "b", "mode", "plan"]);
    succeeds(&home, &["set", "b", "model", "m2"]);
    std::fs::write(dir.join("modes"), "default acceptEdits").unwrap();
    std::fs::write(dir.join("models"), "m1").unwrap();
    home.kill_owner("b");
    succeeds(&home, &["resume", "b"]);
    assert_eq!(agent_state(&dir), "mode=acceptEdits model=m1 effort=low fast=false");
    let said = notices(&home, "b");
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].starts_with("model m2 (from `set`) not applied") && said[1].starts_with("mode plan (from `set`) not applied"), "{said:?}");
}

#[cfg(unix)]
#[test]
fn a_refused_set_keeps_nothing_and_a_record_without_set_values_resumes_with_the_profile() {
    let (home, dir) = home_with_options_session("0");
    for value in ["nonsense", "locked"] {
        assert!(!home.run(&["set", "b", "mode", value]).status.success(), "{value}");
    }
    home.kill_owner("b");
    let record = std::fs::read_to_string(home.dir.path().join("state/sessions/b.json")).unwrap();
    assert!(!record.contains("set_options"), "{record}");
    succeeds(&home, &["resume", "b"]);
    assert_eq!(agent_state(&dir), "mode=acceptEdits model=m1 effort=low fast=false");
    assert_eq!(notices(&home, "b"), Vec::<String>::new());

    succeeds(&home, &["set", "b", "mode", "plan"]);
    assert!(!home.run(&["set", "b", "mode", "locked"]).status.success());
    home.kill_owner("b");
    succeeds(&home, &["resume", "b"]);
    assert_eq!(agent_state(&dir), "mode=plan model=m1 effort=low fast=false", "a refused set leaves the earlier one");
}

/// A select option of an agent's `configOptions`; the first value is the current one.
fn select(id: &str, category: &str, values: &[&str]) -> Value {
    let listed: Vec<Value> = values.iter().map(|value| serde_json::json!({"value": value, "name": value})).collect();
    serde_json::json!({"id": id, "name": id, "category": category, "type": "select", "currentValue": values[0], "options": listed})
}

/// Runs a session of an agent that offers `options` and answers each change in turn with one of `changes` (a `result`
/// or an `error`). The session has to run its turn; returns its notices.
fn notices_of_a_start(options: &[Value], changes: &[Value], args: &[&str]) -> Vec<String> {
    let mut answers = vec![
        ("initialize", serde_json::json!({"result": {"protocolVersion": 1, "agentCapabilities": {}, "authMethods": []}})),
        ("session/new", serde_json::json!({"result": {"sessionId": "a-1", "configOptions": options}})),
    ];
    answers.extend(changes.iter().map(|change| ("session/set_config_option", change.clone())));
    answers.push(("session/prompt", serde_json::json!({"result": {"stopReason": "end_turn"}})));
    let mut lines = String::new();
    for (id, (method, mut answer)) in answers.into_iter().enumerate() {
        answer["jsonrpc"] = "2.0".into();
        answer["id"] = id.into();
        let request = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method});
        lines.push_str(&format!("{}\n", serde_json::json!({"to": "agent", "msg": request})));
        lines.push_str(&format!("{}\n", serde_json::json!({"to": "client", "msg": answer})));
    }
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("agent.jsonl");
    std::fs::write(&recording, lines).unwrap();
    let home = home(&[("fake", recording.to_str().unwrap(), CLAUDE)]);
    succeeds(&home, &[&["run", "fake", "--name", "b"], args, &["Start"]].concat());
    assert_eq!(home.wait_for("b", "turn.finished")["stop_reason"], "end_turn");
    notices(&home, "b")
}

fn refused_change() -> Value {
    serde_json::json!({"error": {"code": -32000, "message": "switched off"}})
}

#[test]
fn a_start_whose_agent_refuses_the_permission_mode_gets_a_notice() {
    let mode = select("mode", "mode", &["default", "acceptEdits"]);
    let said = notices_of_a_start(&[mode], &[refused_change()], &["--permissions", "workspace"]);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("permissions workspace (mode acceptEdits) not applied: ") && said[0].contains("switched off"), "{said:?}");
}

#[test]
fn a_start_whose_agent_does_not_list_the_permission_mode_gets_a_notice() {
    let said = notices_of_a_start(&[select("mode", "mode", &["default", "acceptEdits"])], &[], &["--permissions", "read-only"]);
    assert_eq!(said, ["permissions read-only (mode plan) not applied: plan is not a value of fake option mode; values: default, acceptEdits"]);
}

#[test]
fn a_start_whose_agent_has_no_mode_or_model_option_gets_a_notice_for_each() {
    let said = notices_of_a_start(&[], &[], &["--permissions", "workspace", "--model", "m1"]);
    assert_eq!(said, ["fake offers no model option; the model m1 is not applied", "fake offers no mode option; mode acceptEdits is not applied"]);
}

#[test]
fn a_start_whose_agent_refuses_the_effort_gets_a_notice_and_still_sets_the_mode() {
    let mode = |values| select("mode", "mode", values);
    let effort = select("effort", "thought_level", &["low", "high"]);
    let mode_set = serde_json::json!({"result": {"configOptions": [mode(&["acceptEdits", "default"]), effort]}});
    let said = notices_of_a_start(&[mode(&["default", "acceptEdits"]), effort], &[refused_change(), mode_set], &["--effort", "high"]);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("effort high not applied: ") && said[0].contains("switched off"), "{said:?}");
}

#[test]
fn a_start_whose_agent_refuses_the_effort_in_the_models_name_gets_a_notice_and_still_sets_the_model_and_mode() {
    let options = |model, mode| vec![select("model", "model", model), select("effort", "thought_level", &["low", "high"]), select("mode", "mode", mode)];
    let model_set = serde_json::json!({"result": {"configOptions": options(&["m1", "m0"], &["default", "acceptEdits"])}});
    let mode_set = serde_json::json!({"result": {"configOptions": options(&["m1", "m0"], &["acceptEdits", "default"])}});
    let changes = [model_set, refused_change(), mode_set];
    let said = notices_of_a_start(&options(&["m0", "m1"], &["default", "acceptEdits"]), &changes, &["--model", "m1-high"]);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("effort high not applied: ") && said[0].contains("switched off"), "{said:?}");
}

/// HARN-205: `allow` approved the request, and `ask` kept the turn open for an answer.
#[cfg(unix)]
fn a_request_after_a_cancel_is_cancelled(policy: &str, next_by: &str) {
    let home = home(&[]);
    let dir = fake_acp(&home);
    let event = |turn: u64, event_type: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(event) = home.events("b").into_iter().find(|e| e["turn"] == turn && e["type"] == event_type) {
                return event;
            }
            assert!(Instant::now() < deadline, "no {event_type} in turn {turn}\n{}", home.logs());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    succeeds(&home, &["run", "fake", "--name", "b", "--on-permission", policy, "Start"]);
    succeeds(&home, &["send", "b", "Ask once cancelled"]);
    succeeds(&home, &["cancel", "b"]);
    let late = event(2, "permission.answered");
    assert_eq!((&late["option"], &late["by"]), (&Value::Null, &"cancel".into()), "{late}");
    assert_eq!(event(2, "turn.finished")["stop_reason"], "cancelled");
    let sent: Value = serde_json::from_str(std::fs::read_to_string(dir.join("answers")).unwrap().trim()).unwrap();
    assert_eq!(sent["result"]["outcome"]["outcome"], "cancelled", "{sent}");

    succeeds(&home, &["send", "b", "Ask"]);
    let request = event(3, "permission.requested")["request"].as_str().unwrap().to_string();
    if policy == "ask" {
        succeeds(&home, &["answer", "b", &request, "yes"]);
    }
    let next = event(3, "permission.answered");
    assert_eq!((&next["option"], &next["by"]), (&"yes".into(), &next_by.into()), "{next}");
    assert_eq!(event(3, "turn.finished")["stop_reason"], "end_turn");
}

#[cfg(unix)]
#[test]
fn a_permission_request_after_a_cancel_is_cancelled_with_policy_allow() {
    a_request_after_a_cancel_is_cancelled("allow", "policy allow");
}

#[cfg(unix)]
#[test]
fn a_permission_request_after_a_cancel_is_cancelled_with_policy_ask() {
    a_request_after_a_cancel_is_cancelled("ask", "caller");
}

/// A session `b` of [`fake_acp`] whose agent asked for a permission between two turns, and the fake's directory.
#[cfg(unix)]
fn home_with_a_request_between_turns(idle_ttl: &str) -> (Home, PathBuf) {
    let home = home(&[]);
    let dir = fake_acp(&home);
    succeeds(&home, &["run", "fake", "--name", "b", "--on-permission", "ask", "--idle-ttl", idle_ttl, "Start"]);
    std::fs::write(dir.join("ask"), "").unwrap();
    succeeds(&home, &["set", "b", "effort", "high"]);
    let requested = home.wait_for("b", "permission.requested");
    assert!(requested["turn"].is_null(), "{requested}");
    assert_eq!(session_state(&home), "waiting");
    (home, dir)
}

#[cfg(unix)]
fn session_state(home: &Home) -> String {
    let status: Value = serde_json::from_slice(&home.run(&["status", "b", "--json"]).stdout).unwrap();
    status["state"].as_str().unwrap().to_string()
}

/// The outcome in the one answer [`fake_acp`] got to its permission request.
#[cfg(unix)]
fn agent_outcome(home: &Home, dir: &Path) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let answers = std::fs::read_to_string(dir.join("answers")).unwrap_or_default();
        if answers.ends_with('\n') {
            let sent: Value = serde_json::from_str(answers.trim()).unwrap();
            assert!(sent["error"].is_null(), "{sent}");
            return sent["result"]["outcome"].clone();
        }
        assert!(Instant::now() < deadline, "the agent got no answer\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// HARN-264: the end of the next turn made the session idle, and the idle stop could end it with the request open.
#[cfg(unix)]
#[test]
fn a_permission_request_between_turns_keeps_the_session_waiting_until_it_is_answered() {
    let (home, dir) = home_with_a_request_between_turns("2");
    succeeds(&home, &["send", "b", "--wait", "Go on"]);
    assert_eq!(session_state(&home), "waiting");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(session_state(&home), "waiting", "{}", home.logs());
    assert!(!home.events("b").iter().any(|e| e["type"] == "session.ended"), "{}", home.logs());

    succeeds(&home, &["answer", "b", "p1", "yes"]);
    assert_eq!(agent_outcome(&home, &dir)["optionId"], "yes");
    home.wait_for("b", "session.ended");
}

/// HARN-264: `cancel` left the request open, and `close` didn't log its answer.
#[cfg(unix)]
#[test]
fn cancel_and_close_without_a_running_turn_answer_an_open_permission_request_as_cancelled() {
    for (command, state) in [("cancel", "idle"), ("close", "ended")] {
        let (home, dir) = home_with_a_request_between_turns("0");
        succeeds(&home, &[command, "b"]);
        let answered = home.wait_for("b", "permission.answered");
        assert_eq!((&answered["request"], &answered["option"], &answered["by"]), (&"p1".into(), &Value::Null, &"cancel".into()), "{command}: {answered}");
        assert_eq!(agent_outcome(&home, &dir)["outcome"], "cancelled", "{command}");
        assert_eq!(home.record("b")["state"], state, "{command}");
    }
}

/// HARN-264: the agent got an internal error, and the log had no answer.
#[cfg(unix)]
#[test]
fn a_turn_that_ends_with_its_permission_request_open_answers_it_as_cancelled() {
    let home = home(&[]);
    let dir = fake_acp(&home);
    succeeds(&home, &["run", "fake", "--name", "b", "--on-permission", "ask", "Ask and end"]);
    assert_eq!(agent_outcome(&home, &dir)["outcome"], "cancelled");
    let events = home.events("b");
    let ends: Vec<_> = events.iter().filter(|e| e["type"] == "permission.answered" || e["type"] == "turn.finished").collect();
    assert_eq!(ends.len(), 2, "{ends:?}");
    assert_eq!((&ends[0]["type"], &ends[0]["turn"], &ends[0]["by"]), (&"permission.answered".into(), &1.into(), &"cancel".into()), "{ends:?}");
    assert_eq!(session_state(&home), "idle");
}

/// Runs `set b mode plan` on the muted [`fake_acp`] and returns once the agent has the request.
#[cfg(unix)]
fn unanswered_set(home: &Home, dir: &Path) -> std::process::Child {
    std::fs::write(dir.join("mute"), "").unwrap();
    let _ = std::fs::remove_file(dir.join("sets"));
    let set = home.cmd(&["set", "b", "mode", "plan"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !dir.join("sets").exists() {
        assert!(Instant::now() < deadline, "the agent got no set\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(20));
    }
    set
}

/// HARN-140: the session handled nothing else until the agent answered.
#[cfg(unix)]
#[test]
fn a_session_goes_on_while_the_agent_does_not_answer_a_set_which_fails_and_a_later_one_works() {
    let home = home(&[]);
    let dir = fake_acp(&home);
    succeeds(&home, &["run", "fake", "--name", "b", "--on-permission", "ask", "Start"]);
    let mut set = unanswered_set(&home, &dir);

    succeeds(&home, &["send", "b", "--wait", "Go on"]);
    succeeds(&home, &["send", "b", "Ask"]);
    let request = home.wait_for("b", "permission.requested")["request"].as_str().unwrap().to_string();
    succeeds(&home, &["answer", "b", &request, "yes"]);
    let args = ["send", "b", "--wait", "Hold"];
    let hold = home.cmd(&args).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !home.events("b").iter().any(|e| e["type"] == "turn.started" && e["prompt"] == "Hold") {
        assert!(Instant::now() < deadline, "Hold did not start\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(20));
    }
    succeeds(&home, &["cancel", "b"]);
    let held = home.finish(hold, &args);
    assert_eq!(held.status.code(), Some(2), "{}", text(&held));
    assert!(set.try_wait().unwrap().is_none(), "all of that ran while the set waited");

    let set = home.finish(set, &["set"]);
    assert!(!set.status.success(), "{}", text(&set));
    assert!(text(&set).contains("fake did not answer the change of mode to plan within 25 s"), "{}", text(&set));
    std::fs::remove_file(dir.join("mute")).unwrap();
    succeeds(&home, &["set", "b", "effort", "high"]);
    assert_eq!(agent_state(&dir), "mode=acceptEdits model=m0 effort=high fast=false");
    let changed: Vec<Value> = home.events("b").into_iter().filter(|e| e["type"] == "config.changed").map(|e| e["option"].clone()).collect();
    assert_eq!(changed, ["effort"]);
}

#[cfg(unix)]
#[test]
fn close_ends_the_session_and_its_agent_while_a_set_is_unanswered() {
    let (home, dir) = home_with_options_session("0");
    let set = unanswered_set(&home, &dir);
    succeeds(&home, &["close", "b"]);
    let set = home.finish(set, &["set"]);
    assert!(!set.status.success(), "{}", text(&set));
    assert!(text(&set).contains("the session stopped before fake answered the change of mode to plan"), "{}", text(&set));
    let status: Value = serde_json::from_slice(&home.run(&["status", "b", "--json"]).stdout).unwrap();
    assert_eq!(status["state"], "ended", "{status}");
    let pid = std::fs::read_to_string(dir.join("pid")).unwrap().trim().to_string();
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::process::Command::new("kill").args(["-0", &pid]).stderr(std::process::Stdio::null()).status().unwrap().success() {
        assert!(Instant::now() < deadline, "the agent {pid} still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn start_errors_reach_the_caller_and_leave_no_session() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let model = home.run(&["run", "claude", "--name", "m", "--model", "gpt-9", "hi"]);
    assert_eq!(model.status.code(), Some(69), "{}", text(&model));
    let stderr = String::from_utf8_lossy(&model.stderr);
    assert!(stderr.contains("gpt-9 is not a value of claude option model; values: default, opus"), "{stderr}");

    std::fs::write(
        home.dir.path().join("config/agents.toml"),
        "[agents.ghost]\nkind = \"acp\"\ncommand = [\"no-such-agent-cli\"]\nrequires = \"no-such-agent-cli\"\n",
    )
    .unwrap();
    let missing = home.run(&["run", "ghost", "--name", "g", "hi"]);
    assert_eq!(missing.status.code(), Some(69), "{}", text(&missing));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("not installed or not on PATH. Install no-such-agent-cli"), "{}", text(&missing));
    let sessions: Vec<Value> = serde_json::from_slice(&home.run(&["list", "--json"]).stdout).unwrap();
    assert!(sessions.is_empty(), "{sessions:?}");
    let socket = harnessmux::Registry::new(home.dir.path().join("state")).socket_name("g");
    assert!(cfg!(windows) || !Path::new(&socket).exists(), "{socket} left behind");
}

/// HARN-283: the recording file is the caller's mistake, not the agent's.
#[test]
fn a_recording_file_that_cannot_be_written_is_a_file_error() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    for file in [home.dir.path().join("missing").join("x.jsonl"), home.cwd.clone()] {
        let path = file.to_str().unwrap();
        for prompt in [&["hi"][..], &[]] {
            let run = home.run(&[&["run", "claude", "--name", "r", "--record", path], prompt].concat());
            assert_eq!(run.status.code(), Some(74), "{}", text(&run));
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(stderr.starts_with(&format!("harnessmux: creating {path}: ")), "{stderr}");
            let sessions: Vec<Value> = serde_json::from_slice(&home.run(&["list", "--json"]).stdout).unwrap();
            assert!(sessions.is_empty(), "{sessions:?}");
        }
    }

    // One that exists is overwritten.
    let wire = home.dir.path().join("wire.jsonl");
    std::fs::write(&wire, "an earlier recording\n").unwrap();
    let prompt = "Reply with exactly the word: pong";
    succeeds(&home, &["run", "claude", "--name", "r", "--model", "haiku", "--effort", "low", "--record", wire.to_str().unwrap(), prompt]);
    let recorded = std::fs::read_to_string(&wire).unwrap();
    assert!(recorded.contains("session/new") && !recorded.contains("an earlier recording"), "{recorded}");
}

/// An agent that ends before its session is open says why on stderr; the error has that text whether harnessmux sees
/// the exit or the closed pipe first (HARN-210), and has it once (HARN-218).
#[cfg(unix)]
#[test]
fn an_agent_that_exits_while_the_session_opens_fails_with_its_stderr() {
    let home = home(&[]);
    let dir = fake_acp(&home);
    let agent = dir.join("agent");
    let works = std::fs::read_to_string(&agent).unwrap();
    let dies_at = |method: &str, code: u8| {
        let case = format!("  case \"$line\" in *'\"method\":\"{method}\"'*) echo \"please log in\" >&2; exit {code} ;; esac\n  case \"$line\" in\n");
        std::fs::write(&agent, works.replacen("  case \"$line\" in\n", &case, 1)).unwrap();
    };
    let fails = |args: &[&str], case: &str| {
        let output = home.run(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(69), "{case}: {}", text(&output));
        assert_eq!(stderr.matches("please log in").count(), 1, "{case}: {stderr}");
    };
    for code in [1, 0] {
        for method in ["initialize", "session/new"] {
            dies_at(method, code);
            fails(&["run", "fake", "--name", "n", "hi"], &format!("run, {method}, exit {code}"));
        }
    }
    std::fs::write(&agent, &works).unwrap();
    succeeds(&home, &["run", "fake", "--name", "b", "hi"]);
    home.kill_owner("b");
    for code in [1, 0] {
        for method in ["initialize", "session/resume"] {
            dies_at(method, code);
            fails(&["send", "b", "hi"], &format!("send, {method}, exit {code}"));
            fails(&["resume", "b"], &format!("resume, {method}, exit {code}"));
        }
    }

    // harnessmux's own error comes without what the agent wrote.
    std::fs::write(&agent, works.replacen("echo $$ > pid", "echo $$ > pid; echo chatter >&2", 1)).unwrap();
    let model = home.run(&["run", "fake", "--name", "m", "--model", "gpt-9", "hi"]);
    let stderr = String::from_utf8_lossy(&model.stderr);
    assert!(stderr.contains("gpt-9 is not a value of fake option model") && !stderr.contains("chatter"), "{stderr}");
}

/// HARN-333: an agent that ended while an option was set got a `not applied` notice, and the session counted as started.
#[cfg(unix)]
#[test]
fn an_agent_that_exits_while_an_option_is_set_fails_the_start_with_its_stderr() {
    let home = home(&[]);
    let dir = fake_acp(&home);
    let agent = dir.join("agent");
    let works = std::fs::read_to_string(&agent).unwrap();
    let dies_at = |script: &str, request: &str, code: u8| {
        let case = format!("  case \"$line\" in *'{request}'*) echo \"lost my mind\" >&2; exit {code} ;; esac\n  case \"$line\" in\n");
        std::fs::write(&agent, script.replacen("  case \"$line\" in\n", &case, 1)).unwrap();
    };
    let fails = |args: &[&str], case: &str, code: u8| {
        let output = home.run(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(69), "{case}: {}", text(&output));
        assert_eq!(stderr.matches("lost my mind").count(), 1, "{case}: {stderr}");
        assert_eq!(stderr.contains(&format!("exit status: {code}")), code != 0, "{case}: {stderr}");
        assert!(!text(&output).contains("not applied"), "{case}: {}", text(&output));
    };

    // An agent with ACP's older session modes gets `session/set_mode`.
    let modes = r#"\"modes\":{\"currentModeId\":\"default\",\"availableModes\":[{\"id\":\"default\",\"name\":\"d\"},{\"id\":\"acceptEdits\",\"name\":\"a\"}]}"#;
    let older = works.replacen(r#"\"sessionId\":\"a-1\",$(options)"#, &format!(r#"\"sessionId\":\"a-1\",{modes}"#), 1);
    assert_ne!(older, works);
    let starts: [(&str, &str, &[&str]); 4] = [
        (&works, r#""configId":"mode""#, &["--permissions", "workspace"]),
        (&older, r#""method":"session/set_mode""#, &["--permissions", "workspace"]),
        (&works, r#""configId":"effort""#, &["--effort", "high"]),
        (&works, r#""configId":"effort""#, &["--model", "m1-high"]),
    ];
    for code in [3, 0] {
        for (script, request, profile) in starts {
            dies_at(script, request, code);
            for prompt in [&["hi"][..], &[]] {
                fails(&[&["run", "fake", "--name", "n"], profile, prompt].concat(), &format!("run {profile:?} {prompt:?}, {request}, exit {code}"), code);
                let sessions: Vec<Value> = serde_json::from_slice(&home.run(&["list", "--json"]).stdout).unwrap();
                assert!(sessions.is_empty(), "{sessions:?}");
            }
        }
    }

    // `b` has a value from `set` for options its profile also sets, `c` for one its profile doesn't name.
    std::fs::write(&agent, &works).unwrap();
    run_options_session(&home, "0");
    succeeds(&home, &["run", "fake", "--name", "c", "--idle-ttl", "0", "Start"]);
    for (name, option, value) in [("b", "model", "m2"), ("b", "mode", "plan"), ("b", "fast", "true"), ("c", "fast", "true")] {
        succeeds(&home, &["set", name, option, value]);
    }
    home.kill_owner("b");
    home.kill_owner("c");
    for code in [3, 0] {
        for (name, option) in [("b", "model"), ("b", "effort"), ("b", "mode"), ("b", "fast"), ("c", "fast")] {
            dies_at(&works, &format!(r#""configId":"{option}""#), code);
            fails(&["resume", name], &format!("resume {name}, {option}, exit {code}"), code);
            fails(&["send", name, "hi"], &format!("send {name}, {option}, exit {code}"), code);
        }
    }
    for name in ["b", "c"] {
        assert_eq!(notices(&home, name), Vec::<String>::new(), "{name}");
    }
    // The sessions and their `set` values are still there.
    std::fs::write(&agent, &works).unwrap();
    succeeds(&home, &["resume", "b"]);
    assert_eq!(agent_state(&dir), "mode=plan model=m2 effort=low fast=true");
}

/// Runs `args` with a recording that takes no line until `ready` holds and half a second more has passed: harnessmux
/// records a line before it writes it, so its first write to the agent waits that long.
#[cfg(unix)]
fn run_with_late_writes(home: &Home, args: &[&str], ready: impl Fn() -> bool) -> Output {
    use tokio::net::unix::pipe::OpenOptions;
    let recording = home.dir.path().join("recording");
    let _ = std::fs::remove_file(&recording);
    assert!(std::process::Command::new("mkfifo").arg(&recording).status().unwrap().success());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _entered = runtime.enter();
    let reader = OpenOptions::new().open_receiver(&recording).unwrap();
    let writer = OpenOptions::new().open_sender(&recording).unwrap();
    runtime.block_on(writer.writable()).unwrap();
    for size in [4096, 1] {
        while writer.try_write(&vec![b' '; size]).is_ok() {}
    }

    let mut command = home.cmd(args);
    command.env("HARNESSMUX_RECORD", &recording).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "the agent never started\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    // Emptied once: that is room for all the lines of an agent that is gone.
    let mut buffer = [0; 4096];
    loop {
        runtime.block_on(async { tokio::time::timeout(Duration::from_millis(100), reader.readable()).await }).ok();
        if reader.try_read(&mut buffer).is_err() {
            break;
        }
    }
    home.finish(child, args)
}

/// The first write to an agent that is gone fails; the error still has what the agent wrote to stderr (HARN-260).
#[cfg(unix)]
#[test]
fn an_agent_gone_before_the_first_write_fails_with_its_stderr() {
    let home = home(&[]);
    let dir = fake_acp(&home);
    let agent = dir.join("agent");
    let works = std::fs::read_to_string(&agent).unwrap();
    succeeds(&home, &["run", "fake", "--name", "b", "hi"]);
    home.kill_owner("b");
    let gone = dir.join("gone");
    for code in [0, 3] {
        std::fs::write(&agent, works.replacen("echo $$ > pid", &format!("echo 'please log in' >&2; touch gone; exit {code}"), 1)).unwrap();
        for args in [&["run", "fake", "--name", "n", "hi"][..], &["send", "b", "hi"], &["resume", "b"]] {
            let _ = std::fs::remove_file(&gone);
            let output = run_with_late_writes(&home, args, || gone.exists());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(69), "{args:?}, exit {code}: {}", text(&output));
            assert_eq!(stderr.matches("please log in").count(), 1, "{args:?}, exit {code}: {stderr}");
        }
    }
}

/// A process the agent left behind in a group of its own holds stdout and stderr open: the error comes all the same,
/// with what was written until then (HARN-260).
#[cfg(unix)]
#[test]
fn an_agents_child_that_keeps_stderr_open_does_not_hold_up_the_error() {
    for code in [0, 3] {
        let home = home(&[]);
        let started = Instant::now();
        let error = failed_capabilities(&home, &format!("set -m; sleep 30 & echo $! > \"$1/pids\"; echo 'no config found' >&2; exit {code}"), &[]);
        let took = started.elapsed();
        let pid = std::fs::read_to_string(home.dir.path().join("pids")).unwrap();
        let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        assert_eq!(error.matches("no config found").count(), 1, "exit {code}: {error}");
        assert!(took < Duration::from_secs(15), "exit {code} took {took:?}");
    }
}

/// A delete error stops `prune` with exit 74, after it has printed what it removed before (HARN-81).
#[cfg(unix)]
#[test]
fn prune_lists_what_it_removed_before_a_delete_error() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = home(&[]);
    let state = home.dir.path().join("state");
    let registry = harnessmux::Registry::new(state.clone());
    // A stray owner log, removed first, then a dead socket in a directory it can't delete from.
    let log = state.join("sessions/gone.owner.log");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86_400);
    std::fs::File::create(&log).unwrap().set_modified(old).unwrap();
    let socket = PathBuf::from(registry.socket_name("dead"));
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    std::fs::write(&socket, "").unwrap();
    std::fs::set_permissions(socket.parent().unwrap(), std::fs::Permissions::from_mode(0o500)).unwrap();

    let output = home.run(&["prune"]);
    // Also when nobody reads the list any more.
    std::fs::File::create(&log).unwrap().set_modified(old).unwrap();
    let unread = run_unread(&home, &["prune"]);
    std::fs::set_permissions(socket.parent().unwrap(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(unread.status.code(), Some(74), "{}", text(&unread));
    assert_eq!(output.status.code(), Some(74), "{}", text(&output));
    assert_eq!(String::from_utf8_lossy(&output.stdout), format!("{}\n", log.display()), "{}", text(&output));
    assert!(!log.exists() && socket.exists());
}

/// Runs a command whose stdout nobody reads any more, as after `| head` ended.
fn run_unread(home: &Home, args: &[&str]) -> Output {
    let child = home.cmd(args).stdin(std::process::Stdio::null()).stdout(unread_pipe()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    home.finish(child, args)
}

/// `prune` finishes its deletes when nobody reads its list any more (HARN-118).
#[test]
fn prune_deletes_everything_when_its_stdout_closes() {
    let home = home(&[]);
    let sessions = home.dir.path().join("state/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86_400);
    for n in 0..5 {
        std::fs::File::create(sessions.join(format!("gone-{n}.owner.log"))).unwrap().set_modified(old).unwrap();
    }
    let output = run_unread(&home, &["prune"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert!(output.stderr.is_empty(), "{}", text(&output));
    assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), 0);
}

/// `prune` deletes an old adapter version and keeps the pinned one; `--dry-run` only lists it (HARN-148).
#[test]
fn prune_deletes_an_adapter_version_the_table_does_not_pin() {
    let home = home(&[("claude", "claude-two-turns.jsonl", r#"adapter = { npm = "@fake/adapter", version = "2.0.0", bin = "fake-cli-acp" }"#)]);
    let adapters = home.dir.path().join("data").join("adapters");
    let (old, pinned) = (adapters.join("fake-cli-acp-1.0.0"), adapters.join("fake-cli-acp-2.0.0"));
    for dir in [&old, &pinned] {
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
    }
    let recent = home.run(&["prune"]);
    assert!(recent.status.success() && recent.stdout.is_empty() && old.exists(), "{}", text(&recent));
    for (args, stays) in [(["prune", "--older-than", "0", "--dry-run"].as_slice(), true), (&["prune", "--older-than", "0"], false)] {
        let output = home.run(args);
        assert!(output.status.success(), "{}", text(&output));
        assert_eq!(String::from_utf8_lossy(&output.stdout), format!("{}\n", old.display()), "{}", text(&output));
        assert_eq!((old.exists(), pinned.exists()), (stays, true));
    }
}

/// A home with session `a` and a record that isn't JSON, whose path is returned.
fn home_with_a_broken_record() -> (Home, PathBuf) {
    let home = home_with_session_a();
    let broken = home.dir.path().join("state/sessions/broken.json");
    std::fs::write(&broken, "{broken").unwrap();
    (home, broken)
}

/// The writing end of a pipe nobody reads.
fn unread_pipe() -> std::io::PipeWriter {
    std::io::pipe().unwrap().1
}

/// Until HARN-247 the warning about the broken record panicked: exit 101 and no session listed.
#[test]
fn list_skips_a_broken_record_when_nobody_reads_stderr() {
    let (home, _broken) = home_with_a_broken_record();
    let args = ["list", "--json"];
    let child = home.cmd(&args).stdout(std::process::Stdio::piped()).stderr(unread_pipe()).spawn().unwrap();
    let output = home.finish(child, &args);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let listed: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed.iter().map(|session| &session["name"]).collect::<Vec<_>>(), ["a"]);
}

#[test]
fn attach_project_skips_a_broken_record_when_nobody_reads_stderr() {
    let (home, broken) = home_with_a_broken_record();
    let mut command = home.cmd(&["attach", "--project", "--json"]);
    command.stderr(unread_pipe());
    let mut attached = Attached::spawn(command);
    attached.wait_following(&home, "a");
    // Warned about again while it follows.
    std::fs::write(&broken, "{still broken").unwrap();
    let later = home.run(&["run", "claude", "--name", "b", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(later.status.success(), "{}", text(&later));
    attached.until(&home, |event| event["session"] == "b" && event["type"] == "turn.finished");
    assert!(attached.child.try_wait().unwrap().is_none(), "attach --project ended");
}

#[test]
fn the_warning_about_a_skipped_record_names_its_file_once() {
    let (home, _broken) = home_with_a_broken_record();
    // Not a session name, so the error itself doesn't name the file.
    std::fs::write(home.dir.path().join("state/sessions/a copy.json"), "{}").unwrap();
    let output = home.run(&["list"]);
    assert!(output.status.success(), "{}", text(&output));
    let warnings = String::from_utf8_lossy(&output.stderr);
    assert_eq!(warnings.lines().count(), 2, "{warnings}");
    for file in ["broken.json", "a copy.json"] {
        assert_eq!(warnings.matches(file).count(), 1, "{file}: {warnings}");
    }
}

/// Commands that print stop with exit 141 and no message when stdout closes; a turn they started runs on (HARN-118).
#[test]
fn printing_commands_stop_quietly_when_stdout_closes_and_their_turn_runs_on() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let stops = |args: &[&str]| {
        let output = run_unread(&home, args);
        assert_eq!(output.status.code(), Some(141), "{args:?}: {}", text(&output));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("stdout"), "{args:?}: {}", text(&output));
    };
    let finished = |turn: u64| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !home.events("a").iter().any(|event| event["type"] == "turn.finished" && event["turn"] == turn) {
            assert!(Instant::now() < deadline, "turn {turn} did not finish\n{}", home.logs());
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    stops(&["run", "claude", "--name", "a", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    finished(1);
    stops(&["send", "a", "--wait", "--json", "What word did you reply with last time? One word."]);
    finished(2);
    stops(&["list"]);
    stops(&["status", "a"]);
    stops(&["capabilities"]);
    stops(&["attach", "a", "--from-start"]);
}

/// A fake `t3` CLI in `dir`: `thread show` prints `show.json`, `environment list` prints `env.json`, `auth pairing create` prints pairing code `pair-1` (fails while
/// `pairing-fail` exists); every call is appended to `calls`. While `down` holds a number above 0, `thread show` counts
/// it down and fails as T3's CLI does when its server is down, or, while `not-running` exists, as it does when T3 Code
/// was stopped and removed its `server-runtime.json`, or, while `owns-db` exists, as it does when a T3 Code server from before an app update owns the database (on stdout, as t3 0.1.15 does), each with Electron's note on
/// stderr; while `unreadable` holds a number above 0, it counts that down and
/// fails with another error; while `show-hangs` exists, it doesn't return. A [`fake_t3_server`] answers T3 Code's MCP endpoint.
/// T3 Code's database ([`t3_db`]) has the token counts of the runs r1, r2 and r3 (sizes 1, 10 and 100, [`t3_run`]).
#[cfg(unix)]
fn fake_t3(home: &Home) -> PathBuf {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    let dir = home.dir.path().join("t3");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("t3");
    std::fs::write(
        &script,
        r#"#!/bin/sh
dir=$(dirname "$0")
echo "$1 $2" >> "$dir/calls"
electron="[1208/191600.000000:ERROR:electron/shell/app/node_main.cc:154] Node.js environment variables are disabled because this process is invoked by other apps"
case "$1 $2" in
  "auth pairing")
    if [ -f "$dir/pairing-fail" ]; then echo "Could not reach the T3 Code server at http://127.0.0.1:3773" >&2; exit 1; fi
    echo '{"credential":"pair-1","expiresAt":"2026-01-01T00:02:00.000Z","id":"p","label":"harnessmux","scopes":[]}' ;;
  "environment list") cat "$dir/env.json" ;;
  "thread show")
    if [ -f "$dir/show-hangs" ]; then exec sleep 60; fi
    down=$(cat "$dir/down" 2>/dev/null || echo 0)
    unreadable=$(cat "$dir/unreadable" 2>/dev/null || echo 0)
    if [ "$unreadable" -gt 0 ]; then
      echo $((unreadable - 1)) > "$dir/unreadable"
      echo "SqlError: database is locked" >&2
      echo "$electron" >&2
      exit 1
    fi
    if [ "$down" -gt 0 ]; then
      echo $((down - 1)) > "$dir/down"
      if [ -f "$dir/owns-db" ]; then echo "[12:00:00.000] ERROR (#2): ServerOwnsDatabaseError: Another T3 Code process owns ~/.t3/userdata"; echo "$electron" >&2; exit 1; fi
      if [ -f "$dir/not-running" ]; then echo "No running T3 Code server uses $T3CODE_HOME. Start T3 Code, then retry." >&2; exit 1; fi
      echo "Could not reach the T3 Code server at http://127.0.0.1:3773" >&2
      exit 1
    fi
    cat "$dir/show.json" ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let t3_home = dir.join("t3home");
    std::fs::create_dir_all(t3_home.join("userdata")).unwrap();
    for (run, ordinal, size) in [("r1", 1, 1), ("r2", 2, 10), ("r3", 3, 100)] {
        t3_run(&dir, run, ordinal, size);
    }
    start_fake_t3_server(&dir, &home.cwd);
    // Appended: without its entry, an agent from `home` would run its real adapter.
    let mut table = std::fs::OpenOptions::new().append(true).open(home.dir.path().join("config/agents.toml")).unwrap();
    write!(
        table,
        "[agents.t3]\nkind = \"t3\"\ncommand = [{:?}]\nlive = false\nenv = {{ T3CODE_HOME = {:?} }}\n",
        script.display().to_string(),
        t3_home.display().to_string()
    )
    .unwrap();
    dir
}

/// A made-up T3 Code database for `dir`, with the tables and columns harnessmux reads.
#[cfg(unix)]
fn t3_db(dir: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(dir.join("t3home/userdata/statev2.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS orchestration_v2_projection_runs (run_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL, status TEXT NOT NULL, completed_at TEXT, payload_json TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_run_attempts (attempt_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_provider_turns (provider_turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_attempt_id TEXT, payload_json TEXT NOT NULL);",
    )
    .unwrap();
    db
}

/// Thread t1's completed `run` in the [`t3_db`], from minute `ordinal` to 30 seconds later, with `size` output tokens
/// and 2, 4 and 8 times as many cache-write, cached and input tokens.
#[cfg(unix)]
fn t3_run(dir: &Path, run: &str, ordinal: u8, size: u64) {
    let db = t3_db(dir);
    let (start, end) = (format!("2026-12-27T10:{ordinal:02}:00.000Z"), format!("2026-12-27T10:{ordinal:02}:30.000Z"));
    let payload = serde_json::json!({"id": run, "startedAt": start, "completedAt": end}).to_string();
    let usage = serde_json::json!({
        "usageScope": "main_agent", "usageStatus": "complete", "hasSubagents": true, "otherUsage": {"inputTokens": 5000, "outputTokens": 7000},
        "inputTokens": 8 * size, "cachedInputTokens": 4 * size, "cacheCreationTokens": 2 * size, "outputTokens": size
    });
    db.execute("INSERT INTO orchestration_v2_projection_runs VALUES (?1, 't1', ?2, 'completed', ?3, ?4)", (run, ordinal, end, payload)).unwrap();
    db.execute("INSERT INTO orchestration_v2_projection_run_attempts VALUES (?1, 't1', ?2)", (format!("a-{run}"), run)).unwrap();
    let turn = serde_json::json!({"turnTokenUsage": usage}).to_string();
    db.execute("INSERT INTO orchestration_v2_projection_provider_turns VALUES (?1, 't1', ?2, ?3)", (format!("p-{run}"), format!("a-{run}"), turn)).unwrap();
}

/// The `usage` of a turn whose [`t3_run`]s have `size` together.
#[cfg(unix)]
fn t3_usage(size: u64) -> Value {
    serde_json::json!({"input_tokens": 8 * size, "cached_input_tokens": 4 * size, "cache_write_tokens": 2 * size, "output_tokens": size})
}

/// The end of session `name`'s last turn.
#[cfg(unix)]
fn last_end(home: &Home, name: &str) -> Value {
    home.events(name).into_iter().rfind(|e| e["type"] == "turn.finished" || e["type"] == "turn.failed").unwrap()
}

/// Starts a [`fake_t3_server`] for `dir` and writes its origin to T3 Code's runtime file; returns the origin.
#[cfg(unix)]
fn start_fake_t3_server(dir: &Path, project: &Path) -> String {
    let origin = fake_t3_server(dir, project);
    std::fs::write(dir.join("t3home/userdata/server-runtime.json"), format!(r#"{{"version":1,"origin":"{origin}"}}"#)).unwrap();
    origin
}

/// T3 Code restarts on another port: its server stops, with its event streams, and a new one, which knows none of the
/// old one's tokens, writes its origin to the runtime file.
#[cfg(unix)]
fn move_fake_t3_server(home: &Home, dir: &Path) {
    let runtime: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("t3home/userdata/server-runtime.json")).unwrap()).unwrap();
    let old = runtime["origin"].as_str().unwrap();
    let address = old.strip_prefix("http://").unwrap();
    std::fs::write(stopped_file(dir, old), "").unwrap();
    // Each connection wakes the listener until it is gone.
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(address).is_ok() {
        assert!(Instant::now() < deadline, "the fake T3 Code server at {old} didn't stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_ne!(start_fake_t3_server(dir, &home.cwd), old);
}

/// T3 Code restarts on the same port: its event streams and open calls end, it forgets its MCP sessions, and its tokens
/// stay valid.
#[cfg(unix)]
fn restart_fake_t3_server(dir: &Path) {
    let runtime: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("t3home/userdata/server-runtime.json")).unwrap()).unwrap();
    let address = runtime["origin"].as_str().unwrap().strip_prefix("http://").unwrap();
    let restart = dir.join("restart");
    std::fs::write(&restart, "").unwrap();
    // The server sees the file at its next connection.
    drop(std::net::TcpStream::connect(address).unwrap());
    until("restart of the fake T3 Code server", || !restart.exists());
}

/// Once it exists, the fake T3 Code server at `origin` stops.
#[cfg(unix)]
fn stopped_file(dir: &Path, origin: &str) -> PathBuf {
    dir.join(format!("stopped-{}", origin.rsplit(':').next().unwrap()))
}

#[cfg(unix)]
fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
        }
    }
    out
}

/// A fake T3 Code server for `dir`'s fake `t3`, with one project at `project`: the MCP OAuth sign-in (the pairing code
/// `pair-1`, PKCE checked) and `/mcp`. `t3_thread_launch` returns thread t1 (the same thread for a repeated
/// `clientRequestId`), or fails with the text in `launch-error`, or refuses a `runtimeMode` not in `runtime-modes` as T3
/// Code does; while `launch-lost` exists it makes the thread and closes the connection without an answer;
/// `t3_thread_list` returns the threads in `list.json` (fails while `list-fail` exists, never answers
/// while `list-hang` does); `t3_thread_send` and the launch name run r2 (a send with `after-send.json` makes it
/// `show.json` and names its latest run), appending each run's prompt to `runs`: a repeated `clientRequestId` returns
/// the first send's run, but starts another after a new sign-in, as T3 Code keeps the ids per sign-in. A send fails with
/// the text in `send-error`; while `send-lost` holds a number above 0, it starts its run and closes the connection
/// without an answer, and revokes every token if `lost-send-revokes` exists;
/// `t3_thread_read` pages the items in `activity.json` (without it, the assistant replies in `show.json`; from the second
/// page read on, also those in `activity-more.json`; a page read after the number in `read-fail-after` fails, one after the number in `read-hangs-after` never answers) as T3 Code does for a client outside a thread: the oldest `limit` without a position, the newest `limit` before
/// `beforePosition`, the oldest `limit` after `afterPosition`, an item's text from `textOffset` with `itemId` (no item when it is gone); texts are
/// cut at `maxCharsPerItem`, and a page holds at most the number in `activity-page` (T3 Code's byte budget). View `messages` returns the thread and messages of `show.json` (a thread that is gone once
/// `gone` exists; refused with the code in `read-refused`, `<code> [<times>]`, for that many reads or until it is
/// removed; answered with 503 while `down` holds a number above 0; paged as the activity is, at most the number in
/// `messages-page` per page, as T3 Code's byte budget does, and with `earlierPosition` when older ones are left).
/// An item's text read on by its id is refused while `text-refused` exists. The activity's items made from `show.json`
/// have the same ids. `t3_thread_wait` never answers while `wait-hangs` exists and is refused with the code in
/// `wait-refused`, once if the file says `<code> once`; `outputs.json` has the results by the run they were accepted
/// for, `output.json` one for any run; without a result it moves
/// `continuation.json`, the thread once T3 Code asks again for the result, to `show.json`. Each
/// sign-in step and tool call is appended to `calls` (`oauth token`, `mcp <tool> <arguments>`). Once `revoke` exists,
/// the next `/mcp` request finds every token revoked (and removes the file); a launch makes it, and `pairing-fail`, a
/// second later when `revoke-mid-turn` exists. Each `initialize` starts an MCP session with an id of its own; a request
/// with an unknown id gets T3 Code's 404. Once `restart` exists, the next connection finds it restarted
/// ([`restart_fake_t3_server`]). While `send-status` exists, `t3_thread_send` is answered with the HTTP status in it;
/// while `no-session-id` exists, `initialize` names no session. It stops once its [`stopped_file`] exists. Returns the
/// origin.
#[cfg(unix)]
fn fake_t3_server(dir: &Path, project: &Path) -> String {
    use sha2::Digest as _;
    use std::collections::{HashMap, HashSet};
    use std::io::{BufRead as _, Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (dir, project) = (dir.to_path_buf(), project.to_path_buf());
    let stopped = stopped_file(&dir, &origin);
    std::thread::spawn(move || {
        let log = |line: String| {
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("calls")).unwrap();
            writeln!(file, "{line}").unwrap();
        };
        let (mut tokens, mut codes, mut threads) = (HashSet::new(), HashMap::new(), HashMap::new());
        let (mut sessions, mut session_count) = (HashSet::new(), 0);
        let mut sends: HashMap<(String, String), Value> = HashMap::new();
        // The event streams end once it is dropped.
        let mut running = std::sync::Arc::new(());
        let mut page_reads = 0;
        // Connections of calls that never get an answer, kept open.
        let mut unanswered = Vec::new();
        let mut shows = ShowJson::default();
        for stream in listener.incoming() {
            if stopped.exists() {
                return;
            }
            if std::fs::remove_file(dir.join("restart")).is_ok() {
                sessions.clear();
                unanswered.clear();
                running = std::sync::Arc::new(());
            }
            let Ok(mut stream) = stream else { continue };
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let path = request_line.split_whitespace().nth(1).unwrap_or_default().to_string();
            let (mut length, mut bearer, mut session) = (0, String::new(), None);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                let (key, value) = line.split_once(':').unwrap();
                match key.to_ascii_lowercase().as_str() {
                    "content-length" => length = value.trim().parse().unwrap(),
                    "authorization" => bearer = value.trim().trim_start_matches("Bearer ").to_string(),
                    "mcp-session-id" => session = Some(value.trim().to_string()),
                    _ => {}
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            let json = |status: u16, value: Value| (status, value.to_string());
            let (status, answer) = match path.as_str() {
                "/oauth/mcp/register" => {
                    log("oauth register".into());
                    json(201, serde_json::json!({"client_id": "c1"}))
                }
                "/oauth/mcp/decision" => {
                    let request: Value = serde_json::from_str(&body).unwrap();
                    let decision = &request["decision"];
                    if decision["code"] != "pair-1" || decision["access"] != "full-access" {
                        json(400, serde_json::json!({"error": "invalid_grant", "error_description": "Invalid pairing code"}))
                    } else {
                        let code = format!("ac{}", codes.len() + 1);
                        codes.insert(code.clone(), request["authorization"]["code_challenge"].as_str().unwrap().to_string());
                        json(200, serde_json::json!({"redirectTo": format!("http://127.0.0.1/callback?code={code}&state=s")}))
                    }
                }
                "/oauth/mcp/token" => {
                    let form: HashMap<&str, &str> = body.split('&').filter_map(|pair| pair.split_once('=')).collect();
                    let challenge = codes.remove(form["code"]).unwrap();
                    assert_eq!(base64url(&sha2::Sha256::digest(form["code_verifier"].as_bytes())), challenge, "PKCE");
                    let token = format!("tok-secret-{}", tokens.len() + 1);
                    tokens.insert(token.clone());
                    log("oauth token".into());
                    json(200, serde_json::json!({"access_token": token, "token_type": "Bearer", "expires_in": 2_592_000}))
                }
                "/mcp" => {
                    if std::fs::remove_file(dir.join("revoke")).is_ok() {
                        tokens.clear();
                    }
                    let request: Value = serde_json::from_str(&body).unwrap();
                    if !tokens.contains(&bearer) {
                        json(401, serde_json::json!({"error": "invalid_mcp_credential"}))
                    } else if session.as_ref().is_some_and(|session| !sessions.contains(session)) {
                        let message = "Unknown or expired MCP-Session-Id; send initialize without an MCP-Session-Id header to start a new session";
                        json(404, serde_json::json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": message}}))
                    } else if request.get("id").is_none() {
                        (202, String::new())
                    } else if request["method"] == "events/stream" {
                        let name = request["params"]["name"].as_str().unwrap().to_string();
                        log(format!("events {name} {}", request["params"]["arguments"]));
                        if dir.join("events-fail").exists() {
                            json(
                                404,
                                serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32601, "message": "Method not found: events/stream"}}),
                            )
                        } else {
                            let (dir, server) = (dir.clone(), std::sync::Arc::downgrade(&running));
                            let arguments = request["params"]["arguments"].clone();
                            std::thread::spawn(move || serve_events(stream, &dir, &server, &name, &arguments));
                            continue;
                        }
                    } else if request["params"]["name"] == "t3_thread_read"
                        && request["params"]["arguments"]["view"] == "messages"
                        && std::fs::read_to_string(dir.join("down")).is_ok_and(|down| down.trim() != "0")
                    {
                        // The server is down for `t3 thread show` too, which counts `down` down.
                        (503, String::new())
                    } else if request["method"] == "initialize" {
                        if !dir.join("no-session-id").exists() {
                            session_count += 1;
                            session = Some(format!("s{session_count}"));
                            sessions.extend(session.clone());
                        }
                        json(200, serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": {"protocolVersion": "2025-06-18", "capabilities": {}}}))
                    } else {
                        let (tool, arguments) = (request["params"]["name"].as_str().unwrap(), &request["params"]["arguments"]);
                        // Decided before the call is logged: a test that saw the call may remove the file.
                        let hangs = (tool == "t3_thread_list" && dir.join("list-hang").exists())
                            || (tool == "t3_thread_wait" && dir.join("wait-hangs").exists())
                            || (tool == "t3_thread_read"
                                && arguments["view"] == "activity"
                                && std::fs::read_to_string(dir.join("read-hangs-after"))
                                    .is_ok_and(|after| page_reads >= after.trim().parse::<usize>().unwrap()));
                        log(format!("mcp {tool} {arguments}"));
                        let send_status = std::fs::read_to_string(dir.join("send-status")).ok().filter(|_| tool == "t3_thread_send");
                        if let Some(status) = send_status {
                            let _ = write!(stream, "HTTP/1.1 {status} X\r\ncontent-length: 7\r\nconnection: close\r\n\r\nno send");
                            continue;
                        }
                        if hangs {
                            unanswered.push(stream);
                            continue;
                        }
                        let thread = |id: &str| serde_json::json!({"threadId": id, "link": format!("https://t3/{id}"), "runId": "r2", "status": "starting"});
                        let result = match tool {
                            "t3_project_list" => Ok(serde_json::json!({"projects": [{"id": "p1", "workspaceRoot": project}], "nextCursor": null})),
                            "t3_thread_list" if dir.join("list-fail").exists() => {
                                Err("Could not reach the T3 Code server at http://127.0.0.1:3773".to_string())
                            }
                            "t3_thread_list" => Ok(
                                serde_json::json!({"threads": serde_json::from_str::<Value>(&std::fs::read_to_string(dir.join("list.json")).unwrap()).unwrap(), "nextCursor": null}),
                            ),
                            "t3_thread_launch" => match std::fs::read_to_string(dir.join("launch-error")) {
                                Ok(error) => Err(error),
                                // The provider's modes (`runtime-modes`): T3 Code refuses a mode it doesn't offer.
                                Err(_)
                                    if std::fs::read_to_string(dir.join("runtime-modes"))
                                        .is_ok_and(|modes| !modes.split(", ").any(|mode| arguments["runtimeMode"] == mode.trim())) =>
                                {
                                    let modes = std::fs::read_to_string(dir.join("runtime-modes")).unwrap();
                                    let message = format!(
                                        "Provider muse does not offer runtime mode {}, so it would run as approval-required. Use one of: {}.",
                                        arguments["runtimeMode"].as_str().unwrap(),
                                        modes.trim()
                                    );
                                    Err(serde_json::json!({"_tag": "OrchestratorMcpFailure", "code": "invalid_request", "message": message}).to_string())
                                }
                                Err(_) => {
                                    let n = threads.len() + 1;
                                    let id = threads.entry(arguments["clientRequestId"].as_str().unwrap().to_string()).or_insert_with(|| format!("t{n}"));
                                    std::fs::write(dir.join("launched"), id.as_str()).unwrap();
                                    if dir.join("launch-lost").exists() {
                                        continue;
                                    }
                                    if dir.join("revoke-mid-turn").exists() {
                                        let dir = dir.clone();
                                        std::thread::spawn(move || {
                                            std::thread::sleep(Duration::from_secs(1));
                                            std::fs::write(dir.join("pairing-fail"), "").unwrap();
                                            std::fs::write(dir.join("revoke"), "").unwrap();
                                        });
                                    }
                                    Ok(thread(id))
                                }
                            },
                            "t3_thread_send" if dir.join("send-error").exists() => Err(std::fs::read_to_string(dir.join("send-error")).unwrap()),
                            "t3_thread_send" => {
                                let request = (bearer.clone(), arguments["clientRequestId"].as_str().unwrap().to_string());
                                let sent = sends.entry(request).or_insert_with(|| {
                                    let mut runs = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("runs")).unwrap();
                                    writeln!(runs, "{}", arguments["message"].as_str().unwrap()).unwrap();
                                    // The sent run's thread, from `after-send.json`: its `latestRunId` names the run.
                                    let mut sent = thread(arguments["threadId"].as_str().unwrap());
                                    if let Ok(after) = std::fs::read_to_string(dir.join("after-send.json")) {
                                        sent["runId"] = serde_json::from_str::<Value>(&after).unwrap()["thread"]["latestRunId"].clone();
                                        std::fs::rename(dir.join("after-send.json"), dir.join("show.json")).unwrap();
                                    }
                                    sent
                                });
                                let lost = std::fs::read_to_string(dir.join("send-lost")).map_or(0, |lost| lost.trim().parse::<u32>().unwrap());
                                if lost > 0 {
                                    std::fs::write(dir.join("send-lost"), (lost - 1).to_string()).unwrap();
                                    if dir.join("lost-send-revokes").exists() {
                                        std::fs::write(dir.join("revoke"), "").unwrap();
                                    }
                                    continue;
                                }
                                Ok(sent.clone())
                            }
                            "t3_thread_wait" if dir.join("wait-refused").exists() => {
                                let refused = std::fs::read_to_string(dir.join("wait-refused")).unwrap();
                                let code = refused.split_whitespace().next().unwrap();
                                if refused.ends_with(" once") {
                                    std::fs::remove_file(dir.join("wait-refused")).unwrap();
                                }
                                Err(serde_json::json!({"_tag": "OrchestratorMcpFailure", "code": code, "message": format!("Refused with {code}.")}).to_string())
                            }
                            "t3_thread_wait" if dir.join("outputs.json").exists() => {
                                let outputs: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("outputs.json")).unwrap()).unwrap();
                                let run = arguments["runId"].as_str().unwrap();
                                let mut waited = serde_json::json!({"threadId": arguments["threadId"], "runId": run, "status": "completed", "timedOut": false});
                                match outputs.get(run) {
                                    Some(output) => waited["output"] = output.clone(),
                                    None => waited["timedOut"] = dir.join("wait-times-out").exists().into(),
                                }
                                Ok(waited)
                            }
                            "t3_thread_wait" => Ok(match std::fs::read_to_string(dir.join("output.json")) {
                                Ok(output) => {
                                    serde_json::json!({"threadId": arguments["threadId"], "runId": "r2", "status": "completed", "timedOut": false, "output": serde_json::from_str::<Value>(&output).unwrap()})
                                }
                                // T3 Code times the wait out when the run submitted nothing and no continuation runs (HARN-101).
                                Err(_) => {
                                    let _ = std::fs::rename(dir.join("continuation.json"), dir.join("show.json"));
                                    serde_json::json!({"threadId": arguments["threadId"], "runId": "r2", "status": "completed", "timedOut": dir.join("wait-times-out").exists()})
                                }
                            }),
                            "t3_thread_read"
                                if arguments.get("itemId").is_none()
                                    && std::fs::read_to_string(dir.join("read-fail-after"))
                                        .is_ok_and(|after| page_reads >= after.trim().parse::<usize>().unwrap()) =>
                            {
                                Err("Thread read failed".to_string())
                            }
                            "t3_thread_read" if arguments.get("itemId").is_some() && dir.join("text-refused").exists() => {
                                Err(serde_json::json!({"_tag": "OrchestratorMcpFailure", "code": "capability_denied", "message": "Refused."}).to_string())
                            }
                            "t3_thread_read" if arguments["view"] == "messages" => {
                                // T3 Code's refusal: `{"_tag":"OrchestratorMcpFailure","code":…,"message":…}`.
                                let refuse = |code: &str, message: String| {
                                    Err(serde_json::json!({"_tag": "OrchestratorMcpFailure", "code": code, "message": message}).to_string())
                                };
                                let refused = std::fs::read_to_string(dir.join("read-refused")).ok();
                                if dir.join("gone").exists() {
                                    refuse("thread_not_found", format!("Thread {} is no longer available.", arguments["threadId"].as_str().unwrap()))
                                } else if let Some(refused) = refused {
                                    let mut words = refused.split_whitespace();
                                    let code = words.next().unwrap().to_string();
                                    match words.next().map(|times| times.parse::<u32>().unwrap()) {
                                        Some(1) => std::fs::remove_file(dir.join("read-refused")).unwrap(),
                                        Some(times) => std::fs::write(dir.join("read-refused"), format!("{code} {}", times - 1)).unwrap(),
                                        None => {}
                                    }
                                    refuse(&code, format!("Refused with {code}."))
                                } else {
                                    let show = shows.read(&dir).unwrap();
                                    let kind = |role: &Value| if role == "user" { "user_message" } else { "assistant_message" };
                                    let items: Vec<Value> = show["messages"]
                                        .as_array()
                                        .unwrap()
                                        .iter()
                                        .enumerate()
                                        .map(|(n, m)| serde_json::json!({"position": n, "itemId": format!("m{n}"), "runId": m["runId"], "type": kind(&m["role"]), "text": m["text"]}))
                                        .collect();
                                    // The newest `limit` before `beforePosition`, at most `messages-page` of them (T3 Code's byte budget).
                                    let before = arguments["beforePosition"].as_u64().unwrap_or(u64::MAX);
                                    let budget = std::fs::read_to_string(dir.join("messages-page")).map_or(usize::MAX, |n| n.trim().parse().unwrap());
                                    let limit = (arguments["limit"].as_u64().unwrap() as usize).min(budget);
                                    let older: Vec<&Value> = items.iter().filter(|item| item["position"].as_u64().unwrap() < before).collect();
                                    let page = &older[older.len().saturating_sub(limit)..];
                                    let earlier = page.first().filter(|_| page.len() < older.len()).map(|item| item["position"].clone());
                                    let max = arguments["maxCharsPerItem"].as_u64().unwrap() as usize;
                                    let page: Vec<Value> = page
                                        .iter()
                                        .map(|item| {
                                            let mut item = (*item).clone();
                                            let (text, next) = chars_from(item["text"].as_str().unwrap_or_default(), 0, max);
                                            if let Some((text, next)) = next.map(|next| (text.to_string(), next)) {
                                                item["text"] = text.into();
                                                item["textTruncated"] = true.into();
                                                item["nextTextOffset"] = next.into();
                                            }
                                            item
                                        })
                                        .collect();
                                    Ok(serde_json::json!({"thread": show["thread"], "items": page, "earlierPosition": earlier, "hasMore": false}))
                                }
                            }
                            "t3_thread_read" => {
                                // The activity holds the replies `thread show` prints, unless `activity.json` says what it holds.
                                let mut items: Vec<Value> = match std::fs::read_to_string(dir.join("activity.json")) {
                                    Ok(activity) => serde_json::from_str(&activity).unwrap(),
                                    Err(_) => shows
                                        .read(&dir)
                                        .and_then(|show| show["messages"].as_array().cloned())
                                        .unwrap_or_default()
                                        .into_iter()
                                        .enumerate()
                                        .filter(|(_, m)| m["role"] == "assistant")
                                        .map(|(n, m)| serde_json::json!({"itemId": format!("m{n}"), "runId": m["runId"], "type": "assistant_message", "status": "completed", "text": m["text"]}))
                                        .collect(),
                                };
                                // The items in `activity-more.json` arrive after the first page read.
                                if arguments.get("itemId").is_none() {
                                    page_reads += 1;
                                }
                                if page_reads > 1
                                    && let Ok(more) = std::fs::read_to_string(dir.join("activity-more.json"))
                                {
                                    items.extend(serde_json::from_str::<Vec<Value>>(&more).unwrap());
                                }
                                // Positions count from 0 where an item has none.
                                let items: Vec<Value> = items
                                    .into_iter()
                                    .enumerate()
                                    .map(|(n, mut item)| {
                                        if item.get("position").is_none() {
                                            item["position"] = n.into();
                                        }
                                        item
                                    })
                                    .collect();
                                let at = |item: &Value| item["position"].as_u64().unwrap();
                                let budget = std::fs::read_to_string(dir.join("activity-page")).map_or(usize::MAX, |n| n.trim().parse().unwrap());
                                let limit = arguments["limit"].as_u64().map_or(20, |n| n as usize).min(budget);
                                let max = arguments["maxCharsPerItem"].as_u64().map_or(usize::MAX, |n| n as usize);
                                if let Some(id) = arguments["itemId"].as_str() {
                                    let from = arguments["textOffset"].as_u64().unwrap_or(0) as usize;
                                    let part = items.iter().find(|item| item["itemId"] == id).map(|item| {
                                        let (text, next) = chars_from(item["text"].as_str().unwrap(), from, max);
                                        let mut part = item.clone();
                                        part["text"] = text.into();
                                        part["textTruncated"] = next.is_some().into();
                                        part["nextTextOffset"] = next.map_or(Value::Null, Into::into);
                                        part
                                    });
                                    Ok(serde_json::json!({"items": Vec::from_iter(part)}))
                                } else {
                                    let page: Vec<&Value> = match (arguments["beforePosition"].as_u64(), arguments["afterPosition"].as_i64()) {
                                        (Some(before), _) => {
                                            let older: Vec<&Value> = items.iter().filter(|item| at(item) < before).collect();
                                            older[older.len().saturating_sub(limit)..].to_vec()
                                        }
                                        (None, Some(after)) => items.iter().filter(|item| at(item) as i64 > after).take(limit).collect(),
                                        (None, None) => items.iter().take(limit).collect(),
                                    };
                                    let earlier = page.first().filter(|first| items.iter().any(|item| at(item) < at(first))).map(|first| at(first));
                                    let has_more = page.last().is_some_and(|last| items.iter().any(|item| at(item) > at(last)));
                                    let page: Vec<Value> = page
                                        .into_iter()
                                        .map(|item| {
                                            let mut item = item.clone();
                                            let (text, next) = chars_from(item["text"].as_str().unwrap_or_default(), 0, max);
                                            if let Some((text, next)) = next.map(|next| (text.to_string(), next)) {
                                                item["text"] = text.into();
                                                item["textTruncated"] = true.into();
                                                item["nextTextOffset"] = next.into();
                                            }
                                            item
                                        })
                                        .collect();
                                    Ok(serde_json::json!({"items": page, "hasMore": has_more, "earlierPosition": earlier}))
                                }
                            }
                            _ => Ok(serde_json::json!({"sequence": 1})),
                        };
                        let result = match result {
                            Ok(content) => {
                                serde_json::json!({"content": [{"type": "text", "text": content.to_string()}], "structuredContent": content, "isError": false})
                            }
                            Err(error) => serde_json::json!({"content": [{"type": "text", "text": error}], "isError": true}),
                        };
                        json(200, serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
                    }
                }
                _ => (404, String::new()),
            };
            let session = session.filter(|_| status != 404).map(|session| format!("mcp-session-id: {session}\r\n")).unwrap_or_default();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{session}content-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    origin
}

/// One `events/stream` subscription of the fake T3 Code server, as SSE over chunked transfer: `active`, then each
/// event once. `thread.run_settled`: the data in `settled.json`, else the run of `show.json` once it neither runs nor
/// waits for an answer (`outcome`: its status); while `settle-after-read` exists, only once the activity was read, so the
/// turn reads it again on this event (HARN-119). `thread.needs_input`: once `show.json` has a pending request. The
/// events name the subscribed thread, or for a project the thread launched last. With `events-drop`, the stream is
/// terminated; once `server` is dropped, its server is gone and the connection closes.
#[cfg(unix)]
fn serve_events(mut stream: std::net::TcpStream, dir: &Path, server: &std::sync::Weak<()>, name: &str, arguments: &Value) {
    use std::io::Write as _;
    let send = |stream: &mut std::net::TcpStream, message: Value| {
        let event = format!("data: {message}\n\n");
        write!(stream, "{:x}\r\n{event}\r\n", event.len()).and_then(|()| stream.flush())
    };
    if write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n").is_err()
        || send(&mut stream, serde_json::json!({"jsonrpc": "2.0", "method": "notifications/events/active", "params": {"cursor": "c0"}})).is_err()
    {
        return;
    }
    let mut sent = std::collections::HashSet::new();
    let mut shows = ShowJson::default();
    loop {
        std::thread::sleep(Duration::from_millis(50));
        if server.strong_count() == 0 {
            return;
        }
        if dir.join("events-drop").exists() {
            let _ = send(
                &mut stream,
                serde_json::json!({"jsonrpc": "2.0", "method": "notifications/events/terminated", "params": {"error": {"message": "the server stopped"}}}),
            );
            let _ = write!(stream, "0\r\n\r\n");
            return;
        }
        let thread = shows.read(dir).map(|shown| shown["thread"].clone()).unwrap_or_default();
        let thread = &thread;
        let id = match arguments["threadIds"][0].as_str() {
            Some(id) => id.to_string(),
            None => std::fs::read_to_string(dir.join("launched")).unwrap_or_default(),
        };
        let data = match name {
            "thread.run_settled"
                if dir.join("settle-after-read").exists() && !mcp_calls(dir, "t3_thread_read").iter().any(|read| read["view"] == "activity") =>
            {
                None
            }
            "thread.run_settled" => match std::fs::read_to_string(dir.join("settled.json")) {
                Ok(settled) => serde_json::from_str(&settled).ok(),
                Err(_) => {
                    let status = thread["status"].as_str().unwrap_or_default();
                    let settled = thread.is_object() && thread["activeRunId"].is_null() && !matches!(status, "running" | "starting" | "waiting");
                    (settled && thread["pendingRequestCount"].as_u64().unwrap_or(0) == 0)
                        .then(|| serde_json::json!({"type": name, "threadId": id, "runId": thread["latestRunId"], "outcome": status}))
                }
            },
            _ => (thread["pendingRequestCount"].as_u64().unwrap_or(0) > 0)
                .then(|| serde_json::json!({"type": name, "threadId": id, "requestId": "q1", "kind": "user_input"})),
        };
        if let Some(data) = data.filter(|data| sent.insert(data.to_string())) {
            let event = serde_json::json!({"jsonrpc": "2.0", "method": "notifications/events/event", "params": {"eventId": sent.len().to_string(), "name": name, "data": data}});
            if send(&mut stream, event).is_err() {
                return;
            }
        }
    }
}

/// `text`'s characters from `from`, at most `max`, and the offset after them when the text goes on. An ASCII text is cut
/// by bytes: the fake T3 Code server cuts a reply of 450,000 characters on each of a test's 64 reads, and copying it into
/// a `Vec<char>` each time, unoptimized, was most of that test's work, which took over 40 s at background priority under
/// load (HARN-79).
#[cfg(unix)]
fn chars_from(text: &str, from: usize, max: usize) -> (&str, Option<usize>) {
    let ascii = text.is_ascii();
    let at = |n: usize| if ascii { n.min(text.len()) } else { text.char_indices().nth(n).map_or(text.len(), |(i, _)| i) };
    let (start, end) = (at(from), at(from.saturating_add(max)));
    (&text[start..end], (end < text.len()).then(|| from + max))
}

/// The fake T3 Code server's `show.json`, parsed again only when its text changed: a reply of 450,000 characters was
/// parsed, unoptimized, on each of a test's 70 reads and every 50 ms for the events, which slowed it under load (HARN-79).
#[cfg(unix)]
#[derive(Default)]
struct ShowJson(Option<(String, Value)>);

#[cfg(unix)]
impl ShowJson {
    fn read(&mut self, dir: &Path) -> Option<&Value> {
        let text = std::fs::read_to_string(dir.join("show.json")).ok()?;
        if self.0.as_ref().is_none_or(|(parsed, _)| *parsed != text) {
            let value = serde_json::from_str(&text).ok()?;
            self.0 = Some((text, value));
        }
        self.0.as_ref().map(|(_, value)| value)
    }
}

/// The fake T3 Code server's calls of `tool`, with their arguments.
#[cfg(unix)]
fn mcp_calls(dir: &Path, tool: &str) -> Vec<Value> {
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
    let prefix = format!("mcp {tool} ");
    calls.lines().filter_map(|line| line.strip_prefix(&prefix)).map(|args| serde_json::from_str(args).unwrap()).collect()
}

#[cfg(unix)]
fn count_calls(dir: &Path, call: &str) -> usize {
    std::fs::read_to_string(dir.join("calls")).unwrap_or_default().lines().filter(|line| *line == call).count()
}

/// Makes `home.cwd` a git repository with a commit and adds the worktree `<home>/wt`; returns its path.
#[cfg(unix)]
fn git_worktree(home: &Home) -> PathBuf {
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").args(args).current_dir(&home.cwd).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", text(&output));
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "first"]);
    let worktree = home.dir.path().join("wt");
    git(&["worktree", "add", "-q", "-b", "agent/DEV-1", worktree.to_str().unwrap()]);
    worktree.canonicalize().unwrap()
}

/// Replaces a JSON file the fake T3 Code server reads by a rename, so that a read during the write gets the old or the
/// new text, never a part.
#[cfg(unix)]
fn put_json(dir: &Path, name: &str, json: &str) {
    use std::io::Write as _;
    let mut file = tempfile::NamedTempFile::new_in(dir).unwrap();
    file.write_all(json.as_bytes()).unwrap();
    file.persist(dir.join(name)).unwrap();
}

#[cfg(unix)]
fn show(dir: &Path, status: &str, active: &str, pending: u64, messages: &str) {
    let json = format!(
        r#"{{"thread":{{"threadId":"t1","link":"https://t3/t1","status":"{status}","activeRunId":{active},"latestRunId":"r2","pendingRequestCount":{pending}}},"messages":{messages}}}"#
    );
    put_json(dir, "show.json", &json);
}

/// HARN-213: the fake server read `show.json` cut short by a write and panicked.
#[cfg(unix)]
#[test]
fn the_fake_t3_servers_show_json_is_never_read_half_written() {
    let dir = tempfile::tempdir().unwrap();
    show(dir.path(), "running", "null", 0, "[]");
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| (0..2000).for_each(|_| show(dir.path(), "running", "null", 0, "[]")));
        while !writer.is_finished() {
            assert!(ShowJson::default().read(dir.path()).is_some());
        }
    });
}

/// Ends the run of `show.json` after `seconds`, with `messages`.
#[cfg(unix)]
fn complete_after(dir: &Path, seconds: u64, messages: &'static str) {
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(seconds));
        show(&dir, "completed", "null", 0, messages);
    });
}

#[cfg(unix)]
#[test]
fn a_t3_turn_reports_the_threads_tool_calls_thoughts_and_replies_from_its_activity() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let long = "word ".repeat(1000);
    show(&dir, "completed", "null", 0, &serde_json::json!([{"role": "assistant", "runId": "r2", "text": long}]).to_string());
    let item = |id: &str, kind: &str, status: &str, text: &str| serde_json::json!({"itemId": id, "runId": "r2", "type": kind, "status": status, "title": null, "text": text});
    let items = [
        item("u1", "user_message", "completed", "Fix it"),
        item("th1", "reasoning", "completed", "Reading the tests."),
        item("c1", "command_execution", "failed", "$ cargo test\nerror: 1 failed"),
        item("m1", "assistant_message", "completed", &long),
        item("x1", "command_execution", "completed", "$ ls")
            .as_object()
            .cloned()
            .map(|mut other| {
                other.insert("runId".into(), "r1".into());
                Value::Object(other)
            })
            .unwrap(),
    ];
    std::fs::write(dir.join("activity.json"), Value::from(items.to_vec()).to_string()).unwrap();
    let run = home.run(&["run", "t3", "--name", "a", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("a");
    let types: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).filter(|t| *t != "session.started").collect();
    assert_eq!(
        types,
        ["turn.started", "thought.delta", "tool.started", "tool.finished", "message.delta", "milestone", "message", "turn.finished"],
        "{events:?}"
    );
    let tool = events.iter().find(|e| e["type"] == "tool.started").unwrap();
    assert_eq!((&tool["id"], &tool["title"], &tool["kind"]), (&"c1".into(), &"cargo test".into(), &"execute".into()), "{tool}");
    assert_eq!(tool["raw"]["text"], "$ cargo test\nerror: 1 failed", "{tool}");
    let done = events.iter().find(|e| e["type"] == "tool.finished").unwrap();
    assert_eq!((&done["id"], &done["status"]), (&"c1".into(), &"failed".into()), "{done}");
    assert_eq!(done["output"], "error: 1 failed", "{done}");
    // The reply is longer than one read gives; it is read on by its id.
    let reply = events.iter().find(|e| e["type"] == "message.delta").unwrap();
    assert_eq!(reply["text"].as_str().unwrap(), format!("{long}\n\n"));
    assert!(mcp_calls(&dir, "t3_thread_read").iter().any(|read| read["itemId"] == "m1" && read["textOffset"] == 4000));
}

#[cfg(unix)]
#[test]
fn a_t3_tool_result_too_long_to_read_keeps_its_tool_call_and_the_later_ones() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let long = "x".repeat(450_000);
    let item = |id: &str, kind: &str, title: Value, text: &str| serde_json::json!({"itemId": id, "runId": "r2", "type": kind, "status": "completed", "title": title, "text": text});
    // T3 Code's JSON of a call: the name, the input, then the output (HARN-445).
    let shot = format!(r#"{{"toolName":"preview_snapshot","input":{{"tab":1}},"output":{{"content":[{{"type":"image","data":"{long}"}}]}}}}"#);
    let written = format!(r#"{{"toolName":"Write","input":{{"content":"{long}"}},"output":"ok"}}"#);
    let items = [
        item("s1", "dynamic_tool", "preview_snapshot".into(), &shot),
        item("c1", "command_execution", Value::Null, &format!("$ yes\n{long}")),
        item("c2", "command_execution", Value::Null, &format!("$ seq\n{}", "y".repeat(20_000))),
        item("f1", "file_change", Value::Null, &format!("/work/repo/a.rs\n+1 -0\n{long}")),
        item("w1", "dynamic_tool", Value::Null, &written),
        item("c3", "command_execution", Value::Null, "$ ls\na.rs"),
        item("m1", "assistant_message", Value::Null, "Done."),
    ];
    std::fs::write(dir.join("activity.json"), Value::from(items.to_vec()).to_string()).unwrap();
    let run = home.run(&["run", "t3", "--name", "a", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("a");
    assert!(!events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("could not read")), "a notice");
    let tools = |kind: &str| events.iter().filter(|e| e["type"] == kind).cloned().collect::<Vec<Value>>();
    let (started, finished) = (tools("tool.started"), tools("tool.finished"));
    let named = [("s1", "preview_snapshot"), ("c1", "yes"), ("c2", "seq"), ("f1", "/work/repo/a.rs"), ("w1", "Write"), ("c3", "ls")];
    for events in [&started, &finished] {
        let got: Vec<(&str, &str)> = events.iter().map(|e| (e["id"].as_str().unwrap(), e["title"].as_str().unwrap())).collect();
        assert_eq!(got, named);
    }
    assert!(finished.iter().all(|e| e["status"] == "completed"));
    assert_eq!(started[0]["input"], serde_json::json!({"tab": 1}));
    assert_eq!(started[3]["locations"], serde_json::json!(["/work/repo/a.rs"]));
    let output = |n: usize| finished[n]["output"].as_str().unwrap_or_default();
    assert!(output(0).starts_with(r#"{"content":[{"type":"image","data":"xxx"#), "{}", &output(0)[..60]);
    for n in [0, 1] {
        assert!(output(n).contains("… [at least ") && output(n).ends_with(" more bytes]"), "{n}");
        assert!(output(n).len() < 16 * 1024 + 50, "{n}");
    }
    // Read whole, its length is known.
    assert!(output(2).ends_with(&format!("… [{} more bytes]", 20_000 - 16 * 1024)));
    // An input that goes on after 20 reads is left out, with the output behind it.
    assert!(started[4].get("input").is_none() && finished[4].get("output").is_none());
    assert_eq!(output(5), "a.rs");
    let reads = mcp_calls(&dir, "t3_thread_read");
    let counts = named.map(|(id, _)| reads.iter().filter(|read| read["itemId"] == id).count());
    assert_eq!(counts, [1, 1, 1, 0, 20, 0]);
}

#[cfg(unix)]
#[test]
fn a_t3_turn_reads_its_activity_page_by_page_without_missing_or_repeating_an_item() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done"}]"#);
    let command = |n: usize, run: &str| serde_json::json!({"itemId": format!("c{n}"), "runId": run, "type": "command_execution", "status": "completed", "text": format!("$ step {n}")});
    // An earlier run, then more than two pages of this run's items before the first read, and more than two after it.
    let before: Vec<Value> = (0..5).map(|n| command(n, "r1")).chain((5..255).map(|n| command(n, "r2"))).collect();
    let after: Vec<Value> = (255..505).map(|n| command(n, "r2")).collect();
    std::fs::write(dir.join("activity.json"), Value::from(before).to_string()).unwrap();
    std::fs::write(dir.join("activity-more.json"), Value::from(after).to_string()).unwrap();
    std::fs::write(dir.join("settle-after-read"), "").unwrap();
    let run = home.run(&["run", "t3", "--name", "p", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("p");
    let started: Vec<&str> = events.iter().filter(|e| e["type"] == "tool.started").map(|e| e["id"].as_str().unwrap()).collect();
    let expected: Vec<String> = (5..505).map(|n| format!("c{n}")).collect();
    assert_eq!(started, expected);
    assert_eq!(events.iter().filter(|e| e["type"] == "tool.finished").count(), 500);
    let reads = mcp_calls(&dir, "t3_thread_read");
    assert!(reads.iter().filter(|read| read.get("beforePosition").is_some()).count() >= 3, "{reads:?}");
    assert!(reads.iter().filter(|read| read.get("afterPosition").is_some()).count() >= 3, "{reads:?}");
}

/// `count` command items `c<n>` of run r2 from `from` on.
#[cfg(unix)]
fn commands(from: usize, count: usize) -> Vec<Value> {
    let command = |n: usize| serde_json::json!({"itemId": format!("c{n}"), "runId": "r2", "type": "command_execution", "status": "completed", "text": format!("$ step {n}")});
    (from..from + count).map(command).collect()
}

/// The tool ids of `events` of type `kind`, in order.
#[cfg(unix)]
fn tool_ids<'a>(events: &'a [Value], kind: &str) -> Vec<&'a str> {
    events.iter().filter(|e| e["type"] == kind).map(|e| e["id"].as_str().unwrap()).collect()
}

/// HARN-157: each poll read on from the oldest open item, 1000 items at most, so it never got past them.
#[cfg(unix)]
#[test]
fn a_t3_tool_call_that_stays_open_doesnt_hold_back_the_items_after_it() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "running", "\"r2\"", 0, "[]");
    let mut first = commands(0, 5);
    first[0]["status"] = "running".into();
    std::fs::write(dir.join("activity.json"), Value::from(first).to_string()).unwrap();
    std::fs::write(dir.join("activity-more.json"), Value::from(commands(5, 1545)).to_string()).unwrap();
    let ends = dir.clone();
    std::thread::spawn(move || {
        // The first poll's read, the second's eleven, and the third's first: the command ends after a few polls saw it open.
        while mcp_calls(&ends, "t3_thread_read").iter().filter(|read| read["view"] == "activity").count() < 13 {
            std::thread::sleep(Duration::from_millis(50));
        }
        put_json(&ends, "activity.json", &Value::from(commands(0, 5)).to_string());
        show(&ends, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done"}]"#);
    });
    let run = home.run(&["run", "t3", "--name", "o", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("o");
    let expected: Vec<String> = (0..1550).map(|n| format!("c{n}")).collect();
    assert_eq!(tool_ids(&events, "tool.started"), expected);
    let finished = tool_ids(&events, "tool.finished");
    assert_eq!(finished.iter().filter(|id| **id == "c0").count(), 1);
    assert_eq!(finished.into_iter().filter(|id| *id != "c0").collect::<Vec<_>>(), expected[1..]);
    // Only the open item is read again, not those after it.
    let again: Vec<Value> = mcp_calls(&dir, "t3_thread_read").into_iter().filter(|read| read["afterPosition"] == -1).collect();
    assert!(again.len() >= 2 && again.iter().all(|read| read["limit"] == 1), "{again:?}");
}

/// The activity reads and the polls (each reads the thread's messages once) of a t3 session so far.
#[cfg(unix)]
fn activity_reads(dir: &Path) -> (Vec<Value>, usize) {
    let (activity, messages): (Vec<Value>, Vec<Value>) = mcp_calls(dir, "t3_thread_read").into_iter().partition(|read| read["view"] == "activity");
    (activity, messages.len())
}

/// HARN-446: T3 Code removed an earlier item, so an open call and the items after it moved down one position. The call
/// never got its `tool.finished`, and an item that landed on the last read position was never sent.
#[cfg(unix)]
#[test]
fn a_t3_tool_call_that_moves_down_while_open_is_reported_to_its_end_with_the_items_after_it() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "running", "\"r2\"", 0, "[]");
    // c0 is removed later; c1 runs on.
    let mut first = commands(0, 4);
    first[1]["status"] = "running".into();
    put_json(&dir, "activity.json", &Value::from(first.clone()).to_string());
    succeeds(&home, &["run", "t3", "--name", "mv", "--no-wait", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    until("a few polls", || activity_reads(&dir).1 >= 4);
    // Nothing moved: a poll reads the open item and the new ones, and looks for nothing.
    let (reads, polls) = activity_reads(&dir);
    assert!(reads.len() <= 2 * polls, "{polls} polls: {reads:?}");
    assert_eq!(reads.iter().filter(|read| read.get("afterPosition").is_none()).count(), 1, "{reads:?}");
    // c4 lands on c3's old position, the last one read.
    let mut moved = commands(1, 4);
    moved[0]["status"] = "running".into();
    put_json(&dir, "activity.json", &Value::from(moved).to_string());
    until("the item at the last read position", || tool_ids(&home.events("mv"), "tool.started").contains(&"c4"));
    let mut ended = commands(1, 4);
    ended[0]["text"] = "$ step 1\nok".into();
    put_json(&dir, "activity.json", &Value::from(ended).to_string());
    until("end of c1", || tool_ids(&home.events("mv"), "tool.finished").contains(&"c1"));
    // The last item read is removed, and two more come.
    put_json(&dir, "activity.json", &Value::from([commands(1, 3), commands(5, 2)].concat()).to_string());
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done"}]"#);
    home.wait_for("mv", "turn.finished");
    let events = home.events("mv");
    assert_eq!(tool_ids(&events, "tool.started"), ["c0", "c1", "c2", "c3", "c4", "c5", "c6"], "{events:?}");
    assert_eq!(tool_ids(&events, "tool.finished"), ["c0", "c2", "c3", "c4", "c1", "c5", "c6"], "{events:?}");
    let end = events.iter().find(|e| e["type"] == "tool.finished" && e["id"] == "c1").unwrap();
    assert_eq!((&end["status"], &end["output"]), (&"completed".into(), &"ok".into()), "{end}");
}

/// HARN-446: an open item that T3 Code removed is looked for once, not on each poll.
#[cfg(unix)]
#[test]
fn a_t3_tool_call_removed_while_open_is_looked_for_once() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "running", "\"r2\"", 0, "[]");
    let mut first = commands(0, 4);
    first[1]["status"] = "running".into();
    put_json(&dir, "activity.json", &Value::from(first).to_string());
    succeeds(&home, &["run", "t3", "--name", "rm", "--no-wait", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    until("the first read", || !activity_reads(&dir).0.is_empty());
    put_json(&dir, "activity.json", &Value::from([commands(0, 1), commands(2, 2)].concat()).to_string());
    let lookups = || activity_reads(&dir).0.iter().filter(|read| read["itemId"] == "c1").count();
    until("the lookup of c1", || lookups() > 0);
    let polls = activity_reads(&dir).1;
    until("a few more polls", || activity_reads(&dir).1 >= polls + 4);
    put_json(&dir, "activity.json", &Value::from([commands(0, 1), commands(2, 3)].concat()).to_string());
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done"}]"#);
    home.wait_for("rm", "turn.finished");
    assert_eq!(lookups(), 1);
    // The turn's first read, and one back from the last read position when the items had moved.
    let (reads, _) = activity_reads(&dir);
    assert_eq!(reads.iter().filter(|read| read.get("beforePosition").is_some()).count(), 2, "{reads:?}");
    assert_eq!(tool_ids(&home.events("rm"), "tool.started"), ["c0", "c1", "c2", "c3", "c4"]);
}

/// HARN-159: the change to the run T3 Code resumed forgot the first run's open tool call and its items not read yet.
#[cfg(unix)]
#[test]
fn a_t3_tool_call_open_when_a_later_run_starts_is_reported_to_its_end() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "running", "\"r2\"", 0, "[]");
    // Run r2 starts c0, which goes on, and c1; its c2 and run r3's c3 come after the first read, c4 when c0 has ended.
    let activity = |count: usize, first: &str| {
        let mut items = commands(0, count);
        items[0]["status"] = first.into();
        for item in items.iter_mut().skip(3) {
            item["runId"] = "r3".into();
        }
        Value::from(items).to_string()
    };
    put_json(&dir, "activity.json", &activity(2, "running"));
    succeeds(&home, &["run", "t3", "--name", "l", "--no-wait", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    let reads = || mcp_calls(&dir, "t3_thread_read").iter().filter(|read| read["view"] == "activity").count();
    let show_r3 = |status: &str, active: &str, messages: &str| {
        let json = format!(
            r#"{{"thread":{{"threadId":"t1","link":"https://t3/t1","status":"{status}","activeRunId":{active},"latestRunId":"r3","pendingRequestCount":0}},"messages":{messages}}}"#
        );
        put_json(&dir, "show.json", &json);
    };
    until("first activity read", || reads() > 0);
    // The thread first: a poll reads it before the activity, so none sees c2 while r2 is still the run.
    show_r3("running", "\"r3\"", "[]");
    put_json(&dir, "activity.json", &activity(4, "running"));
    // Two polls or more see c0 open during r3.
    let seen = reads();
    until("polls that see c0 open", || reads() >= seen + 5);
    put_json(&dir, "activity.json", &activity(4, "completed"));
    // c4 only after c0's end was reported: a poll reads the open items before the new ones, so it could see c4 first.
    until("end of c0", || tool_ids(&home.events("l"), "tool.finished").contains(&"c0"));
    put_json(&dir, "activity.json", &activity(5, "completed"));
    show_r3("completed", "null", r#"[{"role":"assistant","runId":"r3","text":"Done"}]"#);
    home.wait_for("l", "turn.finished");
    let events = home.events("l");
    assert_eq!(tool_ids(&events, "tool.started"), ["c0", "c1", "c2", "c3", "c4"], "{events:?}");
    assert_eq!(tool_ids(&events, "tool.finished"), ["c1", "c2", "c3", "c0", "c4"], "{events:?}");
}

/// T3 Code's byte budget ends a page before its `limit`: the first read goes on back to the run's start, and a run that
/// ends with more than one poll's pages unread is read to its end.
#[cfg(unix)]
#[test]
fn a_t3_turn_reads_short_activity_pages_to_the_runs_start_and_end() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done"}]"#);
    std::fs::write(dir.join("activity-page"), "3").unwrap();
    std::fs::write(dir.join("activity.json"), Value::from(commands(0, 40)).to_string()).unwrap();
    std::fs::write(dir.join("activity-more.json"), Value::from(commands(40, 80)).to_string()).unwrap();
    std::fs::write(dir.join("settle-after-read"), "").unwrap();
    let run = home.run(&["run", "t3", "--name", "b", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("b");
    assert_eq!(tool_ids(&events, "tool.started"), (0..120).map(|n| format!("c{n}")).collect::<Vec<_>>());
    assert!(!events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("activity")), "{events:?}");
}

#[cfg(unix)]
#[test]
fn a_t3_run_too_long_for_the_first_activity_read_says_its_oldest_items_are_missing() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done"}]"#);
    std::fs::write(dir.join("activity-page"), "1").unwrap();
    std::fs::write(dir.join("activity.json"), Value::from(commands(0, 105)).to_string()).unwrap();
    let run = home.run(&["run", "t3", "--name", "k", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("k");
    // 100 pages back from the newest.
    assert_eq!(tool_ids(&events, "tool.started"), (5..105).map(|n| format!("c{n}")).collect::<Vec<_>>());
    let missing =
        |e: &&Value| e["type"] == "notice" && e["text"].as_str().unwrap().contains("some of its earlier tool calls, thoughts and replies are not shown");
    assert_eq!(events.iter().filter(missing).count(), 1, "{events:?}");
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_activity_cant_be_read_still_streams_its_replies() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    std::fs::write(dir.join("read-fail-after"), "0").unwrap();
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Working"}]"#);
    let run = home.run(&["run", "t3", "--name", "f", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("f");
    let notices: Vec<&Value> = events.iter().filter(|e| e["type"] == "notice").collect();
    // Without a sign-in, the thread is read with `t3 thread show` too.
    assert_eq!(notices.len(), 2, "{events:?}");
    assert!(notices[0]["text"].as_str().unwrap().contains("the thread is read with `t3 thread show`"), "{events:?}");
    assert!(notices[1]["text"].as_str().unwrap().contains("shows its replies but not its tool calls"), "{events:?}");
    let replies: Vec<&Value> = events.iter().filter(|e| e["type"] == "message.delta").collect();
    assert_eq!(replies.len(), 1, "{events:?}");
    assert_eq!(replies[0]["text"], "Working\n\n");
}

#[cfg(unix)]
#[test]
fn a_t3_reply_still_running_when_the_activity_read_fails_streams_once_from_thread_show() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Working"}]"#);
    // The first read shows the reply still running; the next one fails.
    let reply = serde_json::json!({"itemId": "m1", "runId": "r2", "type": "assistant_message", "status": "running", "text": "Work"});
    std::fs::write(dir.join("activity.json"), Value::from(vec![reply]).to_string()).unwrap();
    std::fs::write(dir.join("read-fail-after"), "1").unwrap();
    std::fs::write(dir.join("settle-after-read"), "").unwrap();
    let run = home.run(&["run", "t3", "--name", "r", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("r");
    assert!(events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("shows its replies but not its tool calls")), "{events:?}");
    let replies: Vec<&Value> = events.iter().filter(|e| e["type"] == "message.delta").collect();
    assert_eq!(replies.len(), 1, "{events:?}");
    assert_eq!(replies[0]["text"], "Working\n\n");
}

#[cfg(unix)]
#[test]
fn a_t3_reply_the_activity_sent_before_its_read_fails_doesnt_come_again_from_thread_show() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"First"},{"role":"assistant","runId":"r2","text":"Second"}]"#);
    // The first read sends the first reply; the next one fails.
    let reply = serde_json::json!({"itemId": "m0", "runId": "r2", "type": "assistant_message", "status": "completed", "text": "First"});
    std::fs::write(dir.join("activity.json"), Value::from(vec![reply]).to_string()).unwrap();
    std::fs::write(dir.join("read-fail-after"), "1").unwrap();
    std::fs::write(dir.join("settle-after-read"), "").unwrap();
    let run = home.run(&["run", "t3", "--name", "s", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("s");
    assert!(events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("shows its replies but not its tool calls")), "{events:?}");
    let replies: Vec<&str> = events.iter().filter(|e| e["type"] == "message.delta").map(|e| e["text"].as_str().unwrap()).collect();
    assert_eq!(replies, ["First\n\n", "Second\n\n"], "{events:?}");
}

/// HARN-179: `t3 thread show` prints the newest 20 messages; the turn counted the replies it had sent and skipped as many.
#[cfg(unix)]
#[test]
fn a_t3_turn_prints_its_replies_past_the_20th_when_its_activity_cant_be_read() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let window = |last: usize| {
        let reply = |n: usize| serde_json::json!({"role": "assistant", "runId": "r2", "text": format!("Reply {n}.")});
        Value::from((last - 19..=last).map(reply).collect::<Vec<_>>()).to_string()
    };
    // The first activity read sends 22 replies; every MCP read after it fails.
    let reply = |n: usize| serde_json::json!({"itemId": format!("m{n}"), "runId": "r2", "type": "assistant_message", "status": "completed", "text": format!("Reply {n}.")});
    std::fs::write(dir.join("activity.json"), Value::from((1..=22).map(reply).collect::<Vec<_>>()).to_string()).unwrap();
    std::fs::write(dir.join("read-fail-after"), "1").unwrap();
    show(&dir, "running", "\"r2\"", 0, &window(22));
    let fake = dir.clone();
    std::thread::spawn(move || {
        let wait_for = |done: &dyn Fn() -> bool| {
            while !done() {
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        wait_for(&|| mcp_calls(&fake, "t3_thread_read").iter().any(|read| read["view"] == "activity"));
        show(&fake, "running", "\"r2\"", 0, &window(24));
        // The second `thread show` starts once the first was read.
        wait_for(&|| count_calls(&fake, "thread show") >= 2);
        show(&fake, "completed", "null", 0, &window(25));
    });
    let run = home.run(&["run", "t3", "--name", "w", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let printed = String::from_utf8_lossy(&run.stdout).into_owned();
    let replies: Vec<String> = printed.lines().filter(|line| line.starts_with("Reply")).map(str::to_string).collect();
    assert_eq!(replies, (1..=25).map(|n| format!("Reply {n}.")).collect::<Vec<_>>(), "{}", text(&run));
}

#[cfg(unix)]
#[test]
fn a_t3_thread_waiting_for_an_answer_ends_the_turn_with_its_link() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "running", "\"r1\"", 1, "[]");
    let run = home.run(&["run", "t3", "--name", "w", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert_eq!(run.status.code(), Some(3), "{}", text(&run));
    let events = home.events("w");
    let started = events.iter().find(|e| e["type"] == "session.started").unwrap();
    assert_eq!(started["link"], "https://t3/t1", "{started}");
    let end = events.iter().find(|e| e["type"] == "turn.finished").unwrap();
    assert_eq!(end["stop_reason"], "waiting_for_answer", "{end}");
    assert!(events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("waits for an answer; answer it in T3 Code: https://t3/t1")));
}

#[cfg(unix)]
#[test]
fn a_t3_thread_starts_at_the_profiles_effort_as_a_model_option() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Done."}]"#);
    let run = home.run(&["run", "t3", "--name", "e", "--provider", "codex", "--model", "m", "--effort", "high", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let launch = &mcp_calls(&dir, "t3_thread_launch")[0];
    let model = serde_json::json!({"instanceId": "codex", "model": "m", "options": [{"id": "effort", "value": "high"}]});
    assert_eq!(launch["modelSelection"], model, "{launch}");
    let events = home.events("e");
    assert!(!events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("effort")), "{events:?}");

    let run = home.run(&["run", "t3", "--name", "n", "--effort", "high", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let launch = &mcp_calls(&dir, "t3_thread_launch")[1];
    assert!(launch.get("modelSelection").is_none(), "{launch}");
    let events = home.events("n");
    assert!(events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("only with a provider and model")), "{events:?}");
}

/// Adds an agent `amp` that answers every prompt with "Done.", one that holds "slow" after 2 seconds.
#[cfg(unix)]
fn fake_amp(home: &Home) {
    use std::os::unix::fs::PermissionsExt as _;
    let amp = home.dir.path().join("amp");
    let script = r#"#!/bin/sh
case "$(cat)" in *slow*) sleep 2 ;; esac
echo '{"type":"result","subtype":"success","session_id":"T1","result":"Done."}'
"#;
    std::fs::write(&amp, script).unwrap();
    std::fs::set_permissions(&amp, std::fs::Permissions::from_mode(0o755)).unwrap();
    let agents = home.dir.path().join("config/agents.toml");
    let table = std::fs::read_to_string(&agents).unwrap();
    std::fs::write(&agents, format!("{table}\n[agents.amp]\nkind = \"amp\"\ncommand = [{:?}]\nlive = false\n", amp.display().to_string())).unwrap();
}

/// The events `--json` printed.
#[cfg(unix)]
fn printed(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout).lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

/// The notices on stderr, without their `note: `.
#[cfg(unix)]
fn notes(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr).lines().filter_map(|line| line.strip_prefix("note: ")).map(str::to_string).collect()
}

/// HARN-125: a flag that isn't applied is said to whoever passed it, not only to the log.
#[cfg(unix)]
#[test]
fn run_and_send_wait_print_the_notices_of_the_session_they_start() {
    const NOTICE: &str = "amp runs without --allow-tool; not applied";
    let home = home(&[]);
    fake_amp(&home);

    let run = home.run(&["run", "amp", "--name", "plain", "--idle-ttl", "1", "--allow-tool", "Read", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    assert_eq!(String::from_utf8_lossy(&run.stdout), "Done.\n");
    assert_eq!(notes(&run), [NOTICE]);

    let run = home.run(&["run", "amp", "--name", "json", "--idle-ttl", "1", "--allow-tool", "Read", "--json", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = printed(&run);
    assert_eq!(events, home.events("json")[..events.len()], "all from the first event to the turn's end");
    assert_eq!(events.iter().filter(|e| e["type"] == "session.started").count(), 1, "{events:#?}");
    assert_eq!(events.iter().filter(|e| e["text"] == NOTICE).count(), 1, "{events:#?}");
    assert_eq!(events.last().unwrap()["type"], "turn.finished");

    // `send` starts an owner, which says it again; nothing from before the command is printed.
    wait_idle_stop(&home, "plain", 1);
    let send = home.run(&["send", "plain", "--wait", "Go on"]);
    assert!(send.status.success(), "{}", text(&send));
    assert_eq!(String::from_utf8_lossy(&send.stdout), "Done.\n");
    assert_eq!(notes(&send), [NOTICE]);

    wait_idle_stop(&home, "json", 1);
    let before = home.events("json").len();
    let send = home.run(&["send", "json", "--wait", "--json", "Go on"]);
    assert!(send.status.success(), "{}", text(&send));
    let events = printed(&send);
    assert_eq!(events, home.events("json")[before..before + events.len()]);
    assert_eq!(events.iter().filter(|e| e["type"] == "session.started").count(), 1, "{events:#?}");
    assert_eq!(events.iter().filter(|e| e["text"] == NOTICE).count(), 1, "{events:#?}");
    assert_eq!(events.last().unwrap()["turn"], 2);
}

/// HARN-125: an owner that already runs said its notices before; the turn ahead in the queue isn't the caller's.
#[cfg(unix)]
#[test]
fn send_wait_behind_another_turn_prints_only_its_own() {
    let home = home(&[]);
    fake_amp(&home);
    assert!(home.run(&["run", "amp", "--name", "q", "--allow-tool", "Read", "Fix it"]).status.success());
    assert!(home.run(&["send", "q", "slow"]).status.success());
    let send = home.run(&["send", "q", "--wait", "--json", "Go on"]);
    assert!(send.status.success(), "{}", text(&send));
    let events = printed(&send);
    assert!(events.iter().any(|e| e["text"] == "queued behind turn 2"), "{events:#?}");
    assert!(events.iter().all(|e| e["turn"] == 3), "{events:#?}");
}

/// HARN-184: an SSE server went to the agent as `http`. An agent without `mcpCapabilities.sse` (codex) refuses it.
#[test]
fn an_sse_mcp_server_reaches_the_agent_as_sse_or_is_refused_by_name() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE), ("codex", "codex-two-turns.jsonl", CODEX)]);
    let mcp = home.dir.path().join("mcp.json");
    std::fs::write(&mcp, r#"{"mcpServers":{"events":{"type":"sse","url":"https://e.test/sse","headers":{"A":"b"}},"web":{"url":"https://e.test/mcp"}}}"#)
        .unwrap();
    let mcp = mcp.to_str().unwrap();
    let wire = home.dir.path().join("wire.jsonl");
    let prompt = "Reply with exactly the word: pong";
    let run = home.run(&["run", "claude", "--name", "c", "--model", "haiku", "--effort", "low", "--mcp", mcp, "--record", wire.to_str().unwrap(), prompt]);
    assert!(run.status.success(), "{}", text(&run));
    let sent: Vec<Value> = std::fs::read_to_string(&wire).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let new = sent.iter().find(|e| e["to"] == "agent" && e["msg"]["method"] == "session/new").unwrap();
    assert_eq!(
        new["msg"]["params"]["mcpServers"],
        serde_json::json!([
            {"type": "sse", "name": "events", "url": "https://e.test/sse", "headers": [{"name": "A", "value": "b"}]},
            {"type": "http", "name": "web", "url": "https://e.test/mcp", "headers": []}
        ])
    );

    let refused = home.run(&["run", "codex", "--name", "x", "--mcp", mcp, prompt]);
    assert_eq!(refused.status.code(), Some(69), "{}", text(&refused));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("codex doesn't support MCP servers of type sse: events;"), "{}", text(&refused));
}

/// A fake T3 Code whose thread has answered, and a fake `amp` that answers each prompt, both in the agent table.
#[cfg(unix)]
fn with_amp_and_t3() -> Home {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Done."}]"#);
    fake_amp(&home);
    home
}

/// HARN-117, HARN-249: amp and t3 have no allowed tools, MCP servers or extra directories to set and no ACP messages to
/// record; a session that asks for them says so once, by flag, and its turn still runs.
#[cfg(unix)]
#[test]
fn amp_and_t3_say_which_flags_they_do_not_apply() {
    let home = with_amp_and_t3();
    let mcp = home.dir.path().join("mcp.json");
    std::fs::write(&mcp, r#"{"mcpServers":{"lotar":{"command":"lotar"}}}"#).unwrap();
    let mcp = mcp.display().to_string();

    let wire = home.dir.path().join("wire.jsonl");
    let record = wire.display().to_string();

    let every = ["--on-permission", "allow-reads", "--allow-tool", "Read", "--mcp", &mcp, "--add-dir", "/tmp", "--record", &record];
    let cases: [(&str, &[&str], Option<&str>); 6] = [
        ("every", &every, Some("--on-permission, --allow-tool, --mcp, --add-dir, --record")),
        ("record", &["--record", &record], Some("--record")),
        ("one", &["--allow-tool", "Read"], Some("--allow-tool")),
        ("allow", &["--on-permission", "allow"], Some("--on-permission")),
        ("ask", &["--on-permission", "ask"], Some("--on-permission")),
        ("none", &[], None),
    ];
    for agent in ["amp", "t3"] {
        for (case, flags, named) in &cases {
            let name = format!("{agent}-{case}");
            let run = home.run(&[&["run", agent, "--name", &name], *flags, &["Fix it"]].concat());
            assert!(run.status.success(), "{name}: {}", text(&run));
            let events = home.events(&name);
            let first_turn = events.iter().position(|e| e["type"] == "turn.started").unwrap();
            let said: Vec<(usize, &str)> = events
                .iter()
                .enumerate()
                .filter_map(|(at, e)| Some((at, e["text"].as_str().filter(|_| e["type"] == "notice")?)))
                .filter(|(_, text)| text.contains("runs without"))
                .collect();
            match named {
                Some(named) => {
                    assert_eq!(said.len(), 1, "{name}: {events:?}");
                    assert_eq!(said[0].1, format!("{agent} runs without {named}; not applied"));
                    assert!(said[0].0 < first_turn, "{name}: said at the start: {events:?}");
                }
                None => assert!(said.is_empty(), "{name}: {events:?}"),
            }
        }
    }

    assert!(!wire.exists(), "amp and t3 record nothing");

    let acp = self::home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let run = acp.run(
        &[&["run", "claude", "--name", "acp", "--model", "haiku", "--effort", "low"], &every[2..], &BANS, &["Reply with exactly the word: pong"]].concat(),
    );
    assert!(run.status.success(), "{}", text(&run));
    let events = acp.events("acp");
    assert!(!events.iter().any(|e| e["type"] == "notice"), "an ACP agent takes them all: {events:?}");
    assert!(std::fs::read_to_string(&wire).unwrap().contains("session/new"), "an ACP agent is recorded");
}

/// HARN-276: an ACP agent that doesn't report `additionalDirectories` isn't sent any, however its session opens, and the
/// session says so before its next turn; an agent that reports it gets them without a notice.
#[cfg(unix)]
#[test]
fn an_acp_agent_gets_extra_directories_only_when_it_reports_support() {
    const NOTICE: &str = "copilot runs without --add-dir; not applied";
    let home = home(&[]);
    let played = home.dir.path().join("copilot.jsonl");
    let command = [cargo_bin("harnessmux").display().to_string(), "replay".into(), played.display().to_string()];
    let table = format!("[agents.copilot]\nkind = \"acp\"\ncommand = {command:?}\nlive = false\noptions = {{ model = \"model\" }}\n");
    std::fs::write(home.dir.path().join("config/agents.toml"), table).unwrap();
    let recorded = recording("copilot-one-turn.jsonl");
    // Copilot can load a session; `capabilities` is what it reports beyond that.
    let answers = |capabilities: &str, method: &str| {
        let caps = r#""sessionCapabilities":{"#;
        let new = r#""method":"session/new""#;
        assert!(recorded.contains(caps) && recorded.contains(new));
        let text = recorded.replace(caps, &format!("{caps}{capabilities}")).replace(new, &format!(r#""method":"{method}""#));
        std::fs::write(&played, text).unwrap();
    };
    let sent = |wire: &Path, method: &str| -> Value {
        let text = std::fs::read_to_string(wire).unwrap();
        let mut lines = text.lines().map(|line| serde_json::from_str::<Value>(line).unwrap());
        lines.find(|line| line["msg"]["method"] == method).unwrap_or_else(|| panic!("no {method}: {text}"))["msg"]["params"].clone()
    };

    for supported in [false, true] {
        let extra = if supported { r#""additionalDirectories":{},"# } else { "" };
        let directories = if supported { serde_json::json!(["/tmp"]) } else { Value::Null };
        for (how, reopen, capabilities) in [("resumed", "session/resume", format!(r#"{extra}"resume":{{}},"#)), ("loaded", "session/load", extra.to_string())] {
            let name = format!("{how}-{supported}");
            let wire = home.dir.path().join(format!("{name}.wire.jsonl"));
            answers(&capabilities, "session/new");
            succeeds(
                &home,
                &[
                    "run",
                    "copilot",
                    "--name",
                    &name,
                    "--model",
                    "auto",
                    "--add-dir",
                    "/tmp",
                    "--record",
                    wire.to_str().unwrap(),
                    "Reply with exactly the word: pong",
                ],
            );
            assert_eq!(sent(&wire, "session/new")["additionalDirectories"], directories, "{name}");
            home.kill_owner(&name);

            answers(&capabilities, reopen);
            let rewire = home.dir.path().join(format!("{name}.rewire.jsonl"));
            let resumed = home.cmd(&["resume", &name]).env("HARNESSMUX_RECORD", &rewire).output().unwrap();
            assert!(resumed.status.success(), "{name}: {}", text(&resumed));
            assert_eq!(sent(&rewire, reopen)["additionalDirectories"], directories, "{name}");

            let events = home.events(&name);
            let opened: Vec<&Value> = events.iter().filter(|e| e["type"] == "session.started").map(|e| &e["how"]).collect();
            assert_eq!(opened, ["new", how], "{events:?}");
            let said: Vec<usize> = (0..events.len()).filter(|at| events[*at]["text"] == NOTICE).collect();
            assert_eq!(said.len(), if supported { 0 } else { 2 }, "once each time the agent starts: {events:?}");
            let first_turn = events.iter().position(|e| e["type"] == "turn.started").unwrap();
            assert!(said.first().is_none_or(|at| *at < first_turn), "said at the start: {events:?}");
        }
    }
}

/// HARN-276: what Claude, Codex and Antigravity report, as recorded.
#[test]
fn claude_codex_and_antigravity_get_the_extra_directories() {
    for recorded in ["claude-two-turns.jsonl", "codex-two-turns.jsonl", "antigravity-tool-calls.jsonl"] {
        let home = home(&[("rec", recorded, "")]);
        let extra = home.dir.path().join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        let wire = home.dir.path().join("wire.jsonl");
        // The replayed turn needs the recording's model and prompt; the directories go out before it.
        home.run(&["run", "rec", "--name", "r", "--add-dir", extra.to_str().unwrap(), "--record", wire.to_str().unwrap(), "hi"]);
        let sent = std::fs::read_to_string(&wire).unwrap();
        let new = sent.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()).find(|line| line["msg"]["method"] == "session/new").unwrap();
        assert_eq!(new["msg"]["params"]["additionalDirectories"], serde_json::json!([extra]), "{recorded}: {new}");
        assert!(!home.events("r").iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("--add-dir")), "{recorded}");
    }
}

/// The flags that forbid something, each with a value.
#[cfg(unix)]
const BANS: [&str; 7] = ["--on-permission", "deny", "--deny-command", "git push", "--deny-tool", "Bash", "--confine-writes"];

/// HARN-124 (owner 2026-12-22: "Refuse to start, after lotar is adapted"): amp and t3 can't hold a ban, so a session
/// with one doesn't start.
#[cfg(unix)]
#[test]
fn amp_and_t3_refuse_to_start_with_a_ban_they_cannot_enforce() {
    let home = with_amp_and_t3();
    let cases: [(&[&str], &str); 6] = [
        (&BANS[..2], "--on-permission deny"),
        (&BANS[2..4], "--deny-command"),
        (&BANS[4..6], "--deny-tool"),
        (&BANS[6..], "--confine-writes"),
        (&BANS, "--on-permission deny, --deny-command, --deny-tool, --confine-writes"),
        (&["--allow-tool", "Read", "--deny-tool", "Bash"], "--deny-tool"),
    ];
    for agent in ["amp", "t3"] {
        for (flags, named) in cases {
            let run = home.run(&[&["run", agent, "--name", "s"], flags, &["Fix it"]].concat());
            assert_eq!(run.status.code(), Some(64), "{agent} {flags:?}: {}", text(&run));
            let said = String::from_utf8_lossy(&run.stderr).to_string();
            assert!(said.contains(&format!("agent {agent} can't enforce {named};")), "{agent} {flags:?}: {said}");
        }
    }
    let sessions: Vec<Value> = serde_json::from_slice(&home.run(&["list", "--json"]).stdout).unwrap();
    assert!(sessions.is_empty(), "a refused start leaves no session: {sessions:?}");
}

/// HARN-124: a session saved with a ban, before harnessmux refused them, is refused when it would start again.
#[cfg(unix)]
#[test]
fn amp_and_t3_refuse_to_resume_a_session_saved_with_a_ban() {
    let home = with_amp_and_t3();
    for agent in ["amp", "t3"] {
        let run = home.run(&["run", agent, "--name", agent, "Fix it"]);
        assert!(run.status.success(), "{}", text(&run));
        let path = home.dir.path().join(format!("state/sessions/{agent}.json"));
        let mut record = home.record(agent);
        record["profile"]["rules"] = serde_json::json!({"deny_commands": ["git push"]});
        std::fs::write(&path, record.to_string()).unwrap();

        // An older owner may still be running when the client upgrades.
        assert_ban_refused(&home, agent);
        home.kill_owner(agent);
        assert_ban_refused(&home, agent);
    }
}

#[cfg(unix)]
fn assert_ban_refused(home: &Home, agent: &str) {
    let refused = format!("agent {agent} can't enforce --deny-command;");
    for args in [&["resume", agent][..], &["send", agent, "--wait", "Again"]] {
        let again = home.run(args);
        assert_eq!(again.status.code(), Some(64), "{args:?}: {}", text(&again));
        assert!(String::from_utf8_lossy(&again.stderr).contains(&refused), "{args:?}: {}", text(&again));
    }
    let mut mcp = Mcp::new(home);
    mcp.ask_tool(1, "send", serde_json::json!({"name": agent, "prompt": "Again"}));
    let reply = mcp.reply(1);
    assert_eq!(reply["isError"], true, "{reply}");
    assert!(reply["content"][0]["text"].as_str().unwrap().contains(&refused), "{reply}");
    let turns = home.events(agent).iter().filter(|e| e["type"] == "turn.started").count();
    assert_eq!(turns, 1, "no turn ran without its ban");
}

#[cfg(unix)]
#[test]
fn a_t3_turn_reads_its_thread_over_mcp_and_falls_back_to_thread_show_saying_so_once() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    // A poll that starts `t3 thread show` starts T3 Code's Electron binary and makes an auth session (HARN-39).
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    complete_after(&dir, 3, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let run = home.run(&["run", "t3", "--name", "m", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    assert!(mcp_calls(&dir, "t3_thread_read").iter().filter(|read| read["view"] == "messages").count() >= 2);
    assert_eq!(count_calls(&dir, "thread show"), 0);

    // T3 Code refuses the read: each read falls back to `t3 thread show`, and one notice says so.
    std::fs::write(dir.join("read-refused"), "capability_denied").unwrap();
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    complete_after(&dir, 3, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let again = home.run(&["run", "t3", "--name", "m2", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(again.status.success(), "{}", text(&again));
    assert!(count_calls(&dir, "thread show") >= 2);
    let events = home.events("m2");
    let notices =
        events.iter().filter(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("t3_thread_read failed (Refused with capability_denied.)"));
    assert_eq!(notices.count(), 1, "{events:?}");
    assert!(events.iter().any(|e| e["type"] == "message.delta" && e["text"].as_str().unwrap().contains("Working.")), "{events:?}");
}

#[cfg(unix)]
#[test]
fn a_t3_thread_read_over_mcp_pages_back_and_reads_a_long_reply_whole() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    // T3 Code's byte budget leaves out older messages and cuts a reply at `maxCharsPerItem`; `t3 thread show` pages
    // and reads on, so the read over MCP must too.
    let long = "x".repeat(25_000);
    let mut messages: Vec<Value> = (0..8).map(|n| serde_json::json!({"role": "user", "runId": "r1", "text": format!("ask {n}")})).collect();
    messages.push(serde_json::json!({"role": "assistant", "runId": "r2", "text": long}));
    let messages = Value::from(messages).to_string();
    show(&dir, "completed", "null", 0, &messages);
    std::fs::write(dir.join("messages-page"), "3").unwrap();
    let run = home.run(&["run", "t3", "--name", "l", "--cwd", worktree.to_str().unwrap(), "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("l");
    let reply = events.iter().find(|e| e["type"] == "message").unwrap();
    assert_eq!(reply["text"].as_str().unwrap().len(), 25_000, "{reply}");
    let reads = mcp_calls(&dir, "t3_thread_read");
    assert!(reads.iter().any(|read| read["view"] == "messages" && read["beforePosition"] == 6), "{reads:?}");
    assert!(reads.iter().any(|read| read["itemId"] == "m8" && read["textOffset"] == 20_000), "{reads:?}");
    assert_eq!(count_calls(&dir, "thread show"), 0);
}

#[cfg(unix)]
#[test]
fn a_t3_session_whose_mcp_sign_in_fails_reads_with_thread_show_without_signing_in_each_poll() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let run = home.run(&["run", "t3", "--name", "s", "--provider", "claudeAgent", "--model", "m", "Start"]);
    assert!(run.status.success(), "{}", text(&run));
    // The second turn's run keeps running; the owner dies while it follows the run.
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let turn = home.run(&["send", "s", "Fix it"]);
    assert!(turn.status.success(), "{}", text(&turn));
    home.wait_for("s", "message.delta");
    home.kill_owner("s");

    // The resumed session waits for the run it didn't send; T3 Code refuses its token and the sign-in fails, so once
    // the run ends the prompt can't be sent.
    std::fs::write(dir.join("pairing-fail"), "").unwrap();
    std::fs::write(dir.join("revoke"), "").unwrap();
    let (shows, pairings) = (count_calls(&dir, "thread show"), count_calls(&dir, "auth pairing"));
    complete_after(&dir, 5, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let resumed = home.run(&["send", "s", "--wait", "Go on"]);
    assert_eq!(resumed.status.code(), Some(1), "{}", text(&resumed));
    // Each sign-in starts `t3 auth pairing create`: the reads don't try it again after it failed; the first read, the
    // milestones and the send each do.
    let (shows, pairings) = (count_calls(&dir, "thread show") - shows, count_calls(&dir, "auth pairing") - pairings);
    assert!(shows >= 3, "{shows}");
    assert!(pairings <= 3, "{pairings} sign-ins for {shows} reads");
}

#[cfg(unix)]
#[test]
fn a_t3_session_whose_token_is_refused_mid_turn_and_sign_in_fails_reads_with_thread_show_without_signing_in_each_poll() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    // A second after the thread is made, T3 Code revokes the session's token and pairing fails from then on.
    std::fs::write(dir.join("revoke-mid-turn"), "").unwrap();
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    complete_after(&dir, 6, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let run = home.run(&["run", "t3", "--name", "v", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    // One sign-in when the thread is made, one after the token is refused; none for each later read.
    let (shows, pairings) = (count_calls(&dir, "thread show"), count_calls(&dir, "auth pairing"));
    assert!(shows >= 2, "{shows}");
    assert_eq!(pairings, 2, "{pairings} sign-ins for {shows} reads");
}

#[cfg(unix)]
#[test]
fn a_t3_thread_read_over_mcp_pages_back_to_the_newest_twenty_messages() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    // One message per page, as T3 Code's byte budget gives for long messages: 20 pages for the newest 20 of 22.
    let messages: Vec<Value> = (0..22).map(|n| serde_json::json!({"role": "assistant", "runId": "r1", "text": format!("reply {n}")})).collect();
    show(&dir, "completed", "null", 0, &Value::from(messages).to_string());
    std::fs::write(dir.join("messages-page"), "1").unwrap();
    let run = home.run(&["run", "t3", "--name", "p", "--cwd", worktree.to_str().unwrap(), "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let reads: Vec<Value> = mcp_calls(&dir, "t3_thread_read").into_iter().filter(|read| read["view"] == "messages").collect();
    assert!(reads.iter().any(|read| read["beforePosition"] == 3), "{reads:?}");
    assert!(!reads.iter().any(|read| read["beforePosition"] == 2), "{reads:?}");
    assert_eq!(count_calls(&dir, "thread show"), 0);
}

#[cfg(unix)]
#[test]
fn a_t3_reply_too_long_to_read_over_mcp_is_read_with_thread_show() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    // 20,000 characters a read and 20 reads on: a longer reply isn't whole over MCP, so `t3 thread show` reads it.
    let long = "x".repeat(450_000);
    show(&dir, "completed", "null", 0, &serde_json::json!([{"role": "assistant", "runId": "r2", "text": long}]).to_string());
    let run = home.run(&["run", "t3", "--name", "w", "--cwd", worktree.to_str().unwrap(), "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("w");
    let reply = events.iter().find(|e| e["type"] == "message").unwrap();
    assert_eq!(reply["text"].as_str().unwrap().len(), 450_000);
    assert!(count_calls(&dir, "thread show") >= 1);
    // Read on part by part once (20 reads), not again by the activity or the reads after it (HARN-84).
    let parts = mcp_calls(&dir, "t3_thread_read").into_iter().filter(|read| read["itemId"] == "m0").count();
    assert_eq!(parts, 20);
}

#[cfg(unix)]
#[test]
fn a_t3_turn_that_loses_the_server_waits_for_it_and_ends_from_the_thread() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    // The server stops answering after the launch; the thread finishes meanwhile (lotar DEV-467).
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    // More failed reads than a run is followed through otherwise, all with the server down.
    std::fs::write(dir.join("down"), "4").unwrap();
    let run = home.run(&["run", "t3", "--name", "u", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("u");
    let end = events.iter().find(|e| e["type"] == "turn.finished").unwrap();
    assert_eq!(end["stop_reason"], "end_turn", "{end}");
    assert!(!events.iter().any(|e| e["type"] == "turn.failed"), "{events:?}");
    assert!(events.iter().any(|e| e["type"] == "message" && e["text"] == "Done."), "{events:?}");
    assert!(events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("The T3 Code server doesn't answer")), "{events:?}");
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_thread_cant_be_read_for_a_while_says_why_and_ends_from_the_thread() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    // `t3 thread show` fails a few times in a row while the run goes on (HARN-83); reads fall back to it.
    std::fs::write(dir.join("read-refused"), "capability_denied").unwrap();
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    std::fs::write(dir.join("unreadable"), "4").unwrap();
    let run = home.run(&["run", "t3", "--name", "r", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("r");
    let end = events.iter().find(|e| e["type"] == "turn.finished").unwrap();
    assert_eq!(end["stop_reason"], "end_turn", "{end}");
    assert!(!events.iter().any(|e| e["type"] == "turn.failed"), "{events:?}");
    assert!(events.iter().any(|e| e["type"] == "message" && e["text"] == "Done."), "{events:?}");
    let notices: Vec<&str> = events.iter().filter(|e| e["type"] == "notice").filter_map(|e| e["text"].as_str()).collect();
    assert_eq!(
        notices.iter().filter(|n| n.contains("could not read the T3 Code thread") && n.contains("SqlError: database is locked")).count(),
        1,
        "{notices:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_cli_finds_the_old_server_owning_the_database_waits_and_ends_from_the_thread() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    // After a T3 Code update the old server keeps running the thread; its CLI can't read it until a restart (HARN-59).
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    std::fs::write(dir.join("down"), "4").unwrap();
    std::fs::write(dir.join("owns-db"), "").unwrap();
    let run = home.run(&["run", "t3", "--name", "o", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("o");
    let end = events.iter().find(|e| e["type"] == "turn.finished").unwrap();
    assert_eq!(end["stop_reason"], "end_turn", "{end}");
    assert!(!events.iter().any(|e| e["type"] == "turn.failed"), "{events:?}");
    assert!(events.iter().any(|e| e["type"] == "message" && e["text"] == "Done."), "{events:?}");
    let notices: Vec<&str> = events.iter().filter(|e| e["type"] == "notice").filter_map(|e| e["text"].as_str()).collect();
    assert!(notices.iter().any(|n| n.contains("The T3 Code server doesn't answer")), "{notices:?}");
    assert_eq!(notices.iter().filter(|n| n.contains("T3 Code needs a restart after its update")).count(), 1, "{notices:?}");
}

/// HARN-439: T3 Code removes `server-runtime.json` when it stops, and its CLI then names no running server; that read
/// error got the 10 minutes of a thread that can't be read.
#[cfg(unix)]
#[test]
fn a_t3_turn_waits_for_a_stopped_server_as_for_one_that_doesnt_answer() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    std::fs::write(dir.join("down"), "4").unwrap();
    std::fs::write(dir.join("not-running"), "").unwrap();
    let run = home.run(&["run", "t3", "--name", "n", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("n");
    assert!(events.iter().any(|e| e["type"] == "message" && e["text"] == "Done."), "{events:?}");
    let said = notices(&home, "n");
    assert_eq!(said.iter().filter(|n| n.contains("The T3 Code server doesn't answer; waiting up to 60 minutes")).count(), 1, "{said:?}");
    assert!(!said.iter().any(|n| n.contains("could not read the T3 Code thread")), "{said:?}");
    assert_eq!(mcp_calls(&dir, "t3_thread_launch").len(), 1);
    assert!(mcp_calls(&dir, "t3_thread_send").is_empty());

    std::fs::write(dir.join("down"), "1000").unwrap();
    let kept = home.run(&["settle", "n"]);
    assert!(!kept.status.success() && text(&kept).contains("T3 Code doesn't answer; not settled"), "{}", text(&kept));
}

/// HARN-439, for the wait for an earlier run before the next prompt.
#[cfg(unix)]
#[test]
fn a_t3_turn_that_waits_for_an_earlier_run_waits_for_a_stopped_server() {
    let home = home(&[]);
    let dir = owner_died_mid_turn(&home, "n");
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    std::fs::write(dir.join("not-running"), "").unwrap();
    std::fs::write(dir.join("down"), "4").unwrap();
    the_next_prompt_is_sent(&home, &dir, "n");
    let said = notices(&home, "n");
    assert!(said.iter().any(|n| n.contains("waiting up to 60 minutes for the thread's previous run")), "{said:?}");
    assert!(!said.iter().any(|n| n.contains("could not read the T3 Code thread")), "{said:?}");
}

/// The next prompt to session `name` is sent as the second `t3_thread_send` and answered by its run.
#[cfg(unix)]
fn the_next_prompt_is_sent(home: &Home, dir: &Path, name: &str) {
    sent_run_answers(dir, "Answer.");
    let next = home.run(&["send", name, "--wait", "Again"]);
    assert!(next.status.success(), "{}", text(&next));
    assert!(String::from_utf8_lossy(&next.stdout).contains("Answer."), "{}", text(&next));
    assert_eq!(mcp_calls(dir, "t3_thread_send").len(), 2);
}

/// Session `name` launched its thread (run r1), sent a second turn whose run r2 keeps running, and its owner died while
/// it followed that run. Returns the fake T3's directory.
#[cfg(unix)]
fn owner_died_mid_turn(home: &Home, name: &str) -> PathBuf {
    let dir = running_second_turn(home, name);
    home.kill_owner(name);
    dir
}

#[cfg(unix)]
fn running_second_turn(home: &Home, name: &str) -> PathBuf {
    let dir = fake_t3(home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let first = home.run(&["run", "t3", "--name", name, "--provider", "claudeAgent", "--model", "m", "Start"]);
    assert!(first.status.success(), "{}", text(&first));
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let turn = home.run(&["send", name, "Go on"]);
    assert!(turn.status.success(), "{}", text(&turn));
    home.wait_for(name, "message.delta");
    dir
}

#[cfg(unix)]
fn check_killed_owner(close: bool) {
    let home = home(&[]);
    let dir = running_second_turn(&home, "k");
    succeeds(&home, &["send", "k", "Queued"]);
    home.kill_owner("k");
    if close {
        succeeds(&home, &["close", "k"]);
    } else {
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        sent_run_answers(&dir, "Answer.");
        succeeds(&home, &["send", "k", "--wait", "Continue"]);
    }
    let events = home.events("k");
    let boundary = events.iter().position(|e| e["type"] == "session.ended" || e["turn"] == 4).unwrap();
    let ends: Vec<_> = events[..boundary].iter().filter(|e| e["type"] == "turn.failed" || e["type"] == "turn.finished").collect();
    assert_eq!(ends.len(), 3, "{ends:?}");
    let mut mcp = Mcp::new(&home);
    for turn in [2, 3] {
        let end = ends[turn - 1];
        assert_eq!(end["turn"], turn);
        assert_eq!(end["type"], "turn.failed");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("owner stopped"));
        assert_eq!(error.contains("never ran"), turn == 3);
        let wait = mcp.call(turn as u64, "wait", serde_json::json!({"name":"k","turn":turn,"timeout_seconds":1}));
        assert_eq!(wait["outcome"]["failed"], error);
    }
}

#[cfg(unix)]
#[test]
fn resume_ends_running_and_queued_turns_after_a_killed_owner() {
    check_killed_owner(false);
}

#[cfg(unix)]
#[test]
fn close_ends_running_and_queued_turns_after_a_killed_owner() {
    check_killed_owner(true);
}

#[cfg(unix)]
#[test]
fn close_after_a_killed_owner_leaves_no_owner_pid() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    succeeds(&home, &["run", "claude", "--name", "k", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    home.kill_owner("k");
    assert!(home.record("k")["owner_pid"].is_number(), "{}", home.record("k"));
    succeeds(&home, &["close", "k"]);
    let status: Value = serde_json::from_slice(&home.run(&["status", "k", "--json"]).stdout).unwrap();
    let list: Value = serde_json::from_slice(&home.run(&["list", "--json"]).stdout).unwrap();
    for session in [&status, &list[0]] {
        assert_eq!((&session["state"], session.get("owner_pid")), (&Value::from("ended"), None), "{session}");
    }
}

#[cfg(unix)]
#[test]
fn a_t3_session_whose_owner_died_mid_turn_waits_for_the_thread_run_then_sends_the_prompt() {
    let home = home(&[]);
    let dir = owner_died_mid_turn(&home, "k");

    // The resumed session waits for that run to end, then sends the prompt; the turn ends with its run's reply (HARN-70).
    complete_after(&dir, 3, r#"[{"role":"assistant","runId":"r2","text":"Working."},{"role":"assistant","runId":"r2","text":"Finished."}]"#);
    sent_run_answers(&dir, "Answer.");
    let resumed = home.run(&["send", "k", "--wait", "Continue"]);
    assert!(resumed.status.success(), "{}", text(&resumed));
    let stdout = String::from_utf8_lossy(&resumed.stdout);
    assert!(stdout.contains("Answer.") && !stdout.contains("Finished."), "{}", text(&resumed));
    let sends = mcp_calls(&dir, "t3_thread_send");
    assert_eq!(sends.len(), 2, "{sends:?}");
    assert_eq!(sends[1]["message"], "Continue");
    let events = home.events("k");
    let last = events.iter().rfind(|e| e["type"] == "turn.started").unwrap()["turn"].clone();
    let messages: Vec<&Value> = events.iter().filter(|e| e["turn"] == last && e["type"] == "message").collect();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0]["text"], "Answer.");
    assert_eq!(events.iter().rfind(|e| e["type"] == "turn.finished").unwrap()["stop_reason"], "end_turn", "{events:?}");
}

#[cfg(unix)]
#[test]
fn a_t3_session_resumed_following_ends_its_first_turn_with_the_threads_run_without_sending() {
    let home = home(&[]);
    let dir = running_second_turn(&home, "f");
    succeeds(&home, &["send", "f", "Queued"]);
    home.kill_owner("f");

    // Resumed with --follow (HARN-93), the first turn follows the run to its end and answers with its reply; the
    // prompt isn't sent.
    let resumed = home.run(&["resume", "f", "--follow"]);
    assert!(resumed.status.success(), "{}", text(&resumed));
    complete_after(&dir, 3, r#"[{"role":"assistant","runId":"r2","text":"Working."},{"role":"assistant","runId":"r2","text":"Finished."}]"#);
    let turn = home.run(&["send", "f", "--wait", "Continue"]);
    assert!(turn.status.success(), "{}", text(&turn));
    assert!(String::from_utf8_lossy(&turn.stdout).contains("Finished."), "{}", text(&turn));
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);
    let events = home.events("f");
    assert_eq!(events.iter().filter(|e| e["turn"] == 2 && e["type"] == "turn.started").count(), 1);
    assert!(events.iter().any(|e| e["turn"] == 3 && e["type"] == "turn.failed" && e["error"].as_str().unwrap().contains("never ran")));
    let ends: Vec<_> = events.iter().filter(|e| e["turn"] == 2 && (e["type"] == "turn.failed" || e["type"] == "turn.finished")).collect();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0]["type"], "turn.finished");
    assert!(events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("doesn't send the prompt")), "{events:?}");
    assert_eq!(events.iter().rfind(|e| e["type"] == "turn.finished").unwrap()["stop_reason"], "end_turn", "{events:?}");

    // The next prompt is sent as usual.
    the_next_prompt_is_sent(&home, &dir, "f");
    assert!(home.events("f").iter().any(|e| e["turn"] == 4 && e["type"] == "turn.finished"));
}

#[cfg(unix)]
#[test]
fn a_t3_session_whose_owner_died_while_the_thread_waits_for_an_answer_fails_the_turn_without_sending() {
    let home = home(&[]);
    let dir = owner_died_mid_turn(&home, "j");

    // The previous run asks a question: the prompt isn't sent, and the turn fails saying so.
    show(&dir, "running", "\"r2\"", 1, r#"[{"role":"assistant","runId":"r2","text":"Which one?"}]"#);
    let resumed = home.run(&["send", "j", "--wait", "Continue"]);
    assert_eq!(resumed.status.code(), Some(1), "{}", text(&resumed));
    let failed = home.events("j").into_iter().rfind(|e| e["type"] == "turn.failed").unwrap();
    let error = failed["error"].as_str().unwrap();
    assert!(error.contains("waits for an answer") && error.contains("the prompt wasn't sent") && error.contains("https://t3/t1"), "{error}");
    assert!(!home.events("j").iter().any(|e| e["type"] == "message" && e["text"] == "Which one?"), "{:?}", home.events("j"));
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);

    // Once it is answered in T3 Code, the next prompt is sent as usual.
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    the_next_prompt_is_sent(&home, &dir, "j");
}

#[cfg(unix)]
#[test]
fn a_t3_session_whose_owner_died_mid_turn_says_why_it_cant_read_the_thread_and_still_sends_the_prompt() {
    let home = home(&[]);
    let dir = owner_died_mid_turn(&home, "h");

    // Once the resumed turn waits for the previous run (the resume read the thread and its link), neither
    // `t3_thread_read` nor `t3 thread show` can read the thread for a few reads while that run ends: the turn says why
    // and goes on reading, as a running turn does (HARN-83), then sends the prompt.
    let wait = home.cmd(&["send", "h", "--wait", "Continue"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !home.events("h").iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("waits for the T3 Code thread's run to end")) {
        assert!(Instant::now() < deadline, "{}", home.logs());
        std::thread::sleep(Duration::from_millis(50));
    }
    std::fs::write(dir.join("read-refused"), "capability_denied").unwrap();
    std::fs::write(dir.join("unreadable"), "4").unwrap();
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."},{"role":"assistant","runId":"r2","text":"Finished."}]"#);
    sent_run_answers(&dir, "Answer.");
    let resumed = home.finish(wait, &["send", "h", "--wait", "Continue"]);
    assert!(resumed.status.success(), "{}", text(&resumed));
    let stdout = String::from_utf8_lossy(&resumed.stdout);
    assert!(stdout.contains("Answer.") && !stdout.contains("Finished."), "{}", text(&resumed));
    let events = home.events("h");
    assert_eq!(events.iter().filter(|e| e["type"] == "turn.failed").map(|e| &e["turn"]).collect::<Vec<_>>(), [&Value::from(2)]);
    let notices: Vec<&str> = events.iter().filter(|e| e["type"] == "notice").filter_map(|e| e["text"].as_str()).collect();
    assert_eq!(
        notices
            .iter()
            .filter(|n| n.contains("could not read the T3 Code thread") && n.contains("SqlError: database is locked") && n.contains("https://t3/t1"))
            .count(),
        1,
        "{notices:?}"
    );
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 2);
}

/// The next `t3_thread_send` starts run r3, which has completed with `reply`.
#[cfg(unix)]
fn sent_run_answers(dir: &Path, reply: &str) {
    let json = serde_json::json!({
        "thread": {"threadId": "t1", "link": "https://t3/t1", "status": "completed", "activeRunId": null, "latestRunId": "r3", "pendingRequestCount": 0},
        "messages": [{"role": "assistant", "runId": "r2", "text": "Finished."}, {"role": "assistant", "runId": "r3", "text": reply}],
    });
    std::fs::write(dir.join("after-send.json"), json.to_string()).unwrap();
}

#[cfg(unix)]
#[test]
fn a_t3_thread_waiting_on_its_own_background_task_keeps_the_turn_running() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let first = home.run(&["run", "t3", "--name", "b", "--provider", "claudeAgent", "--model", "m", "Start"]);
    assert!(first.status.success(), "{}", text(&first));

    // The agent ended its run with t3_background_wait on a build: T3 Code resumes it when the build ends (HARN-3).
    let waiting = r#"{"thread":{"threadId":"t1","link":"https://t3/t1","status":"waiting","activeRunId":null,"latestRunId":"r2","pendingRequestCount":0,
        "blockedOnThreadWait":false,"pendingBackgroundTasks":[{"taskId":"b1"}]},"messages":[{"role":"assistant","runId":"r2","text":"Waiting for the build."}]}"#;
    put_json(&dir, "show.json", waiting);
    let wait = home.cmd(&["send", "b", "--wait", "Build it"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    home.wait_for("b", "message.delta");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!home.events("b").iter().any(|e| e["type"] == "turn.failed"), "{:?}", home.events("b"));

    show(
        &dir,
        "completed",
        "null",
        0,
        r#"[{"role":"assistant","runId":"r2","text":"Waiting for the build."},{"role":"assistant","runId":"r2","text":"Built."}]"#,
    );
    let waited = home.finish(wait, &["send", "b", "--wait", "Build it"]);
    assert!(waited.status.success(), "{}", text(&waited));
    let events = home.events("b");
    assert!(!events.iter().any(|e| e["type"] == "turn.failed"), "{events:?}");
    assert_eq!(events.iter().rfind(|e| e["type"] == "turn.finished").unwrap()["stop_reason"], "end_turn", "{events:?}");
}

#[cfg(unix)]
#[test]
fn a_t3_run_resumed_under_a_new_run_id_is_followed_to_its_end() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let first = home.run(&["run", "t3", "--name", "r", "--provider", "claudeAgent", "--model", "m", "Start"]);
    assert!(first.status.success(), "{}", text(&first));

    // The sent run r2 waits on its background task; T3 Code resumes it as run r3 (HARN-4).
    let thread = |status: &str, active: &str, latest: &str, tasks: &str, messages: &str| {
        let json = format!(
            r#"{{"thread":{{"threadId":"t1","link":"https://t3/t1","status":"{status}","activeRunId":{active},"latestRunId":"{latest}","pendingRequestCount":0,"blockedOnThreadWait":false,"pendingBackgroundTasks":{tasks}}},"messages":{messages}}}"#
        );
        put_json(&dir, "show.json", &json);
    };
    let r2 = r#"{"role":"assistant","runId":"r2","text":"Waiting for the build."}"#;
    thread("waiting", "null", "r2", r#"[{"taskId":"b1"}]"#, &format!("[{r2}]"));
    let wait = home.cmd(&["send", "r", "--wait", "Build it"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    home.wait_for("r", "message.delta");
    std::thread::sleep(Duration::from_millis(500));

    let r3 = r#"{"role":"assistant","runId":"r3","text":"Testing."}"#;
    thread("running", "\"r3\"", "r3", "[]", &format!("[{r2},{r3}]"));
    std::thread::sleep(Duration::from_millis(500));
    let ended = |e: &Value| e["type"] == "turn.failed" || (e["type"] == "turn.finished" && e["turn"] == 2);
    assert!(!home.events("r").iter().any(ended), "{:?}", home.events("r"));

    thread("completed", "null", "r3", "[]", &format!(r#"[{r2},{r3},{{"role":"assistant","runId":"r3","text":"Built."}}]"#));
    let waited = home.finish(wait, &["send", "r", "--wait", "Build it"]);
    assert!(waited.status.success(), "{}", text(&waited));
    assert!(String::from_utf8_lossy(&waited.stdout).contains("Built."), "{}", text(&waited));
    let events = home.events("r");
    assert!(!events.iter().any(|e| e["type"] == "turn.failed"), "{events:?}");
    assert_eq!(events.iter().rfind(|e| e["type"] == "message").unwrap()["text"], "Built.", "{events:?}");
    assert_eq!(events.iter().rfind(|e| e["type"] == "turn.finished").unwrap()["stop_reason"], "end_turn", "{events:?}");
}

#[cfg(unix)]
const NO_USAGE: &str = "This turn has no token usage";

/// HARN-352: a t3 turn sent no `usage`.
#[cfg(unix)]
#[test]
fn a_completed_t3_turn_has_the_token_counts_of_its_run_in_t3_codes_database() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    // Neither the thread's earlier run r1, its later r3, the subagents' tokens nor another thread's run count.
    let other = t3_db(&dir);
    other.execute("INSERT INTO orchestration_v2_projection_runs VALUES ('x', 't9', 2, 'running', NULL, '{}')", ()).unwrap();
    succeeds(&home, &["run", "t3", "--name", "u", "Fix it"]);
    assert_eq!(last_end(&home, "u")["usage"], t3_usage(10), "{}", home.logs());
    assert!(!home.logs().contains(NO_USAGE), "{}", home.logs());
}

/// A database locked for a moment is read once the lock is gone.
#[cfg(unix)]
#[test]
fn a_t3_turns_usage_waits_for_a_short_lock_on_t3_codes_database() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let db = t3_db(&dir);
    db.execute_batch("BEGIN EXCLUSIVE").unwrap();
    succeeds(&home, &["run", "t3", "--name", "u", "--no-wait", "Fix it"]);
    home.wait_for("u", "message");
    std::thread::sleep(Duration::from_millis(300));
    db.execute_batch("COMMIT").unwrap();
    assert_eq!(home.wait_for("u", "turn.finished")["usage"], t3_usage(10), "{}", home.logs());
}

/// T3 Code went on with run r3 (after a background task) and then r4; no read of the thread showed r3.
#[cfg(unix)]
#[test]
fn a_t3_turns_usage_counts_the_runs_t3_code_continued_it_with() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    t3_run(&dir, "r4", 4, 1000);
    // Queued, and cancelled before it began: neither has token counts.
    let db = t3_db(&dir);
    db.execute("INSERT INTO orchestration_v2_projection_runs VALUES ('r5', 't1', 5, 'cancelled', '2026-12-27T10:05:00.000Z', '{\"startedAt\":null}')", ())
        .unwrap();
    t3_run(&dir, "r6", 6, 10_000);
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Waiting for the build."}]"#);
    succeeds(&home, &["run", "t3", "--name", "u", "--no-wait", "Build it"]);
    home.wait_for("u", "message.delta");
    put_json(
        &dir,
        "show.json",
        r#"{"thread":{"threadId":"t1","link":"https://t3/t1","status":"completed","activeRunId":null,"latestRunId":"r6","pendingRequestCount":0},"messages":[{"role":"assistant","runId":"r6","text":"Built."}]}"#,
    );
    put_json(&dir, "settled.json", r#"{"type":"thread.run_settled","threadId":"t1","runId":"r6","outcome":"completed"}"#);
    let end = home.wait_for("u", "turn.finished");
    assert_eq!(end["usage"], t3_usage(11_110), "{}", home.logs());
}

/// Run r2's typed result, submitted after r2 ended: by r3.
#[cfg(unix)]
const LATE_RESULT: &str = r#"UPDATE orchestration_v2_projection_runs
    SET payload_json = '{"startedAt":"2026-12-27T10:02:00.000Z","output":{"value":{"ok":true},"submittedAt":"2026-12-27T10:03:20.000Z"}}' WHERE run_id = 'r2';"#;

/// The run that submits the typed result goes on for a moment, and its counts come after its end.
#[cfg(unix)]
#[test]
fn a_t3_turns_usage_counts_the_run_that_submitted_its_typed_result_once_that_ends() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    std::fs::write(dir.join("output.json"), r#"{"ok":true}"#).unwrap();
    let db = t3_db(&dir);
    db.execute_batch(LATE_RESULT).unwrap();
    db.execute("UPDATE orchestration_v2_projection_runs SET status = 'running', completed_at = NULL WHERE run_id = 'r3'", ()).unwrap();
    let counts: String =
        db.query_row("SELECT payload_json FROM orchestration_v2_projection_provider_turns WHERE provider_turn_id = 'p-r3'", (), |row| row.get(0)).unwrap();
    db.execute("UPDATE orchestration_v2_projection_provider_turns SET payload_json = '{}' WHERE provider_turn_id = 'p-r3'", ()).unwrap();
    // A later prompt's run isn't the turn's.
    t3_run(&dir, "r4", 4, 1000);
    succeeds(&home, &["run", "t3", "--name", "o", "--no-wait", "--output-schema", &any_schema(&home), "Fix it"]);
    home.wait_for("o", "turn.output");
    // Longer than a run that has ended may lack its counts.
    std::thread::sleep(Duration::from_secs(4));
    assert!(!home.events("o").iter().any(|e| e["type"] == "turn.finished"), "{}", home.logs());
    db.execute("UPDATE orchestration_v2_projection_runs SET status = 'completed', completed_at = '2026-12-27T10:03:30.000Z' WHERE run_id = 'r3'", ()).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    db.execute("UPDATE orchestration_v2_projection_provider_turns SET payload_json = ?1 WHERE provider_turn_id = 'p-r3'", [counts]).unwrap();
    assert_eq!(home.wait_for("o", "turn.finished")["usage"], t3_usage(110), "{}", home.logs());
}

/// A resume that follows the interrupted turn's run counts all of it; a prompt sent after waiting for that run doesn't.
#[cfg(unix)]
#[test]
fn a_resumed_t3_sessions_usage_counts_only_the_runs_its_turn_followed() {
    for follow in [true, false] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
        succeeds(&home, &["run", "t3", "--name", "r", "--no-wait", "Start"]);
        home.wait_for("r", "message.delta");
        home.kill_owner("r");
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Finished."}]"#);
        if follow {
            succeeds(&home, &["resume", "r", "--follow"]);
            succeeds(&home, &["send", "r", "--wait", "Start"]);
        } else {
            put_json(
                &dir,
                "after-send.json",
                r#"{"thread":{"threadId":"t1","link":"https://t3/t1","status":"completed","activeRunId":null,"latestRunId":"r3","pendingRequestCount":0},"messages":[{"role":"assistant","runId":"r3","text":"Again."}]}"#,
            );
            put_json(&dir, "settled.json", r#"{"type":"thread.run_settled","threadId":"t1","runId":"r3","outcome":"completed"}"#);
            succeeds(&home, &["send", "r", "--wait", "Go on"]);
        }
        let end = home.wait_for("r", "turn.finished");
        assert_eq!(end["usage"], t3_usage(if follow { 10 } else { 100 }), "follow {follow}: {}", home.logs());
    }
}

/// Without the fields that show which run submitted the typed result, the counts could lack that run's.
#[cfg(unix)]
#[test]
fn a_t3_turn_whose_typed_results_run_cant_be_told_ends_without_usage() {
    const RUN: &str = "UPDATE orchestration_v2_projection_runs SET payload_json = json_";
    let cases = [
        ("start missing", format!("{RUN}remove(payload_json, '$.startedAt') WHERE run_id = 'r3'"), "the run r3 has no 'startedAt'"),
        ("start empty", format!("{RUN}set(payload_json, '$.startedAt', NULL) WHERE run_id = 'r3'"), "the run r3 has no 'startedAt'"),
        ("no later run", "DELETE FROM orchestration_v2_projection_runs WHERE run_id = 'r3'".into(), "no later run"),
        (
            "submission renamed",
            format!(
                "{RUN}remove(json_set(payload_json, '$.output.sentAt', payload_json ->> '$.output.submittedAt'), '$.output.submittedAt') WHERE run_id = 'r2'"
            ),
            "the run r2 has no 'submittedAt'",
        ),
        (
            "result renamed",
            format!("{RUN}remove(json_set(payload_json, '$.result', payload_json -> '$.output'), '$.output') WHERE run_id = 'r2'"),
            "typed result",
        ),
    ];
    let check = |case: &str, change: &str, why: &str| {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        std::fs::write(dir.join("output.json"), r#"{"ok":true}"#).unwrap();
        t3_db(&dir).execute_batch(&format!("{LATE_RESULT} {change}")).unwrap();
        succeeds(&home, &["run", "t3", "--name", "o", "--output-schema", &any_schema(&home), "Fix it"]);
        let end = last_end(&home, "o");
        assert!(end["stop_reason"] == "end_turn" && end.get("usage").is_none(), "{case}: {end}");
        let said: Vec<String> = notices(&home, "o").into_iter().filter(|text| text.starts_with(NO_USAGE)).collect();
        assert!(said.len() == 1 && said[0].contains(why), "{case}: {said:?}");
    };
    std::thread::scope(|scope| {
        for (case, change, why) in &cases {
            scope.spawn(|| check(case, change, why));
        }
    });
}

/// Whatever the database lacks leaves the turn without `usage`, never with a part of it, and one notice in the session
/// says why.
#[cfg(unix)]
#[test]
fn a_t3_turn_whose_token_counts_cant_be_read_ends_without_usage() {
    const TURN: &str = "UPDATE orchestration_v2_projection_provider_turns SET payload_json = json_";
    let cases = [
        ("missing", String::new(), "unable to open database file"),
        ("locked", String::new(), "database is locked"),
        ("not a database", String::new(), "file is not a database"),
        ("table", "ALTER TABLE orchestration_v2_projection_runs RENAME TO runs_v3".into(), "no such table"),
        ("column", "ALTER TABLE orchestration_v2_projection_provider_turns RENAME COLUMN run_attempt_id TO attempt".into(), "no such column"),
        ("run", "DELETE FROM orchestration_v2_projection_runs WHERE run_id = 'r2'".into(), "doesn't have the run r2"),
        ("attempt", "DELETE FROM orchestration_v2_projection_run_attempts".into(), "no attempt of the run r2"),
        ("provider turn", "DELETE FROM orchestration_v2_projection_provider_turns".into(), "the run r2 has no token counts"),
        ("field", format!("{TURN}remove(payload_json, '$.turnTokenUsage')"), "the run r2 has no token counts"),
        ("count", format!("{TURN}remove(payload_json, '$.turnTokenUsage.cacheCreationTokens')"), "no 'cacheCreationTokens'"),
        // One of the run's two provider turns.
        (
            "partial",
            format!(
                "INSERT INTO orchestration_v2_projection_run_attempts VALUES ('a2', 't1', 'r2');
                 INSERT INTO orchestration_v2_projection_provider_turns VALUES ('p2', 't1', 'a2', '{{\"turnTokenUsage\":{{}}}}');
                 {TURN}set(payload_json, '$.turnTokenUsage.usageStatus', 'partial') WHERE provider_turn_id = 'p2'"
            ),
            "marked 'partial'",
        ),
    ];
    let check = |case: &str, change: &str, why: &str| {
        let home = home(&[]);
        let dir = fake_t3(&home);
        let file = dir.join("t3home/userdata/statev2.sqlite");
        let db = t3_db(&dir);
        db.execute_batch(change).unwrap();
        match case {
            "missing" => std::fs::remove_file(&file).unwrap(),
            "locked" => db.execute_batch("BEGIN EXCLUSIVE").unwrap(),
            "not a database" => std::fs::write(&file, "no database, but long enough to have a header. ".repeat(10)).unwrap(),
            _ => {}
        }
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        let asked = Instant::now();
        succeeds(&home, &["run", "t3", "--name", "n", "Fix it"]);
        assert!(asked.elapsed() < Duration::from_secs(15), "{case} took {:?}", asked.elapsed());
        succeeds(&home, &["send", "n", "--wait", "Again"]);
        let ends: Vec<Value> = home.events("n").into_iter().filter(|e| e["type"] == "turn.finished").collect();
        assert_eq!(ends.len(), 2, "{case}: {}", home.logs());
        assert!(ends.iter().all(|end| end["stop_reason"] == "end_turn" && end.get("usage").is_none()), "{case}: {ends:?}");
        let said: Vec<String> = notices(&home, "n").into_iter().filter(|text| text.starts_with(NO_USAGE)).collect();
        assert!(said.len() == 1 && said[0].contains(why), "{case}: {said:?}");
        assert!(case != "missing" || !file.exists(), "harnessmux made T3 Code's database");
    };
    std::thread::scope(|scope| {
        for (case, change, why) in &cases {
            scope.spawn(|| check(case, change, why));
        }
    });
}

/// Turns that didn't complete, and those on a linked environment, whose database is elsewhere, don't look for it.
#[cfg(unix)]
#[test]
fn a_t3_turn_that_didnt_complete_or_ran_on_a_linked_environment_has_no_usage_and_no_notice() {
    for (case, status, pending) in [("failed", "failed", 0), ("waiting", "waiting", 1), ("cancelled", "running", 0), ("linked", "completed", 0)] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        linked(&dir, "reachable");
        let active = if case == "cancelled" { "\"r2\"" } else { "null" };
        show(&dir, status, active, pending, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        let mut args = vec!["run", "t3", "--name", "e", "--no-wait"];
        if case == "linked" {
            args.extend(["--environment", "dyson"]);
        }
        args.push("Fix it");
        succeeds(&home, &args);
        if case == "cancelled" {
            home.wait_for("e", "message.delta");
            succeeds(&home, &["cancel", "e"]);
        }
        let end = home.wait_for("e", if case == "failed" { "turn.failed" } else { "turn.finished" });
        assert!(end.get("usage").is_none(), "{case}: {end}");
        assert!(!home.logs().contains(NO_USAGE), "{case}: {}", home.logs());
    }
}

#[cfg(unix)]
#[test]
fn an_owner_that_takes_over_numbers_its_events_after_the_logs_last() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let first = home.run(&["run", "t3", "--name", "q", "--provider", "claudeAgent", "--model", "m", "Start"]);
    assert!(first.status.success(), "{}", text(&first));

    // The owner dies after logging an event it never saved the count of.
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let turn = home.run(&["send", "q", "Go on"]);
    assert!(turn.status.success(), "{}", text(&turn));
    home.wait_for("q", "message.delta");
    home.kill_owner("q");
    let record: Value = serde_json::from_str(&std::fs::read_to_string(home.dir.path().join("state/sessions/q.json")).unwrap()).unwrap();
    let logged = home.events("q").last().unwrap()["seq"].as_u64().unwrap();
    assert!(record["events"].as_u64().unwrap() < logged, "the record saved the count of every event: {record}");

    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Finished."}]"#);
    let resumed = home.run(&["send", "q", "--wait", "Continue"]);
    assert!(resumed.status.success(), "{}", text(&resumed));
    let seqs: Vec<u64> = home.events("q").iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>(), "{}", home.logs());
}

#[cfg(unix)]
#[test]
fn a_wait_whose_owner_dies_mid_turn_ends_with_an_error() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let first = home.run(&["run", "t3", "--name", "d", "--provider", "claudeAgent", "--model", "m", "Start"]);
    assert!(first.status.success(), "{}", text(&first));

    // The second turn's run keeps running; the owner dies while `send --wait` follows the turn.
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let wait = home.cmd(&["send", "d", "--wait", "Go on"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    home.wait_for("d", "message.delta");
    let status: Value = serde_json::from_slice(&home.run(&["status", "d", "--json"]).stdout).unwrap();
    let pid = status["owner_pid"].as_u64().unwrap().to_string();
    assert!(std::process::Command::new("kill").args(["-9", &pid]).status().unwrap().success());

    let waited = home.finish(wait, &["send", "d", "--wait", "Go on"]);
    assert!(!waited.status.success(), "{}", text(&waited));
    assert!(String::from_utf8_lossy(&waited.stderr).contains("the owner of d stopped during turn 2"), "{}", text(&waited));
}

#[cfg(unix)]
#[test]
fn list_and_status_show_a_running_session_whose_owner_died_as_interrupted() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let first = home.run(&["run", "t3", "--name", "i", "--provider", "claudeAgent", "--model", "m", "Start"]);
    assert!(first.status.success(), "{}", text(&first));
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    assert!(home.run(&["send", "i", "Go on"]).status.success());
    home.wait_for("i", "message.delta");

    let listed = |home: &Home| -> (String, Value) {
        let text = String::from_utf8(home.run(&["list"]).stdout).unwrap();
        let json: Vec<Value> = serde_json::from_slice(&home.run(&["list", "--json"]).stdout).unwrap();
        (text, json.into_iter().find(|s| s["name"] == "i").unwrap())
    };
    let status = |home: &Home| -> (String, Value) {
        let text = String::from_utf8(home.run(&["status", "i"]).stdout).unwrap();
        (text, serde_json::from_slice(&home.run(&["status", "i", "--json"]).stdout).unwrap())
    };

    // A live owner: as before, no owner_alive.
    let (text, json) = listed(&home);
    assert!(text.starts_with("i\tt3\trunning\t"), "{text}");
    assert_eq!(json["state"], "running");
    assert!(json.get("owner_alive").is_none(), "{json}");
    let (text, json) = status(&home);
    assert!(text.starts_with("i: running (t3)"), "{text}");
    assert!(json.get("owner_alive").is_none(), "{json}");

    home.kill_owner("i");
    let (text, json) = listed(&home);
    assert!(text.starts_with("i\tt3\tinterrupted\t"), "{text}");
    assert_eq!(json["state"], "running", "{json}");
    assert_eq!(json["owner_alive"], false, "{json}");
    let (text, json) = status(&home);
    assert!(text.starts_with("i: interrupted (t3)"), "{text}");
    assert_eq!(json["state"], "running", "{json}");
    assert_eq!(json["owner_alive"], false, "{json}");
    // The record keeps its state for resume.
    let record: Value = serde_json::from_str(&std::fs::read_to_string(home.dir.path().join("state/sessions/i.json")).unwrap()).unwrap();
    assert_eq!(record["state"], "running", "{record}");
}

/// A stopped owner takes the connection and doesn't answer: `status` gives up after 30 s, and it called the session
/// interrupted (HARN-236).
#[cfg(unix)]
#[test]
fn status_of_a_session_whose_owner_is_slow_to_answer_is_its_recorded_state() {
    let home = home(&[(
        "rec",
        "permission-then-error.jsonl",
        r#"options = { mode = "mode" }
modes = { workspace = "acceptEdits" }"#,
    )]);
    let started = home.run(&["run", "rec", "--name", "w", "--on-permission", "ask", "--no-wait", "Fix add()"]);
    assert!(started.status.success(), "{}", text(&started));
    let deadline = Instant::now() + Duration::from_secs(30);
    while home.record("w")["state"] != "waiting" {
        assert!(Instant::now() < deadline, "{}", home.record("w"));
        std::thread::sleep(Duration::from_millis(20));
    }

    let owner = home.record("w")["owner_pid"].to_string();
    let signal = |name: &str| assert!(std::process::Command::new("kill").args([name, &owner]).status().unwrap().success());
    signal("-STOP");
    let asked = Instant::now();
    let (plain, json) = std::thread::scope(|scope| {
        let plain = scope.spawn(|| home.run(&["status", "w"]));
        let json = home.run(&["status", "w", "--json"]);
        (plain.join().unwrap(), json)
    });
    let took = asked.elapsed();
    signal("-CONT");
    assert!(text(&plain).contains("w: waiting (rec)"), "{}", text(&plain));
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!((&json["state"], json.get("owner_alive")), (&"waiting".into(), None), "{json}");
    assert!(took < Duration::from_secs(50), "status waited for the owner twice: {took:?}");

    home.kill_owner("w");
    let gone = home.run(&["status", "w"]);
    assert!(text(&gone).contains("w: interrupted (rec)"), "{}", text(&gone));
}

/// Session `n` with title "DEV-1 Fix" whose owner died in its first turn after `t3_thread_launch` made t1 and before it
/// saved t1's id: the record notes when the thread was asked for, not its id. `list.json` lists t1 as made then.
/// Returns the record's path.
#[cfg(unix)]
fn owner_died_before_it_saved_the_thread(home: &Home, dir: &Path) -> PathBuf {
    show(dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    let turn = home.run(&["run", "t3", "--name", "n", "--provider", "claudeAgent", "--model", "m", "--title", "DEV-1 Fix", "--no-wait", "Start"]);
    assert!(turn.status.success(), "{}", text(&turn));
    home.wait_for("n", "session.started");
    home.kill_owner("n");

    let path = home.dir.path().join("state/sessions/n.json");
    let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(record["agent_session"], "t1");
    assert_eq!(record["state"], "running");
    assert!(record.get("agent_session_asked").is_none(), "cleared once the id is saved: {record}");
    let since = record["last_used"].as_str().unwrap().to_string();
    record.as_object_mut().unwrap().remove("agent_session");
    record["agent_session_asked"] = Value::String(since.clone());
    std::fs::write(&path, record.to_string()).unwrap();
    let list = format!(
        r#"[{{"threadId":"t0","title":"DEV-1 Fix","createdAt":"2000-01-01T00:00:00.000Z"}},{{"threadId":"t1","title":"DEV-1 Fix","createdAt":"{since}"}}]"#
    );
    std::fs::write(dir.join("list.json"), list).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn a_t3_session_whose_owner_died_before_it_saved_the_thread_finds_the_thread_by_its_title() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let path = owner_died_before_it_saved_the_thread(&home, &dir);

    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Finished."}]"#);
    sent_run_answers(&dir, "Answer.");
    let resumed = home.run(&["send", "n", "--wait", "Continue"]);
    assert!(resumed.status.success(), "{}", text(&resumed));
    assert!(String::from_utf8_lossy(&resumed.stdout).contains("Answer."), "{}", text(&resumed));
    assert_eq!(mcp_calls(&dir, "t3_thread_launch").len(), 1);
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);
    let record: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(record["agent_session"], "t1");
    // Looked up in the project the thread was launched in, not the one `t3 thread list --project` resolves by path.
    let (launched, listed) = (mcp_calls(&dir, "t3_thread_launch"), mcp_calls(&dir, "t3_thread_list"));
    assert!(!listed.is_empty() && listed.iter().all(|list| list["projectId"] == launched[0]["projectId"]), "{listed:?}");
    assert_eq!(count_calls(&dir, "thread list"), 0);
}

#[cfg(unix)]
#[test]
fn a_t3_session_that_cant_look_up_the_interrupted_turns_thread_starts_no_second_one() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    owner_died_before_it_saved_the_thread(&home, &dir);
    std::fs::write(dir.join("list-fail"), "").unwrap();

    for prompt in ["Continue", "And again"] {
        let resumed = home.run(&["send", "n", "--wait", prompt]);
        assert_eq!(resumed.status.code(), Some(1), "{}", text(&resumed));
    }
    let failed: Vec<Value> = home.events("n").into_iter().filter(|e| e["type"] == "turn.failed").collect();
    assert_eq!(failed.len(), 3, "{failed:?}");
    assert!(failed[0]["error"].as_str().unwrap().contains("owner stopped"));
    let error = failed[1]["error"].as_str().unwrap();
    assert!(error.contains("can't tell whether that turn made a thread") && error.contains("Could not reach the T3 Code server"), "{error}");
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    assert_eq!(mcp_calls(&dir, "t3_thread_launch").len(), 1, "{calls}");
    // Three tries at the resume, three more at each prompt.
    assert_eq!(mcp_calls(&dir, "t3_thread_list").len(), 9, "{calls}");

    // The failed turns left the session idle; a later owner keeps the note and still doesn't start a thread.
    let status: Value = serde_json::from_slice(&home.run(&["status", "n", "--json"]).stdout).unwrap();
    assert_eq!(status["state"], "idle", "{status}");
    home.kill_owner("n");
    let resumed = home.run(&["resume", "n"]);
    assert!(resumed.status.success(), "{}", text(&resumed));
    let path = home.dir.path().join("state/sessions/n.json");
    let record: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(record.get("agent_session").is_none() && record["agent_session_asked"].is_string(), "{record}");

    // Once T3 answers, the next prompt finds t1, waits for its run and sends to it instead of starting a thread.
    std::fs::remove_file(dir.join("list-fail")).unwrap();
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Finished."}]"#);
    sent_run_answers(&dir, "Answer.");
    let found = home.run(&["send", "n", "--wait", "Third"]);
    assert!(found.status.success(), "{}", text(&found));
    assert!(String::from_utf8_lossy(&found.stdout).contains("Answer."), "{}", text(&found));
    let record: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(record["agent_session"], "t1", "{record}");
    assert!(record.get("agent_session_asked").is_none(), "{record}");
    assert_eq!(mcp_calls(&dir, "t3_thread_launch").len(), 1);
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);
}

#[cfg(unix)]
#[test]
fn a_t3_session_resumed_following_without_a_thread_to_follow_fails_the_interrupted_turn_and_starts_the_next_one() {
    // T3 made no thread for the interrupted turn: known at the resume, or only once its list can be read again, as it
    // fails or never answers during the resume.
    for trouble in [None, Some("list-fail"), Some("list-hang")] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        owner_died_before_it_saved_the_thread(&home, &dir);
        std::fs::write(dir.join("list.json"), "[]").unwrap();
        if let Some(trouble) = trouble {
            std::fs::write(dir.join(trouble), "").unwrap();
        }
        let mut resume = home.cmd(&["resume", "n", "--follow"]);
        if trouble == Some("list-hang") {
            resume.env("HARNESSMUX_TEST_FOLLOW_LOOKUP", "3");
        }
        let resumed = resume.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let resumed = home.finish(resumed, &["resume", "n", "--follow"]);
        assert!(resumed.status.success(), "{trouble:?}: {}", text(&resumed));
        // The call that never got an answer is cut off, not tried again.
        let lookups = if trouble == Some("list-fail") { 3 } else { 1 };
        assert_eq!(mcp_calls(&dir, "t3_thread_list").len(), lookups, "{trouble:?}");
        if let Some(trouble) = trouble {
            std::fs::remove_file(dir.join(trouble)).unwrap();
        }
        let mut mcp = Mcp::new(&home);
        let interrupted = |mcp: &mut Mcp, id| {
            let wait = mcp.call(id, "wait", serde_json::json!({"name": "n", "turn": 1, "timeout_seconds": 1}));
            assert!(wait["outcome"]["failed"].as_str().is_some_and(|error| error.contains("owner stopped")), "{wait}");
        };
        interrupted(&mut mcp, 1);

        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Answer."}]"#);
        succeeds(&home, &["send", "n", "--wait", "Something else"]);
        interrupted(&mut mcp, 2);
        let wait = mcp.call(3, "wait", serde_json::json!({"name": "n", "turn": 2, "timeout_seconds": 1}));
        assert_eq!(wait["reply"], "Answer.", "{wait}");
        assert_eq!(mcp_calls(&dir, "t3_thread_launch").len(), 2);
        let events = home.events("n");
        let at = |turn: u64, kind: &str| {
            let found: Vec<usize> = (0..events.len()).filter(|&i| events[i]["turn"] == turn && events[i]["type"] == kind).collect();
            assert_eq!(found.len(), 1, "{kind} of turn {turn}: {events:?}");
            found[0]
        };
        assert!(at(1, "turn.failed") < at(2, "turn.started"));
        assert_eq!(events[at(2, "turn.started")]["prompt"], "Something else");
        at(2, "turn.finished");
        assert!(!events.iter().any(|e| e["turn"] == 1 && e["type"] == "turn.finished"), "{events:?}");
    }
}

/// Every file under `root` that holds `needle`, the kept credential aside.
#[cfg(unix)]
fn files_holding(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.file_name().is_some_and(|name| name != "t3-credential.json")
                && std::fs::read(&path).is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(needle))
            {
                found.push(path);
            }
        }
    }
    found
}

#[cfg(unix)]
#[test]
fn a_t3_session_in_a_worktree_launches_its_thread_there_and_sends_later_turns_through_mcp() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let wt = worktree.to_str().unwrap();
    let run =
        home.run(&["run", "t3", "--name", "w", "--cwd", wt, "--provider", "claudeAgent", "--model", "m", "--effort", "high", "--title", "DEV-1 Fix", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    assert!(String::from_utf8_lossy(&run.stdout).contains("Done."), "{}", text(&run));

    let launches = mcp_calls(&dir, "t3_thread_launch");
    assert_eq!(launches.len(), 1, "{launches:?}");
    let launch = &launches[0];
    assert_eq!(launch["projectId"], "p1", "{launch}");
    assert_eq!(launch["workspaceStrategy"]["type"], "existing_worktree", "{launch}");
    assert_eq!(Path::new(launch["workspaceStrategy"]["worktreePath"].as_str().unwrap()).canonicalize().unwrap(), worktree);
    assert_eq!(launch["runtimeMode"], "auto-accept-edits", "workspace permissions, the default: {launch}");
    assert_eq!(launch["title"], "DEV-1 Fix", "{launch}");
    let model = serde_json::json!({"instanceId": "claudeAgent", "model": "m", "options": [{"id": "effort", "value": "high"}]});
    assert_eq!(launch["modelSelection"], model, "{launch}");
    assert_eq!(launch["message"], "Fix it", "{launch}");
    let launch_id = launch["clientRequestId"].as_str().unwrap();
    assert!(launch_id.starts_with("harnessmux:w:") && launch_id.ends_with(":launch"), "{launch_id}");
    let events = home.events("w");
    let started = events.iter().find(|e| e["type"] == "session.started").unwrap();
    assert_eq!(started["link"], "https://t3/t1", "{started}");

    // The credential is kept for the user only; the token reaches no log or record.
    let credential = home.dir.path().join("state/t3-credential.json");
    assert_eq!(std::fs::metadata(&credential).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(std::fs::read_to_string(&credential).unwrap().contains("tok-secret-1"));
    assert_eq!(files_holding(&home.dir.path().join("state"), "tok-secret"), Vec::<PathBuf>::new());
    assert_eq!(files_holding(&home.dir.path().join("state"), "pair-1"), Vec::<PathBuf>::new());

    let next = home.run(&["send", "w", "--wait", "Go on"]);
    assert!(next.status.success(), "{}", text(&next));
    let sends = mcp_calls(&dir, "t3_thread_send");
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0]["threadId"], "t1");
    assert_eq!(sends[0]["message"], "Go on");
    assert_eq!(sends[0]["mode"], "auto");
    let send_id = sends[0]["clientRequestId"].as_str().unwrap();
    assert!(send_id.starts_with("harnessmux:w:") && send_id.ends_with(":2"), "{send_id}");

    // A second session signs in no more; full permissions launch full access.
    let other = home.run(&["run", "t3", "--name", "x", "--cwd", wt, "--permissions", "full", "--provider", "claudeAgent", "--model", "m", "Other"]);
    assert!(other.status.success(), "{}", text(&other));
    assert_eq!(count_calls(&dir, "oauth token"), 1);
    let other = &mcp_calls(&dir, "t3_thread_launch")[1];
    assert_eq!(other["title"], "x");
    assert_eq!(other["runtimeMode"], "full-access", "{other}");
}

#[cfg(unix)]
#[test]
fn a_t3_session_in_its_project_launches_its_thread_in_the_runtime_mode_of_its_permissions() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    // `t3 thread start` takes no runtime mode, so its thread would get the project's default, maybe full access.
    for (name, permissions, mode) in [("w", "workspace", "auto-accept-edits"), ("r", "read-only", "approval-required"), ("f", "full", "full-access")] {
        let run = home.run(&["run", "t3", "--name", name, "--permissions", permissions, "Fix it"]);
        assert!(run.status.success(), "{}", text(&run));
        let launch = mcp_calls(&dir, "t3_thread_launch").pop().unwrap();
        // No strategy, as `t3 thread start` sends none: the project's default worktree setting applies.
        assert!(launch.get("workspaceStrategy").is_none(), "{launch}");
        assert_eq!(launch["runtimeMode"], mode, "{permissions}: {launch}");
    }
    let run = home.run(&["run", "t3", "--name", "n", "--worktree", "main", "--branch", "agent/x", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let launch = mcp_calls(&dir, "t3_thread_launch").pop().unwrap();
    assert_eq!(launch["workspaceStrategy"], serde_json::json!({"type": "worktree", "baseRef": "main", "branch": "agent/x"}), "{launch}");
    assert_eq!(launch["runtimeMode"], "auto-accept-edits", "{launch}");
    assert!(!std::fs::read_to_string(dir.join("calls")).unwrap().contains("thread start"));
}

/// HARN-127: only t3 takes a provider, worktree, branch and environment, and amp takes no options; a session that asks
/// for one its agent doesn't use says so once, by flag, and its turn still runs.
#[cfg(unix)]
#[test]
fn each_agent_says_which_options_and_t3_flags_it_does_not_apply() {
    use std::io::Write as _;
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Done."}]"#);
    let mut table = std::fs::OpenOptions::new().append(true).open(home.dir.path().join("config/agents.toml")).unwrap();
    let answer = r#"echo '{"type":"result","subtype":"success","session_id":"T1","result":"Done."}'"#;
    write!(table, "\n[agents.amp]\nkind = \"amp\"\ncommand = [\"/bin/sh\", \"-c\", {answer:?}]\nlive = false\n").unwrap();

    const T3_FLAGS: [&str; 8] = ["--provider", "codex", "--worktree", "main", "--branch", "agent/x", "--environment", "dyson"];
    const T3_NAMED: &str = "--provider, --worktree, --branch, --environment";
    const NO_MODEL: &str = "T3 takes effort and model options only with a provider and model; they are not applied";
    let runs_without = |agent: &str, flags: &str| format!("{agent} runs without {flags}; not applied");
    let claude = ["--model", "haiku", "--effort", "low"];
    let cases: [(&str, Vec<&str>, Vec<String>); 12] = [
        ("amp", vec!["--option", "speed=fast"], vec![runs_without("amp", "--option")]),
        ("amp", T3_FLAGS.to_vec(), vec![runs_without("amp", T3_NAMED)]),
        (
            "amp",
            [&["--add-dir", "/tmp", "--option", "speed=fast"], &T3_FLAGS[..]].concat(),
            vec![runs_without("amp", &format!("--add-dir, --option, {T3_NAMED}"))],
        ),
        ("amp", vec![], vec![]),
        ("claude", [&claude, &T3_FLAGS[..]].concat(), vec![runs_without("claude", T3_NAMED)]),
        ("claude", [&claude, &T3_FLAGS[2..4]].concat(), vec![runs_without("claude", "--worktree")]),
        ("claude", claude.to_vec(), vec![]),
        ("t3", vec!["--branch", "agent/x"], vec![runs_without("t3", "--branch")]),
        ("t3", vec!["--effort", "high", "--option", "a=b", "--branch", "agent/x"], vec![NO_MODEL.into(), runs_without("t3", "--branch")]),
        ("t3", vec!["--option", "a=b"], vec![NO_MODEL.into()]),
        ("t3", vec!["--provider", "codex", "--model", "m", "--option", "a=b", "--worktree", "main", "--branch", "agent/x"], vec![]),
        ("t3", vec![], vec![]),
    ];
    for (at, (agent, flags, expected)) in cases.iter().enumerate() {
        let name = format!("s{at}");
        let run = home.run(&[&["run", agent, "--name", &name], flags.as_slice(), &["Reply with exactly the word: pong"]].concat());
        assert!(run.status.success(), "{agent} {flags:?}: {}", text(&run));
        let events = home.events(&name);
        let start = events.iter().take_while(|e| e["type"] != "turn.started");
        let at_start: Vec<&str> = start.filter(|e| e["type"] == "notice").map(|e| e["text"].as_str().unwrap()).collect();
        assert_eq!(at_start, *expected, "{agent} {flags:?}: {events:?}");
        let said = events.iter().filter(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("not applied")).count();
        assert_eq!(said, expected.len(), "{agent} {flags:?}: said once: {events:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_t3_thread_whose_provider_lacks_the_permissions_mode_launches_in_the_broadest_offered_mode_they_allow() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    // As T3 Code's Muse Code provider: no auto-accept-edits, whether the profile or the project's default picks it.
    std::fs::write(dir.join("runtime-modes"), "approval-required, full-access").unwrap();
    for (name, provider) in [("d", &[][..]), ("m", &["--provider", "muse", "--model", "m"][..])] {
        let run = home.run(&[&["run", "t3", "--name", name][..], provider, &["Fix it"]].concat());
        assert!(run.status.success(), "{name}: {}", text(&run));
        let launches = mcp_calls(&dir, "t3_thread_launch");
        let [.., refused, launched] = &launches[..] else { panic!("{launches:?}") };
        assert_eq!(refused["runtimeMode"], "auto-accept-edits", "{refused}");
        assert_eq!(launched["runtimeMode"], "approval-required", "never full-access for workspace: {launched}");
        assert!(launched["clientRequestId"].as_str().unwrap().ends_with(":launch:approval-required"), "{launched}");
        assert!(home.events(name).iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("runs in approval-required")), "{name}");
    }
    // Nothing narrower than approval-required: the refusal ends the turn.
    std::fs::write(dir.join("runtime-modes"), "full-access").unwrap();
    let run = home.run(&["run", "t3", "--name", "r", "--permissions", "read-only", "Fix it"]);
    assert!(!run.status.success(), "{}", text(&run));
    assert!(text(&run).contains("T3 Code refused t3_thread_launch: Provider muse does not offer runtime mode approval-required"), "{}", text(&run));
    assert_eq!(mcp_calls(&dir, "t3_thread_launch").len(), 5, "no second launch for read-only");
}

#[cfg(unix)]
#[test]
fn a_t3_session_in_a_folder_of_its_project_launches_its_thread_in_that_project() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    // Not a git repository, so the session's project is its directory; T3 Code's project p1 holds it.
    let folder = home.cwd.join("docs/notes");
    std::fs::create_dir_all(&folder).unwrap();
    let run = home.run(&["run", "t3", "--name", "s", "--cwd", folder.to_str().unwrap(), "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let launch = &mcp_calls(&dir, "t3_thread_launch")[0];
    assert_eq!(launch["projectId"], "p1", "{launch}");
    assert_eq!(launch["runtimeMode"], "auto-accept-edits", "{launch}");
}

#[cfg(unix)]
#[test]
fn a_t3_agent_without_a_safe_runtime_mode_for_the_permissions_starts_no_thread() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    // T3 Code gives a thread launched without a runtime mode the caller's, full access for harnessmux.
    let config = home.dir.path().join("config/agents.toml");
    let t3 = std::fs::read_to_string(&config).unwrap();
    let agent = |name: &str, modes: &str| t3.replace("[agents.t3]", &format!("[agents.{name}]")).replace("live = false\n", &format!("live = false\n{modes}"));
    let agents = [
        agent("t3", ""),
        agent("mine", ""),
        agent("only-full", "modes = { full = \"full-access\" }\n"),
        agent("wide", "modes = { workspace = \"full-access\" }\n"),
        agent("odd", "modes = { workspace = \"yolo\" }\n"),
    ];
    std::fs::write(&config, agents.concat()).unwrap();
    for (name, why) in [
        ("mine", "agent mine has no T3 runtime mode for --permissions workspace"),
        ("only-full", "agent only-full has no T3 runtime mode for --permissions workspace"),
        ("wide", "T3 runtime mode full-access allows more than --permissions workspace"),
        ("odd", "yolo is not a T3 runtime mode"),
    ] {
        let run = home.run(&["run", name, "--name", name, "Fix it"]);
        assert!(!run.status.success(), "{}", text(&run));
        assert!(text(&run).contains(why), "{name}: {}", text(&run));
    }
    assert!(mcp_calls(&dir, "t3_thread_launch").is_empty());
    let full = home.run(&["run", "only-full", "--name", "f", "--permissions", "full", "Fix it"]);
    assert!(full.status.success(), "{}", text(&full));
    assert_eq!(mcp_calls(&dir, "t3_thread_launch")[0]["runtimeMode"], "full-access");
}

#[cfg(unix)]
#[test]
fn a_t3_turn_ends_on_its_runs_milestone_while_thread_show_is_behind() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    // `thread show` still shows the run running; the milestone says it completed.
    show(&dir, "running", r#""r2""#, 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    std::fs::write(dir.join("settled.json"), r#"{"type":"thread.run_settled","threadId":"t1","runId":"r2","outcome":"completed"}"#).unwrap();
    let wt = worktree.to_str().unwrap();
    let run = home.run(&["run", "t3", "--name", "m", "--cwd", wt, "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("m");
    let milestone = events.iter().find(|e| e["type"] == "milestone").unwrap();
    assert_eq!(
        (&milestone["name"], &milestone["run"], &milestone["outcome"]),
        (&"thread.run_settled".into(), &"r2".into(), &"completed".into()),
        "{milestone}"
    );
    let finished = events.iter().find(|e| e["type"] == "turn.finished").unwrap();
    assert_eq!(finished["stop_reason"], "end_turn", "{events:?}");
    assert!(events.iter().any(|e| e["type"] == "message" && e["text"] == "Done."), "{events:?}");
    assert!(!events.iter().any(|e| e["type"] == "notice"), "{events:?}");

    // Opened before the thread starts: for the project, then for the thread before each send.
    let next = home.run(&["send", "m", "--wait", "Go on"]);
    assert!(next.status.success(), "{}", text(&next));
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    let at = |prefix: &str| calls.lines().position(|line| line.starts_with(prefix)).unwrap_or_else(|| panic!("no {prefix} in {calls}"));
    assert!(at(r#"events thread.run_settled {"projectIds":["p1"]}"#) < at("mcp t3_thread_launch"), "{calls}");
    assert!(at(r#"events thread.needs_input {"projectIds":["p1"]}"#) < at("mcp t3_thread_launch"), "{calls}");
    assert!(at(r#"events thread.run_settled {"threadIds":["t1"]}"#) < at("mcp t3_thread_send"), "{calls}");
    assert_eq!(home.events("m").iter().filter(|e| e["type"] == "turn.finished" && e["stop_reason"] == "end_turn").count(), 2);
}

#[cfg(unix)]
#[test]
fn a_t3_thread_that_needs_input_ends_the_turn_on_its_milestone() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    show(&dir, "running", r#""r2""#, 1, r#"[{"role":"assistant","runId":"r2","text":"Which one?"}]"#);
    let wt = worktree.to_str().unwrap();
    let run = home.run(&["run", "t3", "--name", "q", "--cwd", wt, "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert_eq!(run.status.code(), Some(3), "{}", text(&run));
    let events = home.events("q");
    let milestone = events.iter().find(|e| e["type"] == "milestone").unwrap();
    assert_eq!(
        (&milestone["name"], &milestone["request"], &milestone["kind"]),
        (&"thread.needs_input".into(), &"q1".into(), &"user_input".into()),
        "{milestone}"
    );
    let finished = events.iter().find(|e| e["type"] == "turn.finished").unwrap();
    assert_eq!(finished["stop_reason"], "waiting_for_answer", "{events:?}");
}

/// Writes thread t1 to `show.json`: its status, active and latest run, pending background tasks, and replies as
/// `(run, text)`.
#[cfg(unix)]
fn show_runs(dir: &Path, status: &str, active: Option<&str>, latest: &str, tasks: &[&str], replies: &[(&str, &str)]) {
    let tasks: Vec<Value> = tasks.iter().map(|task| serde_json::json!({"taskId": task})).collect();
    let messages: Vec<Value> = replies.iter().map(|(run, text)| serde_json::json!({"role": "assistant", "runId": run, "text": text})).collect();
    let thread = serde_json::json!({"threadId": "t1", "link": "https://t3/t1", "status": status, "activeRunId": active, "latestRunId": latest,
        "pendingRequestCount": 0, "blockedOnThreadWait": false, "pendingBackgroundTasks": tasks});
    put_json(dir, "show.json", &serde_json::json!({"thread": thread, "messages": messages}).to_string());
}

/// The fake T3 Code server sends that `run` completed.
#[cfg(unix)]
fn settle_run(dir: &Path, run: &str) {
    put_json(dir, "settled.json", &serde_json::json!({"type": "thread.run_settled", "threadId": "t1", "runId": run, "outcome": "completed"}).to_string());
}

/// From here on every read of the thread fails, until [`readable`].
#[cfg(unix)]
fn unreadable(dir: &Path) {
    std::fs::write(dir.join("unreadable"), "1000").unwrap();
    std::fs::write(dir.join("read-refused"), "capability_denied").unwrap();
}

#[cfg(unix)]
fn readable(dir: &Path) {
    std::fs::remove_file(dir.join("read-refused")).unwrap();
}

/// Waits until the thread was read `more` times from here on.
#[cfg(unix)]
fn reads(dir: &Path, more: usize) {
    let count = || mcp_calls(dir, "t3_thread_read").iter().filter(|read| read["view"] == "messages").count();
    let from = count();
    until("read of the thread", || count() >= from + more);
}

/// Starts session `k`'s first turn, which sends run r2, and waits for a read after its first milestone.
#[cfg(unix)]
fn turn_past_its_milestone(home: &Home, dir: &Path) -> std::process::Child {
    let turn = home.cmd(&KEPT_TURN).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    home.wait_for("k", "milestone");
    reads(dir, 1);
    turn
}

/// [`turn_past_its_milestone`] while the thread can't be read, also at the milestone.
#[cfg(unix)]
fn turn_with_a_kept_milestone(home: &Home, dir: &Path) -> std::process::Child {
    unreadable(dir);
    turn_past_its_milestone(home, dir)
}

#[cfg(unix)]
const KEPT_TURN: [&str; 9] = ["run", "t3", "--name", "k", "--provider", "claudeAgent", "--model", "m", "Build it"];

/// The turn of [`turn_with_a_kept_milestone`] hasn't ended yet.
#[cfg(unix)]
fn assert_kept_turn_goes_on(home: &Home) {
    let events = home.events("k");
    assert!(!events.iter().any(|e| e["type"] == "turn.finished" || e["type"] == "turn.failed"), "ended early: {events:?}");
}

/// It ends with the reply `Built.`.
#[cfg(unix)]
fn assert_kept_turn_ends_built(home: &Home, turn: std::process::Child) {
    let out = home.finish(turn, &KEPT_TURN);
    assert!(out.status.success(), "{}", text(&out));
    let events = home.events("k");
    assert_eq!(events.iter().rfind(|e| e["type"] == "message").unwrap()["text"], "Built.", "{events:?}");
    assert_eq!(events.iter().rfind(|e| e["type"] == "turn.finished").unwrap()["stop_reason"], "end_turn", "{events:?}");
}

/// HARN-307: the read at r2's milestone failed, and the next good read ended the turn with r2's interim reply.
#[cfg(unix)]
#[test]
fn a_t3_turn_whose_thread_cant_be_read_as_its_run_settles_goes_on_when_t3_resumes_it() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show_runs(&dir, "waiting", None, "r2", &["b1"], &[("r2", "Waiting for the build.")]);
    settle_run(&dir, "r2");
    let turn = turn_with_a_kept_milestone(&home, &dir);
    readable(&dir);
    reads(&dir, 2);
    assert_kept_turn_goes_on(&home);

    show_runs(&dir, "completed", None, "r3", &[], &[("r2", "Waiting for the build."), ("r3", "Built.")]);
    settle_run(&dir, "r3");
    assert_kept_turn_ends_built(&home, turn);
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_thread_cant_be_read_as_its_run_settles_follows_the_later_run_already_active() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    settle_run(&dir, "r2");
    // No read ever shows r2 as the thread's run.
    show_runs(&dir, "running", Some("r3"), "r3", &[], &[("r2", "Waiting for the build."), ("r3", "Testing.")]);
    let turn = turn_with_a_kept_milestone(&home, &dir);
    readable(&dir);
    reads(&dir, 2);
    assert_kept_turn_goes_on(&home);

    show_runs(&dir, "completed", None, "r3", &[], &[("r2", "Waiting for the build."), ("r3", "Built.")]);
    settle_run(&dir, "r3");
    assert_kept_turn_ends_built(&home, turn);
}

#[cfg(unix)]
#[test]
fn a_t3_turn_ends_with_the_resumed_run_when_both_runs_settle_while_the_thread_cant_be_read() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show_runs(&dir, "waiting", None, "r2", &["b1"], &[("r2", "Waiting for the build.")]);
    settle_run(&dir, "r2");
    let turn = turn_with_a_kept_milestone(&home, &dir);
    show_runs(&dir, "completed", None, "r3", &[], &[("r2", "Waiting for the build."), ("r3", "Built.")]);
    settle_run(&dir, "r3");
    until("milestone of r3", || home.events("k").iter().any(|e| e["type"] == "milestone" && e["run"] == "r3"));
    reads(&dir, 1);
    assert_kept_turn_goes_on(&home);
    readable(&dir);
    assert_kept_turn_ends_built(&home, turn);
    let ended = home.events("k").into_iter().rfind(|e| e["type"] == "turn.finished").unwrap();
    assert_eq!(ended["turn"], 1, "{ended}");
}

#[cfg(unix)]
#[test]
fn a_t3_turn_ends_with_the_resumed_run_when_the_thread_can_be_read_again_as_that_settles() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show_runs(&dir, "waiting", None, "r2", &["b1"], &[("r2", "Waiting for the build.")]);
    settle_run(&dir, "r2");
    let turn = turn_with_a_kept_milestone(&home, &dir);
    show_runs(&dir, "completed", None, "r3", &[], &[("r2", "Waiting for the build."), ("r3", "Built.")]);
    // Right after a poll, so that the next read is the one at r3's milestone.
    reads(&dir, 1);
    readable(&dir);
    settle_run(&dir, "r3");
    assert_kept_turn_ends_built(&home, turn);
}

/// The reads work, but none shows r2 as the thread's run: the turn never ended.
#[cfg(unix)]
#[test]
fn a_t3_turn_whose_run_was_resumed_before_the_first_read_ends_with_the_resumed_run() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    settle_run(&dir, "r2");
    show_runs(&dir, "running", Some("r3"), "r3", &[], &[("r2", "Waiting for the build."), ("r3", "Testing.")]);
    let turn = turn_past_its_milestone(&home, &dir);
    assert_kept_turn_goes_on(&home);
    show_runs(&dir, "completed", None, "r3", &[], &[("r2", "Waiting for the build."), ("r3", "Built.")]);
    settle_run(&dir, "r3");
    assert_kept_turn_ends_built(&home, turn);
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_thread_cant_be_read_as_its_run_settles_ends_when_nothing_resumes_it() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show_runs(&dir, "completed", None, "r2", &[], &[("r2", "Built.")]);
    let turn = turn_with_a_kept_milestone(&home, &dir);
    assert_kept_turn_goes_on(&home);
    readable(&dir);
    assert_kept_turn_ends_built(&home, turn);
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_thread_cant_be_read_as_it_needs_input_ends_waiting_for_the_answer() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "running", r#""r2""#, 1, r#"[{"role":"assistant","runId":"r2","text":"Which one?"}]"#);
    let turn = turn_with_a_kept_milestone(&home, &dir);
    assert_kept_turn_goes_on(&home);
    readable(&dir);
    let out = home.finish(turn, &KEPT_TURN);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let events = home.events("k");
    assert_eq!(events.iter().rfind(|e| e["type"] == "turn.finished").unwrap()["stop_reason"], "waiting_for_answer", "{events:?}");
}

#[cfg(unix)]
#[test]
fn a_t3_session_whose_events_cant_be_read_follows_its_runs_by_polling_and_says_so_once() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    std::fs::write(dir.join("events-fail"), "").unwrap();
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let wt = worktree.to_str().unwrap();
    let run = home.run(&["run", "t3", "--name", "p", "--cwd", wt, "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    // A turn's first failed subscription ends the others, at times before they are sent: count both milestones.
    let tried = count_calls_starting(&dir, "events thread.");
    let next = home.run(&["send", "p", "--wait", "Go on"]);
    assert!(next.status.success(), "{}", text(&next));
    let events = home.events("p");
    let notices: Vec<&Value> = events.iter().filter(|e| e["type"] == "notice").collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    let notice = notices[0]["text"].as_str().unwrap();
    assert!(
        notice.contains("MCP events can't be read") && notice.contains("Method not found: events/stream") && notice.contains("every 2 seconds"),
        "{notice}"
    );
    assert_eq!(events.iter().filter(|e| e["type"] == "turn.finished" && e["stop_reason"] == "end_turn").count(), 2, "{events:?}");
    // Each turn tries again.
    assert!(tried >= 1 && count_calls_starting(&dir, "events thread.") > tried, "{tried}");

    // A stream that drops mid-turn: the turn goes on by polling.
    std::fs::remove_file(dir.join("events-fail")).unwrap();
    show(&dir, "running", r#""r2""#, 0, "[]");
    let dropped = home.run(&["send", "p", "Once more"]);
    assert!(dropped.status.success(), "{}", text(&dropped));
    std::thread::sleep(Duration::from_millis(500));
    std::fs::write(dir.join("events-drop"), "").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let deadline = Instant::now() + Duration::from_secs(20);
    while home.events("p").iter().filter(|e| e["type"] == "turn.finished").count() < 3 {
        assert!(Instant::now() < deadline, "{:?}", home.events("p"));
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(home.events("p").iter().filter(|e| e["type"] == "notice").count(), 1, "said once per session");
}

#[cfg(unix)]
fn count_calls_starting(dir: &Path, prefix: &str) -> usize {
    std::fs::read_to_string(dir.join("calls")).unwrap_or_default().lines().filter(|line| line.starts_with(prefix)).count()
}

#[cfg(unix)]
#[test]
fn a_t3_turn_with_an_output_schema_reports_the_result_its_run_submitted() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    std::fs::write(dir.join("output.json"), r#"{"summary":"Fixed the parser"}"#).unwrap();
    let output = r#"UPDATE orchestration_v2_projection_runs
        SET payload_json = json_set(payload_json, '$.output', json('{"value":{"summary":"Fixed the parser"},"submittedAt":"2026-12-27T10:02:20.000Z"}'))
        WHERE run_id = 'r2'"#;
    t3_db(&dir).execute_batch(output).unwrap();
    let schema = home.dir.path().join("schema.json");
    std::fs::write(&schema, r#"{"type":"object","properties":{"summary":{"type":"string"}},"required":["summary"]}"#).unwrap();
    let wt = worktree.to_str().unwrap();
    let schema_arg = schema.to_str().unwrap();
    let run = home.run(&["run", "t3", "--name", "o", "--cwd", wt, "--provider", "claudeAgent", "--model", "m", "--output-schema", schema_arg, "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let wanted: Value = serde_json::from_str(&std::fs::read_to_string(&schema).unwrap()).unwrap();
    assert_eq!(mcp_calls(&dir, "t3_thread_launch")[0]["outputSchema"], wanted);
    let waits = mcp_calls(&dir, "t3_thread_wait");
    assert_eq!((&waits[0]["threadId"], &waits[0]["runId"], &waits[0]["untilOutput"]), (&"t1".into(), &"r2".into(), &true.into()), "{waits:?}");
    let events = home.events("o");
    let kinds: Vec<&str> = events.iter().filter(|e| e["turn"] == 1).filter_map(|e| e["type"].as_str()).filter(|kind| !kind.ends_with(".delta")).collect();
    assert_eq!(kinds, ["turn.started", "milestone", "message", "turn.output", "turn.finished"], "{events:?}");
    let output = events.iter().find(|e| e["type"] == "turn.output").unwrap();
    assert_eq!(output["output"], serde_json::json!({"summary": "Fixed the parser"}));

    let next = home.run(&["send", "o", "--wait", "Go on"]);
    assert!(next.status.success(), "{}", text(&next));
    assert_eq!(mcp_calls(&dir, "t3_thread_send")[0]["outputSchema"], wanted);
}

#[cfg(unix)]
#[test]
fn a_t3_turn_reports_the_result_its_continuation_run_submitted() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    // The run ends without a result; T3 Code asks again in run r3, which submits one after the first wait timed out.
    show(&dir, "running", "\"r3\"", 0, "[]");
    std::fs::rename(dir.join("show.json"), dir.join("continuation.json")).unwrap();
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    std::fs::write(dir.join("wait-times-out"), "").unwrap();
    let submit = std::thread::spawn({
        let dir = dir.clone();
        move || {
            until("a second wait", || mcp_calls(&dir, "t3_thread_wait").len() >= 2);
            std::fs::write(dir.join("output.tmp"), r#"{"ok":true}"#).unwrap();
            std::fs::rename(dir.join("output.tmp"), dir.join("output.json")).unwrap();
        }
    });
    let run = home.run(&["run", "t3", "--name", "c", "--output-schema", &any_schema(&home), "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    submit.join().unwrap();
    let events = home.events("c");
    let output = events.iter().find(|e| e["type"] == "turn.output").unwrap();
    assert_eq!(output["output"], serde_json::json!({"ok": true}), "{events:?}");
    assert_eq!(events.last().unwrap()["stop_reason"], "end_turn", "{events:?}");
}

/// HARN-423: a result the agent submitted once the thread went on by itself is accepted for the run before, and was lost.
#[cfg(unix)]
#[test]
fn a_t3_turn_reports_the_result_accepted_for_any_of_its_runs_and_none_of_an_earlier_turn() {
    // Turn 1 is run r2; turn 2 starts as r3 and goes on as r4.
    let cases = [
        (r#"{"r2":1,"r3":3}"#, false, Some(3)),
        (r#"{"r2":1,"r3":3}"#, true, Some(3)),
        (r#"{"r2":1,"r3":3,"r4":4}"#, false, Some(4)),
        (r#"{"r2":1}"#, false, None),
        (r#"{"r2":1}"#, true, None),
    ];
    let check = |outputs: &str, times_out: bool, wanted: Option<u64>| {
        let home = home(&[]);
        let dir = fake_t3(&home);
        std::fs::write(dir.join("outputs.json"), outputs).unwrap();
        if times_out {
            std::fs::write(dir.join("wait-times-out"), "").unwrap();
        }
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Started."}]"#);
        succeeds(&home, &["run", "t3", "--name", "o", "--output-schema", &any_schema(&home), "Start"]);
        let results = |turn: u64| -> Vec<Value> {
            home.events("o").iter().filter(|e| e["type"] == "turn.output" && e["turn"] == turn).map(|e| e["output"].clone()).collect()
        };
        assert_eq!(results(1), [1], "{outputs}");

        let thread = |file: &str, status: &str, active: Value, latest: &str, tasks: Value| {
            let thread = serde_json::json!({"threadId": "t1", "link": "https://t3/t1", "status": status, "activeRunId": active, "latestRunId": latest,
                "pendingRequestCount": 0, "blockedOnThreadWait": false, "pendingBackgroundTasks": tasks});
            let messages = serde_json::json!([{"role": "assistant", "runId": latest, "text": format!("Reply of {latest}.")}]);
            put_json(&dir, file, &serde_json::json!({"thread": thread, "messages": messages}).to_string());
        };
        thread("after-send.json", "waiting", Value::Null, "r3", serde_json::json!([{"taskId": "b1"}]));
        succeeds(&home, &["send", "o", "Build it"]);
        until("reply of r3", || home.events("o").iter().any(|e| e["type"] == "message.delta" && e["text"].as_str().unwrap().contains("r3")));
        thread("show.json", "completed", Value::Null, "r4", serde_json::json!([]));
        until("end of turn 2", || home.events("o").iter().any(|e| e["type"] == "turn.finished" && e["turn"] == 2));

        assert_eq!(results(2), wanted.map(Value::from).into_iter().collect::<Vec<_>>(), "{outputs} {times_out}: {}", home.logs());
        let missing = notices(&home, "o").iter().filter(|text| text.contains("submitted no result")).count();
        assert_eq!(missing, usize::from(wanted.is_none()), "{outputs} {times_out}: {}", home.logs());
        // The turn's last run first, with the long wait; the run before only when that one has none, briefly.
        let waits: Vec<(Value, bool)> =
            mcp_calls(&dir, "t3_thread_wait")[1..].iter().map(|wait| (wait["runId"].clone(), wait["timeoutMs"].as_u64().unwrap() <= 1000)).collect();
        let asked: &[(Value, bool)] = &[("r4".into(), false), ("r3".into(), true)];
        assert_eq!(waits, asked[..if wanted == Some(4) { 1 } else { 2 }], "{outputs} {times_out}");
    };
    std::thread::scope(|scope| {
        for (outputs, times_out, wanted) in cases {
            scope.spawn(move || check(outputs, times_out, wanted));
        }
    });
}

/// The path of an output schema that takes any object.
#[cfg(unix)]
fn any_schema(home: &Home) -> String {
    let schema = home.dir.path().join("schema.json");
    std::fs::write(&schema, r#"{"type":"object"}"#).unwrap();
    schema.display().to_string()
}

#[cfg(unix)]
fn until(what: &str, done: impl Fn() -> bool) {
    until_within(Duration::from_secs(30), what, done);
}

#[cfg(unix)]
fn until_within(limit: Duration, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Session `name` hangs in its first turn: `cancel` ends the turn, or `close` the session, within a few seconds.
#[cfg(unix)]
fn stops_soon(home: &Home, name: &str, command: &str) {
    let asked = Instant::now();
    succeeds(home, &[command, name]);
    let end = home.wait_for(name, "turn.finished");
    assert_eq!(end["stop_reason"], "cancelled", "{end}");
    if command == "close" {
        home.wait_for(name, "session.ended");
    }
    assert!(asked.elapsed() < Duration::from_secs(10), "{command} took {:?}\n{}", asked.elapsed(), home.logs());
    let ends = home.events(name).iter().filter(|e| e["type"] == "turn.finished" || e["type"] == "turn.failed").count();
    assert_eq!(ends, 1, "{}", home.logs());
}

/// HARN-156: the turn didn't read its commands during a call to T3 Code.
#[cfg(unix)]
#[test]
fn cancel_and_close_end_a_t3_turn_that_waits_for_its_output_schema_result() {
    for command in ["cancel", "close"] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        std::fs::write(dir.join("wait-hangs"), "").unwrap();
        succeeds(&home, &["run", "t3", "--name", "o", "--no-wait", "--output-schema", &any_schema(&home), "Fix it"]);
        until("wait for the result", || !mcp_calls(&dir, "t3_thread_wait").is_empty());
        stops_soon(&home, "o", command);
        if command == "cancel" {
            // The session goes on: the next turn runs and gets its result.
            std::fs::remove_file(dir.join("wait-hangs")).unwrap();
            std::fs::write(dir.join("output.json"), r#"{"ok":true}"#).unwrap();
            succeeds(&home, &["send", "o", "--wait", "Again"]);
            assert!(home.events("o").iter().any(|e| e["type"] == "turn.output" && e["turn"] == 2), "{}", home.logs());
        }
    }
}

/// HARN-174: a T3 Code restart during the wait for the result ended the turn without it; HARN-291: so did one on the
/// same port, where T3 Code no longer knows the MCP session.
#[cfg(unix)]
#[test]
fn a_t3_turn_that_waits_for_its_output_schema_result_asks_again_after_t3_code_restarted() {
    for same_port in [false, true] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        std::fs::write(dir.join("wait-hangs"), "").unwrap();
        succeeds(&home, &["run", "t3", "--name", "o", "--no-wait", "--output-schema", &any_schema(&home), "Fix it"]);
        until("wait for the result", || !mcp_calls(&dir, "t3_thread_wait").is_empty());
        std::fs::remove_file(dir.join("wait-hangs")).unwrap();
        std::fs::write(dir.join("output.json"), r#"{"ok":true}"#).unwrap();
        if same_port {
            restart_fake_t3_server(&dir);
        } else {
            move_fake_t3_server(&home, &dir);
        }
        home.wait_for("o", "turn.finished");
        let events = home.events("o");
        let output = events.iter().find(|e| e["type"] == "turn.output").unwrap_or_else(|| panic!("same port {same_port}, no output: {events:?}"));
        assert_eq!(output["output"], serde_json::json!({"ok": true}));
        let notices = notices(&home, "o");
        assert_eq!(notices.iter().filter(|text| text.contains("trying again for up to 10 minutes")).count(), 1, "{notices:?}");
    }
}

/// HARN-174: a refusal ends the wait at once; a linked environment that doesn't answer (`orchestration_error`) is asked
/// again.
#[cfg(unix)]
#[test]
fn a_t3_turn_asks_again_for_its_output_schema_result_only_when_t3_code_did_not_refuse() {
    for (environment, refused, waits) in
        [(None, "capability_denied", 1), (Some("dyson"), "capability_denied", 1), (Some("dyson"), "orchestration_error once", 2)]
    {
        let home = home(&[]);
        let dir = fake_t3(&home);
        linked(&dir, "reachable");
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        std::fs::write(dir.join("wait-refused"), refused).unwrap();
        std::fs::write(dir.join("output.json"), r#"{"ok":true}"#).unwrap();
        let schema = any_schema(&home);
        let mut args = vec!["run", "t3", "--name", "o", "--provider", "claudeAgent", "--model", "m", "--output-schema", &schema];
        args.extend(environment.iter().flat_map(|name| ["--environment", name]));
        args.push("Fix it");
        succeeds(&home, &args);
        let case = format!("{environment:?} {refused}: {:?}", home.events("o"));
        assert_eq!(mcp_calls(&dir, "t3_thread_wait").len(), waits, "{case}");
        assert_eq!(home.events("o").iter().any(|e| e["type"] == "turn.output"), waits == 2, "{case}");
        assert!(notices(&home, "o").iter().any(|text| text.contains("Refused with ")), "{case}");
    }
}

/// HARN-162: a finished run's unread activity is read to its end, which can take many reads; what a cancel or a close
/// leaves unread was dropped without a word.
#[cfg(unix)]
#[test]
fn cancel_and_close_end_a_t3_turn_that_reads_its_finished_runs_activity_and_say_that_items_are_missing() {
    // Pages of one item. The first poll reads one page, the second ten, of which the first is the last item read again; the
    // reads after those are the finished run's rest.
    // It hangs in the rest's first batch of ten, or in the first poll's pages back from the newest item.
    for (command, first, hangs_after, shown) in [("cancel", 1, 16, 10), ("close", 1, 16, 10), ("cancel", 50, 5, 0), ("close", 50, 5, 0)] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        std::fs::write(dir.join("activity-page"), "1").unwrap();
        std::fs::write(dir.join("activity.json"), Value::from(commands(0, first)).to_string()).unwrap();
        std::fs::write(dir.join("activity-more.json"), Value::from(commands(first, 200)).to_string()).unwrap();
        std::fs::write(dir.join("settle-after-read"), "").unwrap();
        std::fs::write(dir.join("read-hangs-after"), hangs_after.to_string()).unwrap();
        succeeds(&home, &["run", "t3", "--name", "u", "--no-wait", "Fix it"]);
        until("the read that hangs", || mcp_calls(&dir, "t3_thread_read").iter().filter(|read| read["view"] == "activity").count() > hangs_after);
        stops_soon(&home, "u", command);
        let events = home.events("u");
        assert_eq!(tool_ids(&events, "tool.started"), (0..shown).map(|n| format!("c{n}")).collect::<Vec<_>>());
        let missing =
            |e: &Value| e["type"] == "notice" && e["turn"] == 1 && e["text"].as_str().unwrap().contains("tool calls, thoughts and replies are not shown");
        assert_eq!(events.iter().filter(|e| missing(e)).count(), 1, "{command}: {events:?}");
        let end = events.iter().position(|e| e["type"] == "turn.finished").unwrap();
        assert!(events.iter().position(missing).unwrap() < end, "{command}: {events:?}");
    }
}

#[cfg(unix)]
#[test]
fn cancel_and_close_end_a_t3_turn_whose_thread_show_hangs() {
    for command in ["cancel", "close"] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "running", "\"r2\"", 0, "[]");
        std::fs::write(dir.join("read-refused"), "capability_denied").unwrap();
        std::fs::write(dir.join("show-hangs"), "").unwrap();
        succeeds(&home, &["run", "t3", "--name", "h", "--no-wait", "Fix it"]);
        until("thread show", || count_calls(&dir, "thread show") > 0);
        stops_soon(&home, "h", command);
    }
}

/// A resumed session reads its thread's link before it takes commands, and its turn first waits for the previous run.
#[cfg(unix)]
#[test]
fn cancel_and_close_reach_a_resumed_t3_session_whose_thread_show_hangs() {
    for command in ["cancel", "close"] {
        let home = home(&[]);
        let dir = owner_died_mid_turn(&home, "k");
        std::fs::write(dir.join("read-refused"), "capability_denied").unwrap();
        std::fs::write(dir.join("show-hangs"), "").unwrap();
        succeeds(&home, &["send", "k", "Continue"]);
        until("thread show", || count_calls(&dir, "thread show") > 0);
        let asked = Instant::now();
        succeeds(&home, &[command, "k"]);
        until("cancelled turn", || home.events("k").iter().any(|e| e["turn"] == 3 && e["stop_reason"] == "cancelled"));
        assert!(asked.elapsed() < Duration::from_secs(12), "{command} took {:?}\n{}", asked.elapsed(), home.logs());
        assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);
    }
}

#[cfg(unix)]
#[test]
fn a_t3_turn_goes_on_after_a_hung_thread_show_reaches_its_time_limit() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    std::fs::write(dir.join("read-refused"), "capability_denied").unwrap();
    std::fs::write(dir.join("show-hangs"), "").unwrap();
    let args = ["run", "t3", "--name", "l", "Fix it"];
    let mut run = home.cmd(&args);
    run.env("HARNESSMUX_TEST_T3_LIMIT", "1").stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let run = run.spawn().unwrap();
    let notice = "didn't end within 1 seconds";
    until("notice of the time limit", || home.events("l").iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains(notice)));
    std::fs::remove_file(dir.join("show-hangs")).unwrap();
    let run = home.finish(run, &args);
    assert!(run.status.success(), "{}", text(&run));
    assert!(String::from_utf8_lossy(&run.stdout).contains("Done."), "{}", text(&run));
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_run_submitted_no_result_says_so() {
    // T3 Code ends the wait with no output, or times it out when no continuation runs (HARN-101): neither waits on.
    for (times_out, said) in [(false, "also after T3 Code asked again"), (true, "started no run that asks again")] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        if times_out {
            std::fs::write(dir.join("wait-times-out"), "").unwrap();
        }
        let schema = home.dir.path().join("schema.json");
        std::fs::write(&schema, r#"{"type":"object"}"#).unwrap();
        let started = Instant::now();
        let run = home.run(&["run", "t3", "--name", "n", "--output-schema", schema.to_str().unwrap(), "Fix it"]);
        assert!(run.status.success(), "{}", text(&run));
        assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
        let events = home.events("n");
        let notice = events.iter().find(|e| e["type"] == "notice").unwrap();
        assert!(notice["text"].as_str().unwrap().contains(said), "{notice}");
        assert!(!events.iter().any(|e| e["type"] == "turn.output"), "{events:?}");
        assert_eq!(events.iter().find(|e| e["type"] == "turn.finished").unwrap()["stop_reason"], "end_turn");
    }
}

#[test]
fn a_claude_turn_with_an_output_schema_reports_what_its_structured_output_tool_handed_in() {
    let home = home(&[("claude", "claude-output-schema.jsonl", CLAUDE), ("codex", "codex-two-turns.jsonl", CODEX)]);
    let schema = home.dir.path().join("schema.json");
    std::fs::write(&schema, r#"{"type":"object","properties":{"word":{"type":"string"},"n":{"type":"integer"}},"required":["word","n"]}"#).unwrap();
    let schema = schema.to_str().unwrap();
    let run = home.run(&["run", "claude", "--name", "s1", "--output-schema", schema, "Reply with the word pong and the number 7."]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("s1");
    let kinds: Vec<&str> = events.iter().filter(|e| e["turn"] == 1).filter_map(|e| e["type"].as_str()).filter(|kind| *kind != "usage").collect();
    assert_eq!(kinds, ["turn.started", "tool.started", "tool.updated", "tool.updated", "tool.finished", "turn.output", "turn.finished"], "{events:?}");
    let output = events.iter().find(|e| e["type"] == "turn.output").unwrap();
    assert_eq!(output["output"], serde_json::json!({"word": "pong", "n": 7}), "the last input of the completed call");

    let refused = home.run(&["run", "codex", "--name", "x1", "--output-schema", schema, "Reply"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("agent codex can't return a result for --output-schema"), "{}", text(&refused));
    assert!(!home.run(&["status", "x1"]).status.success(), "no session record is left");
}

#[test]
fn run_refuses_an_output_schema_that_is_no_json_object() {
    let home = home(&[("claude", "claude-output-schema.jsonl", CLAUDE)]);
    let schema = home.dir.path().join("schema.json");
    let schema_arg = schema.to_str().unwrap();
    for (json, holds) in [("5", "a number"), ("[]", "an array"), ("null", "null"), (r#""x""#, "a string"), ("true", "a boolean")] {
        std::fs::write(&schema, json).unwrap();
        let refused = home.run(&["run", "claude", "--name", "s1", "--output-schema", schema_arg, "Reply"]);
        assert_eq!(refused.status.code(), Some(64), "{json}: {}", text(&refused));
        let said = format!("--output-schema {schema_arg}: output schema holds {holds}, not a JSON object");
        assert!(String::from_utf8_lossy(&refused.stderr).contains(&said), "{json}: {}", text(&refused));
        assert!(!home.run(&["status", "s1"]).status.success(), "{json}: no session record is left");
    }
}

/// HARN-280
#[test]
fn run_names_the_mcp_file_it_refuses() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let mcp = home.dir.path().join("mcp.json");
    let mcp_arg = mcp.to_str().unwrap();
    for (json, why) in [
        ("{bad", "key must be a string at line 1 column 2"),
        ("[]", "expected {\"mcpServers\""),
        (r#"{"mcpServers":{"good":{"command":"x"},"wrong":{"cmd":"x"}}}"#, "server wrong: it has neither a `command` nor a `url`"),
        (r#"{"mcpServers":{"web":{"url":"https://e.test","headers":{"A":"${HM_NOT_SET}"}}}}"#, "server web: the environment variable HM_NOT_SET isn't set"),
    ] {
        std::fs::write(&mcp, json).unwrap();
        let refused = home.run(&["run", "claude", "--name", "s1", "--mcp", mcp_arg, "Reply"]);
        assert_eq!(refused.status.code(), Some(64), "{json}: {}", text(&refused));
        let said = format!("--mcp {mcp_arg}: {why}");
        assert!(String::from_utf8_lossy(&refused.stderr).contains(&said), "{json}: {}", text(&refused));
        assert!(!home.run(&["status", "s1"]).status.success(), "{json}: no session record is left");
    }
}

/// HARN-298: the agent got `${VAR}` as text, and a key harnessmux doesn't know was dropped without a word.
#[test]
fn run_fills_in_the_variables_of_an_mcp_file_and_names_the_keys_it_ignores() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let mcp = home.dir.path().join("mcp.json");
    std::fs::write(
        &mcp,
        r#"{"mcpServers":{
            "a":{"command":"${HM_BIN}/x","args":["${HM_UNSET:-dflt}","$HM_BIN"],"env":{"K":"${HM_TOKEN}"},"cwd":"/tmp","envv":{"typo":"1"}},
            "b":{"type":"http","url":"${HM_UNSET:-https://e.test}/mcp","headers":{"Authorization":"Bearer ${HM_TOKEN}"},"timeout":5000},
            "c":{"type":"sse","url":"https://${HM_HOST}/sse"}}}"#,
    )
    .unwrap();
    let mcp = mcp.to_str().unwrap();
    let wire = home.dir.path().join("wire.jsonl");
    let prompt = "Reply with exactly the word: pong";
    let mut args = vec!["run", "claude", "--name", "s1", "--model", "haiku", "--effort", "low", "--mcp", mcp, "--env", "HM_HOST=given.test"];
    args.extend(["--record", wire.to_str().unwrap(), prompt]);
    let mut command = home.cmd(&args);
    command.env("HM_BIN", "/opt/bin").env("HM_TOKEN", "sekret").env("HM_HOST", "inherited.test").env_remove("HM_UNSET");
    let child = command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    let run = home.finish(child, &args);
    assert!(run.status.success(), "{}", text(&run));
    let sent: Vec<Value> = std::fs::read_to_string(&wire).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let new = sent.iter().find(|e| e["to"] == "agent" && e["msg"]["method"] == "session/new").unwrap();
    assert_eq!(
        new["msg"]["params"]["mcpServers"],
        serde_json::json!([
            {"name": "a", "command": "/opt/bin/x", "args": ["dflt", "$HM_BIN"], "env": [{"name": "K", "value": "sekret"}]},
            {"type": "http", "name": "b", "url": "https://e.test/mcp", "headers": [{"name": "Authorization", "value": "Bearer sekret"}]},
            {"type": "sse", "name": "c", "url": "https://given.test/sse", "headers": []}
        ])
    );
    let record = std::fs::read_to_string(home.dir.path().join("state/sessions/s1.json")).unwrap();
    assert!(record.contains("Bearer sekret"), "a resume from another environment uses the same values: {record}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(wire.metadata().unwrap().permissions().mode() & 0o777, 0o600, "the recording holds the token");
    }
    let said = format!("note: --mcp {mcp}: ignored keys: cwd, envv of server a; timeout of server b\n");
    assert!(String::from_utf8_lossy(&run.stderr).contains(&said), "{}", text(&run));
}

#[test]
fn a_result_for_the_output_schema_finishes_the_turn_whatever_the_reply_says() {
    // The recorded turn with a last message that alone would fail it, also after tools ran.
    let chunk = r#"{"to":"client","msg":{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"b03af464-f7dd-4ed8-b42c-c14f724f072d","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Flex capacity unavailable."}}}}}"#;
    let recorded = recording("claude-output-schema.jsonl");
    let (before, end) = recorded.trim_end().rsplit_once('\n').unwrap();
    let dir = tempfile::tempdir().unwrap();
    let changed = dir.path().join("reply.jsonl");
    std::fs::write(&changed, format!("{before}\n{chunk}\n{end}\n")).unwrap();
    let home = home(&[("claude", changed.to_str().unwrap(), CLAUDE)]);
    let schema = home.dir.path().join("schema.json");
    std::fs::write(&schema, r#"{"type":"object"}"#).unwrap();
    let run = home.run(&["run", "claude", "--name", "s1", "--output-schema", schema.to_str().unwrap(), "Reply with the word pong and the number 7."]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("s1");
    assert_eq!(events.iter().find(|e| e["type"] == "message").unwrap()["text"], "Flex capacity unavailable.");
    assert_eq!(events.iter().find(|e| e["type"] == "turn.output").unwrap()["output"], serde_json::json!({"word": "pong", "n": 7}));
    assert!(events.iter().any(|e| e["type"] == "turn.finished"), "{events:?}");
}

#[test]
fn a_claude_turn_that_handed_in_no_result_for_its_output_schema_says_so() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let schema = home.dir.path().join("schema.json");
    std::fs::write(&schema, r#"{"type":"object"}"#).unwrap();
    let run = home.run(&[
        "run",
        "claude",
        "--name",
        "n1",
        "--model",
        "haiku",
        "--effort",
        "low",
        "--output-schema",
        schema.to_str().unwrap(),
        "Reply with exactly the word: pong",
    ]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("n1");
    let notice = events.iter().find(|e| e["type"] == "notice").unwrap();
    assert_eq!(notice["text"], "claude handed in no result for the output schema this turn", "{notice}");
    assert!(!events.iter().any(|e| e["type"] == "turn.output"), "{events:?}");
    assert_eq!(events.iter().find(|e| e["type"] == "turn.finished").unwrap()["stop_reason"], "end_turn");
}

#[cfg(unix)]
#[test]
fn a_failed_t3_run_ends_the_turn_with_the_error_from_the_threads_activity() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    show(&dir, "failed", "null", 0, "[]");
    // T3 Code keeps a run's error as an `error` item of the thread's activity; `t3 thread show` has none. The run
    // worked before it hit the limit, so its error is past the oldest 20 items.
    let mut items = vec![serde_json::json!({"type": "error", "runId": "r1", "title": "Old", "text": "an earlier run's error"})];
    items.extend((0..25).map(|n| serde_json::json!({"type": "command_execution", "runId": "r2", "text": format!("$ step {n}")})));
    items.push(serde_json::json!({"type": "error", "runId": "r2", "status": "failed", "title": "Provider error", "text": "Claude API rate limit reached. Try again later."}));
    std::fs::write(dir.join("activity.json"), serde_json::Value::from(items).to_string()).unwrap();
    let run = home.run(&["run", "t3", "--name", "w", "--cwd", worktree.to_str().unwrap(), "Fix it"]);
    assert!(!run.status.success(), "{}", text(&run));
    let events = home.events("w");
    let failed = events.iter().find(|e| e["type"] == "turn.failed").unwrap();
    let error = failed["error"].as_str().unwrap();
    assert!(error.contains("status 'failed': Provider error: Claude API rate limit reached. Try again later. (https://t3/t1)"), "{failed}");
    assert!(!error.contains("earlier run"), "{failed}");
    assert_eq!((&failed["kind"], &failed["retryable"]), (&"rate_limited".into(), &true.into()), "{failed}");
    assert!(mcp_calls(&dir, "t3_thread_read").iter().any(|read| read["view"] == "activity"));
}

#[cfg(unix)]
#[test]
fn a_revoked_or_expired_t3_credential_signs_in_again() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let wt = worktree.to_str().unwrap();
    let run = home.run(&["run", "t3", "--name", "r", "--cwd", wt, "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    assert_eq!(count_calls(&dir, "oauth token"), 1);

    std::fs::write(dir.join("revoke"), "").unwrap();
    let revoked = home.run(&["send", "r", "--wait", "Go on"]);
    assert!(revoked.status.success(), "{}", text(&revoked));
    assert_eq!(count_calls(&dir, "oauth token"), 2);

    let path = home.dir.path().join("state/t3-credential.json");
    let mut credential: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    credential["expires_at"] = Value::from(1);
    std::fs::write(&path, credential.to_string()).unwrap();
    // A running session keeps its token; a new one reads the expired credential.
    let expired = home.run(&["run", "t3", "--name", "e", "--cwd", wt, "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(expired.status.success(), "{}", text(&expired));
    assert_eq!(count_calls(&dir, "oauth token"), 3);
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);
}

#[cfg(unix)]
#[test]
fn an_open_t3_session_sends_to_the_server_after_it_moved_to_another_port() {
    let (home, dir) = home_with_t3_session("m", "300");
    let subscribed = count_calls_starting(&dir, "events thread.");
    move_fake_t3_server(&home, &dir);

    let sent = home.run(&["send", "m", "--wait", "Again"]);
    assert!(sent.status.success(), "{}", text(&sent));
    let sends = mcp_calls(&dir, "t3_thread_send");
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0]["message"], "Again");
    // The same owner sent it, with its milestones from the new server.
    assert!(!home.events("m").iter().any(|e| e["type"] == "session.ended"), "{:?}", home.events("m"));
    assert_eq!(count_calls_starting(&dir, "events thread.") - subscribed, 2);
    assert_eq!(notices(&home, "m"), Vec::<String>::new());
}

/// Session `g`, on the linked `environment` if any, whose second turn runs as r2.
#[cfg(unix)]
fn home_with_running_t3_turn(environment: Option<&str>) -> (Home, PathBuf) {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "reachable");
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    let mut args = vec!["run", "t3", "--name", "g", "--provider", "claudeAgent", "--model", "m"];
    args.extend(environment.iter().flat_map(|name| ["--environment", name]));
    args.push("Start");
    succeeds(&home, &args);
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    succeeds(&home, &["send", "g", "Go on"]);
    wait_for_text(&home, "g", "message.delta", "Working.");
    (home, dir)
}

#[cfg(unix)]
#[test]
fn a_running_t3_turn_follows_its_run_after_the_server_moved_to_another_port() {
    for environment in [Some("dyson"), None] {
        let (home, dir) = home_with_running_t3_turn(environment);

        move_fake_t3_server(&home, &dir);
        let reads = mcp_calls(&dir, "t3_thread_read").len();
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        wait_for_text(&home, "g", "message", "Done.");
        // Read from the new server, not only with T3's CLI.
        assert!(mcp_calls(&dir, "t3_thread_read").len() > reads, "{environment:?}: {:?}", home.events("g"));
        assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1, "{environment:?}");
    }
}

#[cfg(unix)]
#[test]
fn an_open_t3_session_sends_once_after_the_server_restarted_on_the_same_port() {
    let (home, dir) = home_with_t3_session("m", "300");
    restart_fake_t3_server(&dir);

    let sent = home.run(&["send", "m", "--wait", "Again"]);
    assert!(sent.status.success(), "{}", text(&sent));
    let sends = mcp_calls(&dir, "t3_thread_send");
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0]["message"], "Again");
    // The same owner sent it, with the token it had.
    assert!(!home.events("m").iter().any(|e| e["type"] == "session.ended"), "{:?}", home.events("m"));
    assert_eq!(count_calls(&dir, "oauth token"), 1);
    assert_eq!(notices(&home, "m"), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn a_running_t3_turn_reads_its_activity_after_the_server_restarted_on_the_same_port() {
    for environment in [Some("dyson"), None] {
        let (home, dir) = home_with_running_t3_turn(environment);

        restart_fake_t3_server(&dir);
        // Only the activity has thoughts, not `t3 thread show`.
        let thought = serde_json::json!([{"position": 50, "itemId": "th", "runId": "r2", "type": "reasoning", "status": "completed", "text": "Hm."}]);
        std::fs::write(dir.join("activity.json"), thought.to_string()).unwrap();
        wait_for_text(&home, "g", "thought.delta", "Hm.");
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
        until("end of the turn", || home.events("g").iter().any(|e| e["type"] == "turn.finished" && e["turn"] == 2));
        assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1, "{environment:?}");
        assert_eq!(count_calls(&dir, "oauth token"), 1, "{environment:?}");
    }
}

/// [`home_with_running_t3_turn`], whose server restarts while r2 runs and then shows r2 `cancelled`, until the turn has
/// read that and goes on.
#[cfg(unix)]
fn home_with_t3_run_cancelled_by_a_restart(environment: Option<&str>) -> (Home, PathBuf) {
    let (home, dir) = home_with_running_t3_turn(environment);
    std::fs::write(dir.join("down"), "1000").unwrap();
    restart_fake_t3_server(&dir);
    until("read of the stopped server", || notices(&home, "g").iter().any(|notice| notice.contains("doesn't answer")));
    show_runs(&dir, "cancelled", None, "r2", &[], &[("r2", "Working.")]);
    let from = mcp_calls(&dir, "t3_thread_read").len();
    std::fs::remove_file(dir.join("down")).unwrap();
    until("reads of the cancelled run", || last_end(&home, "g")["turn"] == 2 || mcp_calls(&dir, "t3_thread_read").len() >= from + 3);
    assert_eq!(last_end(&home, "g")["turn"], 1, "{environment:?}: ended early: {:?}", home.events("g"));
    (home, dir)
}

/// HARN-384: the read between the restart and the run that continues r2 ended the turn as failed.
#[cfg(unix)]
#[test]
fn a_t3_turn_whose_run_a_restart_cancelled_ends_with_the_run_that_continues_it() {
    for environment in [Some("dyson"), None] {
        let (home, dir) = home_with_t3_run_cancelled_by_a_restart(environment);
        show_runs(&dir, "running", Some("r3"), "r3", &[], &[("r2", "Working."), ("r3", "Going on.")]);
        wait_for_text(&home, "g", "message.delta", "Going on.");
        show_runs(&dir, "completed", None, "r3", &[], &[("r2", "Working."), ("r3", "Done.")]);
        until("end of the turn", || last_end(&home, "g")["turn"] == 2);
        let events = home.events("g");
        assert_eq!(last_end(&home, "g")["stop_reason"], "end_turn", "{environment:?}: {events:?}");
        assert_eq!(events.iter().rfind(|e| e["type"] == "message").unwrap()["text"], "Done.", "{environment:?}: {events:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_run_a_restart_cancelled_fails_when_no_run_continues_it() {
    let (home, _dir) = home_with_t3_run_cancelled_by_a_restart(None);
    until_within(Duration::from_secs(60), "end of the turn", || last_end(&home, "g")["turn"] == 2);
    let end = last_end(&home, "g");
    assert_eq!(end["type"], "turn.failed", "{end}");
    assert!(end.to_string().contains("run ended with status 'cancelled'"), "{end}");
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_run_is_cancelled_without_a_restart_fails_at_once() {
    for environment in [Some("dyson"), None] {
        let (home, dir) = home_with_running_t3_turn(environment);
        show_runs(&dir, "cancelled", None, "r2", &[], &[("r2", "Working.")]);
        // Less than the wait for a run that continues it.
        until_within(Duration::from_secs(15), "end of the turn", || last_end(&home, "g")["turn"] == 2);
        let end = last_end(&home, "g");
        assert!(end.to_string().contains("run ended with status 'cancelled'"), "{environment:?}: {end}");
    }
}

/// HARN-291: only a 404 to a request that named an MCP session is repeated, and once.
#[cfg(unix)]
#[test]
fn a_t3_send_is_repeated_once_and_only_when_t3_code_does_not_know_its_mcp_session() {
    for (status, session, sends) in [("404", true, 2), ("404", false, 1), ("503", true, 1)] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        if !session {
            std::fs::write(dir.join("no-session-id"), "").unwrap();
        }
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
        succeeds(&home, &["run", "t3", "--name", "m", "--provider", "claudeAgent", "--model", "m", "Start"]);
        std::fs::write(dir.join("send-status"), status).unwrap();
        let sent = home.run(&["send", "m", "--wait", "Again"]);
        let case = format!("{status}, session {session}: {}", text(&sent));
        assert!(!sent.status.success(), "{case}");
        assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), sends, "{case}");
        let events = home.events("m");
        let failed = events.iter().find(|e| e["type"] == "turn.failed").unwrap_or_else(|| panic!("{case}: {events:?}"));
        assert!(failed.to_string().contains(&format!("answered {status}: no send")), "{case}: {failed}");
    }
}

/// HARN-441: a prompt that never reached T3 Code, as it doesn't run, ended as `other`, not retryable. A runtime file that
/// harnessmux can't use stays so.
#[cfg(unix)]
#[test]
fn a_t3_prompt_that_never_reached_a_stopped_t3_code_is_retryable() {
    // Nothing listens on a port that was just let go of.
    let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let refused = format!(r#"{{"version":1,"origin":"http://{refused}"}}"#);
    let cases = [
        ("no runtime file", None, "transport"),
        ("connection refused", Some(refused.as_str()), "transport"),
        ("not JSON", Some("{"), "other"),
        ("no origin", Some(r#"{"version":1}"#), "other"),
    ];
    for (case, runtime, kind) in cases {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
        let file = dir.join("t3home/userdata/server-runtime.json");
        let running = std::fs::read(&file).unwrap();
        let breaks = || match runtime {
            Some(text) => std::fs::write(&file, text).unwrap(),
            None => std::fs::remove_file(&file).unwrap(),
        };
        let fails = |what: &str, args: &[&str]| {
            let output = home.run(args);
            assert_eq!(output.status.code(), Some(1), "{case}, {what}: {}", text(&output));
            let end = last_end(&home, "d");
            assert_eq!((end["kind"].as_str(), end["retryable"].as_bool()), (Some(kind), Some(kind == "transport")), "{case}, {what}: {end}");
        };
        breaks();
        fails("first prompt", &["run", "t3", "--name", "d", "--provider", "claudeAgent", "--model", "m", "Start"]);
        assert!(mcp_calls(&dir, "t3_thread_launch").is_empty(), "{case}");
        std::fs::write(&file, &running).unwrap();
        succeeds(&home, &["send", "d", "--wait", "Start"]);
        // A new owner has no connection yet.
        home.kill_owner("d");
        breaks();
        fails("later prompt", &["send", "d", "--wait", "Again"]);
        assert!(!sent_runs(&dir).contains(&"Again".to_string()), "{case}");
    }
}

/// The prompts the fake T3 Code server ran after a `t3_thread_send`.
#[cfg(unix)]
fn sent_runs(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("runs")).unwrap_or_default().lines().map(str::to_string).collect()
}

/// HARN-330: the turn failed though the prompt ran, so a caller's retry ran it twice.
#[cfg(unix)]
#[test]
fn a_t3_turn_whose_send_got_no_answer_ends_with_the_reply_of_the_run_it_started() {
    let (home, dir) = home_with_t3_session("l", "60");
    sent_run_answers(&dir, "Lost and found.");
    std::fs::write(dir.join("send-lost"), "1").unwrap();
    let sent = home.run(&["send", "l", "--wait", "Second prompt"]);
    assert!(sent.status.success(), "{}", text(&sent));
    assert!(String::from_utf8_lossy(&sent.stdout).contains("Lost and found."), "{}", text(&sent));
    let sends = mcp_calls(&dir, "t3_thread_send");
    assert_eq!(sends.len(), 2, "{sends:?}");
    assert_eq!(sends[0], sends[1]);
    assert_eq!(sent_runs(&dir), ["Second prompt"]);
}

/// The thread while the run r3 of a prompt whose send answers were lost goes on.
#[cfg(unix)]
const LOST_RUN: &str = r#"{"thread":{"threadId":"t1","link":"https://t3/t1","status":"running","activeRunId":"r3","latestRunId":"r3","pendingRequestCount":0},
    "messages":[{"role":"assistant","runId":"r3","text":"Lost answer."}]}"#;

/// Session `l`, whose "Second prompt" runs as r3 though T3 Code's `lost` answers to its send didn't arrive.
#[cfg(unix)]
fn home_with_unconfirmed_t3_send(lost: &str, revokes: bool) -> (Home, PathBuf) {
    let (home, dir) = home_with_t3_session("l", "60");
    put_json(&dir, "after-send.json", LOST_RUN);
    std::fs::write(dir.join("send-lost"), lost).unwrap();
    if revokes {
        std::fs::write(dir.join("lost-send-revokes"), "").unwrap();
    }
    let unknown = home.run(&["send", "l", "--wait", "Second prompt"]);
    assert_eq!(unknown.status.code(), Some(1), "{}", text(&unknown));
    assert_eq!(sent_runs(&dir), ["Second prompt"]);
    (home, dir)
}

/// Runs `send`, which starts a turn of session `l`, until that turn waits for the thread's run; it hasn't sent its prompt.
#[cfg(unix)]
fn waits_for_the_lost_run(home: &Home, dir: &Path, case: &str, send: &[&str]) -> std::process::Child {
    let waits = || {
        home.events("l").iter().filter(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("waits for the T3 Code thread's run to end")).count()
    };
    let before = waits();
    let sent = home.cmd(send).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    until(&format!("{case}: the wait for the lost run"), || waits() > before);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(sent_runs(dir), ["Second prompt"], "{case}");
    sent
}

/// The next prompt to session `l` waits until the lost run ends, then runs once and gets its own answer.
#[cfg(unix)]
fn the_next_prompt_waits_for_the_lost_run(home: &Home, dir: &Path, case: &str) {
    let next = waits_for_the_lost_run(home, dir, case, &["send", "l", "--wait", "Next prompt"]);
    let answered = r#"{"thread":{"threadId":"t1","link":"https://t3/t1","status":"completed","activeRunId":null,"latestRunId":"r4","pendingRequestCount":0},
        "messages":[{"role":"assistant","runId":"r3","text":"Lost answer."},{"role":"assistant","runId":"r4","text":"Next answer."}]}"#;
    put_json(dir, "after-send.json", answered);
    put_json(dir, "show.json", &LOST_RUN.replace("\"running\"", "\"completed\"").replace("\"activeRunId\":\"r3\"", "\"activeRunId\":null"));
    let next = next.wait_with_output().unwrap();
    assert!(next.status.success(), "{case}: {}", text(&next));
    let reply = String::from_utf8_lossy(&next.stdout);
    assert!(reply.contains("Next answer.") && !reply.contains("Lost answer."), "{case}: {}", text(&next));
    assert_eq!(sent_runs(dir), ["Second prompt", "Next prompt"], "{case}");
    assert!(home.record("l").get("agent_run_open").is_none(), "{case}: {}", home.record("l"));
}

/// HARN-330: when the repeated send doesn't tell either, the turn says the prompt may be running, and the next prompt
/// waits for that run. A refused sign-in isn't renewed for the repeat: under a new one T3 Code would run the prompt again.
#[cfg(unix)]
#[test]
fn a_t3_turn_that_cant_learn_whether_its_send_ran_says_so_and_the_next_prompt_gets_its_own_answer() {
    for (case, lost, sends) in [("no answer twice", "2", 2), ("sign-in revoked", "1", 1)] {
        let (home, dir) = home_with_unconfirmed_t3_send(lost, case == "sign-in revoked");
        let events = home.events("l");
        let failed = events.iter().find(|e| e["type"] == "turn.failed").unwrap_or_else(|| panic!("{case}: {events:?}"));
        let error = failed["error"].as_str().unwrap();
        assert!(error.contains("the prompt may be running") && error.contains("https://t3/t1"), "{case}: {error}");
        assert_ne!(failed["retryable"], true, "{case}: {failed}");
        assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), sends, "{case}");
        the_next_prompt_waits_for_the_lost_run(&home, &dir, case);
    }
}

/// HARN-338: a new owner didn't know of the unconfirmed prompt, and cancelling the wait for its run ended the wait for
/// good; the next prompt reached the thread while that run went on.
#[cfg(unix)]
#[test]
fn a_t3_prompt_waits_for_an_unconfirmed_one_after_owner_restarts_and_cancelled_waits() {
    for steps in [&["restart"][..], &["cancel"], &["cancel", "restart"], &["restart", "cancel", "restart"]] {
        let case = steps.join(", ");
        let (home, dir) = home_with_unconfirmed_t3_send("2", false);
        for step in steps {
            if *step == "restart" {
                home.kill_owner("l");
                continue;
            }
            let waiting = waits_for_the_lost_run(&home, &dir, &case, &["send", "l", "--wait", "Cancelled prompt"]);
            succeeds(&home, &["cancel", "l"]);
            waiting.wait_with_output().unwrap();
            assert_eq!(home.events("l").last().unwrap()["stop_reason"], "cancelled", "{case}");
        }
        the_next_prompt_waits_for_the_lost_run(&home, &dir, &case);
    }
}

/// HARN-338: the owner dies while a prompt waits for the unconfirmed one's run. That prompt was never sent, so a resume
/// with `--follow` doesn't answer it with that run's reply, and the next prompt waits again.
#[cfg(unix)]
#[test]
fn a_t3_prompt_waits_for_an_unconfirmed_one_after_the_owner_died_during_that_wait() {
    for resume in [&["resume", "l"][..], &["resume", "l", "--follow"]] {
        let case = resume.join(" ");
        let (home, dir) = home_with_unconfirmed_t3_send("2", false);
        let mut waiting = waits_for_the_lost_run(&home, &dir, &case, &["send", "l", "--wait", "Unsent prompt"]);
        home.kill_owner("l");
        let _ = waiting.kill();
        waiting.wait().unwrap();
        succeeds(&home, resume);
        // The resume took the turn off the record; this owner stops too.
        home.kill_owner("l");
        the_next_prompt_waits_for_the_lost_run(&home, &dir, &case);
    }
}

/// HARN-338: an owner resumed with `--follow` that stops before its first prompt gives up the turn it kept open, not
/// the wait for its run.
#[cfg(unix)]
#[test]
fn a_t3_prompt_waits_for_the_interrupted_run_after_a_following_owner_went_idle() {
    let home = home(&[]);
    let dir = owner_died_mid_turn(&home, "k");
    succeeds(&home, &["serve", "k", "--follow", "--idle-ttl", "1"]);
    succeeds(&home, &["send", "k", "Continue"]);
    wait_for_text(&home, "k", "notice", "waits for the T3 Code thread's run to end");
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);
}

/// HARN-330: a resumed session that can't read its thread takes the link from its event log.
#[cfg(unix)]
#[test]
fn a_resumed_t3_session_that_cant_read_its_thread_links_it_when_its_send_gets_no_answer() {
    let (home, dir) = home_with_t3_session("l", "1");
    wait_idle_stop(&home, "l", 1);
    // Neither `t3_thread_read` nor `t3 thread show` reads it.
    std::fs::write(dir.join("gone"), "").unwrap();
    std::fs::write(dir.join("unreadable"), "1").unwrap();
    std::fs::write(dir.join("send-lost"), "2").unwrap();
    let unknown = home.run(&["send", "l", "--wait", "Second prompt"]);
    assert_eq!(unknown.status.code(), Some(1), "{}", text(&unknown));
    let events = home.events("l");
    let resumed = events.iter().find(|e| e["type"] == "session.started" && e["how"] == "resumed").unwrap();
    assert_eq!(resumed["link"], "https://t3/t1", "{events:?}");
    let error = events.iter().find(|e| e["type"] == "turn.failed").unwrap()["error"].as_str().unwrap();
    assert!(error.contains("the prompt may be running") && error.contains("https://t3/t1"), "{error}");
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 2);
    assert_eq!(sent_runs(&dir), ["Second prompt"]);
}

#[cfg(unix)]
#[test]
fn a_t3_send_that_t3_code_refuses_fails_with_its_message_and_isnt_repeated() {
    let (home, dir) = home_with_t3_session("l", "60");
    std::fs::write(dir.join("send-error"), "Thread t1 is archived").unwrap();
    let refused = home.run(&["send", "l", "--wait", "Second prompt"]);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(text(&refused).contains("T3 Code refused t3_thread_send: Thread t1 is archived"), "{}", text(&refused));
    assert!(!text(&refused).contains("may be running"), "{}", text(&refused));
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);
    assert!(sent_runs(&dir).is_empty());
}

/// Waits until `name` has an event of `event_type` with `part` in its text.
#[cfg(unix)]
fn wait_for_text(home: &Home, name: &str, event_type: &str, part: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !home.events(name).iter().any(|e| e["type"] == event_type && e["text"].as_str().unwrap().contains(part)) {
        assert!(Instant::now() < deadline, "no {event_type} with {part}: {:?}", home.events(name));
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn a_t3_session_in_a_worktree_refuses_a_new_worktree() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    let run = home.run(&[
        "run",
        "t3",
        "--name",
        "b",
        "--cwd",
        worktree.to_str().unwrap(),
        "--provider",
        "claudeAgent",
        "--model",
        "m",
        "--worktree",
        "main",
        "Fix it",
    ]);
    assert!(!run.status.success(), "{}", text(&run));
    assert!(text(&run).contains("is already a git worktree of"), "{}", text(&run));
    assert!(mcp_calls(&dir, "t3_thread_launch").is_empty());
}

#[cfg(unix)]
#[test]
fn a_failed_t3_launch_fails_the_turn_and_the_retry_asks_with_the_same_request_id() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let worktree = git_worktree(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let wt = worktree.to_str().unwrap();

    std::fs::write(dir.join("pairing-fail"), "").unwrap();
    let unpaired = home.run(&["run", "t3", "--name", "f", "--cwd", wt, "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(!unpaired.status.success(), "{}", text(&unpaired));
    assert!(text(&unpaired).contains("Could not reach the T3 Code server"), "{}", text(&unpaired));
    assert!(mcp_calls(&dir, "t3_thread_launch").is_empty());
    std::fs::remove_file(dir.join("pairing-fail")).unwrap();

    std::fs::write(dir.join("launch-error"), "Project p1 has no worktree there").unwrap();
    let refused = home.run(&["send", "f", "--wait", "Fix it"]);
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(text(&refused).contains("T3 Code refused t3_thread_launch: Project p1 has no worktree there"), "{}", text(&refused));
    let record: Value = serde_json::from_str(&std::fs::read_to_string(home.dir.path().join("state/sessions/f.json")).unwrap()).unwrap();
    assert!(record.get("agent_session").is_none(), "{record}");
    std::fs::remove_file(dir.join("launch-error")).unwrap();

    let retried = home.run(&["send", "f", "--wait", "Fix it"]);
    assert!(retried.status.success(), "{}", text(&retried));
    let launches = mcp_calls(&dir, "t3_thread_launch");
    assert_eq!(launches.len(), 2, "{launches:?}");
    assert_eq!(launches[0]["clientRequestId"], launches[1]["clientRequestId"]);
}

/// HARN-268: the next prompt was launched under the first one's request id, so T3 Code dropped it and its turn ended with
/// the first prompt's answer.
#[cfg(unix)]
#[test]
fn a_prompt_after_a_lost_t3_launch_answer_is_sent_to_the_thread_that_launch_made() {
    // Without `--title` the thread is titled with the session's name.
    for title in [None, Some("DEV-1 Fix")] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"First answer."}]"#);
        std::fs::write(dir.join("launch-lost"), "").unwrap();
        let mut args = vec!["run", "t3", "--name", "f", "--provider", "claudeAgent", "--model", "m"];
        args.extend(title.iter().flat_map(|title| ["--title", title]));
        args.push("First prompt");
        let lost = home.run(&args);
        assert_eq!(lost.status.code(), Some(1), "{}", text(&lost));
        assert!(text(&lost).contains("its answer is not HTTP"), "{}", text(&lost));
        std::fs::remove_file(dir.join("launch-lost")).unwrap();

        // The list can't be read: the prompt fails and no second thread is started.
        std::fs::write(dir.join("list-fail"), "").unwrap();
        let unknown = home.run(&["send", "f", "--wait", "Unsent prompt"]);
        assert_eq!(unknown.status.code(), Some(1), "{}", text(&unknown));
        assert!(text(&unknown).contains("can't tell whether that turn made a thread"), "{}", text(&unknown));
        std::fs::remove_file(dir.join("list-fail")).unwrap();

        let made = serde_json::json!([{"threadId": "t1", "title": title.unwrap_or("f"), "createdAt": "2999-01-01T00:00:00.000Z"}]);
        std::fs::write(dir.join("list.json"), made.to_string()).unwrap();
        sent_run_answers(&dir, "Second answer.");
        let second = home.run(&["send", "f", "--wait", "Second prompt"]);
        assert!(second.status.success(), "{}", text(&second));
        let reply = String::from_utf8_lossy(&second.stdout);
        assert!(reply.contains("Second answer.") && !reply.contains("First answer."), "{}", text(&second));
        assert_eq!(mcp_calls(&dir, "t3_thread_launch").len(), 1);
        let sends = mcp_calls(&dir, "t3_thread_send");
        assert_eq!(sends.len(), 1, "{sends:?}");
        assert_eq!((&sends[0]["threadId"], &sends[0]["message"]), (&"t1".into(), &"Second prompt".into()));
    }
}

/// HARN-271: when the thread list doesn't show the lost launch's thread, the next prompt was launched again under the
/// same request id, so T3 Code dropped it and its turn ended with the first prompt's answer.
#[cfg(unix)]
#[test]
fn a_prompt_after_a_lost_t3_launch_answer_whose_thread_isnt_listed_is_sent_not_launched() {
    let finished = ("completed", "\"r2\"", r#"[{"role":"assistant","runId":"r2","text":"First answer."}]"#);
    // The launch never reached T3 Code: the repeated one makes a thread without a run.
    let empty = ("idle", "null", "[]");
    for (case, list, (status, latest, messages), restart) in [
        ("not listed", "[]", finished, false),
        ("renamed", r#"[{"threadId":"t1","title":"Renamed","createdAt":"2999-01-01T00:00:00.000Z"}]"#, finished, false),
        ("clock skew", r#"[{"threadId":"t1","title":"f","createdAt":"2000-01-01T00:00:00.000Z"}]"#, finished, false),
        ("owner restarted", "[]", finished, true),
        ("not made", "[]", empty, false),
    ] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        let thread = format!(
            r#"{{"thread":{{"threadId":"t1","link":"https://t3/t1","status":"{status}","activeRunId":null,"latestRunId":{latest},"pendingRequestCount":0}},"messages":{messages}}}"#
        );
        put_json(&dir, "show.json", &thread);
        std::fs::write(dir.join("list.json"), list).unwrap();
        std::fs::write(dir.join("launch-lost"), "").unwrap();
        let lost = home.run(&["run", "t3", "--name", "f", "--provider", "claudeAgent", "--model", "m", "First prompt"]);
        assert_eq!(lost.status.code(), Some(1), "{case}: {}", text(&lost));
        std::fs::remove_file(dir.join("launch-lost")).unwrap();
        if restart {
            // Twice: the first owner's lookup finds nothing, and the next one still knows of the launch.
            for _ in 0..2 {
                home.kill_owner("f");
                succeeds(&home, &["resume", "f"]);
            }
        }

        // T3 Code refuses the repeated launch: the prompt fails, and the next one still knows of the lost launch.
        std::fs::write(dir.join("launch-error"), "The operation could not be completed.").unwrap();
        let refused = home.run(&["send", "f", "--wait", "Unsent prompt"]);
        assert_eq!(refused.status.code(), Some(1), "{case}: {}", text(&refused));
        std::fs::remove_file(dir.join("launch-error")).unwrap();

        sent_run_answers(&dir, "Second answer.");
        let second = home.run(&["send", "f", "--wait", "Second prompt"]);
        assert!(second.status.success(), "{case}: {}", text(&second));
        let reply = String::from_utf8_lossy(&second.stdout);
        assert!(reply.contains("Second answer.") && !reply.contains("First answer."), "{case}: {}", text(&second));
        let launches = mcp_calls(&dir, "t3_thread_launch");
        assert_eq!(launches.len(), 3, "{case}: {launches:?}");
        // One request id, so one thread; only the first launch carries a prompt.
        assert!(launches.iter().all(|launch| launch["clientRequestId"] == launches[0]["clientRequestId"]), "{case}: {launches:?}");
        assert!(launches[1..].iter().all(|launch| launch.get("message").is_none()), "{case}: {launches:?}");
        let sends = mcp_calls(&dir, "t3_thread_send");
        assert_eq!(sends.len(), 1, "{case}: {sends:?}");
        assert_eq!((&sends[0]["threadId"], &sends[0]["message"]), (&"t1".into(), &"Second prompt".into()), "{case}");
        let ended = home.events("f").iter().any(|e| e["text"].as_str().is_some_and(|text| text.contains("previous run ended")));
        assert_eq!(ended, latest != "null", "{case}: {:?}", home.events("f"));
    }
}

/// HARN-288: a launch T3 Code refused made no thread, so after a restart whose lookup finds none the record says
/// so and the next prompt launches one, also when only that prompt's lookup can read the list.
#[cfg(unix)]
#[test]
fn a_prompt_after_a_refused_t3_launch_and_a_restart_launches_the_thread_with_it() {
    for list_fails in [false, true] {
        let home = home(&[]);
        let dir = fake_t3(&home);
        show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Answer."}]"#);
        std::fs::write(dir.join("list.json"), "[]").unwrap();
        std::fs::write(dir.join("launch-error"), "Provider instance is disabled").unwrap();
        let refused = home.run(&["run", "t3", "--name", "f", "--provider", "claudeAgent", "--model", "m", "First prompt"]);
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        std::fs::remove_file(dir.join("launch-error")).unwrap();
        assert!(home.record("f")["agent_session_asked"].is_string(), "{}", home.record("f"));

        home.kill_owner("f");
        if list_fails {
            std::fs::write(dir.join("list-fail"), "").unwrap();
        }
        succeeds(&home, &["resume", "f"]);
        let lookups = if list_fails { 3 } else { 1 };
        let until = Instant::now() + Duration::from_secs(30);
        while mcp_calls(&dir, "t3_thread_list").len() < lookups || home.record("f").get("agent_session_asked").is_some() != list_fails {
            assert!(Instant::now() < until, "{}", home.record("f"));
            std::thread::sleep(Duration::from_millis(50));
        }
        if list_fails {
            std::fs::remove_file(dir.join("list-fail")).unwrap();
        }

        succeeds(&home, &["send", "f", "--wait", "Second prompt"]);
        let launches = mcp_calls(&dir, "t3_thread_launch");
        assert_eq!(launches.len(), 2, "{launches:?}");
        assert_eq!(launches[1]["message"], "Second prompt", "{launches:?}");
        assert!(mcp_calls(&dir, "t3_thread_send").is_empty());
        let record = home.record("f");
        assert!(record.get("agent_session_asked").is_none() && record.get("agent_session_refused").is_none(), "{record}");
    }
}

/// The interrupted turn failed at the resume, as its thread couldn't be looked up; a prompt sent later is a new one.
#[cfg(unix)]
#[test]
fn a_t3_session_resumed_following_that_finds_its_thread_only_later_sends_the_next_prompt() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    owner_died_before_it_saved_the_thread(&home, &dir);
    std::fs::write(dir.join("list-fail"), "").unwrap();
    succeeds(&home, &["resume", "n", "--follow"]);
    std::fs::remove_file(dir.join("list-fail")).unwrap();

    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Finished."}]"#);
    sent_run_answers(&dir, "Answer.");
    let sent = home.run(&["send", "n", "--wait", "Something else"]);
    assert!(sent.status.success(), "{}", text(&sent));
    assert!(String::from_utf8_lossy(&sent.stdout).contains("Answer."), "{}", text(&sent));
    let sends = mcp_calls(&dir, "t3_thread_send");
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0]["message"], "Something else");
}

#[cfg(unix)]
#[test]
fn settle_moves_a_finished_t3_thread_to_settled_and_keeps_one_that_needs_a_look() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Done."}]"#);
    let run = home.run(&["run", "t3", "--name", "s", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));

    for (status, active, pending, why) in [
        ("completed", "null", 1, "waits for an answer"),
        ("running", "\"r2\"", 0, "still runs"),
        ("failed", "null", 0, "ended its last run with status 'failed'"),
    ] {
        show(&dir, status, active, pending, "[]");
        let kept = home.run(&["settle", "s"]);
        assert!(!kept.status.success(), "{}", text(&kept));
        assert!(text(&kept).contains(why) && text(&kept).contains("https://t3/t1"), "{}", text(&kept));
    }
    assert!(mcp_calls(&dir, "t3_thread_organize").is_empty());

    show(&dir, "completed", "null", 0, "[]");
    let settled = home.run(&["settle", "s"]);
    assert!(settled.status.success(), "{}", text(&settled));
    assert!(String::from_utf8_lossy(&settled.stdout).contains("https://t3/t1"), "{}", text(&settled));
    assert_eq!(mcp_calls(&dir, "t3_thread_organize"), vec![serde_json::json!({"threadId": "t1", "action": "settle"})]);
}

/// `env.json` for [`fake_t3`]: the linked environment dyson, in `status`.
#[cfg(unix)]
fn linked(dir: &Path, status: &str) {
    let env = serde_json::json!([{"environmentId": "env-dyson", "label": "dyson", "status": status, "lastError": if status == "reachable" { Value::Null } else { "connect ECONNREFUSED".into() }}]);
    std::fs::write(dir.join("env.json"), env.to_string()).unwrap();
}

#[cfg(unix)]
#[test]
fn a_t3_session_on_a_linked_environment_launches_and_follows_its_thread_there_through_mcp() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "reachable");
    show(&dir, "completed", "null", 0, r#"[{"role":"user","runId":"r2","text":"Fix it"},{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let run = home.run(&["run", "t3", "--name", "d", "--environment", "dyson", "--provider", "claudeAgent", "--model", "m", "--title", "DEV-1 Fix", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    assert!(String::from_utf8_lossy(&run.stdout).contains("Done."), "{}", text(&run));

    let launches = mcp_calls(&dir, "t3_thread_launch");
    assert_eq!(launches.len(), 1, "{launches:?}");
    assert_eq!(launches[0]["workspaceStrategy"], serde_json::json!({"type": "root"}), "{}", launches[0]);
    assert_eq!(launches[0]["projectId"], "p1");
    let record: Value = serde_json::from_str(&std::fs::read_to_string(home.dir.path().join("state/sessions/d.json")).unwrap()).unwrap();
    assert_eq!(record["profile"]["environment"], "dyson", "{record}");

    let next = home.run(&["send", "d", "--wait", "Go on"]);
    assert!(next.status.success(), "{}", text(&next));
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);

    // Every tool call names the environment; T3's CLI only lists the environments and pairs, and no events are asked for.
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    let tools: Vec<&str> = calls.lines().filter(|line| line.starts_with("mcp ")).collect();
    assert!(tools.iter().any(|line| line.starts_with("mcp t3_thread_read ")), "{calls}");
    for line in &tools {
        let arguments: Value = serde_json::from_str(line.splitn(3, ' ').nth(2).unwrap()).unwrap();
        assert_eq!(arguments["environmentId"], "env-dyson", "{line}");
    }
    let cli: Vec<&str> = calls.lines().filter(|line| !line.starts_with("mcp ") && !line.starts_with("oauth ") && !line.starts_with("events ")).collect();
    assert!(cli.iter().all(|line| matches!(*line, "environment list" | "auth pairing")), "{calls}");
    assert!(!calls.contains("events "), "{calls}");
}

#[cfg(unix)]
#[test]
fn a_t3_session_on_a_linked_environment_starts_its_worktree_there_from_the_base() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "reachable");
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let run = home.run(&[
        "run",
        "t3",
        "--name",
        "b",
        "--environment",
        "env-dyson",
        "--worktree",
        "main",
        "--branch",
        "agent/DEV-1",
        "--provider",
        "claudeAgent",
        "--model",
        "m",
        "Fix it",
    ]);
    assert!(run.status.success(), "{}", text(&run));
    let launch = &mcp_calls(&dir, "t3_thread_launch")[0];
    assert_eq!(launch["workspaceStrategy"], serde_json::json!({"type": "worktree", "baseRef": "main", "branch": "agent/DEV-1"}), "{launch}");
    assert_eq!(launch["environmentId"], "env-dyson", "{launch}");
}

#[cfg(unix)]
#[test]
fn a_t3_session_on_an_unknown_unreachable_or_projectless_environment_doesnt_start() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "unreachable");
    let down = home.run(&["run", "t3", "--name", "u", "--environment", "dyson", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(!down.status.success(), "{}", text(&down));
    assert!(text(&down).contains("the T3 Code environment dyson doesn't answer (status 'unreachable': connect ECONNREFUSED)"), "{}", text(&down));

    let unknown = home.run(&["run", "t3", "--name", "k", "--environment", "nyx", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(!unknown.status.success(), "{}", text(&unknown));
    assert!(text(&unknown).contains("T3 Code has no linked environment nyx (linked: dyson)"), "{}", text(&unknown));

    linked(&dir, "reachable");
    let elsewhere = home.dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let none = home.run(&[
        "run",
        "t3",
        "--name",
        "n",
        "--environment",
        "dyson",
        "--cwd",
        elsewhere.to_str().unwrap(),
        "--provider",
        "claudeAgent",
        "--model",
        "m",
        "Fix it",
    ]);
    assert!(!none.status.success(), "{}", text(&none));
    assert!(text(&none).contains("the T3 Code environment dyson has no project for"), "{}", text(&none));

    assert!(mcp_calls(&dir, "t3_thread_launch").is_empty());
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    assert!(!calls.contains("thread show"), "{calls}");
}

#[cfg(unix)]
#[test]
fn a_t3_session_whose_linked_environments_cant_be_listed_starts_no_thread() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    // Without `env.json` the fake CLI fails as `cat` does.
    for (name, env, why) in [("f", None, "exit status: 1): cat: "), ("o", Some("{}"), "exit status: 0): its output is not a JSON list")] {
        if let Some(env) = env {
            std::fs::write(dir.join("env.json"), env).unwrap();
        }
        let run = home.run(&["run", "t3", "--name", name, "--environment", "dyson", "Fix it"]);
        assert!(!run.status.success(), "{}", text(&run));
        let says = format!("could not list T3 Code's linked environments for dyson (`t3 environment list` exited with {why}");
        assert!(text(&run).contains(&says), "{}", text(&run));
    }
    assert!(mcp_calls(&dir, "t3_thread_launch").is_empty());
}

#[cfg(unix)]
#[test]
fn a_t3_session_with_only_a_provider_or_only_a_model_starts_no_thread() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    for (name, flag, value, missing) in [("p", "--provider", "claudeAgent", "model"), ("m", "--model", "opus", "provider")] {
        let run = home.run(&["run", "t3", "--name", name, flag, value, "Fix it"]);
        assert!(!run.status.success(), "{}", text(&run));
        let says = format!("the t3 agent takes a provider and a model together (T3: --provider with --model); set the {missing} too");
        assert!(text(&run).contains(&says), "{}", text(&run));
    }
    assert!(mcp_calls(&dir, "t3_thread_launch").is_empty());
}

#[cfg(unix)]
#[test]
fn a_t3_session_in_a_directory_no_t3_project_holds_starts_no_thread() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    let root = home.dir.path().canonicalize().unwrap();
    let (plain, repo) = (root.join("plain"), root.join("other-repo"));
    std::fs::create_dir(&plain).unwrap();
    assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&repo).status().unwrap().success());
    for (name, cwd, todo) in
        [("p", &plain, "add it in T3 Code first".to_string()), ("g", &repo, format!("add a project rooted at {} in T3 Code first", repo.display()))]
    {
        let run = home.run(&["run", "t3", "--name", name, "--cwd", cwd.to_str().unwrap(), "Fix it"]);
        assert!(!run.status.success(), "{}", text(&run));
        assert!(text(&run).contains(&format!("T3 Code has no project for {}; {todo}", cwd.display())), "{}", text(&run));
    }
    assert!(mcp_calls(&dir, "t3_thread_launch").is_empty());
}

#[cfg(unix)]
#[test]
fn settle_refuses_a_session_of_another_agent() {
    let home = home_with_session_a();
    let dir = fake_t3(&home);
    let refused = home.run(&["settle", "a"]);
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(text(&refused).contains("session a runs claude; only t3 sessions have a thread to settle"), "{}", text(&refused));
    assert!(mcp_calls(&dir, "t3_thread_organize").is_empty());
}

#[cfg(unix)]
#[test]
fn a_following_resume_that_fails_to_start_keeps_the_interrupted_turn_for_the_next_one() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "reachable");
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r1","text":"Started."}]"#);
    succeeds(&home, &["run", "t3", "--name", "v", "--environment", "dyson", "--provider", "claudeAgent", "--model", "m", "Start"]);
    show(&dir, "running", "\"r2\"", 0, r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#);
    succeeds(&home, &["send", "v", "Go on"]);
    home.wait_for("v", "message.delta");
    home.kill_owner("v");

    linked(&dir, "unreachable");
    let before = home.events("v");
    for _ in 0..2 {
        let down = home.run(&["resume", "v", "--follow"]);
        assert!(!down.status.success() && text(&down).contains("the T3 Code environment dyson doesn't answer"), "{}", text(&down));
        assert_eq!(home.events("v"), before);
    }

    linked(&dir, "reachable");
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Finished."}]"#);
    succeeds(&home, &["resume", "v", "--follow"]);
    succeeds(&home, &["send", "v", "--wait", "Continue"]);
    let mut mcp = Mcp::new(&home);
    let mut wait = |id: u64, turn: u64| mcp.call(id, "wait", serde_json::json!({"name": "v", "turn": turn, "timeout_seconds": 1}));
    let expected = |turn: u64, reply: &str| serde_json::json!({"name": "v", "turn": turn, "reply": reply, "outcome": {"finished": "end_turn"}});
    assert_eq!(wait(1, 2), expected(2, "Finished."));
    assert_eq!(mcp_calls(&dir, "t3_thread_send").len(), 1);

    the_next_prompt_is_sent(&home, &dir, "v");
    assert_eq!(wait(2, 3), expected(3, "Answer."));
    let events = home.events("v");
    let ends: Vec<_> = events.iter().filter(|e| e["type"] == "turn.failed" || e["type"] == "turn.finished").map(|e| &e["turn"]).collect();
    assert_eq!(ends, [1, 2, 3], "{events:?}");
}

#[cfg(unix)]
#[test]
fn a_t3_turn_on_a_linked_environment_that_t3_refuses_to_read_fails_right_away_with_its_message() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "reachable");
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    for code in ["capability_denied", "invalid_request"] {
        std::fs::write(dir.join("read-refused"), code).unwrap();
        let name = &code[..1];
        let run = home.run(&["run", "t3", "--name", name, "--environment", "dyson", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
        assert!(!run.status.success(), "{}", text(&run));
        let events = home.events(name);
        let failed = events.iter().find(|e| e["type"] == "turn.failed").unwrap();
        assert!(
            failed["error"].as_str().unwrap().contains(&format!(": Refused with {code}."))
                && failed["error"].as_str().unwrap().starts_with("T3 Code refused to read the thread t"),
            "{failed}"
        );
        assert!(!events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("doesn't answer")), "{events:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_t3_reply_too_long_to_read_over_mcp_on_a_linked_environment_ends_the_turn_from_what_was_read() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "reachable");
    // Past the text-read cap there is no `t3 thread show` to fall back to; the environment still answered every read.
    let long = "x".repeat(450_000);
    show(&dir, "completed", "null", 0, &serde_json::json!([{"role": "assistant", "runId": "r2", "text": long}]).to_string());
    let run = home.run(&["run", "t3", "--name", "l", "--environment", "dyson", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("l");
    assert!(events.iter().any(|e| e["type"] == "turn.finished"), "{events:?}");
    assert!(!events.iter().any(|e| e["type"] == "turn.failed"), "{events:?}");
    assert!(!events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("doesn't answer")), "{events:?}");
    assert!(events.iter().any(|e| e["type"] == "message" && e["text"].as_str().unwrap().len() >= 400_000), "{events:?}");
    assert_eq!(count_calls(&dir, "thread show"), 0);
}

#[cfg(unix)]
#[test]
fn a_t3_reply_whose_text_cant_be_read_on_over_mcp_on_a_linked_environment_ends_the_turn_from_the_first_page() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "reachable");
    // The first page shows the run completed; only reading the reply on is refused, every time.
    show(&dir, "completed", "null", 0, &serde_json::json!([{"role": "assistant", "runId": "r2", "text": "x".repeat(30_000)}]).to_string());
    std::fs::write(dir.join("text-refused"), "").unwrap();
    let started = std::time::Instant::now();
    let run = home.run(&["run", "t3", "--name", "c", "--environment", "dyson", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    assert!(started.elapsed() < std::time::Duration::from_secs(30), "{:?}", started.elapsed());
    let events = home.events("c");
    assert!(events.iter().any(|e| e["type"] == "turn.finished"), "{events:?}");
    assert!(!events.iter().any(|e| e["type"] == "turn.failed"), "{events:?}");
    assert!(!events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("doesn't answer")), "{events:?}");
    assert!(events.iter().any(|e| e["type"] == "message" && e["text"].as_str().unwrap().len() >= 20_000), "{events:?}");
    assert_eq!(count_calls(&dir, "thread show"), 0);
}

#[cfg(unix)]
#[test]
fn a_t3_turn_on_a_linked_environment_waits_for_it_through_orchestration_errors() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "reachable");
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    // More refused reads than a gone thread is read before the turn fails.
    std::fs::write(dir.join("read-refused"), "orchestration_error 4").unwrap();
    let run = home.run(&["run", "t3", "--name", "o", "--environment", "dyson", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));
    let events = home.events("o");
    assert!(events.iter().any(|e| e["type"] == "notice" && e["text"].as_str().unwrap().contains("The T3 Code environment dyson doesn't answer")), "{events:?}");
    assert!(events.iter().any(|e| e["type"] == "message" && e["text"] == "Done."), "{events:?}");
    assert!(!events.iter().any(|e| e["type"] == "turn.failed"), "{events:?}");
}

#[cfg(unix)]
#[test]
fn settle_reads_and_settles_a_t3_thread_on_its_linked_environment() {
    let home = home(&[]);
    let dir = fake_t3(&home);
    linked(&dir, "reachable");
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    let run = home.run(&["run", "t3", "--name", "s", "--environment", "dyson", "--provider", "claudeAgent", "--model", "m", "Fix it"]);
    assert!(run.status.success(), "{}", text(&run));

    std::fs::write(dir.join("gone"), "").unwrap();
    let gone = home.run(&["settle", "s"]);
    assert!(!gone.status.success(), "{}", text(&gone));
    assert!(text(&gone).contains("could not read the T3 Code thread t1 with t3_thread_read"), "{}", text(&gone));
    std::fs::remove_file(dir.join("gone")).unwrap();

    let settled = home.run(&["settle", "s"]);
    assert!(settled.status.success(), "{}", text(&settled));
    assert_eq!(mcp_calls(&dir, "t3_thread_organize"), vec![serde_json::json!({"threadId": "t1", "action": "settle", "environmentId": "env-dyson"})]);
    assert_eq!(count_calls(&dir, "thread show"), 0);
}

/// An agent whose adapter a fake npm installs, and the directory of that npm: it writes a program that fails, reads
/// `wait`, logs its pid and its parent's to `installs`, sleeps for `wait` seconds and then writes the working program.
/// Once `installs` names it, a change of `wait` is only for later runs. With a file `fail` it fails instead of finishing.
/// It keeps the arguments of the last install in `args`, and answers `npm config get` with the file `config`.
/// Its `bin` is none of src/adapters.rs's tests: prune keeps a version that any process on the machine names.
#[cfg(unix)]
fn home_with_fake_npm(wait: &str) -> (Home, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let adapter = r#"adapter = { npm = "@fake/adapter", version = "1.0.0", bin = "fake-npm-acp" }"#;
    let home = home(&[("claude", "claude-two-turns.jsonl", &format!("{adapter}\n{CLAUDE}"))]);
    let dir = home.dir.path().join("fake-npm");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("wait"), wait).unwrap();
    std::fs::write(dir.join("config"), "min-release-age=null\nbefore=null\n").unwrap();
    let npm = format!(
        r#"#!/bin/sh
if [ "$1" = config ]; then cat "{dir}/config"; exit; fi
echo "$*" > "{dir}/args"
while [ "$1" != --prefix ]; do shift; done
bin="$2/node_modules/.bin"
mkdir -p "$bin"
printf '#!/bin/sh\nexit 1\n' > "$bin/fake-npm-acp"
chmod +x "$bin/fake-npm-acp"
wait="$(cat "{dir}/wait")"
echo "$$ $PPID" >> "{dir}/installs"
sleep "$wait"
if [ -f "{dir}/fail" ]; then echo "registry down" >&2; exit 1; fi
printf '#!/bin/sh\nexec "{bin}" "$@"\n' > "$bin/fake-npm-acp"
"#,
        dir = dir.display(),
        bin = cargo_bin("harnessmux").display(),
    );
    std::fs::write(dir.join("npm"), npm).unwrap();
    std::fs::set_permissions(dir.join("npm"), std::fs::Permissions::from_mode(0o755)).unwrap();
    (home, dir)
}

/// Starts session `name` with the fake npm first on PATH.
fn start_with_npm(home: &Home, npm: &Path, name: &str) -> std::process::Child {
    let path = std::env::join_paths(std::iter::once(npm.to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
    let mut command = home.cmd(&["run", "claude", "--name", name, "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    command.env("PATH", path).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap()
}

/// The fake npm's runs: the pids of npm and of the owner that ran it.
#[cfg(unix)]
fn installs(npm: &Path) -> Vec<(String, String)> {
    let log = std::fs::read_to_string(npm.join("installs")).unwrap_or_default();
    log.lines().filter_map(|line| line.split_once(' ')).map(|(npm, owner)| (npm.to_string(), owner.to_string())).collect()
}

/// What `adapters` holds, sorted.
#[cfg(unix)]
fn adapter_files(home: &Home) -> Vec<String> {
    let entries = std::fs::read_dir(home.dir.path().join("data/adapters")).unwrap();
    let mut names: Vec<String> = entries.map(|entry| entry.unwrap().file_name().to_string_lossy().to_string()).collect();
    names.sort();
    names
}

/// Node.js on Windows has the shell script `npm` beside `npm.cmd`, and npm installs an adapter's program the same way.
#[cfg(windows)]
#[test]
fn windows_installs_the_adapter_with_npm_cmd_and_starts_its_cmd() {
    let adapter = r#"adapter = { npm = "@fake/adapter", version = "1.0.0", bin = "fake-npm-acp" }"#;
    let home = home(&[("claude", "claude-two-turns.jsonl", &format!("{adapter}\n{CLAUDE}"))]);
    let npm = home.dir.path().join("fake-npm");
    std::fs::create_dir(&npm).unwrap();
    std::fs::write(npm.join("agent.cmd"), format!("@\"{}\" %*\r\n", cargo_bin("harnessmux").display())).unwrap();
    std::fs::write(npm.join("npm"), "#!/bin/sh\nexit 1\n").unwrap();
    let script = r#"@echo off
if "%~1"=="config" exit /b 0
set "here=%~dp0"
>"%here%args" echo %*
:next
if "%~1"=="" exit /b 1
if "%~1"=="--prefix" goto install
shift
goto next
:install
mkdir "%~2\node_modules\.bin"
copy "%here%agent.cmd" "%~2\node_modules\.bin\fake-npm-acp.cmd" >nul
"#;
    std::fs::write(npm.join("npm.cmd"), script.replace('\n', "\r\n")).unwrap();

    let output = home.finish(start_with_npm(&home, &npm, "s"), &["run", "s"]);
    assert!(output.status.success(), "{}\n{}", text(&output), home.logs());
    let args = std::fs::read_to_string(npm.join("args")).unwrap();
    assert!(args.contains("--ignore-scripts") && args.contains("@fake/adapter@1.0.0"), "{args}");
}

#[cfg(unix)]
#[test]
fn starts_at_the_same_time_install_the_adapter_once() {
    let (home, npm) = home_with_fake_npm("1");
    let runs: Vec<_> = ["a", "b", "c", "d"].map(|name| (name, start_with_npm(&home, &npm, name))).into_iter().collect();
    for (name, run) in runs {
        let output = home.finish(run, &["run", name]);
        assert!(output.status.success(), "{name}: {}\n{}", text(&output), home.logs());
    }
    assert_eq!(installs(&npm).len(), 1);
    assert_eq!(adapter_files(&home), ["fake-npm-acp-1.0.0", "fake-npm-acp-1.0.0.lock"]);
}

/// An install script would run a hijacked dependency release at once; a release that new is often found and removed.
#[cfg(unix)]
#[test]
fn an_adapter_install_runs_no_scripts_and_takes_no_release_younger_than_3_days() {
    // npm's answer (10 says undefined for an option it doesn't know), and whether harnessmux sets its own limit.
    let cases = [
        ("min-release-age=null\nbefore=null\n", true),
        ("min-release-age=undefined\nbefore=null\n", true),
        ("min-release-age=30\nbefore=null\n", false),
        ("min-release-age=0\nbefore=null\n", false),
        ("min-release-age=null\nbefore=Sat Dec 19 2026 16:00:00 GMT-0800 (Pacific Standard Time)\n", false),
    ];
    for (config, limited) in cases {
        let (home, npm) = home_with_fake_npm("0");
        std::fs::write(npm.join("config"), config).unwrap();
        let output = home.finish(start_with_npm(&home, &npm, "s"), &["run", "s"]);
        assert!(output.status.success(), "{}\n{}", text(&output), home.logs());
        let args = std::fs::read_to_string(npm.join("args")).unwrap();
        let args: Vec<_> = args.split_whitespace().collect();
        assert!(args.contains(&"--ignore-scripts"), "{args:?}");
        assert_eq!(args.contains(&"--min-release-age=3"), limited, "{config}: {args:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_failed_or_killed_adapter_install_is_done_again_by_the_next_start() {
    let (home, npm) = home_with_fake_npm("0");
    std::fs::write(npm.join("fail"), "").unwrap();
    let failed = home.finish(start_with_npm(&home, &npm, "failed"), &["run", "failed"]);
    assert_eq!(failed.status.code(), Some(69), "{}", text(&failed));
    assert!(text(&failed).contains("npm install @fake/adapter@1.0.0 failed: registry down"), "{}", text(&failed));
    std::fs::remove_file(npm.join("fail")).unwrap();

    // The owner dies during the install, its npm lives on.
    std::fs::write(npm.join("wait"), "60").unwrap();
    let mut killed = start_with_npm(&home, &npm, "killed");
    let deadline = Instant::now() + Duration::from_secs(30);
    while installs(&npm).len() < 2 {
        assert!(Instant::now() < deadline, "no second install\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(20));
    }
    let (npm_pid, owner) = installs(&npm).remove(1);
    let kill = |pid: &str| assert!(std::process::Command::new("kill").args(["-9", pid]).status().unwrap().success());
    kill(&owner);
    let _ = killed.kill();
    killed.wait().unwrap();

    std::fs::write(npm.join("wait"), "0").unwrap();
    let next = home.finish(start_with_npm(&home, &npm, "next"), &["run", "next"]);
    kill(&npm_pid);
    assert!(next.status.success(), "{}\n{}", text(&next), home.logs());
    assert_eq!(installs(&npm).len(), 3);
    assert_eq!(adapter_files(&home), ["fake-npm-acp-1.0.0", "fake-npm-acp-1.0.0.lock"]);
}

/// Agent `slow` in a home of its own: writes its pid to `agent.pid`, then plays claude-two-turns once `go` exists.
#[cfg(unix)]
fn slow_home() -> Home {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let table = home.dir.path().join("config/agents.toml");
    let dir = home.dir.path().display().to_string();
    let script = format!("echo $$ > '{dir}/agent.pid'; while [ ! -e '{dir}/go' ]; do sleep 0.1; done; exec \"$0\" \"$@\"");
    let text = std::fs::read_to_string(&table).unwrap().replace("command = [", &format!("command = [\"sh\", \"-c\", {script:?}, "));
    std::fs::write(&table, text).unwrap();
    home
}

#[cfg(unix)]
impl Home {
    /// Runs `args` in the background and waits until the slow agent's process runs; returns the command and that pid.
    fn start_slowly(&self, args: &[&str]) -> (std::process::Child, String) {
        self.await_agent(self.cmd(args))
    }

    /// [`Home::start_slowly`] with a start limit of `seconds` instead of 5 minutes.
    fn start_slowly_within(&self, seconds: &str, args: &[&str]) -> (std::process::Child, String) {
        let mut command = self.cmd(args);
        command.env("HARNESSMUX_TEST_START_LIMIT", seconds);
        self.await_agent(command)
    }

    fn await_agent(&self, mut command: std::process::Command) -> (std::process::Child, String) {
        let pid_file = self.dir.path().join("agent.pid");
        let _ = std::fs::remove_file(&pid_file);
        let mut child = command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match std::fs::read_to_string(&pid_file) {
                Ok(pid) if pid.ends_with('\n') => return (child, pid.trim().to_string()),
                _ if child.try_wait().unwrap().is_some() => {
                    panic!("{command:?} ended before the agent started: {}\n{}", text(&child.wait_with_output().unwrap()), self.logs())
                }
                _ => assert!(Instant::now() < deadline, "the agent did not start\n{}", self.logs()),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// [`Home::run`], which must answer within 10 s, well under the 30 s a client waits for an owner.
    fn run_soon(&self, args: &[&str]) -> Output {
        let asked = Instant::now();
        let output = self.run(args);
        assert!(asked.elapsed() < Duration::from_secs(10), "{args:?} took {:?}: {}", asked.elapsed(), text(&output));
        output
    }

    fn let_agent_start(&self) {
        std::fs::write(self.dir.path().join("go"), "").unwrap();
    }
}

#[cfg(unix)]
fn assert_gone(pid: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if stat.is_empty() || stat.starts_with('Z') {
            return;
        }
        assert!(Instant::now() < deadline, "agent {pid} still runs");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A close reaches an owner whose agent still starts: it stops the agent, and `run` says why it ended (HARN-146).
#[cfg(unix)]
#[test]
fn close_during_a_start_stops_the_agent_and_run() {
    let home = slow_home();
    let args = ["run", "claude", "--name", "s", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"];
    let (run, pid) = home.start_slowly(&args);
    let closed = home.run_soon(&["close", "s"]);
    assert!(closed.status.success(), "{}", text(&closed));
    assert_gone(&pid);
    let ran = home.finish(run, &args);
    assert_eq!(ran.status.code(), Some(64), "{}", text(&ran));
    assert!(String::from_utf8_lossy(&ran.stderr).contains("session s was closed while its agent started"), "{}", text(&ran));

    let events = home.events("s");
    let ends: Vec<_> = events.iter().filter(|event| event["type"] == "session.ended").collect();
    assert_eq!(ends.len(), 1, "{events:#?}");
    assert_eq!(ends[0]["reason"], "closed");
    let seqs: Vec<_> = events.iter().map(|event| event["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>());
    assert_eq!(home.record("s")["state"], "ended");
}

/// The same for a session that `send` resumes; the waiting `send` fails and leaves it closed.
#[cfg(unix)]
#[test]
fn close_during_a_resume_stops_it_and_numbers_its_events_on() {
    let home = slow_home();
    home.let_agent_start();
    let first = home.run(&["run", "claude", "--name", "r", "--model", "haiku", "--effort", "low", "--idle-ttl", "1", "Reply with exactly the word: pong"]);
    assert!(first.status.success(), "{}", text(&first));
    wait_idle_stop(&home, "r", 1);
    std::fs::remove_file(home.dir.path().join("go")).unwrap();

    let args = ["send", "r", "What word did you reply with last time? One word."];
    let (send, pid) = home.start_slowly(&args);
    assert!(home.run_soon(&["close", "r"]).status.success());
    assert_gone(&pid);
    let sent = home.finish(send, &args);
    assert_eq!(sent.status.code(), Some(64), "{}", text(&sent));
    let events = home.events("r");
    let seqs: Vec<_> = events.iter().map(|event| event["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>());
    assert_eq!(events.iter().filter(|event| event["type"] == "session.ended" && event["reason"] == "closed").count(), 1, "{events:#?}");
}

/// A `send` while the agent starts waits for it, starts no second owner, and runs after `run`'s prompt (HARN-146).
#[cfg(unix)]
#[test]
fn send_and_status_during_a_start_reach_its_owner() {
    let home = slow_home();
    let run_args = ["run", "claude", "--name", "s", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"];
    let (run, _) = home.start_slowly(&run_args);
    let send_args = ["send", "s", "What word did you reply with last time? One word."];
    let send = home.cmd(&send_args).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    let status: Value = serde_json::from_slice(&home.run_soon(&["status", "s", "--json"]).stdout).unwrap();
    assert_eq!(status["starting"], true, "{status}");
    let shown = home.run_soon(&["status", "s"]);
    assert!(String::from_utf8_lossy(&shown.stdout).starts_with("s: starting "), "{}", text(&shown));
    // Longer than a client waits for an owner's answer: no silence may count as "no owner".
    std::thread::sleep(Duration::from_secs(32));
    assert!(!home.events("s").iter().any(|event| event["type"] == "turn.started"), "{}", home.logs());
    home.let_agent_start();

    let ran = home.finish(run, &run_args);
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "pong", "{}", text(&ran));
    let sent = home.finish(send, &send_args);
    assert_eq!(String::from_utf8_lossy(&sent.stdout).trim(), "2", "{}", text(&sent));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !home.events("s").iter().any(|event| event["type"] == "turn.finished" && event["turn"] == 2) {
        assert!(Instant::now() < deadline, "turn 2 did not finish\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(50));
    }
    let prompts: Vec<_> = home.events("s").into_iter().filter(|event| event["type"] == "turn.started").map(|event| event["prompt"].clone()).collect();
    assert_eq!(prompts, [run_args[8], send_args[2]]);
    assert!(!home.logs().contains("already has an owner"), "{}", home.logs());
    let status: Value = serde_json::from_slice(&home.run(&["status", "s", "--json"]).stdout).unwrap();
    assert!(status.get("starting").is_none(), "{status}");
}

/// The agent ignores its closed stdin and SIGTERM, so its owner is `stopping` for the 3 s until it is killed (HARN-262).
#[cfg(unix)]
#[test]
fn status_says_that_an_idle_session_is_stopping() {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let table = home.dir.path().join("config/agents.toml");
    let script = r#"command = ["sh", "-c", "trap '' TERM; \"$0\" \"$@\"; sleep 30", "#;
    std::fs::write(&table, std::fs::read_to_string(&table).unwrap().replace("command = [", script)).unwrap();
    let args = ["run", "claude", "--name", "s", "--model", "haiku", "--effort", "low", "--idle-ttl", "1", "Reply with exactly the word: pong"];
    let run = home.run(&args);
    assert!(run.status.success(), "{}", text(&run));

    let stopping = || {
        let status: Value = serde_json::from_slice(&home.run(&["status", "s", "--json"]).stdout).unwrap();
        assert_eq!(status["state"], "idle", "{status}");
        status["stopping"] == true
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while !stopping() {
        assert!(Instant::now() < deadline, "the owner was never stopping\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(50));
    }
    let shown = home.run(&["status", "s"]);
    assert!(stopping(), "the owner stopped too soon\n{}", home.logs());
    assert!(String::from_utf8_lossy(&shown.stdout).starts_with("s: stopping (claude) "), "{}", text(&shown));

    wait_idle_stop(&home, "s", 1);
    let shown = home.run(&["status", "s"]);
    assert!(String::from_utf8_lossy(&shown.stdout).starts_with("s: idle (claude) "), "{}", text(&shown));
}

/// A prompt written straight to the socket (`client::request`, as lotar does) waits for the agent, behind `run`'s.
#[cfg(unix)]
#[tokio::test]
async fn a_raw_send_during_a_start_is_held_and_one_given_up_is_dropped() {
    use harnessmux::ipc::Request;
    let home = slow_home();
    let registry = harnessmux::Registry::new(home.dir.path().join("state"));
    let args = ["run", "claude", "--name", "s", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"];
    let (run, _) = home.start_slowly(&args);
    let send = |prompt: &str| {
        let (registry, prompt) = (registry.clone(), prompt.to_string());
        async move { harnessmux::client::request(&registry, "s", &Request::Send { prompt }).await }
    };
    assert!(tokio::time::timeout(Duration::from_millis(500), send("given up")).await.is_err(), "held while the agent starts");
    let held = tokio::spawn(send("held"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    home.let_agent_start();
    assert_eq!(held.await.unwrap().unwrap().turn, Some(2));
    assert!(home.finish(run, &args).status.success(), "{}", home.logs());
    assert!(!home.logs().contains("given up"), "{}", home.logs());
}

/// A `cancel` while the agent starts also drops the prompts held for it: each sender gets an error, and only a prompt
/// sent after the cancel runs (HARN-155).
#[cfg(unix)]
#[tokio::test]
async fn cancel_during_a_start_drops_the_held_prompts() {
    use harnessmux::ipc::Request;
    let home = slow_home();
    let registry = harnessmux::Registry::new(home.dir.path().join("state"));
    let args = ["run", "claude", "--name", "s", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"];
    let (run, _) = home.start_slowly(&args);
    let send = |prompt: &str| {
        let (registry, prompt) = (registry.clone(), prompt.to_string());
        tokio::spawn(async move { harnessmux::client::request(&registry, "s", &Request::Send { prompt }).await })
    };
    let held = [send("held one"), send("held two")];
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cancelled = home.run_soon(&["cancel", "s"]);
    assert!(cancelled.status.success(), "{}", text(&cancelled));
    let later = send("Reply with exactly the word: pong");
    tokio::time::sleep(Duration::from_millis(500)).await;
    home.let_agent_start();

    for prompt in held {
        let error = prompt.await.unwrap().expect_err("a held prompt ran after the cancel").to_string();
        assert!(error.contains("cancelled before it ran"), "{error}");
    }
    assert_eq!(later.await.unwrap().unwrap().turn, Some(2));
    let ran = home.finish(run, &args);
    assert_eq!(ran.status.code(), Some(2), "{}", text(&ran));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !home.events("s").iter().any(|event| event["type"] == "turn.finished" && event["turn"] == 2) {
        assert!(Instant::now() < deadline, "turn 2 did not finish\n{}", home.logs());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let started: Vec<_> = home.events("s").into_iter().filter(|event| event["type"] == "turn.started").map(|event| event["turn"].clone()).collect();
    assert_eq!(started, [2]);
}

/// A start given up on ends its owner and agent, so the prompt never runs, and leaves nothing behind (HARN-164).
#[cfg(unix)]
#[test]
fn a_start_past_its_limit_stops_the_agent_and_frees_the_name() {
    let home = slow_home();
    let args = ["run", "claude", "--name", "s", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"];
    let (run, pid) = home.start_slowly_within("2", &args);
    let ran = home.finish(run, &args);
    assert_eq!(ran.status.code(), Some(69), "{}", text(&ran));
    let error = String::from_utf8_lossy(&ran.stderr).to_string();
    assert!(error.contains("the agent of s was not ready within 2 s"), "{error}");
    assert!(!error.contains("owner.log"), "names a deleted log: {error}");
    assert_gone(&pid);
    home.let_agent_start();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(home.run(&["status", "s"]).status.code(), Some(64), "the record came back\n{}", home.logs());
    assert!(home.events("s").is_empty(), "{}", home.logs());

    let again = home.run(&args);
    assert_eq!(String::from_utf8_lossy(&again.stdout).trim(), "pong", "{}", text(&again));
}

/// The same for a session that `send` resumes: its record and log stay, and a later `send` resumes it.
#[cfg(unix)]
#[test]
fn a_resume_past_its_limit_stops_the_agent_and_keeps_the_session() {
    let home = slow_home();
    home.let_agent_start();
    let first = home.run(&["run", "claude", "--name", "r", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"]);
    assert!(first.status.success(), "{}", text(&first));
    home.kill_owner("r");
    std::fs::remove_file(home.dir.path().join("go")).unwrap();
    let before = home.events("r");

    let args = ["send", "r", "What word did you reply with last time? One word."];
    let (send, pid) = home.start_slowly_within("2", &args);
    let sent = home.finish(send, &args);
    assert_eq!(sent.status.code(), Some(69), "{}", text(&sent));
    assert!(String::from_utf8_lossy(&sent.stderr).contains("the agent of r was not ready within 2 s"), "{}", text(&sent));
    assert_gone(&pid);
    let record = home.record("r");
    assert_eq!((&record["state"], record["owner_pid"].is_number()), (&Value::from("idle"), false), "{record}");
    let events = home.events("r");
    assert_eq!(events[..before.len()], before);
    assert_eq!(events.last().unwrap()["type"], "session.ended");
    assert!(!events.iter().any(|event| event["turn"] == 2), "{events:#?}");
    assert!(home.dir.path().join("state/sessions/r.owner.log").exists());

    // The replayed agent can't resume; that this start gets to ask it shows the session is free again.
    home.let_agent_start();
    let again = home.run(&args);
    assert!(!text(&again).contains("was closed") && !text(&again).contains("already has an owner"), "{}", text(&again));
}

/// An owner that hangs before it can give up itself is killed, with its agent, by the command that started it.
#[cfg(unix)]
#[test]
fn a_start_whose_owner_hangs_is_killed_and_frees_the_name() {
    let home = slow_home();
    let args = ["run", "claude", "--name", "s", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"];
    // When `ps` took too long to list the owner's children, the agent ran on (HARN-203). macOS does without (HARN-231).
    let slow = if cfg!(target_os = "macos") { 40 } else { 6 };
    let bin = home.dir.path().join("slow-ps");
    std::fs::create_dir(&bin).unwrap();
    let ps = bin.join("ps");
    std::fs::write(&ps, format!("#!/bin/sh\n[ \"$1\" != -A ] || sleep {slow}\nexec /bin/ps \"$@\"\n")).unwrap();
    std::fs::set_permissions(&ps, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut command = home.cmd(&args);
    command.env("HARNESSMUX_TEST_START_LIMIT", "2");
    command.env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
    let (run, agent) = home.await_agent(command);
    let owner = home.record("s")["owner_pid"].to_string();
    assert!(std::process::Command::new("kill").args(["-STOP", &owner]).status().unwrap().success());
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(69), "{}", text(&out));
    assert!(text(&out).contains("did not answer"), "{}", text(&out));
    assert_gone(&owner);
    assert_gone(&agent);
    assert_eq!(home.run(&["status", "s"]).status.code(), Some(64), "{}", home.logs());
}

/// The same when it hangs as it is handed the first prompt, after it still said that its agent starts (HARN-238). A
/// proxy on its socket stops it at that request.
#[cfg(unix)]
#[test]
fn a_start_whose_owner_hangs_at_the_first_prompt_is_killed_and_frees_the_name() {
    use std::io::{BufRead as _, Read as _, Write as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    let signal = |name: &str, pid: &str| assert!(std::process::Command::new("kill").args([name, pid]).status().unwrap().success());
    let home = slow_home();
    let registry = harnessmux::Registry::new(home.dir.path().join("state"));
    let socket = PathBuf::from(registry.socket_name("s"));
    // The owner can't listen while the test holds its lock, so `run` can't reach it before the proxy is in place.
    std::fs::create_dir_all(home.dir.path().join("state/sessions")).unwrap();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let asked_first = UnixListener::bind(&socket).unwrap();
    asked_first.set_nonblocking(true).unwrap();
    let lock = std::fs::File::create(registry.lock_path("s")).unwrap();
    lock.lock().unwrap();

    let args = ["run", "claude", "--name", "s", "--model", "haiku", "--effort", "low", "Reply with exactly the word: pong"];
    let mut command = home.cmd(&args);
    command.env("HARNESSMUX_TEST_START_LIMIT", "5").stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let asked = Instant::now();
    let run = command.spawn().unwrap();
    let run_pid = run.id().to_string();
    let wait_for = |what: &str, done: &dyn Fn() -> bool| {
        while !done() {
            assert!(asked.elapsed() < Duration::from_secs(20), "{what}\n{}", home.logs());
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    // Only once the owner runs does it or `run` ask on the socket; `run` stopped while it spawns the owner stops that too.
    wait_for("run started no owner", &|| asked_first.accept().is_ok());
    signal("-STOP", &run_pid);
    drop(asked_first);
    std::fs::remove_file(&socket).unwrap();
    drop(lock);
    let pid_file = home.dir.path().join("agent.pid");
    wait_for("the agent did not start", &|| std::fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n')));
    let agent = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();
    let owner = home.record("s")["owner_pid"].to_string();

    let behind = socket.with_extension("behind");
    std::fs::rename(&socket, &behind).unwrap();
    let proxy = UnixListener::bind(&socket).unwrap();
    let (first_tx, first_rx) = std::sync::mpsc::channel();
    let hung = owner.clone();
    std::thread::spawn(move || {
        for client in proxy.incoming() {
            let mut client = client.unwrap();
            let mut request = String::new();
            std::io::BufReader::new(&client).read_line(&mut request).unwrap();
            if request.contains(r#""op":"first""#) {
                assert!(std::process::Command::new("kill").args(["-STOP", &hung]).status().unwrap().success());
                first_tx.send(()).unwrap();
            }
            // Refused once it is killed.
            let Ok(mut owner) = UnixStream::connect(&behind) else { continue };
            owner.write_all(request.as_bytes()).unwrap();
            let mut answer = String::new();
            let _ = owner.read_to_string(&mut answer);
            let _ = client.write_all(answer.as_bytes());
        }
    });
    signal("-CONT", &run_pid);

    let out = home.finish(run, &args);
    let took = asked.elapsed();
    first_rx.try_recv().expect("run did not hand over the first prompt");
    assert_eq!(out.status.code(), Some(69), "{}", text(&out));
    assert!(text(&out).contains("did not answer and was killed"), "{}", text(&out));
    // The start limit and the 10 s the owner has to give up, and time to kill.
    assert!(took < Duration::from_secs(25), "{took:?}");
    assert_gone(&owner);
    assert_gone(&agent);
    assert_eq!(home.run(&["status", "s"]).status.code(), Some(64), "{}", home.logs());
}

/// The owner log keeps the errors of all starts; a command names only those of its own (HARN-211).
#[cfg(unix)]
#[test]
fn a_failed_resume_shows_only_the_error_of_its_own_start() {
    let (home, dir) = home_with_options_session("0");
    home.kill_owner("b");
    let agent = |script: &str| std::fs::write(dir.join("agent"), format!("#!/bin/sh\n{script}\n")).unwrap();
    let refuse = |error: &str| {
        let id = r#"id=$(printf '%s' "$line" | sed -E 's/.*"id":("[^"]*"|[0-9]+).*/\1/')"#;
        let answer = format!(r#"printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32000,"message":"{error}"}}}}\n' "$id""#);
        agent(&format!("IFS= read -r line\n{id}\n{answer}\ncat > /dev/null"));
    };
    let args = ["send", "b", "--wait", "Go on"];

    refuse("boom one");
    let first = home.run(&args);
    assert!(!first.status.success() && text(&first).contains("boom one"), "{}", text(&first));
    refuse("boom two");
    let second = home.run(&args);
    assert!(!second.status.success() && text(&second).contains("boom two"), "{}", text(&second));
    assert!(!text(&second).contains("boom one"), "{}", text(&second));

    // An owner that hangs and is killed, with a byte in its log that isn't UTF-8.
    agent(&format!("echo $$ > '{}'; exec sleep 60", home.dir.path().join("agent.pid").display()));
    let (send, _) = home.start_slowly_within("2", &args);
    let owner = home.record("b")["owner_pid"].to_string();
    assert!(std::process::Command::new("kill").args(["-STOP", &owner]).status().unwrap().success());
    let log = home.dir.path().join("state/sessions/b.owner.log");
    std::io::Write::write_all(&mut std::fs::File::options().append(true).open(&log).unwrap(), b"boom \xff three\n").unwrap();
    let hung = home.finish(send, &args);
    assert!(text(&hung).contains("did not answer and was killed: boom \u{fffd} three"), "{}", text(&hung));
    assert!(!text(&hung).contains("boom two"), "{}", text(&hung));

    let log = String::from_utf8_lossy(&std::fs::read(log).unwrap()).to_string();
    assert!(["boom one", "boom two", "three"].iter().all(|word| log.contains(word)), "{log}");
}

/// Session `s` with `--idle-ttl <ttl>`, whose owner may have 40 open files; and the 60 connections that use them up.
#[cfg(unix)]
fn home_with_owner_out_of_files(ttl: &str) -> (Home, Vec<std::os::unix::net::UnixStream>) {
    let home = home(&[("claude", "claude-two-turns.jsonl", CLAUDE)]);
    let args = ["run", "claude", "--name", "s", "--model", "haiku", "--effort", "low", "--idle-ttl", ttl, "Reply with exactly the word: pong"];
    let limited = ["-c", "ulimit -n 40 && exec \"$0\" \"$@\""];
    let mut shell = std::process::Command::new("sh");
    shell.args(limited).arg(cargo_bin("harnessmux")).args(args).env("HARNESSMUX_HOME", home.dir.path()).current_dir(&home.cwd);
    let first = shell.output().unwrap();
    assert!(first.status.success(), "{}", text(&first));
    let connections = use_up_files(&home);
    (home, connections)
}

/// Opens 60 connections to the owner of `s`; a request on the last one stays unanswered, as the owner can't accept it.
#[cfg(unix)]
fn use_up_files(home: &Home) -> Vec<std::os::unix::net::UnixStream> {
    use std::io::{Read as _, Write as _};
    let socket = harnessmux::Registry::new(home.dir.path().join("state")).socket_name("s");
    let mut connections: Vec<_> = (0..60).map(|_| std::os::unix::net::UnixStream::connect(&socket).unwrap()).collect();
    let last = connections.last_mut().unwrap();
    // macOS may drop a connection it had no file descriptor for: an error here, or no byte below.
    let _ = last.write_all(b"{\"op\":\"status\"}\n");
    last.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    assert!(!matches!(last.read(&mut [0; 1]), Ok(1)), "the owner had a file descriptor left");
    connections
}

/// HARN-182: after one failed accept the owner accepted nobody.
#[cfg(unix)]
#[test]
fn an_owner_that_ran_out_of_file_descriptors_answers_again() {
    let (home, connections) = home_with_owner_out_of_files("0");
    let owner = home.record("s")["owner_pid"].clone();
    drop(connections);
    let cancel = home.run(&["cancel", "s"]);
    assert!(cancel.status.success(), "{}", text(&cancel));
    assert_eq!(home.record("s")["owner_pid"], owner);
    let close = home.run(&["close", "s"]);
    assert!(close.status.success(), "{}", text(&close));
    assert_gone(&owner.to_string());
}

#[cfg(unix)]
#[test]
fn an_owner_out_of_file_descriptors_still_stops_when_idle() {
    let (home, connections) = home_with_owner_out_of_files("3");
    let owner = home.record("s")["owner_pid"].to_string();
    wait_idle_stop(&home, "s", 1);
    assert_gone(&owner);
    drop(connections);
}

/// HARN-328: `--record` sets `HARNESSMUX_RECORD` only for the session's owner, not for the agent process, so a session
/// the agent starts itself doesn't truncate or overwrite the outer session's recording. An explicit `--env
/// HARNESSMUX_RECORD=…` overrides the removal and still reaches the agent.
#[cfg(unix)]
#[test]
fn a_recorded_session_whose_agent_starts_another_session_keeps_its_recording() {
    use std::os::unix::fs::PermissionsExt as _;

    let home = home(&[]);
    let recording = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recordings/claude-two-turns.jsonl");
    let bin = cargo_bin("harnessmux");
    let seen = home.dir.path().join("seen");
    let start_inner = home.dir.path().join("start-inner");
    let inner_done = home.dir.path().join("inner-done");
    let outer_script = home.dir.path().join("outer");
    let inner_script = home.dir.path().join("inner");
    let amp_script = home.dir.path().join("amp");

    std::fs::write(
        &outer_script,
        format!(
            "#!/bin/sh\n\
             printf '%s' \"${{HARNESSMUX_RECORD-<unset>}}\" > '{}'\n\
             (\n\
               while [ ! -f '{}' ]; do sleep 0.02; done\n\
               '{}' run inner --name inner --model haiku --effort low 'inner turn' >/dev/null 2>&1\n\
               printf '%s' \"$?\" > '{}'\n\
             ) </dev/null >/dev/null 2>&1 &\n\
             exec '{}' replay '{}'\n",
            seen.display(),
            start_inner.display(),
            bin.display(),
            inner_done.display(),
            bin.display(),
            recording.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&outer_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::write(&inner_script, format!("#!/bin/sh\nexec '{}' replay '{}'\n", bin.display(), recording.display())).unwrap();
    std::fs::set_permissions(&inner_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::write(
        &amp_script,
        format!(
            "#!/bin/sh\n\
             printf '%s' \"${{HARNESSMUX_RECORD-<unset>}}\" > '{}'\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"T1\",\"result\":\"Done.\"}}'\n",
            seen.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&amp_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let outer_rec = home.dir.path().join("outer.jsonl");
    let table = format!(
        "[agents.outer]\nkind = \"acp\"\ncommand = [{:?}]\nlive = false\n{CLAUDE}\n\n\
         [agents.inner]\nkind = \"acp\"\ncommand = [{:?}]\nlive = false\n{CLAUDE}\n\n\
         [agents.amp]\nkind = \"amp\"\ncommand = [{:?}]\nlive = false\n\n\
         [agents.replayed]\nkind = \"acp\"\ncommand = [{:?}, \"replay\", {:?}]\nlive = false\n{CLAUDE}\n",
        outer_script.display().to_string(),
        inner_script.display().to_string(),
        amp_script.display().to_string(),
        bin.display().to_string(),
        outer_rec.display().to_string(),
    );
    std::fs::write(home.dir.path().join("config/agents.toml"), table).unwrap();

    // Turn 1 of outer, recorded to outer.jsonl.
    succeeds(&home, &["run", "outer", "--name", "outer", "--model", "haiku", "--effort", "low", "--record", outer_rec.to_str().unwrap(), "outer one"]);
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "<unset>", "the agent process must not inherit HARNESSMUX_RECORD");

    // Let the outer agent start an inner ACP session while outer is still open, then run turn 2 of outer.
    std::fs::write(&start_inner, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !inner_done.exists() {
        assert!(Instant::now() < deadline, "inner session never finished\n{}", home.logs());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(std::fs::read_to_string(&inner_done).unwrap(), "0", "inner session failed\n{}", home.logs());

    succeeds(&home, &["send", "outer", "--wait", "outer two"]);
    home.close_all();

    // outer.jsonl is valid JSONL with both of outer's turns, and `harnessmux replay` plays it back.
    let entries = harnessmux::replay::load(&outer_rec).expect("outer recording should load cleanly");
    let prompts: Vec<&str> = entries
        .iter()
        .filter(|e| e.to == "agent" && e.msg["method"] == "session/prompt")
        .filter_map(|e| e.msg["params"]["prompt"][0]["text"].as_str())
        .collect();
    assert_eq!(prompts, ["outer one", "outer two"]);

    let replay_check = home.run(&["run", "replayed", "--name", "replayed", "--model", "haiku", "--effort", "low", "again one"]);
    assert!(replay_check.status.success(), "replaying outer.jsonl failed: {}", text(&replay_check));
    let replay_turn2 = home.run(&["send", "replayed", "--wait", "again two"]);
    assert!(replay_turn2.status.success(), "replaying turn 2 of outer.jsonl failed: {}", text(&replay_turn2));

    // Explicit `--env HARNESSMUX_RECORD=…` overrides the removal and reaches the agent, while `--record` still records
    // the outer session to its own file.
    let explicit_env = home.dir.path().join("explicit-env.jsonl");
    let outer_rec2 = home.dir.path().join("outer2.jsonl");
    let env_arg = format!("HARNESSMUX_RECORD={}", explicit_env.display());
    let _ = std::fs::remove_file(&start_inner);
    succeeds(
        &home,
        &[
            "run",
            "outer",
            "--name",
            "outer-env",
            "--model",
            "haiku",
            "--effort",
            "low",
            "--record",
            outer_rec2.to_str().unwrap(),
            "--env",
            &env_arg,
            "with env",
        ],
    );
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), explicit_env.display().to_string());
    assert!(!harnessmux::replay::load(&outer_rec2).unwrap().is_empty());

    // Non-ACP agents (amp) don't inherit HARNESSMUX_RECORD either.
    succeeds(&home, &["run", "amp", "--name", "amp-rec", "--record", outer_rec2.to_str().unwrap(), "hi"]);
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "<unset>");

    home.close_all();
}

/// The command `args` with the system refusing, as at the process limit, each start whose command line contains
/// `refused`, until the returned file is gone; a turn tries such a start again for `patience` seconds.
#[cfg(unix)]
fn with_refused_starts(home: &Home, args: &[&str], refused: &str, patience: u32) -> (std::process::Command, PathBuf) {
    let file = home.dir.path().join("refused-starts");
    std::fs::write(&file, refused).unwrap();
    let mut command = home.cmd(args);
    command.env("HARNESSMUX_TEST_REFUSE_STARTS", &file).env("HARNESSMUX_TEST_START_PATIENCE", patience.to_string());
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    (command, file)
}

/// What `t3` is started with when a turn signs in to T3 Code.
#[cfg(unix)]
const SIGN_IN: &str = "auth pairing create";

/// A home with a T3 Code whose run ends with "Done.", and its directory.
#[cfg(unix)]
fn home_with_done_t3() -> (Home, PathBuf) {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "completed", "null", 0, r#"[{"role":"assistant","runId":"r2","text":"Done."}]"#);
    (home, dir)
}

#[cfg(unix)]
fn waits_for_a_process(home: &Home) -> bool {
    notices(home, "p").iter().any(|text| text.contains("no free process"))
}

/// HARN-389: the prompt can't be sent again safely, so the turn itself waits out a reached process limit.
#[cfg(unix)]
#[test]
fn a_t3_turn_whose_sign_in_the_system_refuses_to_start_goes_on_once_a_process_is_free() {
    let (home, _dir) = home_with_done_t3();
    let args = ["run", "t3", "--name", "p", "Fix it"];
    let (mut run, file) = with_refused_starts(&home, &args, SIGN_IN, 60);
    let run = run.spawn().unwrap();
    until("wait for a process", || waits_for_a_process(&home));
    std::fs::remove_file(file).unwrap();
    let run = home.finish(run, &args);
    assert!(run.status.success(), "{}\n{}", text(&run), home.logs());
    assert!(String::from_utf8_lossy(&run.stdout).contains("Done."), "{}", text(&run));
}

#[cfg(unix)]
#[test]
fn a_t3_turn_whose_sign_in_the_system_keeps_refusing_to_start_fails_with_the_systems_error() {
    let (home, _dir) = home_with_done_t3();
    let args = ["run", "t3", "--name", "p", "Fix it"];
    let (mut run, _file) = with_refused_starts(&home, &args, SIGN_IN, 2);
    let started = Instant::now();
    let run = home.finish(run.spawn().unwrap(), &args);
    assert_eq!(run.status.code(), Some(1), "{}", text(&run));
    assert!(started.elapsed() >= Duration::from_secs(2), "{:?}", started.elapsed());
    let failed = home.wait_for("p", "turn.failed").to_string();
    assert!(failed.contains("Resource temporarily unavailable (os error "), "{failed}");
}

#[cfg(unix)]
#[test]
fn cancel_and_close_end_a_t3_turns_wait_for_a_process() {
    for command in ["cancel", "close"] {
        let (home, dir) = home_with_done_t3();
        let args = ["run", "t3", "--name", "p", "--no-wait", "Fix it"];
        let (mut run, file) = with_refused_starts(&home, &args, SIGN_IN, 60);
        let run = home.finish(run.spawn().unwrap(), &args);
        assert!(run.status.success(), "{}", text(&run));
        until("wait for a process", || waits_for_a_process(&home));
        stops_soon(&home, "p", command);
        assert!(mcp_calls(&dir, "t3_thread_launch").is_empty(), "{command}: nothing was sent");
        if command == "cancel" {
            std::fs::remove_file(file).unwrap();
            succeeds(&home, &["send", "p", "--wait", "Go on"]);
        }
    }
}

/// HARN-390: T3 Code refuses the token twice during the turn `args` starts in `home`, once `under_way`, and each new
/// sign-in waits for a free process: one notice per wait. Then the thread's run ends and the turn succeeds.
#[cfg(unix)]
fn notes_each_wait_for_a_process(home: &Home, dir: &Path, args: &[&str], under_way: impl Fn() -> bool) {
    // Refuses nothing until the turn is under way.
    let (mut turn, file) = with_refused_starts(home, args, "no such start", 60);
    let turn = turn.spawn().unwrap();
    until("the turn is under way", under_way);
    let noted = || notices(home, "p").iter().filter(|text| text.contains("no free process")).count();
    for wait in 1..=2 {
        std::fs::write(&file, SIGN_IN).unwrap();
        std::fs::write(dir.join("revoke"), "").unwrap();
        until(&format!("notice {wait}"), || noted() == wait);
        let reads = mcp_calls(dir, "t3_thread_read").len();
        // Two more tries.
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(noted(), wait, "{:?}", notices(home, "p"));
        std::fs::remove_file(&file).unwrap();
        until(&format!("a read under new sign-in {wait}"), || mcp_calls(dir, "t3_thread_read").len() > reads);
    }
    show(dir, "completed", "null", 0, WORKING);
    let turn = home.finish(turn, args);
    assert!(turn.status.success(), "{}\n{}", text(&turn), home.logs());
    assert_eq!(noted(), 2, "{:?}", notices(home, "p"));
}

#[cfg(unix)]
const WORKING: &str = r#"[{"role":"assistant","runId":"r2","text":"Working."}]"#;

/// A home with a T3 Code whose run r2 goes on, and its directory.
#[cfg(unix)]
fn home_with_working_t3() -> (Home, PathBuf) {
    let home = home(&[]);
    let dir = fake_t3(&home);
    show(&dir, "running", "\"r2\"", 0, WORKING);
    (home, dir)
}

#[cfg(unix)]
#[test]
fn a_t3_turn_that_follows_its_run_notes_each_wait_of_a_new_sign_in_for_a_process() {
    let (home, dir) = home_with_working_t3();
    let working = || home.events("p").iter().any(|e| e["type"] == "message.delta");
    notes_each_wait_for_a_process(&home, &dir, &["run", "t3", "--name", "p", "Fix it"], working);
}

#[cfg(unix)]
#[test]
fn a_t3_turn_that_waits_for_an_earlier_run_notes_each_wait_of_a_new_sign_in_for_a_process() {
    let (home, dir) = home_with_working_t3();
    succeeds(&home, &["run", "t3", "--name", "p", "--no-wait", "Fix it"]);
    home.wait_for("p", "message.delta");
    home.kill_owner("p");
    let waits = || notices(&home, "p").iter().any(|text| text.contains("waits for the T3 Code thread's run to end"));
    notes_each_wait_for_a_process(&home, &dir, &["send", "p", "--wait", "Go on"], waits);
}

/// HARN-389: a program that links the crate starts a session again when only a free process was missing.
#[cfg(unix)]
#[tokio::test]
async fn an_agent_start_the_system_refuses_has_an_error_of_its_own_type() {
    use harnessmux::{AgentTable, Error, Profile, Registry, Session, StartOptions};

    // Only a process of its own gets the refusal's environment.
    let Some(root) = std::env::var_os("HARNESSMUX_TEST_REFUSED_ACP") else {
        let dir = tempfile::tempdir().unwrap();
        let refuse = dir.path().join("refused-starts");
        std::fs::write(&refuse, "refused-agent").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "an_agent_start_the_system_refuses_has_an_error_of_its_own_type"])
            .env("HARNESSMUX_TEST_REFUSED_ACP", dir.path())
            .env("HARNESSMUX_TEST_REFUSE_STARTS", &refuse)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        assert!(dir.path().join("checked").exists(), "child test did not run");
        return;
    };
    let dir = PathBuf::from(root);
    // Not executable, so its start fails for another reason.
    let other = dir.join("no-program");
    std::fs::write(&other, "").unwrap();
    let start = async |name: &str, command: String| {
        let config = format!("[agents.fake]\nkind = \"acp\"\ncommand = {command}\nlive = false\n");
        let table = AgentTable::parse("", Some(("test".into(), &config))).unwrap();
        let options = StartOptions { name: Some(name.into()), agent: "fake".into(), cwd: dir.clone(), profile: Profile::default(), idle_ttl: None };
        let Err(error) = Session::start(Registry::new(dir.join("state")), &table, options).await else { panic!("{name} started") };
        error
    };
    let error = start("refused", r#"["sh", "refused-agent"]"#.into()).await;
    assert!(matches!(&error, Error::NoFreeProcess(_, system) if system.kind() == std::io::ErrorKind::WouldBlock), "{error:?}");
    for (name, command) in [("missing", r#"["harnessmux-no-such-program"]"#.into()), ("denied", format!("[{:?}]", other.display().to_string()))] {
        let error = start(name, command).await;
        assert!(matches!(error, Error::Agent(_)), "{name}: {error:?}");
    }
    std::fs::write(dir.join("checked"), "").unwrap();
}
