//! Amp has no ACP server: each turn runs `amp --stream-json -x <prompt>` (later turns `amp threads continue <thread>`),
//! and its Claude-shaped JSON lines become events. Set up from Amp's docs; not run live.

use std::collections::VecDeque;
use std::process::Stdio;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use super::{Command, Report, Reporter, Start, notice_not_applied, refuse};
use crate::error::{Error, Result};
use crate::event::{EventBody, StopReason, Usage};
use crate::profile::Permissions;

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
        args.extend(["--stream-json".into(), "-x".into(), text]);
        let mut command = tokio::process::Command::new(&program);
        for name in crate::registry::GIT_HOOK_ENV {
            command.env_remove(name);
        }
        let mut child = command
            .args(&args)
            .envs(start.spec.env.iter().chain(&profile.env))
            .current_dir(&start.record.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| Error::io(format!("starting {}", program.display()), error))?;
        let stdout = child.stdout.take().ok_or_else(|| Error::Agent("amp: no stdout".into()))?;
        let stderr = child.stderr.take().ok_or_else(|| Error::Agent("amp: no stderr".into()))?;
        let errors = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut text = String::new();
            while let Ok(Some(line)) = lines.next_line().await {
                text.push_str(&line);
                text.push('\n');
            }
            text
        });
        let mut lines = BufReader::new(stdout).lines();
        let mut ended = false;
        let mut cancelled = false;
        loop {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => {
                        let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                        if let Some(id) = value.get("session_id").and_then(Value::as_str).filter(|_| thread.is_none()) {
                            thread = Some(id.to_string());
                            reporter.report(Report::AgentSession { id: id.to_string(), adapter: None });
                        }
                        for body in map_line(&value) {
                            ended |= body.ends_turn();
                            reporter.event(Some(turn), body, Some(value.clone()));
                        }
                    }
                    _ => break,
                },
                command = commands.recv() => match command {
                    Some(Command::Cancel) if !ended => {
                        let _ = child.start_kill();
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
                    Some(Command::Close) | None => {
                        let _ = child.start_kill();
                        return Ok(());
                    }
                    Some(other) => refuse(other, "amp takes no answers and has no options to set"),
                },
            }
        }
        let status = child.wait().await.map_err(|error| Error::io("waiting for amp", error))?;
        let stderr = errors.await.unwrap_or_default();
        // A turn ends once: amp's result line ended it, else the Cancel did, else amp's exit fails it.
        if cancelled && !ended {
            reporter.event(Some(turn), cancelled_turn(), None);
        } else if !ended {
            let error = format!("amp exited with {status} before finishing the turn: {}", stderr.trim());
            reporter.event(Some(turn), EventBody::failed(error), None);
        }
    }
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
                EventBody::failed(if reply.is_empty() { "amp reported an error".into() } else { reply })
            } else {
                EventBody::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage {
                        input_tokens: count("input_tokens"),
                        output_tokens: count("output_tokens"),
                        cached_input_tokens: count("cache_read_input_tokens"),
                        ..Usage::default()
                    },
                }
            });
            events
        }
        _ => Vec::new(),
    }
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

    /// HARN-69: the owner sends the next prompt at amp's result line, while amp may still run. That prompt runs once
    /// amp exits, a Cancel then goes to it (it never started amp), and every turn ends once.
    #[cfg(unix)]
    #[tokio::test]
    async fn prompts_and_cancels_between_the_result_line_and_amps_exit() {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::agents::{AgentTable, BUILTIN};
        use crate::profile::Profile;
        use crate::registry::SessionRecord;

        let dir = tempfile::tempdir().unwrap();
        let amp = dir.path().join("amp");
        // Replies with the prompt (the last argument), then stays alive a second, as amp does after its result line.
        let script =
            "#!/bin/sh\nfor last; do :; done\necho '{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"T1\",\"result\":\"'\"$last\"'\"}'\nsleep 1\n";
        std::fs::write(&amp, script).unwrap();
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
            registry: crate::registry::Registry::new(dir.path().join("state")),
        };
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (report_tx, mut report_rx) = mpsc::unbounded_channel();
        let driver = tokio::spawn(run(start, command_rx, Reporter::new(report_tx)));

        let mut events = Vec::new();
        let mut until_end = async |turn: u64| {
            let wait = std::time::Duration::from_secs(10);
            while let Ok(Some(report)) = tokio::time::timeout(wait, report_rx.recv()).await {
                if let Report::Event { turn: Some(at), body, .. } = report {
                    let ends = body.ends_turn() && at == turn;
                    events.push((at, *body));
                    if ends {
                        return;
                    }
                }
            }
            panic!("turn {turn} did not end within 10 s: {events:?}");
        };
        let prompt = |turn: u64, text: &str| command_tx.send(Command::Prompt { turn, text: text.into() }).unwrap();

        prompt(1, "one");
        until_end(1).await;
        // amp still runs: a Cancel now is for no turn, and the next prompt waits for amp's exit.
        command_tx.send(Command::Cancel).unwrap();
        prompt(2, "two");
        until_end(2).await;
        // A Cancel after the next prompt goes to that prompt, which never started amp.
        prompt(3, "four");
        command_tx.send(Command::Cancel).unwrap();
        until_end(3).await;
        command_tx.send(Command::Close).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), driver).await.unwrap().unwrap().unwrap();

        let ends: Vec<(u64, &EventBody)> = events.iter().filter(|(_, body)| body.ends_turn()).map(|(turn, body)| (*turn, body)).collect();
        assert_eq!(ends.len(), 3, "{events:?}");
        assert!(matches!(ends[0], (1, EventBody::TurnFinished { stop_reason: StopReason::EndTurn, .. })), "{events:?}");
        assert!(matches!(ends[1], (2, EventBody::TurnFinished { stop_reason: StopReason::EndTurn, .. })), "{events:?}");
        assert!(events.contains(&(2, EventBody::Message { text: "two".into() })), "{events:?}");
        assert!(matches!(ends[2], (3, EventBody::TurnFinished { stop_reason: StopReason::Cancelled, .. })), "{events:?}");
        assert!(!events.iter().any(|(_, body)| matches!(body, EventBody::Notice { .. })), "{events:?}");
    }
}
