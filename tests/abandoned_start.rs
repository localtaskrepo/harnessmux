#![cfg(unix)]
#![allow(clippy::disallowed_methods, reason = "tests start their processes directly")]
//! A caller that drops [`Session::start`] before the agent is ready ends the agent (HARN-54), removes the socket file
//! with its directory under /tmp (HARN-239) and clears the record's owner (HARN-72).

use std::time::Duration;

use harnessmux::{AgentTable, Profile, Registry, Session, StartOptions};

/// Whether `pid` runs (a zombie waiting to be reaped counts as ended).
fn running(pid: &str) -> bool {
    let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", pid]).output().expect("ps runs");
    let stat = String::from_utf8_lossy(&out.stdout);
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

#[tokio::test]
async fn dropping_start_ends_an_agent_that_never_answers() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("agent.pid");
    // Writes its pid, then never answers `initialize`.
    let script = format!("echo $$ > {:?}; exec sleep 60", pid_file.display().to_string());
    let table = format!("[agents.hung]\nkind = \"acp\"\ncommand = [\"sh\", \"-c\", {script:?}]\nlive = false\n");
    let table = AgentTable::parse("", Some(("test".into(), &table))).unwrap();
    // So deep that its sockets get a directory under /tmp.
    let registry = Registry::new(dir.path().join("d".repeat(100)));
    let options = StartOptions { name: Some("s".into()), agent: "hung".into(), cwd: dir.path().into(), profile: Profile::default(), idle_ttl: None };

    let start = Session::start(registry.clone(), &table, options);
    assert!(tokio::time::timeout(Duration::from_secs(2), start).await.is_err(), "the hung agent never gets ready");
    assert!(!std::path::Path::new(&registry.socket_name("s")).exists(), "the socket file is removed");
    assert!(!std::path::Path::new(&registry.socket_name("s")).parent().unwrap().exists(), "and its directory");
    assert_eq!(registry.load("s").unwrap().owner_pid, None, "the record names no owner");
    let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();

    for _ in 0..50 {
        if !running(&pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("agent {pid} still runs after the start future was dropped");
}
