//! A completed t3 turn's token counts, read from T3 Code's own database, as neither its CLI nor its MCP tools give them
//! (owner 2026-12-27, lotar DEV-2000: read it, read-only). It is T3's internal format: whatever doesn't look as
//! expected leaves the usage empty, never a partial sum.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior};
use serde_json::Value;

use crate::event::Usage;

/// The database in T3 Code's home.
pub(super) const DATABASE: &str = "userdata/statev2.sqlite";
/// How long the database may stay locked.
const LOCK_WAIT: Duration = Duration::from_secs(2);
/// How long one read takes at most.
const READ_LIMIT: Duration = Duration::from_secs(4);
/// How long a run that has ended may lack its token counts: T3 Code may write them after it says that the run ended.
const COUNTS_WAIT: Duration = Duration::from_secs(3);
/// How long a run may go on that submitted the turn's typed result, which it does before its last reply.
const SUBMITTER_WAIT: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_millis(250);

/// Why a read gives no counts.
#[derive(Debug, PartialEq)]
enum Unread {
    /// The run that submitted the typed result goes on.
    Running(String),
    /// A run ended, but its counts aren't there.
    NoCounts(String),
    /// Another process has the database locked.
    Locked(String),
    /// Reading again doesn't help.
    Failed(String),
}

impl From<rusqlite::Error> for Unread {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy) => Self::Locked(error.to_string()),
            _ => Self::Failed(error.to_string()),
        }
    }
}

/// The token counts of `thread`'s `runs` in `database` and of the runs between them, or why there are none.
/// `typed`: the turn got a typed result, so one of the runs has it.
pub(super) async fn usage(database: PathBuf, thread: &str, runs: &HashSet<String>, typed: bool) -> Result<Usage, String> {
    // Since when the runs have ended, as far as known.
    let (started, mut ended) = (Instant::now(), Instant::now());
    let mut locked = None;
    loop {
        let (path, thread, runs) = (database.clone(), thread.to_string(), runs.clone());
        let read = tokio::task::spawn_blocking(move || read(&path, &thread, &runs, typed));
        let read = tokio::time::timeout(READ_LIMIT, read).await;
        if !matches!(read, Ok(Ok(Err(Unread::Locked(_))))) {
            locked = None;
        }
        let (why, give_up) = match read {
            Ok(Ok(Ok(usage))) => return Ok(usage),
            Ok(Ok(Err(Unread::Running(why)))) => {
                ended = Instant::now();
                (why, started.elapsed() >= SUBMITTER_WAIT)
            }
            Ok(Ok(Err(Unread::NoCounts(why)))) => (why, ended.elapsed() >= COUNTS_WAIT),
            Ok(Ok(Err(Unread::Locked(why)))) => (why, locked.get_or_insert_with(Instant::now).elapsed() >= LOCK_WAIT),
            Ok(Ok(Err(Unread::Failed(why)))) => return Err(why),
            Ok(Err(error)) => return Err(error.to_string()),
            Err(_) => return Err(format!("no answer in {} seconds", READ_LIMIT.as_secs())),
        };
        if give_up {
            return Err(why);
        }
        tokio::time::sleep(RETRY).await;
    }
}

struct Run {
    id: String,
    status: String,
    started_at: Option<String>,
    completed_at: Option<String>,
    /// When its typed result was submitted, if it has one.
    submitted_at: Option<String>,
}

impl Run {
    /// A missing time is an error: without it the sum could lack a run.
    fn new(id: String, status: String, completed_at: Option<String>, payload: &str) -> Result<Self, Unread> {
        let payload: Value = serde_json::from_str(payload).map_err(|error| Unread::Failed(format!("the run {id}: {error}")))?;
        let lacks = |key: &str| Unread::Failed(format!("the run {id} has no '{key}'"));
        let started_at = match payload.get("startedAt") {
            Some(Value::String(at)) => Some(at.clone()),
            Some(Value::Null) if status != "completed" => None,
            _ => return Err(lacks("startedAt")),
        };
        let submitted_at = match payload.get("output").filter(|output| !output.is_null()) {
            Some(output) => Some(output.get("submittedAt").and_then(Value::as_str).ok_or_else(|| lacks("submittedAt"))?.to_string()),
            None => None,
        };
        Ok(Self { id, status, started_at, completed_at, submitted_at })
    }

    /// It waits for its turn, or was cancelled before it began: no model call.
    fn never_started(&self) -> bool {
        self.status == "queued" || (self.status == "cancelled" && self.started_at.is_none())
    }

    /// When its typed result was submitted, if that was after its end: a later run did it.
    fn submitted_late(&self) -> Option<&str> {
        self.submitted_at.as_deref().filter(|at| self.completed_at.as_deref().is_some_and(|end| end < *at))
    }
}

fn read(database: &Path, thread: &str, followed: &HashSet<String>, typed: bool) -> Result<Usage, Unread> {
    let mut db = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    // `usage` waits for a lock instead: SQLite adds up the sleeps it asked for, and a busy machine sleeps longer.
    db.busy_timeout(Duration::ZERO)?;
    // One transaction, so that all rows are of one moment.
    let db = db.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let mut ordinals = Vec::new();
    for run in followed {
        let ordinal = db
            .query_row("SELECT ordinal FROM orchestration_v2_projection_runs WHERE thread_id = ?1 AND run_id = ?2", [thread, run], |row| row.get::<_, i64>(0));
        match ordinal {
            Ok(ordinal) => ordinals.push(ordinal),
            Err(rusqlite::Error::QueryReturnedNoRows) => return Err(Unread::NoCounts(format!("it doesn't have the run {run}"))),
            Err(error) => return Err(error.into()),
        }
    }
    let (Some(first), Some(last_followed)) = (ordinals.iter().min(), ordinals.iter().max()) else {
        return Err(Unread::Failed("T3 Code didn't name the turn's run".into()));
    };
    // From the turn's first run on: the turn also followed a run that began and ended between two reads of the thread.
    let mut rows = db.prepare(
        "SELECT ordinal, run_id, status, completed_at, payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1 AND ordinal >= ?2 ORDER BY ordinal",
    )?;
    let runs = rows
        .query_map((thread, first), |row| Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get::<_, String>(4)?)))?
        .map(|row| {
            let (ordinal, id, status, completed_at, payload) = row?;
            Ok((ordinal, Run::new(id, status, completed_at, &payload)?))
        })
        .collect::<Result<Vec<_>, Unread>>()?;
    let mut last = *last_followed;
    if typed && !runs.iter().any(|(ordinal, run)| *ordinal <= last && run.submitted_at.is_some()) {
        return Err(Unread::NoCounts("it doesn't have the turn's typed result".into()));
    }
    // A result submitted after its run had ended came from a later run: the last one started before it.
    for (ordinal, run) in runs.iter().filter(|(ordinal, _)| ordinal <= last_followed) {
        let Some(at) = run.submitted_late() else { continue };
        let submitter = runs.iter().rfind(|(later, run)| later > ordinal && run.started_at.as_deref().is_some_and(|start| start <= at));
        let Some((submitter, _)) = submitter else {
            return Err(Unread::Failed(format!("no later run shows as the one that submitted the typed result of the run {}", run.id)));
        };
        last = last.max(*submitter);
    }

    let mut sum = Counts::default();
    for (_, run) in runs.iter().filter(|(ordinal, run)| *ordinal <= last && !run.never_started()) {
        if run.completed_at.is_none() {
            return Err(Unread::Running(format!("the run {} hasn't ended", run.id)));
        }
        let mut turns = db.prepare(
            "SELECT turn.payload_json FROM orchestration_v2_projection_run_attempts AS attempt
             LEFT JOIN orchestration_v2_projection_provider_turns AS turn ON turn.run_attempt_id = attempt.attempt_id AND turn.thread_id = attempt.thread_id
             WHERE attempt.thread_id = ?1 AND attempt.run_id = ?2",
        )?;
        let turns = turns.query_map([thread, &run.id], |row| row.get::<_, Option<String>>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if turns.is_empty() {
            return Err(Unread::NoCounts(format!("it has no attempt of the run {}", run.id)));
        }
        for turn in turns {
            sum.add(turn.as_deref()).map_err(|why| match why {
                Unread::NoCounts(why) => Unread::NoCounts(format!("the run {} {why}", run.id)),
                Unread::Failed(why) | Unread::Running(why) | Unread::Locked(why) => Unread::Failed(format!("the run {} {why}", run.id)),
            })?;
        }
    }
    Ok(sum.usage())
}

#[derive(Default)]
struct Counts {
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
}

impl Counts {
    /// Adds a provider turn's `turnTokenUsage`. Its `otherUsage`, the subagents' tokens, has no cached and cache-write
    /// counts and is left out.
    fn add(&mut self, turn: Option<&str>) -> Result<(), Unread> {
        let turn: Value = serde_json::from_str(turn.unwrap_or("null")).map_err(|error| Unread::Failed(format!("can't be read: {error}")))?;
        let Some(usage) = turn.get("turnTokenUsage").filter(|usage| !usage.is_null()) else {
            return Err(Unread::NoCounts("has no token counts".into()));
        };
        let status = usage.get("usageStatus").and_then(Value::as_str).unwrap_or("unknown");
        if status != "complete" {
            return Err(Unread::Failed(format!("has token counts marked '{status}', not 'complete'")));
        }
        let count = |key: &str| usage.get(key).and_then(Value::as_u64).ok_or_else(|| Unread::Failed(format!("has no '{key}' in its token counts")));
        self.input += count("inputTokens")?;
        self.cached += count("cachedInputTokens")?;
        self.cache_write += count("cacheCreationTokens")?;
        self.output += count("outputTokens")?;
        Ok(())
    }

    fn usage(self) -> Usage {
        Usage {
            input_tokens: Some(self.input),
            cached_input_tokens: Some(self.cached),
            cache_write_tokens: Some(self.cache_write),
            output_tokens: Some(self.output),
            ..Usage::default()
        }
    }
}
