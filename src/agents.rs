//! The agent table (`agents.toml`): how each agent starts and which ids its options have.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result, note_err};
use crate::paths;
use crate::profile::{Effort, PermissionPolicy, Permissions, Profile, check_schema};
use crate::rules::Rules;

/// The table shipped with this release.
pub const BUILTIN: &str = include_str!("../agents.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    /// An ACP server on stdio.
    Acp,
    /// Amp's headless `--stream-json` mode.
    Amp,
    /// T3 Code threads through `t3 thread`.
    T3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adapter {
    pub npm: String,
    pub version: String,
    pub bin: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionIds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

/// Where an agent takes [`Rules`] natively in a session's `_meta`: dotted paths of the tool lists and the tool pattern
/// a denied command becomes (`{}` is the command).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulesMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_tools: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_tools: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// How an agent returns a result matching a JSON Schema (`--output-schema`): the dotted `_meta` path that takes
/// `{"type": "json_schema", "schema": …}`, and the title of the tool call whose input is the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputMeta {
    pub meta: String,
    pub tool: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    #[serde(default, skip_deserializing)]
    pub name: String,
    pub kind: AgentKind,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<Adapter>,
    /// The CLI the agent needs besides the adapter (for sign-in), checked by `capabilities`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub docs: String,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub options: OptionIds,
    #[serde(default)]
    pub effort: BTreeMap<String, String>,
    #[serde(default)]
    pub modes: BTreeMap<String, String>,
    /// harnessmux permissions -> the `_meta` sent when a session opens (Claude's sandbox at workspace).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_meta: Option<RulesMeta>,
    /// Where the agent takes `--output-schema` and returns its result; none: it can't (t3 has its own way).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputMeta>,
    /// Ids of the reject options a deny picks first, in order (codex-acp's `cancel` also ends the turn).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reject: Vec<String>,
    /// The agent names the shell command it asks to run only in the request's title (Gemini CLI), so the rules read it
    /// there. Other agents may put a description in the title.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_is_command: bool,
    /// Hosts reachable from the agent's OS sandbox at every permission level (Antigravity: `read_url(<host>)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_hosts: Option<Vec<String>>,
}

impl AgentSpec {
    pub fn effort_value(&self, effort: Effort) -> Option<&str> {
        self.effort.get(effort.as_str()).map(String::as_str)
    }

    pub fn mode_value(&self, permissions: Permissions) -> Option<&str> {
        self.modes.get(permissions.as_str()).map(String::as_str)
    }

    /// Refuses a sealed session (no tools, no MCP servers, no instructions or memory) unless this agent is an ACP agent
    /// whose `meta` maps `sealed`: only that mapping makes the agent itself drop its tools, servers and instructions.
    pub fn check_permissions(&self, permissions: Permissions) -> Result<()> {
        if permissions == Permissions::Sealed && (self.kind != AgentKind::Acp || !self.meta.contains_key(Permissions::Sealed.as_str())) {
            return Err(Error::Invalid(format!(
                "agent {} can't run a sealed session: it has no `sealed` mapping in the agent table that turns off its tools, MCP servers, instructions and memory",
                self.name
            )));
        }
        Ok(())
    }

    /// Refuses a profile that forbids something unless this is an ACP agent: harnessmux can't hold amp or t3 to it, and a
    /// caller must not believe a command is blocked that isn't.
    pub fn check_bans(&self, profile: &Profile) -> Result<()> {
        if self.kind == AgentKind::Acp {
            return Ok(());
        }
        let flags: Vec<&str> = [
            ("--on-permission deny", profile.on_permission == Some(PermissionPolicy::Deny)),
            ("--deny-command", !profile.rules.deny_commands.is_empty()),
            ("--deny-tool", !profile.rules.deny_tools.is_empty()),
            ("--confine-writes", profile.rules.confine_writes),
        ]
        .into_iter()
        .filter_map(|(flag, set)| set.then_some(flag))
        .collect();
        if flags.is_empty() {
            return Ok(());
        }
        Err(Error::Invalid(format!(
            "agent {} can't enforce {}; start a session without them, or use an ACP agent such as claude or codex",
            self.name,
            flags.join(", ")
        )))
    }

    /// Refuses an output schema unless the agent can return a result for it (t3, or an agent with `output`) and it is a
    /// JSON object.
    pub fn check_output_schema(&self, schema: Option<&Value>) -> Result<()> {
        if schema.is_some() && self.kind != AgentKind::T3 && self.output.is_none() {
            return Err(Error::Invalid(format!(
                "agent {} can't return a result for --output-schema: it has no `output` in the agent table (t3 and claude have)",
                self.name
            )));
        }
        schema.map_or(Ok(()), check_schema)
    }

    /// The `_meta` a session opens with: the table's `meta` for the permissions, with the rules' tool lists and
    /// denied commands added where `rules_meta` puts them, and the output schema where `output` puts it.
    pub fn session_meta(&self, permissions: Permissions, rules: &Rules, output_schema: Option<&Value>) -> Option<serde_json::Map<String, Value>> {
        let mut meta = self.meta.get(permissions.as_str()).cloned().unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        if let (Some(output), Some(schema)) = (&self.output, output_schema) {
            *slot(&mut meta, &output.meta) = serde_json::json!({"type": "json_schema", "schema": schema});
        }
        if let Some(native) = &self.rules_meta {
            if let Some(path) = &native.allow_tools {
                append(&mut meta, path, rules.allow_tools.iter().cloned());
            }
            if let Some(path) = &native.deny_tools {
                let commands = native.command.iter().flat_map(|pattern| rules.deny_commands.iter().map(move |command| pattern.replace("{}", command)));
                append(&mut meta, path, rules.deny_tools.iter().cloned().chain(commands));
            }
        }
        match meta {
            Value::Object(map) if !map.is_empty() => Some(map),
            _ => None,
        }
    }

    /// Where the pinned adapter is installed: `<data dir>/adapters/<bin>-<version>`.
    pub fn adapter_dir(&self) -> Option<PathBuf> {
        self.adapter.as_ref().map(|adapter| paths::data_dir().join("adapters").join(format!("{}-{}", adapter.bin, adapter.version)))
    }

    /// The pinned adapter's program, once installed: `adapter_dir` appears only when its install has finished.
    pub(crate) fn installed_adapter(&self) -> Option<PathBuf> {
        let adapter = self.adapter.as_ref()?;
        let bin = if cfg!(windows) { format!("{}.cmd", adapter.bin) } else { adapter.bin.clone() };
        Some(self.adapter_dir()?.join("node_modules").join(".bin").join(bin)).filter(|program| program.exists())
    }

    /// The program to start: the installed pinned adapter, else the command's program on PATH or in `paths`.
    pub fn resolve_program(&self) -> Option<PathBuf> {
        if let Some(program) = self.installed_adapter() {
            return Some(program);
        }
        paths::find_program(self.command.first()?, &self.paths)
    }

    /// The program and its arguments. An agent with an adapter runs the pinned version, installed on first use; the
    /// command's program on PATH is used only when npm is missing.
    pub async fn launch_command(&self) -> Result<(PathBuf, Vec<String>)> {
        let args = self.command.iter().skip(1).cloned().collect();
        // Before it looks for the program, so that a prune from now on keeps it.
        if let Some(dir) = self.adapter_dir() {
            crate::adapters::mark_used(&dir);
        }
        if let Some(adapter) = &self.adapter {
            if self.installed_adapter().is_none() && paths::find_program("npm", &[]).is_some() {
                install_adapter(self, adapter).await?;
            }
            if let Some(program) = self.installed_adapter() {
                return Ok((program, args));
            }
        }
        let program = self.command.first().ok_or_else(|| Error::Invalid(format!("agent {} has an empty command in the agent table", self.name)))?;
        let found = paths::find_program(program, &self.paths).ok_or_else(|| {
            let hint = match (&self.adapter, &self.requires) {
                (Some(adapter), _) => format!(" Installing its adapter {}@{} needs npm (Node.js).", adapter.npm, adapter.version),
                (None, Some(cli)) => format!(" Install {cli} and sign in."),
                (None, None) => String::new(),
            };
            Error::Agent(format!("{program} for agent {} is not installed or not on PATH.{hint} See {}", self.name, self.docs))
        })?;
        Ok((found, args))
    }
}

/// Appends `items` to the list at the dotted `path` of `value`, creating the objects and the list on the way.
fn append(value: &mut Value, path: &str, items: impl Iterator<Item = String>) {
    let items: Vec<Value> = items.map(Value::String).collect();
    if items.is_empty() {
        return;
    }
    match slot(value, path) {
        Value::Array(list) => list.extend(items),
        other => *other = Value::Array(items),
    }
}

/// The value at a dotted path, made (as null, with objects on the way) when missing.
fn slot<'a>(value: &'a mut Value, path: &str) -> &'a mut Value {
    let mut at = value;
    for key in path.split('.') {
        if !at.is_object() {
            *at = Value::Object(serde_json::Map::new());
        }
        at = at.as_object_mut().expect("made an object above").entry(key).or_insert(Value::Null);
    }
    at
}

/// The minimum age of the releases an adapter install takes, as in xtask's check of the pins: only the adapter itself is
/// pinned, its dependencies are ranges. npm before 11.10 doesn't know the option and ignores it.
const MIN_AGE_DAYS: u32 = 3;

/// Whether the user's npm configuration limits the age of releases itself (0 = no limit). Theirs wins: a command line
/// option would replace a stricter one.
async fn sets_release_age(npm: &Path, prefix: &Path) -> bool {
    let mut config = tokio::process::Command::new(npm);
    config.args(["config", "get", "min-release-age", "before", "--prefix"]).arg(prefix);
    let output = config.stdin(std::process::Stdio::null()).kill_on_drop(true).output().await;
    output.is_ok_and(|output| {
        let text = String::from_utf8_lossy(&output.stdout);
        text.lines().filter_map(|line| line.split_once('=')).any(|(_, value)| !matches!(value.trim(), "" | "null" | "undefined"))
    })
}

/// Installs the pinned adapter, one start at a time across processes; the others wait and use that install. npm works in
/// a directory of its own that becomes `adapter_dir` when it is done, so a failed or killed install never counts.
async fn install_adapter(spec: &AgentSpec, adapter: &Adapter) -> Result<()> {
    let dir = spec.adapter_dir().ok_or_else(|| Error::Invalid(format!("agent {} has no adapter", spec.name)))?;
    let npm = paths::find_program("npm", &[]).ok_or_else(|| Error::Agent(format!("installing {}@{} needs npm (Node.js)", adapter.npm, adapter.version)))?;
    let adapters = paths::data_dir().join("adapters");
    std::fs::create_dir_all(&adapters).map_err(|error| Error::io(format!("creating {}", adapters.display()), error))?;
    let name = format!("{}-{}", adapter.bin, adapter.version);
    let _lock = install_lock(&adapters.join(format!("{name}.lock"))).await?;
    if spec.installed_adapter().is_some() {
        return Ok(());
    }
    let partial = format!("{name}.partial-");
    remove_partial(&adapters, &partial).await;
    // A new name each time: the npm of a killed start may still be writing to the old one.
    let random = getrandom::u32().map_err(|error| Error::Agent(format!("no random bytes for the install directory: {error}")))?;
    let work = adapters.join(format!("{partial}{random:08x}"));
    std::fs::create_dir(&work).map_err(|error| Error::io(format!("creating {}", work.display()), error))?;
    note_err(format_args!("harnessmux: installing {}@{} into {}", adapter.npm, adapter.version, dir.display()));
    let mut install = tokio::process::Command::new(&npm);
    install.args(["install", "--no-save", "--no-fund", "--no-audit", "--ignore-scripts", "--loglevel", "error"]);
    if !sets_release_age(&npm, &work).await {
        install.arg(format!("--min-release-age={MIN_AGE_DAYS}"));
    }
    let output = install
        .arg("--prefix")
        .arg(&work)
        .arg(format!("{}@{}", adapter.npm, adapter.version))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| Error::io("running npm install", error))?;
    if !output.status.success() {
        remove_partial(&adapters, &partial).await;
        let error = String::from_utf8_lossy(&output.stderr);
        let hint = if error.contains("with a date before") {
            " (too new for the minimum release age; npm_config_min_release_age=0 in the environment lifts it)"
        } else {
            ""
        };
        return Err(Error::Agent(format!("npm install {}@{} failed{hint}: {}", adapter.npm, adapter.version, error.trim())));
    }
    if dir.exists() {
        // Without the program: what an install by harnessmux 0.6.3 or older left when it failed.
        rename(&dir, &adapters.join(format!("{partial}{random:08x}-old"))).await?;
    }
    rename(&work, &dir).await?;
    remove_partial(&adapters, &partial).await;
    Ok(())
}

/// Waits for the lock file at `path` (never deleted). It polls, so that a start that is given up stops waiting.
async fn install_lock(path: &Path) -> Result<std::fs::File> {
    let failed = |error| Error::io(format!("locking {}", path.display()), error);
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).map_err(failed)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(std::fs::TryLockError::Error(error)) => return Err(failed(error)),
        }
    }
}

/// Deletes the directories in `adapters` whose name starts with `partial`, as far as possible: what stays is tried again
/// at the next install.
async fn remove_partial(adapters: &Path, partial: &str) {
    for entry in std::fs::read_dir(adapters).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(partial) {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

/// Renames a directory. Windows refuses while a virus scanner has one of its new files open, so it tries for 10 s there.
async fn rename(from: &Path, to: &Path) -> Result<()> {
    let mut tries = if cfg!(windows) { 50 } else { 1 };
    loop {
        tries -= 1;
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) if tries > 0 && error.kind() == std::io::ErrorKind::PermissionDenied => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(error) => return Err(Error::io(format!("renaming {} to {}", from.display(), to.display()), error)),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TableFile {
    #[serde(default)]
    agents: BTreeMap<String, toml::Table>,
}

/// Refuses a key of the map `field` that is none of `known`.
fn check_keys<'a, T: ToString>(field: &str, mut keys: impl Iterator<Item = &'a String>, known: &[T]) -> std::result::Result<(), String> {
    let known: Vec<String> = known.iter().map(|value| format!("`{}`", value.to_string())).collect();
    match keys.find(|key| !known.contains(&format!("`{key}`"))) {
        Some(key) => Err(format!("unknown key `{key}`, expected one of {}\nin `{field}`", known.join(", "))),
        None => Ok(()),
    }
}

/// All agents by name.
#[derive(Debug, Clone)]
pub struct AgentTable {
    agents: BTreeMap<String, AgentSpec>,
}

impl AgentTable {
    /// The built-in table with the user's file merged over it (per agent, per key).
    pub fn load() -> Result<Self> {
        let user = paths::config_dir().join("agents.toml");
        let overrides = match std::fs::read_to_string(&user) {
            Ok(text) => Some((user, text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(Error::io(format!("reading {}", user.display()), error)),
        };
        Self::parse(BUILTIN, overrides.as_ref().map(|(path, text)| (path.display().to_string(), text.as_str())))
    }

    pub fn parse(builtin: &str, overrides: Option<(String, &str)>) -> Result<Self> {
        let parse = |origin: &str, text: &str| toml::from_str::<TableFile>(text).map_err(|error| Error::Invalid(format!("{origin}: {error}")));
        let mut merged = parse("built-in agents.toml", builtin)?.agents;
        // The file to name in an agent's error: the user's for each agent it has.
        let mut origins = BTreeMap::new();
        if let Some((origin, text)) = overrides {
            for (name, table) in parse(&origin, text)?.agents {
                origins.insert(name.clone(), origin.clone());
                let entry = merged.entry(name).or_default();
                // A command of the user's own replaces the built-in pinned adapter.
                if table.contains_key("command") && !table.contains_key("adapter") {
                    entry.remove("adapter");
                }
                entry.extend(table);
            }
        }
        let mut agents = BTreeMap::new();
        for (name, table) in merged {
            let origin = origins.get(&name).map_or("built-in agents.toml", String::as_str);
            let invalid = |error: String| Error::Invalid(format!("{origin}: agent {name}: {}", error.trim_end()));
            let mut spec: AgentSpec = toml::Value::Table(table).try_into().map_err(|error: toml::de::Error| invalid(error.to_string()))?;
            if spec.command.is_empty() {
                return Err(invalid("needs a command".into()));
            }
            check_keys("modes", spec.modes.keys(), Permissions::ALL).map_err(invalid)?;
            check_keys("meta", spec.meta.keys(), Permissions::ALL).map_err(invalid)?;
            check_keys("effort", spec.effort.keys(), Effort::ALL).map_err(invalid)?;
            spec.name = name.clone();
            agents.insert(name, spec);
        }
        Ok(Self { agents })
    }

    /// Adds an agent or replaces the one of the same name, such as a copy of a built-in agent with another command. A
    /// command of one's own replaces the pinned adapter only when the caller clears `adapter`, as in `agents.toml`.
    pub fn insert(&mut self, spec: AgentSpec) -> Result<()> {
        if spec.name.is_empty() {
            return Err(Error::Invalid("an agent needs a name".into()));
        }
        if spec.command.is_empty() {
            return Err(Error::Invalid(format!("agent {} needs a command", spec.name)));
        }
        self.agents.insert(spec.name.clone(), spec);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Result<&AgentSpec> {
        self.agents.get(name).ok_or_else(|| Error::Invalid(format!("unknown agent {name}; known agents: {}", self.names().join(", "))))
    }

    pub fn names(&self) -> Vec<&str> {
        self.agents.keys().map(String::as_str).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = &AgentSpec> {
        self.agents.values()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtin_table_has_every_agent_lotar_runs() {
        let table = AgentTable::parse(BUILTIN, None).unwrap();
        for name in ["claude", "codex", "copilot", "gemini", "cursor", "amp", "droid", "opencode", "kilo", "antigravity", "t3"] {
            assert!(table.get(name).is_ok(), "{name} missing");
        }
        let codex = table.get("codex").unwrap();
        assert_eq!(codex.adapter.as_ref().unwrap().npm, "@agentclientprotocol/codex-acp");
        assert_eq!(codex.effort_value(Effort::Max), Some("max"));
        assert_eq!(codex.mode_value(Permissions::Workspace), Some("workspace-write"));
        let antigravity = table.get("antigravity").unwrap();
        assert!(antigravity.live);
        assert_eq!(antigravity.command, ["agy", "acp", "--sandbox"], "without --sandbox, commands reach the network");
        assert_eq!(antigravity.requires.as_deref(), Some("agy"));
        assert_eq!(antigravity.options.effort.as_deref(), Some("thought_level"));
        assert_eq!(antigravity.effort_value(Effort::High), Some("high"));
        assert_eq!(antigravity.effort_value(Effort::Max), Some("xhigh"));
        assert_eq!(antigravity.mode_value(Permissions::ReadOnly), Some("plan"));
        assert_eq!(antigravity.mode_value(Permissions::Workspace), Some("default"));
        assert_eq!(antigravity.mode_value(Permissions::Full), Some("auto"));
        assert_eq!(
            antigravity.sandbox_hosts.as_deref(),
            Some(&["index.crates.io".to_string(), "static.crates.io".to_string(), "crates.io".to_string(), "registry.npmjs.org".to_string()][..])
        );
        assert_eq!(table.get("amp").unwrap().kind, AgentKind::Amp);
    }

    #[test]
    fn a_user_file_overrides_single_keys_and_adds_agents() {
        let user = r#"
[agents.codex]
adapter = { npm = "@agentclientprotocol/codex-acp", version = "2.7.0", bin = "codex-acp" }

[agents.mine]
kind = "acp"
command = ["my-agent", "--acp"]
"#;
        let table = AgentTable::parse(BUILTIN, Some(("user".into(), user))).unwrap();
        let codex = table.get("codex").unwrap();
        assert_eq!(codex.adapter.as_ref().unwrap().version, "2.7.0");
        assert_eq!(codex.options.effort.as_deref(), Some("reasoning_effort"));
        assert_eq!(table.get("mine").unwrap().command, ["my-agent", "--acp"]);
        let own = AgentTable::parse(BUILTIN, Some(("user".into(), "[agents.claude]\ncommand = [\"/opt/claude-agent-acp\"]"))).unwrap();
        assert_eq!(own.get("claude").unwrap().adapter, None, "a command of one's own runs instead of the pinned adapter");
        assert_eq!(own.get("claude").unwrap().options.effort.as_deref(), Some("effort"));
        let err = table.get("nope").unwrap_err().to_string();
        assert!(err.contains("known agents: amp, antigravity"), "{err}");
    }

    #[test]
    fn claude_opens_workspace_sessions_sandboxed_and_takes_rules_natively() {
        let table = AgentTable::parse(BUILTIN, None).unwrap();
        let claude = table.get("claude").unwrap();
        let rules =
            Rules { deny_commands: vec!["git push".into()], allow_tools: vec!["mcp__lotar".into()], deny_tools: vec!["WebFetch".into()], confine_writes: true };
        let meta = Value::Object(claude.session_meta(Permissions::Workspace, &rules, None).unwrap());
        let options = &meta["claudeCode"]["options"];
        assert_eq!(
            options["settings"]["sandbox"],
            serde_json::json!({"enabled": true, "autoAllowBashIfSandboxed": false, "allowUnsandboxedCommands": false, "network": {"deniedDomains": ["github.com", "gitlab.com", "bitbucket.org"]}})
        );
        assert_eq!(options["allowedTools"], serde_json::json!(["mcp__lotar"]));
        assert_eq!(options["disallowedTools"], serde_json::json!(["WebFetch", "Bash(git push:*)"]));
        let path = Rules { deny_commands: vec!["/usr/bin/git.exe push".into()], ..Rules::default() };
        let meta = Value::Object(claude.session_meta(Permissions::Workspace, &path, None).unwrap());
        assert_eq!(meta["claudeCode"]["options"]["disallowedTools"], serde_json::json!(["Bash(/usr/bin/git.exe push:*)"]), "as given");
        let full = Value::Object(claude.session_meta(Permissions::Full, &Rules::default(), None).unwrap_or_default());
        assert_eq!(full.get("claudeCode"), None, "full permissions run unsandboxed");
        assert_eq!(table.get("codex").unwrap().session_meta(Permissions::Workspace, &rules, None), None);
    }

    #[test]
    fn only_claude_and_t3_take_an_output_schema() {
        let table = AgentTable::parse(BUILTIN, None).unwrap();
        let schema = serde_json::json!({"type": "object", "properties": {"summary": {"type": "string"}}});
        let claude = table.get("claude").unwrap();
        claude.check_output_schema(Some(&schema)).unwrap();
        assert_eq!(claude.output.as_ref().unwrap().tool, "StructuredOutput");
        let meta = Value::Object(claude.session_meta(Permissions::Workspace, &Rules::default(), Some(&schema)).unwrap());
        let options = &meta["claudeCode"]["options"];
        assert_eq!(options["outputFormat"], serde_json::json!({"type": "json_schema", "schema": schema}));
        assert_eq!(options["settings"]["sandbox"]["enabled"], serde_json::json!(true), "next to the permissions' meta");
        let full = Value::Object(claude.session_meta(Permissions::Full, &Rules::default(), Some(&schema)).unwrap());
        assert_eq!(full["claudeCode"]["options"]["outputFormat"]["schema"], schema);
        let sealed = Value::Object(claude.session_meta(Permissions::Sealed, &Rules::default(), Some(&schema)).unwrap());
        let without = Value::Object(claude.session_meta(Permissions::Sealed, &Rules::default(), None).unwrap());
        let mut options = sealed["claudeCode"]["options"].as_object().unwrap().clone();
        assert_eq!(options.remove("outputFormat"), Some(serde_json::json!({"type": "json_schema", "schema": schema})));
        assert_eq!(Value::Object(options), without["claudeCode"]["options"], "tools, settingSources, strictMcpConfig and env stay");
        assert_eq!(sealed["claudeCode"]["options"]["tools"], serde_json::json!([]));
        table.get("t3").unwrap().check_output_schema(Some(&schema)).unwrap();
        for name in ["codex", "copilot", "gemini", "cursor", "droid", "opencode", "kilo", "antigravity", "amp"] {
            let spec = table.get(name).unwrap();
            let error = spec.check_output_schema(Some(&schema)).unwrap_err().to_string();
            assert!(error.starts_with(&format!("agent {name} can't return a result for --output-schema")), "{error}");
            spec.check_output_schema(None).unwrap();
            assert_eq!(spec.session_meta(Permissions::Full, &Rules::default(), Some(&schema)), None);
        }
    }

    #[test]
    fn only_claude_runs_sealed_sessions_without_tools_servers_instructions_or_memory() {
        let table = AgentTable::parse(BUILTIN, None).unwrap();
        let claude = table.get("claude").unwrap();
        claude.check_permissions(Permissions::Sealed).unwrap();
        assert_eq!(claude.mode_value(Permissions::Sealed), Some("default"), "asks for every tool; harnessmux denies");
        let meta = Value::Object(claude.session_meta(Permissions::Sealed, &Rules::default(), None).unwrap());
        let options = &meta["claudeCode"]["options"];
        assert_eq!(options["tools"], serde_json::json!([]), "no built-in tools");
        assert_eq!(options["settingSources"], serde_json::json!([]), "no user, project or local settings, hooks or CLAUDE.md");
        assert_eq!(options["strictMcpConfig"], serde_json::json!(true), "no MCP servers from settings or .mcp.json");
        assert_eq!(
            options["env"],
            serde_json::json!({"CLAUDE_CODE_DISABLE_CLAUDE_MDS": "1", "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1", "ENABLE_CLAUDEAI_MCP_SERVERS": "false"})
        );
        assert_eq!(options.get("settings"), None, "no sandbox settings needed without tools");
        for name in ["codex", "copilot", "gemini", "cursor", "droid", "opencode", "kilo", "antigravity", "amp", "t3"] {
            let error = table.get(name).unwrap().check_permissions(Permissions::Sealed).unwrap_err().to_string();
            assert!(error.starts_with(&format!("agent {name} can't run a sealed session")), "{error}");
            table.get(name).unwrap().check_permissions(Permissions::ReadOnly).unwrap();
        }
    }

    #[test]
    fn insert_adds_or_replaces_one_agent() {
        let mut table = AgentTable::parse(BUILTIN, None).unwrap();
        let mut claude = table.get("claude").unwrap().clone();
        claude.command = vec!["/opt/claude-agent-acp".into(), "--debug".into()];
        claude.adapter = None;
        table.insert(claude).unwrap();
        let claude = table.get("claude").unwrap();
        assert_eq!(claude.command, ["/opt/claude-agent-acp", "--debug"]);
        assert_eq!(claude.adapter, None);
        assert_eq!(claude.options.effort.as_deref(), Some("effort"), "the other keys stay");

        let mut mine = table.get("codex").unwrap().clone();
        mine.name = "mine".into();
        table.insert(mine.clone()).unwrap();
        assert!(table.names().contains(&"mine"));

        mine.command.clear();
        let err = table.insert(mine).unwrap_err().to_string();
        assert!(err.contains("agent mine needs a command"), "{err}");
    }

    #[test]
    fn a_broken_user_file_names_itself() {
        let err = AgentTable::parse(BUILTIN, Some(("/home/u/agents.toml".into(), "[agents.x]\nkind = 3"))).unwrap_err().to_string();
        assert!(err.starts_with("/home/u/agents.toml: agent x: "), "{err}");
    }

    #[test]
    fn an_unknown_key_in_the_user_file_is_refused_with_the_file_the_agent_and_the_known_keys() {
        for (text, agent, key, known) in [
            ("[agent.codex]\nlive = true", "", "agent", "agents"),
            ("[agents.claude]\nmetta = { workspace = {} }", "claude", "metta", "meta"),
            ("[agents.claude]\nname = \"other\"", "claude", "name", "command"),
            ("[agents.claude.optoins]\nmodel = \"model\"", "claude", "optoins", "options"),
            ("[agents.claude]\noptions = { modle = \"model\" }", "claude", "modle", "model"),
            ("[agents.claude]\nrules_meta = { deny_tool = \"a.b\" }", "claude", "deny_tool", "deny_tools"),
            ("[agents.claude]\noutput = { meta = \"a.b\", tool = \"T\", tol = \"T\" }", "claude", "tol", "tool"),
            ("[agents.claude]\nadapter = { npm = \"a\", version = \"1.0.0\", bin = \"a\", vesion = \"2\" }", "claude", "vesion", "version"),
            ("[agents.claude]\nmeta = { work-space = {} }", "claude", "work-space", "workspace"),
            ("[agents.claude]\nmodes = { read_only = \"plan\" }", "claude", "read_only", "read-only"),
            ("[agents.claude]\neffort = { hihg = \"high\" }", "claude", "hihg", "high"),
        ] {
            let err = AgentTable::parse(BUILTIN, Some(("/home/u/agents.toml".into(), text))).expect_err(text).to_string();
            let start = if agent.is_empty() { "/home/u/agents.toml: ".into() } else { format!("/home/u/agents.toml: agent {agent}: ") };
            assert!(err.starts_with(&start), "{err}");
            assert!(err.contains(&format!("`{key}`")) && err.contains(known), "{err}");
        }
    }
}
