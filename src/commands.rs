//! The CLI's commands, on top of the library.

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args;
use harnessmux::client::{self, DEFAULT_IDLE_TTL};
use harnessmux::error::note_err;
use harnessmux::follow::Follower;
use harnessmux::ipc::Request;
use harnessmux::profile::{check_schema, parse_mcp_file};
use harnessmux::watch::ProjectWatch;
use harnessmux::{AgentTable, Error, Event, EventBody, Profile, Registry, Result, Rules, Session, SessionState, StartOptions, capabilities, mcp, replay};

use super::{Command, ProjectArg, PromptArgs};

#[derive(Args)]
pub struct RunArgs {
    /// The agent: claude, codex, copilot, gemini, cursor, droid, opencode, kilo, antigravity, amp, t3 (see capabilities).
    agent: String,
    #[command(flatten)]
    prompt: PromptArgs,
    /// Session name (letters, digits, '.', '_', '-'); defaults to <agent>-<date>-<time>, with -2, -3, … when
    /// that is taken.
    #[arg(long)]
    name: Option<String>,
    /// Working directory; defaults to the current one.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// A model the agent lists (`status` and `capabilities <agent>` show them).
    #[arg(long)]
    model: Option<String>,
    /// low, medium, high, xhigh or max.
    #[arg(long)]
    effort: Option<String>,
    /// sealed (no tools, MCP servers, instructions or memory, in an empty folder; claude only), read-only, workspace
    /// (default) or full.
    #[arg(long)]
    permissions: Option<String>,
    /// What to do with the agent's permission requests: deny, allow-reads, allow, ask (wait for `answer`). Default:
    /// allow-reads for read-only, allow otherwise.
    #[arg(long)]
    on_permission: Option<String>,
    /// Refuse a shell command, e.g. "git push" (repeatable).
    #[arg(long = "deny-command", value_name = "COMMAND")]
    deny_commands: Vec<String>,
    /// Allow a tool by the agent's name for it without the policy; a trailing * matches a prefix (repeatable).
    #[arg(long = "allow-tool", value_name = "TOOL")]
    allow_tools: Vec<String>,
    /// Refuse a tool, matched like --allow-tool (repeatable).
    #[arg(long = "deny-tool", value_name = "TOOL")]
    deny_tools: Vec<String>,
    /// Refuse edits outside the working directory and --add-dir directories.
    #[arg(long)]
    confine_writes: bool,
    /// Another config option of the agent, as id=value (repeatable).
    #[arg(long = "option", value_name = "ID=VALUE")]
    options: Vec<String>,
    /// MCP servers for the session: a JSON file in the {"mcpServers": {...}} format; ${VAR} and ${VAR:-default} are
    /// filled in.
    #[arg(long)]
    mcp: Option<PathBuf>,
    /// Another directory the agent may use (repeatable).
    #[arg(long = "add-dir")]
    add_dirs: Vec<PathBuf>,
    /// Environment for the agent, as NAME=VALUE (repeatable).
    #[arg(long = "env", value_name = "NAME=VALUE")]
    env: Vec<String>,
    /// t3: the T3 Code provider instance for --model (claudeAgent, codex).
    #[arg(long)]
    provider: Option<String>,
    /// t3: start the thread in a new git worktree based on this branch, tag or commit.
    #[arg(long)]
    worktree: Option<String>,
    /// t3: the branch for that worktree.
    #[arg(long)]
    branch: Option<String>,
    /// t3: run the thread on this linked T3 Code environment, by id or label (`t3 environment list`).
    #[arg(long, value_name = "ID|LABEL")]
    environment: Option<String>,
    /// Session title (t3 thread title).
    #[arg(long)]
    title: Option<String>,
    /// t3, claude: a JSON Schema file the turn's result must match; the result comes as a turn.output event.
    #[arg(long, value_name = "FILE")]
    output_schema: Option<PathBuf>,
    /// Print events as JSON lines.
    #[arg(long)]
    json: bool,
    /// Don't wait for the first turn; print the session name.
    #[arg(long)]
    no_wait: bool,
    /// Write every ACP message to this file (for `harnessmux replay` and tests). ACP agents only: not amp or t3.
    #[arg(long)]
    record: Option<PathBuf>,
    /// Stop the agent after this many seconds without a turn; the session stays resumable (0: never).
    #[arg(long, default_value_t = DEFAULT_IDLE_TTL.as_secs())]
    idle_ttl: u64,
}

fn pairs(raw: &[String], what: &str) -> Result<BTreeMap<String, String>> {
    raw.iter()
        .map(|item| {
            item.split_once('=')
                .filter(|(key, _)| !key.is_empty())
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .ok_or_else(|| Error::Invalid(format!("{what} {item:?}: write it as name=value")))
        })
        .collect()
}

/// The prompt, if one is given. An empty one is refused: `cmd | harnessmux run claude -` would spend a turn when `cmd` fails.
fn read_prompt(args: &PromptArgs) -> Result<Option<String>> {
    let (text, what) = match (&args.file, args.prompt.as_deref()) {
        (Some(file), _) => {
            let text = std::fs::read_to_string(file).map_err(|error| Error::io(format!("reading {}", file.display()), error))?;
            (text, format!("the prompt in {}", file.display()))
        }
        (None, Some("-")) => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text).map_err(|error| Error::io("reading the prompt from stdin", error))?;
            (text, "the prompt from stdin".to_string())
        }
        (None, Some(text)) => (text.to_string(), "the prompt".to_string()),
        (None, None) => return Ok(None),
    };
    if text.trim().is_empty() {
        return Err(Error::Invalid(format!("{what} is empty")));
    }
    Ok(Some(text))
}

fn read_schema(file: &Path) -> Result<serde_json::Value> {
    let text = std::fs::read_to_string(file).map_err(|error| Error::io(format!("reading {}", file.display()), error))?;
    let invalid = |what: String| Error::Invalid(format!("--output-schema {}: {what}", file.display()));
    let schema = serde_json::from_str(&text).map_err(|error| invalid(format!("not JSON: {error}")))?;
    check_schema(&schema).map_err(|error| invalid(error.to_string()))?;
    Ok(schema)
}

fn profile(args: &RunArgs) -> Result<Profile> {
    let mut profile = Profile {
        model: args.model.clone(),
        effort: args.effort.as_deref().map(str::parse).transpose()?,
        permissions: args.permissions.as_deref().map(str::parse).transpose()?.unwrap_or_default(),
        on_permission: args.on_permission.as_deref().map(str::parse).transpose()?,
        rules: Rules {
            deny_commands: args.deny_commands.clone(),
            allow_tools: args.allow_tools.clone(),
            deny_tools: args.deny_tools.clone(),
            confine_writes: args.confine_writes,
        },
        options: pairs(&args.options, "--option")?,
        env: pairs(&args.env, "--env")?,
        provider: args.provider.clone(),
        worktree_base: args.worktree.clone(),
        branch: args.branch.clone(),
        environment: args.environment.clone(),
        title: args.title.clone(),
        output_schema: args.output_schema.as_deref().map(read_schema).transpose()?,
        ..Profile::default()
    };
    for dir in &args.add_dirs {
        profile.add_dirs.push(std::path::absolute(dir).map_err(|error| Error::io(format!("directory {}", dir.display()), error))?);
    }
    if let Some(file) = &args.mcp {
        let text = std::fs::read_to_string(file).map_err(|error| Error::io(format!("reading {}", file.display()), error))?;
        // `--env` is the agent's environment on top of the inherited one, so it wins here too.
        let var = |name: &str| profile.env.get(name).cloned().map_or_else(|| std::env::var(name), Ok);
        let read = parse_mcp_file(&text, var).map_err(|error| Error::Invalid(format!("--mcp {}: {error}", file.display())))?;
        if !read.ignored.is_empty() {
            let ignored: Vec<String> = read.ignored.iter().map(|(server, keys)| format!("{} of server {server}", keys.join(", "))).collect();
            note_err(format_args!("{}", visible_line(&format!("note: --mcp {}: ignored keys: {}", file.display(), ignored.join("; ")))));
        }
        profile.mcp_servers = read.servers;
    }
    Ok(profile)
}

fn ttl(seconds: u64) -> Option<Duration> {
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

/// The idle time of a `serve`: its `--idle-ttl`, else the session record's, else the default.
fn owner_ttl(given: Option<u64>, saved: Option<u64>) -> Option<Duration> {
    ttl(given.or(saved).unwrap_or(DEFAULT_IDLE_TTL.as_secs()))
}

/// The exit code when the reader of stdout goes away before everything is printed: what a shell reports for a program
/// that SIGPIPE ended (128 + 13), on every platform.
const STDOUT_CLOSED: u8 = 141;

fn write_out(text: std::fmt::Arguments) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_fmt(text)?;
    stdout.flush()
}

/// Prints text to stdout, on a terminal through [`visible_text`]; a pipe or file gets it unchanged.
fn print_out(text: std::fmt::Arguments) {
    end_unless_written(if std::io::stdout().is_terminal() { write_out(format_args!("{}", visible_text(&text.to_string()))) } else { write_out(text) });
}

/// Prints a line of JSON to stdout, unchanged also on a terminal.
fn print_json(json: impl std::fmt::Display) {
    end_unless_written(write_out(format_args!("{json}\n")));
}

/// Ends the process when stdout couldn't be written: quietly when its reader went away. A session's turns run in its
/// owner, another process, and go on.
fn end_unless_written(written: std::io::Result<()>) {
    let Err(error) = written else { return };
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        std::process::exit(STDOUT_CLOSED.into());
    }
    let error = Error::io("writing to stdout", error);
    note_error(&error);
    std::process::exit(error.exit_code().into());
}

/// Prints an error to stderr. It can hold an agent's text, and several lines.
pub fn note_error(error: &Error) {
    note_err(format_args!("harnessmux: {}", visible_text(&error.to_string())));
}

/// `text` with the characters `hide` picks written out (`\r`, `\x1b`, `\u{9b}`): a terminal obeys control characters, so
/// an agent's text could erase what stands before it, or set the clipboard.
fn escape(text: &str, hide: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            _ if !hide(c) => out.push(c),
            '\r' | '\n' | '\t' => out.extend(c.escape_default()),
            '\0'..='\x7f' => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            _ => out.extend(c.escape_unicode()),
        }
    }
    out
}

/// Text of several lines for a terminal: line breaks and tabs stay.
fn visible_text(text: &str) -> String {
    escape(&text.replace("\r\n", "\n"), |c| c.is_control() && !matches!(c, '\n' | '\t'))
}

/// Text for a single line, so a line break in it can't fake another one. Also written out are the characters that
/// reverse the reading direction: they can show a command as another one.
fn visible_line(text: &str) -> String {
    escape(text, |c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

/// `print!` through [`print_out`].
macro_rules! out {
    ($($text:tt)*) => { print_out(format_args!($($text)*)) };
}

/// `println!` through [`print_out`].
macro_rules! outln {
    () => { print_out(format_args!("\n")) };
    ($($text:tt)*) => { print_out(format_args!("{}\n", format_args!($($text)*))) };
}

pub async fn dispatch(command: Command) -> Result<u8> {
    let registry = Registry::default();
    match command {
        Command::Run(args) => run(&registry, *args).await,
        Command::Send { name, prompt, wait, json } => {
            let prompt = read_prompt(&prompt)?.ok_or_else(|| Error::Invalid("send needs a prompt (an argument, - for stdin, or -f FILE)".into()))?;
            let mut follower = Follower::from_end(&client::events_path(&registry, &name)?);
            let turn = client::send(&registry, &name, &prompt).await?;
            if !wait {
                outln!("{turn}");
                return Ok(0);
            }
            print_turn(&registry, &name, &mut follower, turn, json).await
        }
        Command::Attach { name, from_start, json, project } => attach(&registry, name, from_start, json, project).await,
        Command::Resume { name, follow } => {
            if follow {
                client::ensure_owner_following(&registry, &name).await?;
            } else {
                client::ensure_owner(&registry, &name).await?;
            }
            outln!("{name}");
            Ok(0)
        }
        Command::Cancel { name } => simple(&registry, &name, Request::Cancel).await,
        Command::Answer { name, request, option } => simple(&registry, &name, Request::Answer { request, option }).await,
        Command::Set { name, option, value } => {
            client::set(&registry, &name, &option, &value).await?;
            Ok(0)
        }
        Command::List { json, project } => list(&registry, json, project).await,
        Command::Status { name, json } => status(&registry, &name, json).await,
        Command::Close { name, forget } => close(&registry, &name, forget).await,
        Command::Prune { older_than, dry_run } => {
            // Printed as removed: after a delete error, what went before is still listed.
            // Without a reader it still deletes the rest.
            let mut written = Ok(());
            let older_than = Duration::from_secs(older_than.saturating_mul(86_400));
            let mut print = |item| {
                if written.is_ok() {
                    written = match item {
                        harnessmux::Pruned::Session(name) => write_out(format_args!("{name}\n")),
                        harnessmux::Pruned::File(path) | harnessmux::Pruned::Adapter(path) => write_out(format_args!("{}\n", path.display())),
                    };
                }
            };
            registry.prune(older_than, dry_run, &mut print)?;
            harnessmux::prune_adapters(&AgentTable::load()?, &registry, older_than, dry_run, &mut print)?;
            match written {
                Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => Err(Error::io("writing to stdout", error)),
                _ => Ok(0),
            }
        }
        Command::Settle { name } => {
            let record = registry.load(&name)?;
            let link = harnessmux::backend::t3::settle(AgentTable::load()?.get(&record.agent)?, &record).await?;
            outln!("{link}");
            Ok(0)
        }
        Command::Capabilities { agent, timeout, json } => {
            let table = AgentTable::load()?;
            let value = match agent {
                Some(agent) => tokio::select! {
                    // First, so that Ctrl-C is caught before the agent starts. Giving up the probe stops the agent and
                    // deletes its folder.
                    biased;
                    Ok(()) = tokio::signal::ctrl_c() => return Ok(130),
                    value = capabilities::probe(table.get(&agent)?, Duration::from_secs(timeout)) => value?,
                },
                None => serde_json::Value::Array(capabilities::all(&table)),
            };
            if json {
                print_json(value);
            } else {
                print_capabilities(&value);
            }
            Ok(0)
        }
        Command::Mcp => {
            mcp::serve(registry, AgentTable::load()?).await?;
            Ok(0)
        }
        Command::Serve { name, new, follow, idle_ttl } => {
            let table = AgentTable::load()?;
            let idle_ttl = owner_ttl(idle_ttl, registry.load(&name)?.idle_ttl);
            let session = Session::serve(registry, &table, &name, !new, follow, idle_ttl).await?;
            session.wait_finished().await;
            Ok(0)
        }
        Command::Replay { file } => {
            replay::serve(replay::load(&file)?).await?;
            Ok(0)
        }
    }
}

async fn run(registry: &Registry, args: RunArgs) -> Result<u8> {
    let table = AgentTable::load()?;
    let prompt = read_prompt(&args.prompt)?;
    let cwd = match &args.cwd {
        Some(cwd) => cwd.clone(),
        None => std::env::current_dir().map_err(|error| Error::io("current directory", error))?,
    };
    let options = StartOptions { name: args.name.clone(), agent: args.agent.clone(), cwd, profile: profile(&args)?, idle_ttl: ttl(args.idle_ttl) };
    let record = Session::prepare(registry, &table, &options)?;
    let name = record.name.clone();
    let mut follower = Follower::from_start(&registry.events_path(&name));
    let env: Vec<(String, String)> = match &args.record {
        Some(path) => {
            vec![(harnessmux::backend::RECORD_ENV.into(), std::path::absolute(path).map_err(|error| Error::io("--record", error))?.display().to_string())]
        }
        None => Vec::new(),
    };
    let idle_ttl = Duration::from_secs(args.idle_ttl);
    let Some(prompt) = prompt else {
        client::spawn_prepared(registry, &record, idle_ttl, &env).await?;
        outln!("{name}");
        return Ok(0);
    };
    let turn = client::spawn_prepared_with_prompt(registry, &record, idle_ttl, &env, &prompt).await?;
    if args.no_wait {
        outln!("{name}");
        return Ok(0);
    }
    if !args.json {
        note_err(format_args!("harnessmux: session {name}"));
    }
    print_turn(registry, &name, &mut follower, turn, args.json).await
}

/// Prints a turn until it ends, with the session's start and notices from `follower`'s position on; returns the exit code.
async fn print_turn(registry: &Registry, name: &str, follower: &mut Follower, turn: u64, json: bool) -> Result<u8> {
    let mut printer = Printer::new(json);
    let end = client::wait_turn(registry, name, follower, turn, None, |event| printer.print(event)).await?;
    Ok(printer.finish(&end))
}

async fn simple(registry: &Registry, name: &str, request: Request) -> Result<u8> {
    client::request_running(registry, name, &request).await?;
    Ok(0)
}

fn project_of(arg: &ProjectArg) -> Result<Option<PathBuf>> {
    arg.project
        .as_deref()
        .map(|dir| std::path::absolute(dir).map(|dir| client::project_filter(&dir)).map_err(|error| Error::io(format!("directory {}", dir.display()), error)))
        .transpose()
}

async fn list(registry: &Registry, json: bool, project: ProjectArg) -> Result<u8> {
    let project = project_of(&project)?;
    let sessions = client::list(registry, project.as_deref()).await?;
    if json {
        let values: Vec<_> = sessions.iter().map(|(record, gone)| client::record_json(record, *gone)).collect();
        print_json(serde_json::to_string(&values).map_err(|error| Error::Invalid(error.to_string()))?);
        return Ok(0);
    }
    for (record, gone) in sessions {
        let project = record.project.as_deref().map(|p| p.display().to_string()).unwrap_or_else(|| "-".into());
        let state = if gone { "interrupted" } else { record.state.as_str() };
        outln!("{}\t{}\t{}\t{}\t{}", record.name, record.agent, state, project, record.last_used);
    }
    Ok(0)
}

async fn status(registry: &Registry, name: &str, json: bool) -> Result<u8> {
    let value = client::status(registry, name).await?;
    if json {
        print_json(value);
    } else {
        let text = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or("-").to_string();
        let state = if value.get("owner_alive") == Some(&false.into()) {
            "interrupted".into()
        } else if value.get("starting") == Some(&true.into()) {
            "starting".into()
        } else if value.get("stopping") == Some(&true.into()) {
            "stopping".into()
        } else {
            text("state")
        };
        outln!("{name}: {state} ({}) in {}", text("agent"), text("cwd"));
        outln!("agent session: {}", text("agent_session"));
        if let Some(options) = value.get("options").and_then(|v| v.as_array()) {
            for option in options {
                let values = option
                    .get("values")
                    .and_then(|v| v.as_array())
                    .map(|v| v.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", "))
                    .unwrap_or_default();
                outln!(
                    "option {} = {} [{}]",
                    option.get("id").and_then(|v| v.as_str()).unwrap_or("?"),
                    option.get("current").and_then(|v| v.as_str()).unwrap_or(""),
                    values
                );
            }
        }
    }
    Ok(0)
}

async fn close(registry: &Registry, name: &str, forget: bool) -> Result<u8> {
    if forget {
        client::forget(registry, name).await?
    } else {
        client::close(registry, name).await?
    }
    Ok(0)
}

async fn attach(registry: &Registry, name: Option<String>, from_start: bool, json: bool, project: ProjectArg) -> Result<u8> {
    let project = project_of(&project)?;
    let mut printer = Printer::new(json);
    let Some(name) = name else {
        let project = project.ok_or_else(|| Error::Invalid("attach needs a session name, or --project to follow a whole project".into()))?;
        return attach_project(registry, &project, from_start, &mut printer).await;
    };
    // Placed before the state is read: whatever is logged after that read is still printed.
    let path = registry.events_path(&name);
    let mut follower = if from_start { Follower::from_start(&path) } else { Follower::from_end(&path) };
    let record = registry.load(&name)?;
    if let Some(project) = project
        && !record.in_project(&project)
    {
        return Err(Error::Invalid(format!("session {name} is not in project {}", project.display())));
    }
    if record.state == SessionState::Ended && !from_start {
        return Err(Error::Invalid(format!("session {name} was closed; `harnessmux attach {name} --from-start` prints its log")));
    }
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    // A plain thread: the runtime waits for its own blocked stdin read when it stops, so `attach` would only exit after
    // another line.
    std::thread::spawn(move || {
        if let Err(error) = read_typed(std::io::stdin().lock(), &line_tx) {
            note_error(&Error::io("reading stdin, no more lines are sent", error));
        }
    });
    let mut stdin_open = true;
    // Kept open, so its last events can be read after a new session of the name removed it.
    let mut log = None;
    loop {
        let kept = log.is_some();
        if !kept {
            log = follower.open()?;
        }
        // Read after the log was opened: a start removes the old record and log before it saves the new record, so while
        // the record isn't another session's, neither is the log. The record says closed only once `session.ended` is in
        // the log, so the read after it gets the last events.
        let current = registry.load(&name);
        let replaced = current.as_ref().is_ok_and(|now| !now.same_session(&record));
        let ended = match &current {
            Ok(now) => replaced || now.state == SessionState::Ended,
            Err(error) => matches!(error, Error::NoSession(_)),
        };
        if let Some(log) = log.as_ref().filter(|_| kept || !replaced) {
            for event in follower.read_from(log)? {
                printer.print(&event);
            }
        }
        if current.is_err() && !kept {
            // Whose log it is isn't known.
            log = None;
        }
        if ended {
            return Ok(0);
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
            line = line_rx.recv(), if stdin_open => match line {
                Some(line) => {
                    if let Err(error) = client::send_to(registry, &record, &line).await {
                        note_error(&error);
                    }
                }
                None => stdin_open = false,
            },
        }
    }
}

/// Sends each line of `input` that isn't blank to `lines`, until either ends. One that isn't UTF-8 is named on stderr and
/// left out: with replaced characters the prompt would differ from what was typed.
fn read_typed(mut input: impl BufRead, lines: &tokio::sync::mpsc::UnboundedSender<String>) -> std::io::Result<()> {
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? > 0 {
        let typed = line.strip_suffix(b"\n").map_or(&line[..], |typed| typed.strip_suffix(b"\r").unwrap_or(typed));
        match std::str::from_utf8(typed) {
            Ok(typed) if typed.trim().is_empty() => {}
            Ok(typed) => {
                if lines.send(typed.to_string()).is_err() {
                    break;
                }
            }
            Err(_) => note_error(&Error::Invalid(format!("line not sent, it isn't valid UTF-8: {}", String::from_utf8_lossy(typed)))),
        }
        line.clear();
    }
    Ok(())
}

/// One session `attach --project` follows.
struct Followed {
    /// The record's `created`: another session that takes the name after a close has a different one.
    created: String,
    follower: Follower,
    /// Events logged before this time aren't printed.
    since: Option<String>,
    /// The log, kept open while an owner writes it, so its last events can be read after a new session removed it.
    /// Not kept without an owner: a project can have more sessions than a process may have open files.
    log: Option<std::fs::File>,
    /// Closed, and its log read to the end: nothing to read until its record changes.
    done: bool,
    /// The last read of its log failed, and stderr says so.
    unreadable: bool,
}

impl Followed {
    fn new(created: String, follower: Follower) -> Self {
        Self { created, follower, since: None, log: None, done: false, unreadable: false }
    }
}

async fn attach_project(registry: &Registry, project: &Path, from_start: bool, printer: &mut Printer) -> Result<u8> {
    let mut follow = ProjectFollow::new(registry, project, from_start);
    loop {
        follow.pass(printer)?;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The sessions `attach --project` follows.
struct ProjectFollow<'a> {
    registry: &'a Registry,
    project: &'a Path,
    watch: ProjectWatch,
    sessions: BTreeMap<String, Followed>,
    from_start: bool,
    /// When the attach began.
    attached: String,
    /// The first pass is over.
    looked: bool,
}

impl<'a> ProjectFollow<'a> {
    fn new(registry: &'a Registry, project: &'a Path, from_start: bool) -> Self {
        let watch = ProjectWatch::new(registry.clone(), project.to_path_buf());
        Self { registry, project, watch, sessions: BTreeMap::new(), from_start, attached: harnessmux::event::now(), looked: false }
    }

    /// Prints what was logged since the last pass. A log that can't be read is named on stderr once and tried again at
    /// each pass.
    fn pass(&mut self, printer: &mut Printer) -> Result<()> {
        let registry = self.registry;
        for record in self.watch.changed()? {
            let session = self.sessions.entry(record.name.clone()).or_insert_with(|| {
                let path = registry.events_path(&record.name);
                let follower = if self.from_start || self.looked { Follower::from_start(&path) } else { Follower::from_end(&path) };
                // One found later either started since or is an older one the first pass missed: the times tell.
                let since = (!self.from_start && self.looked).then(|| self.attached.clone());
                Followed { since, ..Followed::new(record.created, follower) }
            });
            session.done = false;
        }
        self.looked = true;
        let mut gone = Vec::new();
        for (name, session) in self.sessions.iter_mut().filter(|(_, session)| !session.done) {
            // Again for each session that took the name: waiting for the next pass could miss one that is replaced too.
            loop {
                let kept = session.log.is_some();
                let log = match session.log.take() {
                    Some(log) => Ok(Some(log)),
                    None => session.follower.open(),
                };
                // Read after the log was opened: a start removes the old record and log before it saves the new record,
                // so while the record isn't another session's, neither is the log.
                let current = registry.load(name);
                let replaced = current.as_ref().is_ok_and(|record| record.created != session.created);
                let read = match log {
                    // The new session's, read below.
                    _ if replaced && !kept => Ok(None),
                    Ok(Some(log)) => session.follower.read_from(&log).map(|events| Some((log, events))),
                    Ok(None) => Ok(None),
                    Err(error) => Err(error),
                };
                match read {
                    Ok(Some((log, events))) => {
                        for event in events.iter().filter(|event| session.since.as_ref().is_none_or(|since| event.ts >= *since)) {
                            printer.print(event);
                        }
                        // The record says closed only once `session.ended` is in the log, and a closed session stays closed.
                        session.done = !replaced && current.as_ref().is_ok_and(|record| record.state == SessionState::Ended);
                        session.log = current.as_ref().is_ok_and(|record| record.owner_pid.is_some()).then_some(log);
                        session.unreadable = false;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        if !session.unreadable {
                            printer.end_line();
                            note_error(&error);
                        }
                        session.unreadable = true;
                    }
                }
                match current {
                    Ok(record) if replaced && record.in_project(self.project) => {
                        printer.forget(name);
                        let follower = Follower::from_start(&registry.events_path(name));
                        *session = Followed::new(record.created, follower);
                    }
                    Ok(_) if !replaced => break,
                    // Removed, or the name is now another project's.
                    Ok(_) | Err(Error::NoSession(_)) => {
                        gone.push(name.clone());
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
        for name in gone {
            self.sessions.remove(&name);
            printer.forget(&name);
        }
        Ok(())
    }
}

/// Prints events: JSON lines, or the reply on stdout and the rest as short lines on stderr.
struct Printer {
    json: bool,
    /// The session whose reply left the last line open.
    open_line: Option<String>,
    /// The session and turn of a `\r` that ended a reply's chunk and isn't printed yet, only on a terminal: with a `\n`
    /// at the start of the next chunk it is a line break.
    held_cr: Option<(String, Option<u64>)>,
    color: bool,
    /// Turns whose reply was printed from deltas; the others print the whole `message`.
    streamed: std::collections::BTreeSet<(String, u64)>,
    /// The title printed last for each running tool, by session and tool id: a `tool.updated` prints only a new one.
    tool_titles: BTreeMap<(String, String), String>,
}

impl Printer {
    fn new(json: bool) -> Self {
        Self { json, open_line: None, held_cr: None, color: std::io::stderr().is_terminal(), streamed: Default::default(), tool_titles: Default::default() }
    }

    /// Drops what it knows of a session that is gone: a new one of that name counts its turns from 1 again
    /// and doesn't continue the old one's line.
    fn forget(&mut self, session: &str) {
        if self.open_line.as_deref() == Some(session) {
            self.end_line();
        }
        self.streamed.retain(|(name, _)| name != session);
        self.tool_titles.retain(|(name, _), _| name != session);
    }

    /// Prints a chunk of a reply. An empty one changes nothing: an open line stays open, a `\r` held back stays held.
    fn chunk(&mut self, event: &Event, text: &str) {
        if text.is_empty() {
            return;
        }
        self.end_line_of_another(&event.session);
        let source = (event.session.clone(), event.turn);
        if self.held_cr.as_ref() != Some(&source) {
            self.release_cr();
        }
        let joined = if self.held_cr.take().is_some() { format!("\r{text}") } else { text.to_string() };
        let shown = match joined.strip_suffix('\r') {
            Some(rest) if std::io::stdout().is_terminal() => {
                self.held_cr = Some(source);
                rest
            }
            _ => &joined,
        };
        out!("{shown}");
        self.open_line = (!joined.ends_with('\n')).then(|| event.session.clone());
    }

    /// Prints the `\r` held back, if any: no `\n` followed it.
    fn release_cr(&mut self) {
        if self.held_cr.take().is_some() {
            out!("\r");
        }
    }

    /// Ends the line a reply's chunk left open.
    fn end_line(&mut self) {
        self.release_cr();
        if self.open_line.take().is_some() {
            outln!();
        }
    }

    /// Ends an open line that isn't `session`'s: with `attach --project` several sessions print their replies.
    fn end_line_of_another(&mut self, session: &str) {
        if self.open_line.as_deref().is_some_and(|open| open != session) {
            self.end_line();
        }
    }

    fn note(&mut self, text: &str) {
        self.end_line();
        let text = visible_line(text);
        if self.color { note_err(format_args!("\x1b[2m{text}\x1b[0m")) } else { note_err(format_args!("{text}")) }
    }

    fn print(&mut self, event: &Event) {
        if self.json {
            if let Ok(line) = serde_json::to_string(event) {
                print_json(line);
            }
            return;
        }
        match &event.body {
            EventBody::MessageDelta { text } => {
                if let Some(turn) = event.turn {
                    self.streamed.insert((event.session.clone(), turn));
                }
                self.chunk(event, text);
            }
            EventBody::ToolStarted { id, title, .. } => {
                self.tool_titles.insert((event.session.clone(), id.clone()), title.clone());
                self.note(&format!("· {title}"));
            }
            EventBody::ToolUpdated { id, title: Some(title), .. } if !title.is_empty() => {
                if self.tool_titles.insert((event.session.clone(), id.clone()), title.clone()).as_ref() != Some(title) {
                    self.note(&format!("· {title}"));
                }
            }
            EventBody::ToolFinished { id, status, title, .. } => {
                let shown = self.tool_titles.remove(&(event.session.clone(), id.clone()));
                if status == "failed" {
                    let title = [title.as_deref(), shown.as_deref()].into_iter().flatten().find(|title| !title.is_empty());
                    self.note(&format!("✗ {}", title.unwrap_or("tool failed")));
                }
            }
            EventBody::PermissionRequested { request, title, options } => {
                let ids = options.iter().map(|o| format!("{} ({})", o.id, o.kind)).collect::<Vec<_>>().join(", ");
                self.note(&format!("? {request}: {title} — harnessmux answer {} {request} <{ids}>", event.session));
            }
            EventBody::Notice { text } => self.note(&format!("note: {text}")),
            EventBody::Message { text } if !event.turn.is_some_and(|turn| self.streamed.contains(&(event.session.clone(), turn))) => {
                self.end_line_of_another(&event.session);
                self.release_cr();
                outln!("{}", text.trim_end());
                self.open_line = None;
            }
            EventBody::TurnStarted { prompt } => {
                let first = prompt.lines().next().unwrap_or_default();
                self.note(&format!("> {first}"));
            }
            EventBody::TurnFailed { error, resets_at, .. } => match resets_at {
                Some(at) => self.note(&format!("turn failed: {error} (resets at {at})")),
                None => self.note(&format!("turn failed: {error}")),
            },
            EventBody::TurnFinished { stop_reason, .. } => {
                self.end_line();
                if *stop_reason != harnessmux::StopReason::EndTurn {
                    self.note(&format!("turn ended: {stop_reason:?}"));
                }
            }
            EventBody::SessionEnded { reason } => self.note(&format!("session ended: {reason}")),
            EventBody::Output { output } => self.note(&format!("output: {output}")),
            _ => {}
        }
    }

    fn finish(&mut self, end: &Event) -> u8 {
        self.end_line();
        end.body.exit_code().unwrap_or(1)
    }
}

/// An `attach` that ends, or a wait that fails, still prints the `\r` held back.
impl Drop for Printer {
    fn drop(&mut self) {
        self.release_cr();
    }
}

fn print_capabilities(value: &serde_json::Value) {
    let agents = match value.as_array() {
        Some(list) => list.clone(),
        None => vec![value.clone()],
    };
    for agent in &agents {
        let text = |key: &str| agent.get(key).and_then(|v| v.as_str()).unwrap_or("-").to_string();
        let installed = agent.get("program").is_some_and(|p| !p.is_null());
        let adapter = agent
            .get("adapter")
            .filter(|a| !a.is_null())
            .map(|a| format!("{}@{}", a.get("package").and_then(|v| v.as_str()).unwrap_or("?"), a.get("version").and_then(|v| v.as_str()).unwrap_or("?")));
        let live = if agent.get("live_checked").and_then(|v| v.as_bool()).unwrap_or(false) { "run live" } else { "from docs, not run live" };
        outln!(
            "{}\t{}\t{}\t{}\t{live}",
            text("agent"),
            text("kind"),
            if installed { "installed" } else { "not installed" },
            adapter.unwrap_or_else(|| "native".into())
        );
        if let Some(offers) = agent.get("offers") {
            outln!("{}", serde_json::to_string_pretty(offers).unwrap_or_default());
        }
    }
}

// `close_leaves_a_session_whose_owner_still_answers` needs a Unix socket owner.
#[cfg(all(test, unix))]
mod tests {
    use harnessmux::ipc;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use super::*;

    /// An owner that answers `status` but drops `close` without an answer, as one past the answer timeout: `close`
    /// fails and leaves the record and the log alone (HARN-76).
    #[tokio::test]
    async fn close_leaves_a_session_whose_owner_still_answers() {
        let home = tempfile::tempdir().unwrap();
        let registry = Registry::new(home.path().to_path_buf());
        let record = harnessmux::SessionRecord::new("s", "fake", home.path(), Profile::default()).unwrap();
        registry.save(&record).unwrap();
        let mut listener = ipc::listen(&registry, "s").await.unwrap();
        tokio::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                let (reader, mut writer) = tokio::io::split(stream);
                let mut line = String::new();
                let _ = BufReader::new(reader).read_line(&mut line).await;
                if line.contains(r#""status""#) {
                    let _ = writer.write_all(b"{\"ok\":true}\n").await;
                }
            }
        });
        assert!(close(&registry, "s", true).await.is_err());
        assert_eq!(registry.load("s").unwrap().state, SessionState::Idle);
        assert!(!registry.events_path("s").exists());
    }

    #[test]
    fn control_characters_are_written_out() {
        let text = "a\tb\r\nc\rd\x1b[2K\x07\x7f\u{80}\u{9b}\u{9f}\u{a0}é\u{202e}";
        assert_eq!(visible_text(text), "a\tb\nc\\rd\\x1b[2K\\x07\\x7f\\u{80}\\u{9b}\\u{9f}\u{a0}é\u{202e}");
        assert_eq!(visible_line(text), "a\\tb\\r\\nc\\rd\\x1b[2K\\x07\\x7f\\u{80}\\u{9b}\\u{9f}\u{a0}é\\u{202e}");
    }

    #[test]
    fn serve_takes_the_given_idle_ttl_then_the_records_then_the_default() {
        let seconds = |s| Some(Duration::from_secs(s));
        assert_eq!(owner_ttl(None, Some(0)), None);
        assert_eq!(owner_ttl(None, Some(60)), seconds(60));
        assert_eq!(owner_ttl(None, None), Some(DEFAULT_IDLE_TTL));
        assert_eq!(owner_ttl(Some(5), Some(0)), seconds(5));
        assert_eq!(owner_ttl(Some(0), Some(60)), None);
    }
}

#[cfg(test)]
mod attach_project_tests {
    use super::*;
    use harnessmux::registry::SessionRecord;
    use std::time::SystemTime;

    fn notice(text: &str) -> String {
        format!(r#"{{"v":1,"ts":"t","session":"s","seq":1,"type":"notice","text":"{text}"}}"#) + "\n"
    }

    fn save(registry: &Registry, created: &str, state: SessionState, log: &str) {
        let mut record = SessionRecord::new("s", "claude", Path::new("/w"), Profile::default()).unwrap();
        record.project = Some("/repo".into());
        record.created = created.into();
        record.state = state;
        registry.save(&record).unwrap();
        std::fs::write(registry.events_path("s"), log).unwrap();
        // Old enough that only a change makes the watch return the record again.
        let old = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options().write(true).open(registry.record_path("s")).unwrap().set_modified(old).unwrap();
    }

    /// What a pass left unread in the log of `s`, which gets one more line first.
    fn unread_after_a_pass(registry: &Registry, follow: &mut ProjectFollow, printer: &mut Printer) -> usize {
        use std::io::Write as _;
        std::fs::File::options().append(true).open(registry.events_path("s")).unwrap().write_all(notice("late").as_bytes()).unwrap();
        follow.pass(printer).unwrap();
        follow.sessions.get_mut("s").unwrap().follower.read_new().unwrap().len()
    }

    /// A closed session's log doesn't grow; here it does, to show whether it is read.
    #[test]
    fn attach_project_does_not_read_a_closed_session_again_until_its_name_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let mut printer = Printer::new(true);
        save(&registry, "1", SessionState::Idle, &notice("first"));
        let mut follow = ProjectFollow::new(&registry, Path::new("/repo"), true);
        follow.pass(&mut printer).unwrap();
        assert_eq!(unread_after_a_pass(&registry, &mut follow, &mut printer), 0, "an open session is read on each pass");

        save(&registry, "1", SessionState::Ended, &(notice("first") + &notice("late") + &notice("end")));
        follow.pass(&mut printer).unwrap();
        assert!(follow.sessions.get_mut("s").unwrap().follower.read_new().unwrap().is_empty(), "its last event is read");
        assert_eq!(unread_after_a_pass(&registry, &mut follow, &mut printer), 1);

        save(&registry, "2", SessionState::Idle, &notice("new"));
        follow.pass(&mut printer).unwrap();
        assert_eq!(follow.sessions["s"].created, "2");
        assert_eq!(unread_after_a_pass(&registry, &mut follow, &mut printer), 0, "the new session is read on each pass");
    }
}
