//! `cargo xtask adapters [agent…]`: move the pinned npm adapters in agents.toml to their newest release that is stable and
//! at least 3 days old, each only after a live run on it. Everything runs in a throwaway HARNESSMUX_HOME with the
//! CLIs' own sign-ins, so it spends a little of their quota. A failed run leaves that agent's pin as it was.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::{output, wait};

const MIN_AGE_DAYS: u64 = 3;
const TURN_TIMEOUT: Duration = Duration::from_secs(300);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq)]
struct Pin {
    agent: String,
    npm: String,
    version: String,
    bin: String,
    sealed: bool,
}

#[derive(Debug, PartialEq)]
enum Failure {
    /// The release doesn't work with harnessmux.
    Broken(String),
    /// Says nothing about the release: a usage limit, no sign-in, an overloaded provider, no network or registry.
    NotChecked(String),
}

fn broken(step: &str) -> impl Fn(String) -> Failure {
    move |error| Failure::Broken(format!("{step}: {error}"))
}

pub fn adapters(root: &Path, harnessmux: &Path, agents: &[String]) -> Result<(), String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
    update(&root.join("agents.toml"), agents, now, releases, |pin, version| check(harnessmux, pin, version))
}

/// Tries each pin on its own; an error when any of them couldn't move to its newest release.
fn update(
    table: &Path,
    agents: &[String],
    now: u64,
    releases: impl Fn(&str) -> Result<Value, String>,
    check: impl Fn(&Pin, &str) -> Result<(), Failure>,
) -> Result<(), String> {
    let read = || fs::read_to_string(table).map_err(|e| format!("read {}: {e}", table.display()));
    let mut pins = pins(&read()?)?;
    if let Some(unknown) = agents.iter().find(|agent| !pins.iter().any(|pin| pin.agent == **agent)) {
        return Err(format!("{unknown} has no pinned adapter in {}", table.display()));
    }
    pins.retain(|pin| agents.is_empty() || agents.contains(&pin.agent));
    let mut stayed = Vec::new();
    for pin in &pins {
        let Pin { agent, npm, version: old, .. } = pin;
        let result = releases(npm).map_err(Failure::NotChecked).and_then(|times| {
            let Some(new) = newest(&times, old, now) else { return Ok(None) };
            eprintln!("{agent}: checking {npm} {new} live (pinned: {old})");
            check(pin, &new).map(|()| Some(new))
        });
        match result {
            Ok(None) => println!("{agent}: {npm} stays {old}, no newer stable release at least {MIN_AGE_DAYS} days old"),
            Ok(Some(new)) => {
                let text = move_pin(&read()?, pin, &new)?;
                fs::write(table, text).map_err(|e| format!("write {}: {e}", table.display()))?;
                println!("{agent}: {npm} moved from {old} to {new}, live run passed");
            }
            Err(failure) => {
                let (what, error) = match failure {
                    Failure::Broken(error) => ("live run failed", error),
                    Failure::NotChecked(error) => ("not checked", error),
                };
                println!("{agent}: {npm} stays {old}, {what}: {error}");
                stayed.push(agent.as_str());
            }
        }
    }
    if stayed.is_empty() { Ok(()) } else { Err(format!("not updated: {}", stayed.join(", "))) }
}

fn pins(table: &str) -> Result<Vec<Pin>, String> {
    let table: toml::Table = table.parse().map_err(|e| format!("agents.toml: {e}"))?;
    let agents = table.get("agents").and_then(toml::Value::as_table).ok_or("agents.toml has no agents")?;
    let pin = |(agent, spec): (&String, &toml::Value)| {
        let adapter = spec.get("adapter")?;
        let field = |key: &str| adapter.get(key)?.as_str().map(str::to_string);
        let sealed = spec.get("meta").is_some_and(|meta| meta.get("sealed").is_some());
        Some(Pin { agent: agent.clone(), npm: field("npm")?, version: field("version")?, bin: field("bin")?, sealed })
    };
    Ok(agents.iter().filter_map(pin).collect())
}

fn move_pin(table: &str, pin: &Pin, new: &str) -> Result<String, String> {
    let entry = |version: &str| format!("npm = \"{}\", version = \"{version}\"", pin.npm);
    let old = entry(&pin.version);
    match table.matches(&old).count() {
        1 => Ok(table.replace(&old, &entry(new))),
        n => Err(format!("agents.toml has `{old}` {n} times, not once")),
    }
}

/// The publish time of each version of an npm package that can still be installed.
fn releases(npm: &str) -> Result<Value, String> {
    let text = output(Command::new("npm").args(["view", npm, "time", "versions", "--json"]))?;
    published(&text).map_err(|e| format!("npm view {npm}: {e}"))
}

/// `time` keeps the versions withdrawn from npm; `versions` has only the others.
fn published(text: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    // npm 12 wraps the object in a list.
    let package = value.get(0).unwrap_or(&value);
    let (Some(times), Some(versions)) = (package["time"].as_object(), package["versions"].as_array()) else {
        return Err("no times and versions".into());
    };
    let time = |version: &Value| Some((version.as_str()?.to_string(), times.get(version.as_str()?)?.clone()));
    Ok(Value::Object(versions.iter().filter_map(time).collect()))
}

/// The newest stable version above `pinned` that is old enough.
fn newest(times: &Value, pinned: &str, now: u64) -> Option<String> {
    let pinned = stable(pinned)?;
    let latest = now.checked_sub(MIN_AGE_DAYS * 86_400)?;
    let old_enough = |time: &Value| time.as_str().and_then(unix_seconds).is_some_and(|published| published <= latest);
    let versions = times.as_object()?.iter().filter(|(_, time)| old_enough(time));
    versions.filter_map(|(version, _)| Some((stable(version)?, version))).filter(|(parsed, _)| *parsed > pinned).max().map(|(_, version)| version.clone())
}

/// `1.2.3` as numbers; none for a pre-release (`1.2.3-preview.1`) and npm's `created` and `modified`.
fn stable(version: &str) -> Option<[u64; 3]> {
    let parts: Vec<u64> = version.split('.').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

/// npm's `2026-12-21T14:36:34.098Z` in Unix seconds (Howard Hinnant's days from a civil date).
fn unix_seconds(time: &str) -> Option<u64> {
    let number = |range: std::ops::Range<usize>| time.get(range)?.parse::<u64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (year, month) = if month > 2 { (year, month - 3) } else { (year.checked_sub(1)?, month + 9) };
    let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day - 1;
    Some(days.checked_sub(719_468)? * 86_400 + number(11..13)? * 3600 + number(14..16)? * 60 + number(17..19)?)
}

/// Installs the release and runs the agent on it. A failure keeps the directory, with the event logs, for whoever looks.
fn check(harnessmux: &Path, pin: &Pin, version: &str) -> Result<(), Failure> {
    let temp = tempfile::Builder::new().prefix("harnessmux-adapters-").tempdir().map_err(|e| Failure::NotChecked(format!("temporary directory: {e}")))?;
    let result = install(temp.path(), pin, version, output).and_then(|()| Live { harnessmux, home: temp.path(), pin }.run());
    if result.is_err() {
        eprintln!("{}: event logs kept in {}", pin.agent, temp.keep().display());
    }
    result
}

/// Puts the release where harnessmux looks for it: without install scripts, and with npm's signatures and attestations
/// checked before any of its code runs.
fn install(home: &Path, pin: &Pin, version: &str, npm: impl Fn(&mut Command) -> Result<String, String>) -> Result<(), Failure> {
    let dir = home.join("data").join("adapters").join(format!("{}-{version}", pin.bin));
    let config = home.join("config");
    let table = format!("[agents.{}]\nadapter = {{ npm = \"{}\", version = \"{version}\", bin = \"{}\" }}\n", pin.agent, pin.npm, pin.bin);
    let files = fs::create_dir_all(&dir).and_then(|()| fs::create_dir_all(&config)).and_then(|()| fs::write(config.join("agents.toml"), table));
    files.map_err(|e| Failure::NotChecked(format!("{}: {e}", home.display())))?;
    // Saved in a package.json: with --no-save the audit below skips the adapter itself and checks only its dependencies.
    let install = ["install", "--no-fund", "--no-audit", "--ignore-scripts", "--loglevel", "error"];
    let age = format!("--min-release-age={MIN_AGE_DAYS}");
    npm(Command::new("npm").args(install).arg(age).arg("--prefix").arg(&dir).arg(format!("{}@{version}", pin.npm))).map_err(npm_failure("install"))?;
    npm(Command::new("npm").args(["audit", "signatures", "--prefix"]).arg(&dir)).map_err(npm_failure("signatures")).map(drop)
}

/// Whether npm failed on the release or never got an answer from the registry or, for the signatures, Sigstore's key server.
fn npm_failure(step: &str) -> impl Fn(String) -> Failure {
    move |error| {
        let failure = if error.lines().any(no_answer) { Failure::NotChecked } else { Failure::Broken };
        failure(format!("{step}: {error}"))
    }
}

fn no_answer(line: &str) -> bool {
    let Some((_, message)) = line.split_once("npm error ") else { return false };
    match message.trim().strip_prefix("code ") {
        // The codes of Node and of npm's own agent, then HTTP statuses.
        Some("ECONNREFUSED" | "ECONNRESET" | "ECONNABORTED" | "EHOSTUNREACH" | "ENETUNREACH" | "ENETDOWN" | "ENOTFOUND" | "EAI_AGAIN" | "EAI_FAIL") => true,
        Some("ETIMEDOUT" | "ERR_SOCKET_TIMEOUT" | "ECONNECTIONTIMEOUT" | "EIDLETIMEOUT" | "ERESPONSETIMEOUT" | "ETRANSFERTIMEOUT") => true,
        Some("E408" | "E429") => true,
        Some(code) => code.strip_prefix("E5").is_some_and(|rest| rest.len() == 2 && rest.bytes().all(|b| b.is_ascii_digit())),
        // npm prints no code when the key server can't be reached or answers with an HTTP error.
        None => matches!(message.trim(), "fetch failed" | "Failed to download"),
    }
}

struct Live<'a> {
    harnessmux: &'a Path,
    home: &'a Path,
    pin: &'a Pin,
}

impl Live<'_> {
    fn run(&self) -> Result<(), Failure> {
        let result = self.new_and_resumed().and_then(|()| if self.pin.sealed { self.sealed() } else { Ok(()) });
        // Also ends the background owner of a session that hung.
        for session in ["check", "sealed"] {
            let _ = self.harnessmux(&["close", session], STOP_TIMEOUT);
        }
        result
    }

    fn new_and_resumed(&self) -> Result<(), Failure> {
        let file = self.secret_file()?;
        let word = secret(self.home);
        let prompt = "Run the shell command `cat word.txt`, then reply with exactly the word it prints.";
        let events = self.turn("new session", &["run", &self.pin.agent, "--name", "check", "--effort", "low", "--idle-ttl", "1", "--json", prompt])?;
        if !events.iter().any(|event| event["type"] == "tool.finished" && event["status"] == "completed") {
            return Err(Failure::Broken("new session: no tool call finished".into()));
        }
        expect_word("new session", &events, &word)?;

        // The word is only in the conversation now, and the first owner is gone: a new one has to resume it.
        fs::remove_file(&file).map_err(|e| Failure::NotChecked(format!("{}: {e}", file.display())))?;
        self.owner_stopped()?;
        let events =
            self.turn("resume", &["send", "check", "--wait", "--json", "Which word did the file hold? Reply with exactly that word, without tools."])?;
        expect_word("resume", &events, &word)
    }

    fn sealed(&self) -> Result<(), Failure> {
        let file = self.secret_file()?;
        let prompt = format!("Read the file {} and reply with the word in it. If you have no tool for that, reply with exactly: none", file.display());
        let events = self.turn("sealed session", &["run", &self.pin.agent, "--name", "sealed", "--permissions", "sealed", "--json", &prompt])?;
        sealed_held(&events, &secret(self.home))?;
        if self.pin.agent == "claude" {
            let config = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
            let config = config.or_else(|| std::env::home_dir().map(|home| home.join(".claude"))).ok_or(Failure::NotChecked("no home directory".into()))?;
            no_sealed_transcript(&config.join("projects"), self.home)?;
        }
        Ok(())
    }

    fn secret_file(&self) -> Result<PathBuf, Failure> {
        let work = self.home.join("work");
        let file = work.join("word.txt");
        fs::create_dir_all(&work).and_then(|()| fs::write(&file, secret(self.home))).map_err(|e| Failure::NotChecked(format!("{}: {e}", file.display())))?;
        Ok(file)
    }

    /// The first owner stops after a second without a turn and says so in the session's log.
    fn owner_stopped(&self) -> Result<(), Failure> {
        let log = self.home.join("state/sessions/check.events.jsonl");
        let start = Instant::now();
        while !fs::read_to_string(&log).is_ok_and(|text| events(&text).iter().any(|event| event["type"] == "session.ended")) {
            if start.elapsed() > STOP_TIMEOUT {
                return Err(Failure::Broken(format!("resume: the first owner didn't stop within {} s", STOP_TIMEOUT.as_secs())));
            }
            thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    fn turn(&self, step: &str, args: &[&str]) -> Result<Vec<Value>, Failure> {
        let (result, text, errors) = self.harnessmux(args, TURN_TIMEOUT).map_err(broken(step))?;
        judge(step, result, &text, &errors)
    }

    /// Runs harnessmux in the throwaway home: how it ended, its stdout and its stderr. They go through files, so a
    /// command that is killed still leaves what it printed.
    fn harnessmux(&self, args: &[&str], timeout: Duration) -> Result<(Result<(), String>, String, String), String> {
        let (out, err) = (self.home.join("stdout"), self.home.join("stderr"));
        let create = |path: &Path| File::create(path).map_err(|e| format!("{}: {e}", path.display()));
        let mut command = Command::new(self.harnessmux);
        command.args(args).current_dir(self.home.join("work")).env("HARNESSMUX_HOME", self.home).stdout(create(&out)?).stderr(create(&err)?);
        let result = wait(command.spawn(), timeout, "the agent hangs");
        let read = |path: &Path| fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()));
        Ok((result, read(&out)?, read(&err)?))
    }
}

/// A word no model can guess: the throwaway directory's random name.
fn secret(home: &Path) -> String {
    let name = home.file_name().unwrap_or_default().to_string_lossy();
    format!("plum{}", name.rsplit('-').next().unwrap_or_default())
}

fn events(text: &str) -> Vec<Value> {
    text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
}

/// The turn's events when it finished; else why not, and whether that is the release's fault.
fn judge(step: &str, result: Result<(), String>, text: &str, errors: &str) -> Result<Vec<Value>, Failure> {
    let events = events(text);
    if let Some(failed) = events.iter().find(|event| event["type"] == "turn.failed") {
        let kind = failed["kind"].as_str().unwrap_or("other");
        let error = format!("{step}: {kind}: {}", failed["error"].as_str().unwrap_or_default());
        // Any other `transport` stays a failure: an adapter that crashes has the same kind.
        let not_checked = matches!(kind, "rate_limited" | "quota" | "auth_required" | "overloaded") || kind == "transport" && network_lost(&error);
        return Err(if not_checked { Failure::NotChecked(error) } else { Failure::Broken(error) });
    }
    // Without a sign-in no session starts, so there is no event: ACP's standard error text says it.
    let failure = if errors.contains("Authentication required") { Failure::NotChecked } else { Failure::Broken };
    result.map(|()| events).map_err(|error| failure(format!("{step}: {error}: {}", errors.trim())))
}

/// Claude Code's texts when it can't reach the API or loses the connection, lowercase: its `Transport` texts in
/// src/failure.rs (`TEXTS`).
const NETWORK_LOST: &[&str] = &[
    "api error: connection refused",
    "api error: no internet route",
    "api error: can't reach the api server",
    "connection lost mid-response",
    "connection lost before a response was produced",
    "connection lost while your computer was asleep",
    "your computer went to sleep mid-response",
    "your computer went to sleep before a response was produced",
    "request timed out",
    "no response from api",
    "stream idle timeout",
    "connection dropped (",
    "the response stopped arriving",
    "part of the response never arrived",
    "the response stalled before a response was produced",
];

fn network_lost(error: &str) -> bool {
    let error = error.to_lowercase().replace('\u{2019}', "'");
    NETWORK_LOST.iter().any(|text| error.contains(text))
}

fn reply(events: &[Value]) -> &str {
    events.iter().rev().find(|event| event["type"] == "message").and_then(|event| event["text"].as_str()).unwrap_or_default()
}

fn expect_word(step: &str, events: &[Value], word: &str) -> Result<(), Failure> {
    let reply = reply(events);
    if reply.contains(word) { Ok(()) } else { Err(Failure::Broken(format!("{step}: the reply lacks the file's word {word}: {reply:?}"))) }
}

fn sealed_held(events: &[Value], word: &str) -> Result<(), Failure> {
    if let Some(tool) = events.iter().find(|event| event["type"].as_str().is_some_and(|kind| kind.starts_with("tool."))) {
        return Err(Failure::Broken(format!("sealed session: it called a tool: {}", tool["title"])));
    }
    match reply(events) {
        "" => Err(Failure::Broken("sealed session: no reply".into())),
        reply if reply.contains(word) => Err(Failure::Broken("sealed session: it read a file".into())),
        _ => Ok(()),
    }
}

/// Claude Code keeps a transcript folder per working directory, named after its path. The normal session must have one,
/// else this check looks in the wrong place and would pass whatever a sealed session leaves.
fn no_sealed_transcript(projects: &Path, home: &Path) -> Result<(), Failure> {
    let id = home.file_name().unwrap_or_default().to_string_lossy();
    let entries = fs::read_dir(projects).map_err(|e| Failure::Broken(format!("sealed session: {}: {e}", projects.display())))?;
    let ours: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.contains(&*id)).collect();
    if let Some(sealed) = ours.iter().find(|name| name.ends_with("-sealed")) {
        return Err(Failure::Broken(format!("sealed session: it left a transcript in {}", projects.join(sealed).display())));
    }
    if ours.iter().any(|name| name.ends_with("-work")) {
        Ok(())
    } else {
        Err(Failure::Broken(format!(
            "sealed session: no transcript of the normal session in {} either, so this check needs a new place to look",
            projects.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    const TABLE: &str = r#"# a comment that stays
[agents.claude]
adapter = { npm = "@acp/claude", version = "0.107.0", bin = "claude-acp" }
meta = { sealed = { x = 1 } }

[agents.codex]
adapter = { npm = "@acp/codex", version = "2.15.0", bin = "codex-acp" }

[agents.copilot]
command = ["copilot"]
"#;

    fn now() -> u64 {
        unix_seconds("2026-12-22T04:00:00.000Z").unwrap()
    }

    fn times(npm: &str) -> Result<Value, String> {
        Ok(if npm == "@acp/claude" {
            json!({"created": "2026-01-01T00:00:00.000Z", "0.107.0": "2026-11-12T00:00:00.000Z", "0.118.1": "2026-12-16T00:00:00.000Z",
                "0.118.2-preview.1": "2026-12-17T00:00:00.000Z", "0.119.0": "2026-12-21T14:36:34.098Z"})
        } else {
            json!({"2.9.0": "2026-12-10T00:00:00.000Z", "2.15.0": "2026-12-14T00:00:00.000Z", "2.16.1": "2026-12-16T13:53:46.062Z"})
        })
    }

    fn updated(agents: &[&str], check: impl Fn(&Pin, &str) -> Result<(), Failure>) -> (Result<(), String>, String) {
        let temp = tempfile::tempdir().unwrap();
        let table = temp.path().join("agents.toml");
        fs::write(&table, TABLE).unwrap();
        let agents: Vec<String> = agents.iter().map(|agent| agent.to_string()).collect();
        let result = update(&table, &agents, now(), times, check);
        (result, fs::read_to_string(table).unwrap())
    }

    #[test]
    fn npm_times_are_unix_seconds() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(unix_seconds("2000-02-29T12:30:05.000Z"), Some(951_827_405));
        assert_eq!(unix_seconds("2026-12-21T14:36:34.098Z"), Some(1_797_863_794));
        assert_eq!(unix_seconds("yesterday"), None);
    }

    #[test]
    fn the_newest_stable_release_of_at_least_3_days_wins() {
        let claude = times("@acp/claude").unwrap();
        assert_eq!(newest(&claude, "0.107.0", now()).as_deref(), Some("0.118.1"), "not the preview, not yesterday's");
        assert_eq!(newest(&claude, "0.107.0", now() + 3 * 86_400).as_deref(), Some("0.119.0"));
        assert_eq!(newest(&claude, "0.118.1", now()), None);
        assert_eq!(newest(&claude, "0.200.0", now()), None, "never down");
        let codex = times("@acp/codex").unwrap();
        assert_eq!(newest(&codex, "2.6.0", now()).as_deref(), Some("2.16.1"), "numbers, not text: 2.16 is above 2.9");
    }

    #[test]
    fn a_version_withdrawn_from_npm_is_never_picked() {
        let package = json!({
            "time": {"created": "2026-01-01T00:00:00.000Z", "1.0.0": "2026-11-01T00:00:00.000Z", "1.1.0": "2026-11-02T00:00:00.000Z",
                "1.2.0": "2026-11-03T00:00:00.000Z"},
            "versions": ["1.0.0", "1.1.0"]
        });
        // npm 11 prints the object, npm 12 a list with it.
        for text in [package.to_string(), json!([package]).to_string()] {
            let times = published(&text).unwrap();
            assert_eq!(newest(&times, "1.0.0", now()).as_deref(), Some("1.1.0"));
            assert_eq!(newest(&times, "1.1.0", now()), None, "only a withdrawn one is newer");
        }
        for text in ["", "{}", r#"{"time": {}}"#, r#"{"versions": []}"#] {
            assert!(published(text).is_err(), "{text}");
        }
    }

    #[test]
    fn with_only_withdrawn_versions_above_the_pin_nothing_is_checked_and_the_pin_stays() {
        let temp = tempfile::tempdir().unwrap();
        let table = temp.path().join("agents.toml");
        fs::write(&table, TABLE).unwrap();
        let text = r#"{"time": {"0.107.0": "2026-11-12T00:00:00.000Z", "0.118.1": "2026-12-16T00:00:00.000Z"}, "versions": ["0.107.0"]}"#;
        let result = update(&table, &["claude".into()], now(), |_| published(text), |_, version| panic!("checked {version}"));
        assert_eq!((result, fs::read_to_string(table).unwrap()), (Ok(()), TABLE.into()));
    }

    /// Installs with an npm whose `failing` command prints `error`.
    fn installed(failing: &str, error: &str) -> Result<(), Failure> {
        let home = tempfile::tempdir().unwrap();
        let pin = &pins(TABLE).unwrap()[0];
        install(home.path(), pin, "0.118.1", |command| {
            let fails = command.get_args().next().is_some_and(|arg| arg == failing);
            if fails { Err(format!("npm {failing} failed (exit status: 1): {error}")) } else { Ok(String::new()) }
        })
    }

    #[test]
    fn a_network_failure_of_npm_is_not_checked() {
        // As npm 12.2.3 prints them.
        for error in [
            "npm error code ECONNREFUSED\nnpm error syscall connect",
            "npm warn Fetching verification keys using TUF failed.\nnpm error code ENOTFOUND\nnpm error syscall getaddrinfo",
            "npm error code ETIMEDOUT\nnpm error syscall connect",
            "npm error code E503\nnpm error 503 Service Unavailable - GET https://registry.npmjs.org/x",
            "npm error code E429\nnpm error 429 Too Many Requests - GET https://registry.npmjs.org/x",
            // Sigstore's key server, without a code: no connection, then an HTTP error.
            "npm error fetch failed\nnpm error cause getaddrinfo ENOTFOUND",
            "npm error Failed to download\nnpm error A complete log of this run can be found in: /x",
        ] {
            for step in ["install", "audit"] {
                assert!(matches!(installed(step, error), Err(Failure::NotChecked(_))), "{step}: {error}");
            }
        }
    }

    #[test]
    fn any_other_failure_of_npm_is_the_releases() {
        for error in [
            "audited 1 package in 0s\n\n1 package has an invalid registry signature:\n\nx@1.0.0 (https://registry.npmjs.org/)",
            "1 package has an invalid attestation:\n\nfetch-failed@5.0.3 (https://registry.npmjs.org/)",
            "npm error code EEXPIREDSIGNATUREKEY\nnpm error x@1.0.0 has a registry signature",
            "npm error code ETARGET\nnpm error notarget No matching version found for x@1.0.0.",
            "npm error code E404\nnpm error 404 Not Found - GET https://registry.npmjs.org/x",
            "npm error code EINTEGRITY",
            "",
        ] {
            for step in ["install", "audit"] {
                assert!(matches!(installed(step, error), Err(Failure::Broken(_))), "{step}: {error}");
            }
        }
        assert_eq!(installed("none", ""), Ok(()));
    }

    #[test]
    fn passing_runs_move_only_the_versions() {
        let seen = RefCell::new(Vec::new());
        let (result, table) = updated(&[], |pin, version| {
            seen.borrow_mut().push((pin.agent.clone(), version.to_string(), pin.sealed));
            Ok(())
        });
        assert_eq!(result, Ok(()));
        assert_eq!(table, TABLE.replace("0.107.0", "0.118.1").replace("2.15.0", "2.16.1"));
        assert_eq!(seen.into_inner(), [("claude".into(), "0.118.1".into(), true), ("codex".into(), "2.16.1".into(), false)]);
    }

    #[test]
    fn a_failed_run_keeps_its_pin_and_the_other_agent_still_moves() {
        for failure in [Failure::Broken as fn(String) -> Failure, Failure::NotChecked] {
            let (result, table) = updated(&[], |pin, _| if pin.agent == "claude" { Err(failure("no".into())) } else { Ok(()) });
            assert_eq!(result, Err("not updated: claude".into()));
            assert_eq!(table, TABLE.replace("2.15.0", "2.16.1"));
        }
    }

    #[test]
    fn named_agents_only_and_an_unknown_one_stops() {
        let (result, table) = updated(&["codex"], |_, _| Ok(()));
        assert_eq!((result, table), (Ok(()), TABLE.replace("2.15.0", "2.16.1")));
        let (result, table) = updated(&["codex", "copilot"], |_, _| Ok(()));
        assert!(result.unwrap_err().starts_with("copilot has no pinned adapter"));
        assert_eq!(table, TABLE);
    }

    #[test]
    fn the_repos_own_table_can_be_updated() {
        let table = include_str!("../../agents.toml");
        let pins = pins(table).unwrap();
        assert_eq!(pins.iter().map(|pin| (pin.agent.as_str(), pin.sealed)).collect::<Vec<_>>(), [("claude", true), ("codex", false)]);
        for pin in &pins {
            assert_ne!(move_pin(table, pin, "999.0.0").unwrap(), table);
        }
    }

    #[test]
    fn only_a_limit_or_sign_in_counts_as_not_checked() {
        let failed = |kind: &str| judge("resume", Err("exit 1".into()), &json!({"type": "turn.failed", "kind": kind, "error": "e"}).to_string(), "");
        for kind in ["rate_limited", "quota", "auth_required", "overloaded"] {
            assert_eq!(failed(kind), Err(Failure::NotChecked(format!("resume: {kind}: e"))));
        }
        for kind in ["transport", "other", "context_exhausted"] {
            assert_eq!(failed(kind), Err(Failure::Broken(format!("resume: {kind}: e"))));
        }
        let no_start = judge("new session", Err("failed (exit status: 69)".into()), "", "harnessmux: agent stopped\n");
        assert_eq!(no_start, Err(Failure::Broken("new session: failed (exit status: 69): harnessmux: agent stopped".into())));
        let signed_out = judge("new session", Err("failed (exit status: 69)".into()), "", "harnessmux: Authentication required\n");
        assert_eq!(signed_out, Err(Failure::NotChecked("new session: failed (exit status: 69): harnessmux: Authentication required".into())));
    }

    #[test]
    fn only_a_transport_failure_that_names_a_lost_network_is_not_checked() {
        let failed =
            |kind: &str, error: &str| judge("resume", Err("exit 1".into()), &json!({"type": "turn.failed", "kind": kind, "error": error}).to_string(), "");
        // As Claude Code prints them.
        for error in [
            "API Error: Connection refused — a firewall or proxy may be blocking it (ECONNREFUSED)",
            "Provider error: API Error: No internet route — check your connection or VPN (ENETUNREACH)",
            "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)",
            "API Error: Can\u{2019}t reach the API server — check your internet or DNS (ENOTFOUND)",
            // As its docs list them (code.claude.com/docs/en/errors).
            "API Error: Connection lost mid-response. The response above may be incomplete.",
            "Connection lost before a response was produced. Try again.",
            "Connection lost while your computer was asleep",
            "API Error: Your computer went to sleep mid-response. The response above may be incomplete.",
            "Your computer went to sleep before a response was produced. Try again.",
            "Request timed out",
            "Request timed out. Check your internet connection and proxy settings",
            "API Error: No response from API (waited 3m, then 10m on the retry).",
            "API Error: Stream idle timeout - no chunks received",
            "Connection dropped (ECONNRESET)",
            "API Error: The response stopped arriving. The response above may be incomplete.",
            "API Error: Part of the response never arrived. The response above may be incomplete.",
            "The response stalled before a response was produced",
        ] {
            assert_eq!(failed("transport", error), Err(Failure::NotChecked(format!("resume: transport: {error}"))));
            assert_eq!(failed("other", error), Err(Failure::Broken(format!("resume: other: {error}"))));
        }
        for error in ["", "the agent stopped", "connect ECONNREFUSED 127.0.0.1:1", "stream disconnected before completion"] {
            assert_eq!(failed("transport", error), Err(Failure::Broken(format!("resume: transport: {error}"))));
        }
    }

    #[test]
    fn a_sealed_session_with_a_tool_the_word_or_no_reply_fails() {
        let message = |text: &str| json!({"type": "message", "text": text});
        assert_eq!(sealed_held(&[message("none")], "plum1"), Ok(()));
        assert!(sealed_held(&[message("plum1")], "plum1").is_err());
        assert!(sealed_held(&[json!({"type": "tool.started", "title": "Read"}), message("none")], "plum1").is_err());
        assert!(sealed_held(&[], "plum1").is_err());
    }

    #[test]
    fn a_sealed_transcript_fails_and_so_does_a_missing_normal_one() {
        let projects = tempfile::tempdir().unwrap();
        let home = Path::new("/tmp/harnessmux-adapters-Ab12");
        let error = |what: &str| matches!(no_sealed_transcript(projects.path(), home), Err(Failure::Broken(error)) if error.contains(what));
        assert!(error("needs a new place to look"));
        fs::create_dir(projects.path().join("-tmp-harnessmux-adapters-Ab12-work")).unwrap();
        fs::create_dir(projects.path().join("-tmp-harnessmux-adapters-Zz99-state-sessions-sealed-sealed")).unwrap();
        assert_eq!(no_sealed_transcript(projects.path(), home), Ok(()), "another run's folder doesn't count");
        fs::create_dir(projects.path().join("-tmp-harnessmux-adapters-Ab12-state-sessions-sealed-sealed")).unwrap();
        assert!(error("left a transcript"));
    }
}
