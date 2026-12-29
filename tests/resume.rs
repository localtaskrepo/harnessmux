#![allow(clippy::unwrap_used, reason = "test helpers outside #[test] fns")]
#![allow(clippy::disallowed_methods, reason = "tests start their processes directly")]
//! [`Session::resume`] through the library, with `harnessmux replay` as the agent: a refused `session/resume` or
//! `session/load` is [`Error::NotResumable`], any other refusal while the session starts is [`Error::Protocol`].

mod common;

use common::cargo_bin;
use harnessmux::event::EventBody;
use harnessmux::follow::Follower;
use harnessmux::{AgentTable, Error, Profile, Registry, Rules, Session, SessionRecord, StartOptions};
use serde_json::{Value, json};
use std::path::Path;

const INIT_ID: &str = "init";
const OPEN_ID: &str = "open";

/// The agent's answer to `initialize`, able to resume (`session/resume`) or only to load (`session/load`) sessions.
fn initialized(resume: bool) -> Value {
    let capabilities = if resume { json!({"sessionCapabilities": {"resume": {}}}) } else { json!({"loadSession": true}) };
    json!({"jsonrpc": "2.0", "id": INIT_ID, "result": {"protocolVersion": 1, "agentCapabilities": capabilities, "authMethods": []}})
}

fn refused(id: &str, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32002, "message": message}})
}

/// Session `s` (agent session `a-1`) saved under `dir`, of an agent that replays `recording`.
fn saved(dir: &Path, recording: &Path) -> (AgentTable, Registry) {
    let bin = cargo_bin("harnessmux").display().to_string();
    let table = format!("[agents.fake]\nkind = \"acp\"\ncommand = [{bin:?}, \"replay\", {:?}]\nlive = false\n", recording.display().to_string());
    let table = AgentTable::parse("", Some(("test".into(), &table))).unwrap();
    let registry = Registry::new(dir.join("state"));
    let mut record = SessionRecord::new("s", "fake", dir, Profile::default()).unwrap();
    record.agent_session = Some("a-1".into());
    registry.save(&record).unwrap();
    (table, registry)
}

/// Resumes session `s` (agent session `a-1`) of an agent that replays `recording` (pairs of what harnessmux sends and
/// what the agent answers).
async fn resume(recording: &[(&str, Value)]) -> Result<Session, Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.jsonl");
    let mut lines = String::new();
    for (method, answer) in recording {
        let id = answer["id"].clone();
        lines.push_str(&json!({"to": "agent", "msg": {"jsonrpc": "2.0", "id": id, "method": method}}).to_string());
        lines.push('\n');
        lines.push_str(&json!({"to": "client", "msg": answer}).to_string());
        lines.push('\n');
    }
    std::fs::write(&path, lines).unwrap();
    let (table, registry) = saved(dir.path(), &path);
    let result = Session::resume(registry, &table, "s", None).await;
    if let Ok(session) = &result {
        let _ = session.close().await;
    }
    result
}

#[tokio::test]
async fn a_refused_session_resume_is_not_resumable() {
    let error = resume(&[("initialize", initialized(true)), ("session/resume", refused(OPEN_ID, "Resource not found: a-1"))]).await.err().unwrap();
    assert!(matches!(&error, Error::NotResumable(message) if message.contains("Resource not found: a-1")), "{error:?}");
}

#[tokio::test]
async fn a_refused_session_load_is_not_resumable() {
    let error = resume(&[("initialize", initialized(false)), ("session/load", refused(OPEN_ID, "Resource not found: a-1"))]).await.err().unwrap();
    assert!(matches!(&error, Error::NotResumable(message) if message.contains("Resource not found: a-1")), "{error:?}");
}

#[tokio::test]
async fn a_refused_initialize_on_resume_is_a_protocol_error() {
    let error = resume(&[("initialize", refused(INIT_ID, "Authentication required"))]).await.err().unwrap();
    assert!(matches!(&error, Error::Protocol(message) if message.contains("Authentication required")), "{error:?}");
}

/// `session/load` replays the history as `session/update` notifications before it answers: the log already has them
/// (HARN-76).
#[tokio::test]
async fn history_replayed_by_session_load_is_not_logged_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.jsonl");
    let update = |kind: &str, text: &str| json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "a-1", "update": {"sessionUpdate": kind, "content": {"type": "text", "text": text}}}});
    let lines = [
        json!({"to": "agent", "msg": {"jsonrpc": "2.0", "id": INIT_ID, "method": "initialize"}}),
        json!({"to": "client", "msg": initialized(false)}),
        json!({"to": "agent", "msg": {"jsonrpc": "2.0", "id": OPEN_ID, "method": "session/load"}}),
        json!({"to": "client", "msg": update("user_message_chunk", "earlier prompt")}),
        json!({"to": "client", "msg": update("agent_message_chunk", "earlier reply")}),
        json!({"to": "client", "msg": {"jsonrpc": "2.0", "id": OPEN_ID, "result": {}}}),
    ];
    std::fs::write(&path, lines.iter().map(|line| line.to_string() + "\n").collect::<String>()).unwrap();
    let (table, registry) = saved(dir.path(), &path);
    let session = Session::resume(registry.clone(), &table, "s", None).await.unwrap();
    session.close().await.unwrap();
    let log = std::fs::read_to_string(registry.events_path("s")).unwrap();
    assert!(log.contains("\"how\":\"loaded\""), "{log}");
    assert!(!log.contains("earlier"), "{log}");
}

/// A killed owner's log can end anywhere, as after a full disk or a power loss; here inside a character (HARN-131).
#[tokio::test]
async fn a_resumed_owner_logs_after_a_line_that_was_cut_short() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.jsonl");
    let lines = [
        json!({"to": "agent", "msg": {"jsonrpc": "2.0", "id": INIT_ID, "method": "initialize"}}),
        json!({"to": "client", "msg": initialized(true)}),
        json!({"to": "agent", "msg": {"jsonrpc": "2.0", "id": OPEN_ID, "method": "session/resume"}}),
        json!({"to": "client", "msg": {"jsonrpc": "2.0", "id": OPEN_ID, "result": {}}}),
    ];
    std::fs::write(&path, lines.iter().map(|line| line.to_string() + "\n").collect::<String>()).unwrap();
    let (table, registry) = saved(dir.path(), &path);
    let mut before = br#"{"v":1,"ts":"t","session":"s","seq":7,"type":"notice","text":"whole"}"#.to_vec();
    before.extend(b"\n{\"v\":1,\"ts\":\"t\",\"session\":\"s\",\"seq\":8,\"type\":\"notice\",\"text\":\"\xC3");
    std::fs::write(registry.events_path("s"), &before).unwrap();

    let session = Session::resume(registry.clone(), &table, "s", None).await.unwrap();
    session.close().await.unwrap();
    let after = std::fs::read(registry.events_path("s")).unwrap();
    assert!(after.starts_with(&before), "the log is only appended to");
    let events = Follower::from_start(&registry.events_path("s")).read_new().unwrap();
    let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
    assert_eq!(seqs, (7..7 + seqs.len() as u64).collect::<Vec<_>>());
    // Every event has a line of its own; one more is the cut one.
    assert_eq!(after.iter().filter(|byte| **byte == b'\n').count(), events.len() + 1);
    assert!(matches!(events.last().unwrap().body, EventBody::SessionEnded { .. }));
}

/// amp and t3 can't hold a ban (HARN-124): the library refuses it at the start, before a session is saved, and on a
/// session saved with one.
#[tokio::test]
async fn amp_and_t3_refuse_a_ban_at_start_and_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let table =
        "[agents.amp]\nkind = \"amp\"\ncommand = [\"no-such-amp\"]\nlive = false\n[agents.t3]\nkind = \"t3\"\ncommand = [\"no-such-t3\"]\nlive = false\n";
    let table = AgentTable::parse("", Some(("test".into(), table))).unwrap();
    let registry = Registry::new(dir.path().join("state"));
    let profile = Profile { rules: Rules { confine_writes: true, ..Rules::default() }, ..Profile::default() };
    for agent in ["amp", "t3"] {
        let refused = format!("agent {agent} can't enforce --confine-writes;");
        let options = StartOptions { name: Some(agent.into()), agent: agent.into(), cwd: dir.path().to_path_buf(), profile: profile.clone(), idle_ttl: None };
        let error = Session::start(registry.clone(), &table, options).await.err().unwrap();
        assert!(matches!(&error, Error::Invalid(message) if message.contains(&refused)), "{error:?}");
        assert!(registry.load(agent).is_err(), "a refused start leaves no session");

        registry.save(&SessionRecord::new(agent, agent, dir.path(), profile.clone()).unwrap()).unwrap();
        let error = Session::resume(registry.clone(), &table, agent, None).await.err().unwrap();
        assert!(matches!(&error, Error::Invalid(message) if message.contains(&refused)), "{error:?}");
    }
}

fn request(id: &str, method: &str) -> Value {
    json!({"to": "agent", "msg": {"jsonrpc": "2.0", "id": id, "method": method}})
}

fn result(id: &str, result: &Value) -> Value {
    json!({"to": "client", "msg": {"jsonrpc": "2.0", "id": id, "result": result}})
}

fn update(update: &Value) -> Value {
    json!({"to": "client", "msg": {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "a-1", "update": update}}})
}

fn mode_update(mode: &str) -> Value {
    update(&json!({"sessionUpdate": "current_mode_update", "currentModeId": mode}))
}

/// The config options of an agent that has its mode in the older `modes` list, not among them.
fn only_model(current: &str) -> Value {
    json!([{"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": current,
            "options": [{"value": "a", "name": "A"}, {"value": "b", "name": "B"}]}])
}

fn options_update(model: &str) -> Value {
    update(&json!({"sessionUpdate": "config_option_update", "configOptions": only_model(model)}))
}

/// Resumes session `s` of an agent that starts in mode `plan` of its `modes` list and then plays `lines`; `opening` is
/// what it sends before it answers `session/load`, or None for one that has `session/resume`. `kept` is an earlier `set`.
async fn with_modes(dir: &Path, opening: Option<&[Value]>, kept: &[(&str, &str)], lines: &[Value]) -> Session {
    let path = dir.join("agent.jsonl");
    let method = if opening.is_some() { "session/load" } else { "session/resume" };
    let modes = json!({"currentModeId": "plan", "availableModes": [{"id": "plan", "name": "Plan"}, {"id": "act", "name": "Act"}]});
    let mut all = vec![request(INIT_ID, "initialize"), json!({"to": "client", "msg": initialized(opening.is_none())}), request(OPEN_ID, method)];
    all.extend_from_slice(opening.unwrap_or_default());
    all.push(result(OPEN_ID, &json!({"configOptions": only_model("a"), "modes": modes})));
    all.extend_from_slice(lines);
    std::fs::write(&path, all.iter().map(|line| line.to_string() + "\n").collect::<String>()).unwrap();
    let (table, registry) = saved(dir, &path);
    let mut record = registry.load("s").unwrap();
    record.set_options = kept.iter().map(|(option, value)| ((*option).to_string(), (*value).to_string())).collect();
    registry.save(&record).unwrap();
    Session::resume(registry, &table, "s", None).await.unwrap()
}

/// `status`'s options as `id=current`.
async fn options(session: &Session) -> Vec<String> {
    session.status().await.unwrap().options.iter().map(|option| format!("{}={}", option.id, option.current)).collect()
}

/// Sends a prompt and waits for the end of its turn.
async fn run_turn(session: &Session) {
    let mut events = session.events();
    session.send("Go on").await.unwrap();
    while !matches!(events.recv().await.unwrap().body, EventBody::TurnFinished { .. }) {}
}

/// HARN-142: `status` kept the old mode, and a list of options without the mode lost it.
#[tokio::test]
async fn a_mode_of_the_modes_list_follows_the_agents_own_changes() {
    let dir = tempfile::tempdir().unwrap();
    let end = json!({"stopReason": "end_turn"});
    let lines = [
        request("p1", "session/prompt"),
        mode_update("act"),
        result("p1", &end),
        request("p2", "session/prompt"),
        options_update("b"),
        result("p2", &end),
        request("m", "session/set_mode"),
        result("m", &json!({})),
    ];
    let session = with_modes(dir.path(), None, &[], &lines).await;
    assert_eq!(options(&session).await, ["model=a", "mode=plan"]);
    run_turn(&session).await;
    assert_eq!(options(&session).await, ["model=a", "mode=act"]);
    run_turn(&session).await;
    assert_eq!(options(&session).await, ["model=b", "mode=act"]);
    session.set("mode", "plan").await.unwrap();
    assert_eq!(options(&session).await, ["model=b", "mode=plan"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_mode_of_the_modes_list_follows_the_changes_session_load_replays() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [request("m", "session/set_mode"), result("m", &json!({}))];
    let session = with_modes(dir.path(), Some(&[mode_update("act"), options_update("b")]), &[], &lines).await;
    assert_eq!(options(&session).await, ["model=b", "mode=act"]);
    session.set("mode", "plan").await.unwrap();
    assert_eq!(options(&session).await, ["model=b", "mode=plan"]);
    session.close().await.unwrap();
}

/// An update the agent sent before it took a change is older than the change, also while the session starts.
#[tokio::test]
async fn an_update_sent_before_the_answer_to_a_change_does_not_undo_it() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        request("m1", "session/set_mode"),
        mode_update("plan"),
        result("m1", &json!({})),
        request("p", "session/prompt"),
        result("p", &json!({"stopReason": "end_turn"})),
        request("m2", "session/set_mode"),
        mode_update("act"),
        result("m2", &json!({})),
    ];
    let session = with_modes(dir.path(), None, &[("mode", "act")], &lines).await;
    // Once the turn has ended, every update sent before it is handled.
    run_turn(&session).await;
    assert_eq!(options(&session).await, ["model=a", "mode=act"]);
    session.set("mode", "plan").await.unwrap();
    assert_eq!(options(&session).await, ["model=a", "mode=plan"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn an_agent_that_can_neither_resume_nor_load_starts_anew_with_a_notice() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.jsonl");
    let lines = [
        request(INIT_ID, "initialize"),
        result(INIT_ID, &json!({"protocolVersion": 1, "agentCapabilities": {}, "authMethods": []})),
        request(OPEN_ID, "session/new"),
        result(OPEN_ID, &json!({"sessionId": "a-2"})),
        request("p", "session/prompt"),
        result("p", &json!({"stopReason": "end_turn"})),
    ];
    std::fs::write(&path, lines.iter().map(|line| line.to_string() + "\n").collect::<String>()).unwrap();
    let (table, registry) = saved(dir.path(), &path);
    let session = Session::resume(registry.clone(), &table, "s", None).await.unwrap();
    run_turn(&session).await;
    session.close().await.unwrap();
    assert_eq!(registry.load("s").unwrap().agent_session.as_deref(), Some("a-2"));
    let events = Follower::from_start(&registry.events_path("s")).read_new().unwrap();
    let notice = "fake can neither resume nor load sessions; this is a new session without the earlier turns";
    assert!(events.iter().any(|event| matches!(&event.body, EventBody::Notice { text } if text == notice)), "{events:?}");
    let started =
        |body: &EventBody| matches!(body, EventBody::SessionStarted { how, agent_session, .. } if how == "new" && agent_session.as_deref() == Some("a-2"));
    assert!(events.iter().any(|event| started(&event.body)), "{events:?}");
}
