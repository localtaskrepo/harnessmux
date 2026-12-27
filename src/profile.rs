//! What a session runs with: agent, model, effort, permissions, MCP servers, extra directories and environment.

use std::collections::BTreeMap;
use std::env::VarError;
use std::path::PathBuf;
use std::str::FromStr;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::rules::Rules;

macro_rules! named_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$vmeta])* #[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(raw: &str) -> Result<Self> {
                match raw {
                    $($text => Ok($name::$variant),)+
                    _ => Err(Error::Invalid(format!(
                        "{raw} is not a valid {}; use one of: {}",
                        stringify!($name).to_lowercase(),
                        Self::ALL.iter().map(|value| value.as_str()).collect::<Vec<_>>().join(", ")
                    ))),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

named_enum!(
    /// How much the agent may change: read-only, workspace (the working directory and `add_dirs`), full; sealed: no
    /// tools, no MCP servers, no instructions or memory, in an empty folder (only agents whose table maps it).
    #[derive(Default)]
    Permissions { Sealed = "sealed", ReadOnly = "read-only", #[default] Workspace = "workspace", Full = "full" }
);

named_enum!(
    /// Reasoning effort, mapped onto each agent's own values by the agent table.
    Effort { Low = "low", Medium = "medium", High = "high", Xhigh = "xhigh", Max = "max" }
);

named_enum!(
    /// What happens to a permission request from the agent: deny it, allow only reads, allow it, or wait for `answer`.
    PermissionPolicy { Deny = "deny", AllowReads = "allow-reads", Allow = "allow", Ask = "ask" }
);

impl Permissions {
    /// The policy used when the caller sets none: read-only allows reads; workspace and full allow, because the
    /// agent's mode (plan, accept edits, sandbox) already limits what it asks for.
    pub fn default_policy(self) -> PermissionPolicy {
        match self {
            Self::Sealed => PermissionPolicy::Deny,
            Self::ReadOnly => PermissionPolicy::AllowReads,
            Self::Workspace | Self::Full => PermissionPolicy::Allow,
        }
    }
}

/// An MCP server handed to the agent with the session. `type` picks the variant (`stdio`, `http` or `sse`); an entry
/// without one is `Stdio` with a `command`, `Http` with a `url`. Only `Sse` is saved with a `type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum McpServer {
    Stdio {
        command: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
    /// The older SSE transport; an agent that doesn't report `mcpCapabilities.sse` refuses to start with one.
    #[serde(serialize_with = "serialize_sse")]
    Sse { url: String, headers: BTreeMap<String, String> },
}

fn serialize_sse<S: Serializer>(url: &str, headers: &BTreeMap<String, String>, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Sse<'a> {
        r#type: &'a str,
        url: &'a str,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        headers: &'a BTreeMap<String, String>,
    }
    Sse { r#type: "sse", url, headers }.serialize(serializer)
}

impl<'de> Deserialize<'de> for McpServer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Self::from_entry(&Value::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl McpServer {
    fn from_entry(entry: &Value) -> std::result::Result<Self, String> {
        #[derive(Deserialize)]
        struct Local {
            command: String,
            #[serde(default)]
            args: Vec<String>,
            #[serde(default)]
            env: BTreeMap<String, String>,
        }
        #[derive(Deserialize)]
        struct Remote {
            url: String,
            #[serde(default)]
            headers: BTreeMap<String, String>,
        }
        let stdio = || Local::deserialize(entry).map(|Local { command, args, env }| Self::Stdio { command, args, env }).map_err(|error| error.to_string());
        let remote = || Remote::deserialize(entry).map_err(|error| error.to_string());
        let http = || remote().map(|Remote { url, headers }| Self::Http { url, headers });

        if !entry.is_object() {
            return Err("not an object with a `command` or a `url`".into());
        }
        match entry.get("type").filter(|kind| !kind.is_null()) {
            None if entry.get("command").is_some() => stdio().or_else(|error| http().map_err(|_| error)),
            None if entry.get("url").is_some() => http(),
            None => Err("it has neither a `command` nor a `url`".into()),
            Some(kind) => match kind.as_str() {
                Some("stdio" | "local") => stdio(),
                // Names other tools' files use for the same transport.
                Some("http" | "streamable-http" | "streamableHttp") => http(),
                Some("sse") => remote().map(|Remote { url, headers }| Self::Sse { url, headers }),
                _ => Err(format!("unknown type {kind}; use one of: stdio, http, sse")),
            },
        }
    }

    fn expand(&mut self, var: &impl Fn(&str) -> std::result::Result<String, VarError>) -> std::result::Result<(), String> {
        let texts: Vec<&mut String> = match self {
            Self::Stdio { command, args, env } => std::iter::once(command).chain(args).chain(env.values_mut()).collect(),
            Self::Http { url, headers } | Self::Sse { url, headers } => std::iter::once(url).chain(headers.values_mut()).collect(),
        };
        for text in texts {
            *text = expand(text, var)?;
        }
        Ok(())
    }

    /// The keys of `entry`, the one this server was read from, that it takes nothing from.
    fn ignored_keys(&self, entry: &Value) -> Vec<String> {
        let used: &[&str] = match self {
            Self::Stdio { .. } => &["type", "command", "args", "env"],
            Self::Http { .. } | Self::Sse { .. } => &["type", "url", "headers"],
        };
        let keys = entry.as_object().into_iter().flatten();
        keys.filter(|(key, value)| !used.contains(&key.as_str()) && !value.is_null()).map(|(key, _)| key.clone()).collect()
    }
}

/// What [`parse_mcp_file`] read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpFile {
    pub servers: BTreeMap<String, McpServer>,
    /// Server name to the keys of its entry that its transport doesn't use, such as `timeout` or a misspelled `envv`.
    pub ignored: BTreeMap<String, Vec<String>>,
}

/// `{"mcpServers": {"name": {...}}}`, the format Claude, Cursor and others use, or the bare map. As in Claude's files,
/// `${VAR}` and `${VAR:-default}` in `command`, `args`, `url` and the values of `env` and `headers` become what `var`
/// returns (`std::env::var` for the process's own environment); a variable that isn't set and has no default is an error.
/// An error says what is wrong with the text; the caller names the file.
pub fn parse_mcp_file(text: &str, var: impl Fn(&str) -> std::result::Result<String, VarError>) -> Result<McpFile> {
    let file: Value = serde_json::from_str(text).map_err(|error| Error::Invalid(error.to_string()))?;
    let Some(entries) = file.get("mcpServers").unwrap_or(&file).as_object() else {
        return Err(Error::Invalid("expected {\"mcpServers\": {\"name\": {\"command\": …} | {\"url\": …}}}".into()));
    };
    let mut read = McpFile::default();
    for (name, entry) in entries {
        let invalid = |error| Error::Invalid(format!("server {name}: {error}"));
        let mut server = McpServer::from_entry(entry).map_err(invalid)?;
        server.expand(&var).map_err(invalid)?;
        let ignored = server.ignored_keys(entry);
        if !ignored.is_empty() {
            read.ignored.insert(name.clone(), ignored);
        }
        read.servers.insert(name.clone(), server);
    }
    Ok(read)
}

/// `text` with each `${VAR}` and `${VAR:-default}` filled in. A variable set to nothing counts as set, as in Claude.
fn expand(text: &str, var: &impl Fn(&str) -> std::result::Result<String, VarError>) -> std::result::Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, reference, after)) = rest.split_once("${").and_then(|(before, tail)| {
        let (reference, after) = tail.split_once('}')?;
        Some((before, reference, after))
    }) {
        out.push_str(before);
        let (name, default) = reference.split_once(":-").map_or((reference, None), |(name, default)| (name, Some(default)));
        if default.is_some_and(|default| default.contains("${")) {
            return Err(format!("the default of the environment variable {name} can't hold another variable"));
        }
        match (var(name), default) {
            (Ok(value), _) => out.push_str(&value),
            (Err(VarError::NotPresent), Some(default)) => out.push_str(default),
            (Err(VarError::NotPresent), None) => return Err(format!("the environment variable {name} isn't set")),
            (Err(VarError::NotUnicode(_)), _) => return Err(format!("the environment variable {name} isn't valid UTF-8")),
        }
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

/// Refuses an output schema that isn't a JSON object. JSON Schema's `true` and `false` too: they describe no result.
pub fn check_schema(schema: &Value) -> Result<()> {
    let holds = match schema {
        Value::Object(_) => return Ok(()),
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
    };
    Err(Error::Invalid(format!("output schema holds {holds}, not a JSON object")))
}

/// Everything a session starts with. lotar converts its agent profiles into this.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    /// Model id as the agent lists it; rejected when the agent advertises models and this is not one of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    #[serde(default)]
    pub permissions: Permissions,
    /// Defaults to [`Permissions::default_policy`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_permission: Option<PermissionPolicy>,
    /// Commands, tools and write locations decided before the policy.
    #[serde(default, skip_serializing_if = "Rules::is_empty")]
    pub rules: Rules,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_servers: BTreeMap<String, McpServer>,
    /// Extra directories the agent may use (ACP `additionalDirectories`). A relative one is resolved against the directory
    /// of the process that calls [`crate::Session::prepare`] or [`crate::Session::start`], not the session's. An agent
    /// that doesn't report support for them runs without, and a notice says so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_dirs: Vec<PathBuf>,
    /// Environment for the agent's process, on top of the inherited one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Other ACP config options, set after the session starts: option id to value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
    /// t3 only: the T3 Code provider instance the model runs on (`claudeAgent`, `codex`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// t3 only: start the thread in a new git worktree based on this branch, tag or commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_base: Option<String>,
    /// t3 only: the branch for that worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// t3 only: the linked T3 Code environment the thread runs on, by id or label (`t3 environment list`); none: the
    /// T3 Code server on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Session title (t3 thread title; ignored by agents without titles).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// t3 and claude (agents with `output` in the table; the others refuse it): a JSON Schema the turn's result must
    /// match. T3 Code has the agent submit it (`t3_submit_output`), claude its `StructuredOutput` tool; the result comes
    /// as a `turn.output` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

impl Profile {
    pub fn policy(&self) -> PermissionPolicy {
        if self.permissions == Permissions::Sealed {
            return PermissionPolicy::Deny;
        }
        self.on_permission.unwrap_or_else(|| self.permissions.default_policy())
    }

    /// What a sealed session can't have: anything that hands the agent a tool, a directory or a way to allow a request,
    /// and environment variables or options, which could undo what the agent table's `sealed` mapping turns off.
    pub fn check_sealed(&self) -> Result<()> {
        if self.permissions != Permissions::Sealed {
            return Ok(());
        }
        let mut refused = Vec::new();
        if !self.mcp_servers.is_empty() {
            refused.push("MCP servers (--mcp)");
        }
        if !self.add_dirs.is_empty() {
            refused.push("extra directories (--add-dir)");
        }
        if !self.rules.allow_tools.is_empty() {
            refused.push("allowed tools (--allow-tool)");
        }
        if self.on_permission.is_some_and(|policy| policy != PermissionPolicy::Deny) {
            refused.push("a permission policy other than deny (--on-permission)");
        }
        if !self.env.is_empty() {
            refused.push("environment variables (--env)");
        }
        if !self.options.is_empty() {
            refused.push("options (--option)");
        }
        if refused.is_empty() { Ok(()) } else { Err(Error::Invalid(format!("a sealed session takes no {}", refused.join(", ")))) }
    }

    /// Refuses an empty or blank rule: it matches nothing, so a caller whose variable is unset would believe a command
    /// or tool refused that isn't. Only a new session is checked: one saved with such a rule still resumes.
    pub fn check_rules(&self) -> Result<()> {
        let rules = &self.rules;
        for (flag, rules) in [("--deny-command", &rules.deny_commands), ("--allow-tool", &rules.allow_tools), ("--deny-tool", &rules.deny_tools)] {
            if let Some(blank) = rules.iter().find(|rule| rule.trim().is_empty()) {
                return Err(Error::Invalid(format!("{flag} {blank:?} is empty and would match nothing")));
            }
        }
        Ok(())
    }

    /// A sealed session ends with its owner process: the agent keeps no transcript of it to resume from.
    pub fn check_resume(&self) -> Result<()> {
        if self.permissions == Permissions::Sealed {
            return Err(Error::Invalid(
                "a sealed session can't be resumed once its process ended: the agent keeps no transcript of it; start a new one with `harnessmux run`".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_parse_and_name_the_valid_values() {
        assert_eq!("read-only".parse::<Permissions>().unwrap(), Permissions::ReadOnly);
        assert_eq!("xhigh".parse::<Effort>().unwrap(), Effort::Xhigh);
        let err = "ultra".parse::<Effort>().unwrap_err().to_string();
        assert_eq!(err, "ultra is not a valid effort; use one of: low, medium, high, xhigh, max");
        assert_eq!(Permissions::ReadOnly.default_policy(), PermissionPolicy::AllowReads);
        assert_eq!("sealed".parse::<Permissions>().unwrap(), Permissions::Sealed);
    }

    #[test]
    fn sealed_profiles_refuse_tools_directories_allowing_policies_env_and_options() {
        let sealed = Profile { permissions: Permissions::Sealed, ..Profile::default() };
        sealed.check_sealed().unwrap();
        assert_eq!(Profile { on_permission: Some(PermissionPolicy::Allow), ..sealed.clone() }.policy(), PermissionPolicy::Deny);
        Profile { on_permission: Some(PermissionPolicy::Deny), ..sealed.clone() }.check_sealed().unwrap();
        let open = Profile {
            mcp_servers: BTreeMap::from([("lotar".into(), McpServer::Stdio { command: "lotar".into(), args: vec![], env: BTreeMap::new() })]),
            add_dirs: vec!["/work/other".into()],
            rules: Rules { allow_tools: vec!["Read".into()], ..Rules::default() },
            on_permission: Some(PermissionPolicy::AllowReads),
            env: BTreeMap::from([("CLAUDE_CONFIG_DIR".into(), "/tmp/x".into())]),
            options: BTreeMap::from([("mode".into(), "bypassPermissions".into())]),
            ..sealed
        };
        assert_eq!(
            open.check_sealed().unwrap_err().to_string(),
            "a sealed session takes no MCP servers (--mcp), extra directories (--add-dir), allowed tools (--allow-tool), a permission policy other than deny (--on-permission), environment variables (--env), options (--option)"
        );
        Profile { add_dirs: vec!["/x".into()], ..Profile::default() }.check_sealed().unwrap();
    }

    #[test]
    fn only_sealed_sessions_refuse_a_resume() {
        Profile::default().check_resume().unwrap();
        let sealed = Profile { permissions: Permissions::Sealed, ..Profile::default() };
        assert!(sealed.check_resume().unwrap_err().to_string().starts_with("a sealed session can't be resumed"));
    }

    fn unset(_: &str) -> std::result::Result<String, VarError> {
        Err(VarError::NotPresent)
    }

    #[test]
    fn mcp_files_take_both_shapes() {
        let read = |text: &str| parse_mcp_file(text, unset).map(|file| file.servers);
        let wrapped = read(r#"{"mcpServers":{"lotar":{"command":"lotar","args":["mcp"]},"web":{"url":"http://localhost:1/mcp"}}}"#).unwrap();
        assert_eq!(wrapped["lotar"], McpServer::Stdio { command: "lotar".into(), args: vec!["mcp".into()], env: BTreeMap::new() });
        assert!(matches!(wrapped["web"], McpServer::Http { .. }));
        let bare = read(r#"{"x":{"command":"x"}}"#).unwrap();
        assert_eq!(bare.len(), 1);
        assert!(read("[]").is_err());
    }

    /// HARN-184: `type` decides; without one, `command` or `url` does, as before.
    #[test]
    fn an_mcp_servers_type_picks_its_transport() {
        let one = |entry: &str| parse_mcp_file(&format!(r#"{{"mcpServers":{{"x":{entry}}}}}"#), unset).unwrap().servers.remove("x").unwrap();
        let http = McpServer::Http { url: "https://e.test".into(), headers: BTreeMap::new() };
        let stdio = McpServer::Stdio { command: "x".into(), args: vec![], env: BTreeMap::new() };
        for kind in ["http", "streamable-http", "streamableHttp"] {
            assert_eq!(one(&format!(r#"{{"type":"{kind}","url":"https://e.test"}}"#)), http, "{kind}");
        }
        for kind in ["stdio", "local"] {
            assert_eq!(one(&format!(r#"{{"type":"{kind}","command":"x"}}"#)), stdio, "{kind}");
        }
        assert_eq!(one(r#"{"type":"http","command":"x","url":"https://e.test"}"#), http, "type wins");
        assert_eq!(one(r#"{"command":"x","url":"https://e.test"}"#), stdio);
        assert_eq!(one(r#"{"command":null,"url":"https://e.test"}"#), http);
        assert_eq!(
            one(r#"{"type":"sse","url":"https://e.test","headers":{"A":"b"}}"#),
            McpServer::Sse { url: "https://e.test".into(), headers: BTreeMap::from([("A".into(), "b".into())]) }
        );
    }

    #[test]
    fn a_wrong_mcp_entry_is_an_error_that_names_the_server() {
        for (entry, why) in [
            (r#"{"cmd":"x"}"#, "it has neither a `command` nor a `url`"),
            (r#"{"command":"x","args":"mcp"}"#, "invalid type: string \"mcp\", expected a sequence"),
            (r#"{"type":"sse","command":"x"}"#, "missing field `url`"),
            (r#"{"type":"stdio","url":"https://e.test"}"#, "missing field `command`"),
            (r#"{"type":"ws","url":"https://e.test"}"#, "unknown type \"ws\"; use one of: stdio, http, sse"),
            (r#"{"type":1,"url":"https://e.test"}"#, "unknown type 1; use one of: stdio, http, sse"),
            (r#""x""#, "not an object with a `command` or a `url`"),
        ] {
            for file in
                [format!(r#"{{"mcpServers":{{"good":{{"command":"x"}},"wrong":{entry}}}}}"#), format!(r#"{{"good":{{"command":"x"}},"wrong":{entry}}}"#)]
            {
                assert_eq!(parse_mcp_file(&file, unset).unwrap_err().to_string(), format!("server wrong: {why}"), "{file}");
            }
        }
    }

    /// HARN-298
    #[test]
    fn variables_in_an_mcp_file_are_filled_in_once() {
        let var = |name: &str| match name {
            "A" => Ok("a".to_string()),
            "EMPTY" => Ok(String::new()),
            "TEXT" => Ok("${A}".to_string()),
            "BAD" => Err(VarError::NotUnicode("sekret".into())),
            _ => Err(VarError::NotPresent),
        };
        for (text, filled) in [
            ("${A}-${A}", "a-a"),
            ("${A:-x}", "a"),
            ("${NO:-x:-y}", "x:-y"),
            ("${NO:-}", ""),
            ("${EMPTY:-x}", ""),
            ("${TEXT}", "${A}"),
            ("$A ${A", "$A ${A"),
            ("é${A}é", "éaé"),
        ] {
            assert_eq!(expand(text, &var).as_deref(), Ok(filled), "{text}");
        }
        for (text, why) in [
            ("${NO}", "the environment variable NO isn't set"),
            ("${env:A}", "the environment variable env:A isn't set"),
            ("${BAD:-x}", "the environment variable BAD isn't valid UTF-8"),
            ("${NO:-${A}}", "the default of the environment variable NO can't hold another variable"),
        ] {
            assert_eq!(expand(text, &var), Err(why.to_string()), "{text}");
        }
    }

    /// HARN-298: what the server's transport doesn't use, also a key of the other transport; `null` is no value.
    #[test]
    fn keys_a_server_does_not_use_are_listed() {
        let ignored = |entry: &str| parse_mcp_file(&format!(r#"{{"x":{entry}}}"#), unset).unwrap().ignored.remove("x").unwrap_or_default();
        assert_eq!(ignored(r#"{"type":"stdio","command":"x","args":[],"env":{},"cwd":null}"#), [""; 0]);
        assert_eq!(ignored(r#"{"type":"sse","url":"https://e.test","headers":{}}"#), [""; 0]);
        assert_eq!(ignored(r#"{"command":"x","url":"https://e.test","cwd":"/tmp"}"#), ["url", "cwd"]);
        assert_eq!(ignored(r#"{"url":"https://e.test","env":{},"timeout":1}"#), ["env", "timeout"]);
    }

    /// Records written before HARN-184 hold no `type`; only an SSE server is saved with one.
    #[test]
    fn mcp_servers_load_from_records_and_are_saved_as_before() {
        let saved = r#"{"permissions":"workspace","mcp_servers":{"a":{"command":"a","args":["mcp"],"env":{"K":"v"}},"b":{"url":"https://e.test/mcp","headers":{"A":"b"}},"c":{"type":"sse","url":"https://e.test/sse"}}}"#;
        let profile: Profile = serde_json::from_str(saved).unwrap();
        assert!(matches!(profile.mcp_servers["a"], McpServer::Stdio { .. }));
        assert!(matches!(profile.mcp_servers["b"], McpServer::Http { .. }));
        assert!(matches!(profile.mcp_servers["c"], McpServer::Sse { .. }));
        assert_eq!(serde_json::to_string(&profile).unwrap(), saved);
    }
}
