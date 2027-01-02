//! Permission rules: commands, tools and write locations a session refuses or allows, decided before the policy.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod braces;
mod windows;

use braces::Marked;

/// Rules applied to each permission request before the policy ([`crate::Profile::policy`]). Agents whose table entry
/// has `rules_meta` also get the tool lists and commands natively, for the tool calls they run without asking.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    /// Shell commands refused: a command line that runs one of these is denied, e.g. `git push`. The line is read as
    /// a shell reads it (quotes, `&&`, `;`, `|`, `$(…)`, `sh -c "…"`), with the program's options and their values
    /// skipped; where an unknown option may or may not take the next word, the command is refused. An option in the
    /// denied command (`git push --force`, `rm -rf`) has to be on the line too, at any place. With any command here, a
    /// request to run one (kind `execute`) that names none that can be read is refused, but not an MCP tool's approval.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_commands: Vec<String>,
    /// Tools allowed without the policy, by the name the agent gives them; a trailing `*` matches a prefix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_tools: Vec<String>,
    /// Tools refused, matched like `allow_tools`; refusing wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_tools: Vec<String>,
    /// Refuse edits, deletes and moves of paths outside the working directory and `add_dirs` (also through a symlink),
    /// or that name no path, and Codex's requests to make a folder outside them writable in its sandbox.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confine_writes: bool,
}

impl Rules {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// `Some((allow, why))` when a rule decides the request (the `requestPermission` params as JSON); `None` leaves it
    /// to the policy. `roots` are the working directory and the extra directories.
    pub fn decide(&self, request: &Value, roots: &[PathBuf]) -> Option<(bool, String)> {
        let call = request.get("toolCall").unwrap_or(&Value::Null);
        let cwd = roots.first().map(PathBuf::as_path).unwrap_or(Path::new("/"));
        let (command, script) = (command(call), workflow_script(call, cwd));
        if let Some(command) = &command
            && let Some(denied) = self.deny_commands.iter().find(|denied| runs(command, denied))
        {
            return Some((false, format!("rule deny_commands {denied}")));
        }
        if let Some(script) = &script
            && let Some(denied) = self.deny_commands.iter().find(|denied| script_runs(script, denied))
        {
            return Some((false, format!("rule deny_commands {denied}")));
        }
        if !self.deny_commands.is_empty() && command.is_none() && script.is_none() && asks_for_a_command(request) {
            return Some((false, "rule deny_commands: the request names no command that can be read".into()));
        }
        let tool = tool_name(call);
        if let Some(pattern) = tool.as_deref().and_then(|tool| self.deny_tools.iter().find(|pattern| matches(pattern, tool))) {
            return Some((false, format!("rule deny_tools {pattern}")));
        }
        if self.confine_writes {
            if bypasses_sandbox(request) {
                return Some((false, "rule confine_writes: BypassSandbox is refused".into()));
            }
            let mut touched = Vec::new();
            if let Some(kind) = write_kind(call) {
                touched = paths(call);
                if touched.is_empty() {
                    return Some((false, format!("rule confine_writes: the {kind} names no path")));
                }
            }
            match writable_folders(call) {
                Ok(folders) => touched.extend(folders),
                Err(scope) => return Some((false, format!("rule confine_writes: write access to {scope} can't be checked"))),
            }
            let roots: Vec<PathBuf> = roots.iter().filter_map(|root| resolve(cwd, root)).collect();
            for path in &touched {
                // The system goes to the parent of a link's target on `link/..`; a tool that drops `..` from the text
                // before it opens the path stays next to the link. Both places have to be inside.
                for reading in [cwd.join(path), without_parents(&cwd.join(path))] {
                    let Some(target) = resolve(cwd, &reading) else {
                        return Some((false, format!("rule confine_writes: {} goes through too many symlinks", path.display())));
                    };
                    if !roots.iter().any(|root| target.starts_with(root)) {
                        return Some((false, format!("rule confine_writes: {} is outside the session's directories", target.display())));
                    }
                }
            }
        }
        if let Some(pattern) = tool.as_deref().and_then(|tool| self.allow_tools.iter().find(|pattern| matches(pattern, tool))) {
            return Some((true, format!("rule allow_tools {pattern}")));
        }
        None
    }
}

fn matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

/// Whether one of the commands in `line` runs `denied`: its program (by file name, after variable assignments and
/// wrappers such as `env` or `sudo`), then its other words with the program's options skipped ([`words_match`]), so
/// `git -C . push` and `git -c a=b push` run `git push`; its options may be anywhere ([`arguments_match`]). The line is read as a shell reads it ([`Shell`]), so a quoted word stays one word
/// (`git -C "/tmp/my repo" push`); commands in `sh -c "…"`, `sudo -s "…"`, `ssh host "…"`, `eval`, `trap`, `env -S`, `npx -c`, `tmux new "…"`, `find -exec`, `fd -x` and `$(…)` count too, and those given to PowerShell or `cmd` ([`windows`]). What only the shell knows
/// when it runs the line (a program or subcommand from a variable, an alias set elsewhere, a script piped into `sh`) isn't seen.
fn runs(command: &Command, denied: &str) -> bool {
    let denied = denied_words(denied);
    match command {
        Command::Line(line) => line_runs(line, &denied, false),
        Command::Args(words) => words_run(words, &denied),
    }
}

/// The words of a denied command, its program by file name ([`file_name`]) as [`names`] reads the program of a line.
fn denied_words(denied: &str) -> Vec<&str> {
    let mut words: Vec<&str> = denied.split_whitespace().collect();
    if let Some(program) = words.first_mut() {
        *program = file_name(program);
    }
    words
}

/// Scripts nested deeper than this (`sh -c "sh -c …"`) aren't read.
const MAX_DEPTH: usize = 8;

/// `arrays_run`: as for [`scripts_run`].
fn line_runs(line: &str, denied: &[&str], arrays_run: bool) -> bool {
    scripts_run(vec![line.to_owned()], denied, 0, arrays_run)
}

fn words_run(words: &[String], denied: &[&str]) -> bool {
    let mut scripts = Vec::new();
    command_runs(words, denied, &mut scripts) || scripts_run(scripts, denied, 1, may_run_arrays(words))
}

/// Whether one of `scripts`, nested `depth` deep, or a script in them runs `denied`. All scripts of one depth are read
/// before the deeper ones and each text once: in `watch watch …` the same text is reached in exponentially many ways.
/// `arrays_run`: an array's words count as a command also when its script doesn't use the array ([`may_run_arrays`]).
fn scripts_run(mut scripts: Vec<String>, denied: &[&str], depth: usize, mut arrays_run: bool) -> bool {
    let mut read = HashSet::new();
    // The here-documents and here-strings of the scripts read so far that nothing there runs. A shell in a script nested
    // in those may still read them (`script -c "cat | sh" <<EOF`).
    let mut texts = Vec::new();
    let mut followed = HashSet::new();
    for _ in depth..=MAX_DEPTH {
        let mut nested = Vec::new();
        let mut unread = Vec::new();
        for script in scripts {
            if read.contains(&script) {
                continue;
            }
            let mut shell = Shell::new(&script);
            shell.read_lists();
            read.insert(script);
            arrays_run = arrays_run || shell.commands.iter().any(|words| may_run_arrays(words));
            shell.run_arrays(arrays_run);
            if shell.commands.iter().any(|words| command_runs(words, denied, &mut nested)) {
                return true;
            }
            if texts.is_empty() && shell.bodies.is_empty() && shell.here_strings.is_empty() {
                continue;
            }
            let runs_text = shell.commands.iter().any(|words| may_run_text(words));
            if runs_text {
                nested.append(&mut texts);
            }
            let runs_bodies = runs_text
                || (!shell.bodies.is_empty() && (shell.commands.iter().any(|words| may_run_body(words)) || text_lands_in_script(&shell, &mut followed)));
            if runs_bodies { &mut nested } else { &mut unread }.extend(shell.bodies);
            let runs_strings = runs_text || (!shell.here_strings.is_empty() && shell.commands.iter().any(|words| may_run_input(words)));
            if runs_strings { &mut nested } else { &mut unread }.extend(shell.here_strings);
        }
        texts.append(&mut unread);
        scripts = nested;
    }
    false
}

/// Whether a command may run text it is given: one that names a shell in any word (`docker exec -i box sh`) or in the
/// text of `env -S`, or starts one with an option of `sudo` ([`SHELL_OPTIONS`]), by itself ([`SHELL_STARTERS`]) or through `ssh`, `eval` or `source`. Which here-document reaches it (through a
/// pipe, `"$(…)"`, a file) isn't followed: with one on the line, all of the line's here-documents are read as scripts.
fn may_run_text(words: &[String]) -> bool {
    starts_shell(words) || ssh_commands(words).any(|command| command.is_empty() || remote_command_starts_shell(command))
}

/// Whether the command `words` may run an array its line never names: it runs text or a file in the same shell, makes
/// another name for a variable (`declare -n`), or is a shell in which `a=(git push)` isn't an array.
fn may_run_arrays(words: &[String]) -> bool {
    let named = |programs: &[&str]| words.iter().any(|word| programs.contains(&word.as_str()));
    let other_name = named(&["nameref"]) || (named(DECLARES) && words.iter().any(|word| word.starts_with('-') && word.contains('n')));
    // Looked for first, also in a text `env -S` splits: following a long chain of wrappers takes long.
    let mentioned = |program: &str| words.iter().any(|word| word.split([' ', '\t', '\n', '\'', '"']).any(|word| names(word, program)));
    let runs = |program: &str| mentioned(program) && command_runs(words, &[program], &mut Vec::new());
    other_name || ["eval", "source", ".", "trap", "fish"].iter().chain(windows::SHELLS).any(|program| runs(program))
}

/// Whether the command `ssh` runs may run text it is given. Another `ssh` in it counts without a look at its command.
fn remote_command_starts_shell(command: &[String]) -> bool {
    Shell::read(&command.join(" ")).commands.iter().any(|words| starts_shell(words) || ssh_commands(words).next().is_some())
}

fn starts_shell(words: &[String]) -> bool {
    // Only the words themselves count, not the scripts in them.
    let runs = |words: &[String], program: &[&str]| command_runs(words, program, &mut Vec::new());
    // Only as the program: `cmd` is also a common folder.
    windows::SHELLS.iter().any(|shell| words.iter().any(|word| names(word, shell)) && runs(words, &[shell])) || SHELLS.iter().any(|shell| words.iter().any(|word| names(word, shell)) || runs(words, &[shell]))
        // Each word is tried as a start here, so the programs in them don't again.
        || (0..words.len()).any(|at| SHELL_OPTIONS.iter().any(|shell| command_runs_in(&words[at..], shell, &mut Vec::new(), Tried::All)))
        || ["eval", "source", "."].iter().any(|program| runs(words, &[program]))
        || starts_shell_by_itself(words)
}

/// Whether the program a command runs, itself or behind [`WRAPPERS`] or another of them, is one of the
/// [`SHELL_STARTERS`] without a command.
fn starts_shell_by_itself(words: &[String]) -> bool {
    let mut words = words.to_vec();
    while let Some((first, args)) = program_of(&words) {
        words = if let Some(command) = command_for_shell(first, args) {
            if command.is_empty() {
                return true;
            }
            command
        } else if names(first, "env")
            && let Some(split) = env_split_command(args)
        {
            after_wrapper_options(first, &split).to_vec()
        } else if names_one_of(first, WRAPPERS) && !(first == "command" && args.first().is_some_and(|word| word == "-v" || word == "-V")) {
            after_wrapper_options(first, args).to_vec()
        } else {
            return false;
        };
    }
    false
}

/// The command given to one of the [`SHELL_STARTERS`], empty when it starts a shell; `None` for another program and for
/// one of the [`NO_SHELL`] forms.
fn command_for_shell(first: &str, args: &[String]) -> Option<Vec<String>> {
    let starters = SHELL_STARTERS.iter().filter(|starter| names(first, starter.program));
    let (starter, mut args) = starters.filter_map(|starter| Some((starter, after_subcommand(args, starter.subcommand)?))).next()?;
    let no_shell = NO_SHELL.iter().any(|(program, forms)| *program == starter.program && args.first().is_some_and(|word| forms.contains(&word.as_str())));
    let mut words_before = starter.words_before;
    while let Some((word, rest)) = args.split_first() {
        if word == "--" && starter.words_before == usize::MAX {
            return Some(rest.to_vec());
        }
        if word == "--" && starter.program == "vagrant" {
            // The words after it are arguments of `ssh`, which gets the host from `vagrant`.
            return ssh_command(&[&["host".to_owned()], rest].concat()).map(<[String]>::to_vec);
        }
        match next_option(args, starter.values) {
            Some((Some(('c', value)), rest)) => return Some([&[value.to_owned()], rest].concat()),
            Some((_, rest)) => args = rest,
            // `wsl ~` starts in the home directory.
            None if word == "~" => args = rest,
            // `newgrp - group` and `sg - group` start a login shell.
            None if word == "-" && ["newgrp", "sg"].contains(&starter.program) => args = rest,
            None if words_before == 0 => return Some(args.to_vec()),
            None => {
                words_before -= 1;
                args = rest;
            }
        }
    }
    (!no_shell).then(Vec::new)
}

/// Whether a command may run a here-string's text without a shell on the line: its program runs the lines it reads, or
/// its program or a script it gives comes from a variable or substitution, which may hold the text (`read c <<< …; $c`).
fn may_run_input(words: &[String]) -> bool {
    let mut scripts = Vec::new();
    let mut runs = |program: &str| command_runs(words, &[program], &mut scripts);
    let reads = ["xargs", "parallel", "at", "batch"].iter().any(|program| runs(program));
    let programs: HashSet<&str> = words.iter().map(|word| file_name(word)).filter(|name| name.contains('$')).collect();
    reads || programs.into_iter().any(runs) || scripts.iter().any(|script| script.contains('$'))
}

/// [`may_run_input`] for a here-document, which more often holds a message or a file: a variable counts only where the
/// program is (not in `sudo tee "$f"`), and `xargs` only when its input gives the program (`xargs env`, not `xargs rm`).
fn may_run_body(words: &[String]) -> bool {
    let mut scripts = Vec::new();
    // No program has this name: only the scripts are wanted.
    command_runs(words, &["\0"], &mut scripts);
    let after = |program: &'static str| (1..=words.len()).filter(move |at| names(&words[at - 1], program)).map(|at| &words[at..]);
    let guesses: HashSet<String> = after("parallel").flat_map(parallel_guesses).collect();
    scripts.retain(|script| !guesses.contains(script));
    let inputs = placeholders(words);
    program_is_input(words, &inputs)
        || scripts.iter().any(|script| {
            let commands = Shell::read(script).commands;
            commands.iter().any(|words| program_is_input(words, &[inputs.clone(), placeholders(words)].concat()))
        })
}

/// Whether text that a command of `shell` reads becomes part of a script: a placeholder in it (`xargs -I % script -c
/// "make %"`), a word `xargs` or `parallel` adds (`xargs ssh host make`), or a variable or substitution that holds the
/// text and that this shell expands (`ssh host "make $l"`, not `'make "$l"'`; [`Shell::read_with_inputs`]). `seen`: the
/// scripts, with their placeholders, in which earlier calls found none.
fn text_lands_in_script(shell: &Shell, seen: &mut HashSet<(String, Vec<String>)>) -> bool {
    let mut scripts = vec![(shell.chars.iter().collect::<String>(), vec![READ_TEXT.to_string()])];
    for _ in 0..=MAX_DEPTH {
        let mut nested = Vec::new();
        for (script, inputs) in scripts {
            if !seen.insert((script.clone(), inputs.clone())) {
                continue;
            }
            let commands = Shell::read_with_inputs(&script).commands;
            let added: Vec<_> = commands.iter().filter_map(|words| with_added_words(words)).collect();
            for words in commands.into_iter().chain(added) {
                let after = |program: &'static str| (1..=words.len()).filter(|at| names(&words[at - 1], program)).map(|at| &words[at..]).collect::<Vec<_>>();
                let mut inputs = inputs.clone();
                inputs.extend(after("xargs").into_iter().flat_map(|args| placeholders_of("xargs", args)).map(str::to_owned));
                inputs.sort_unstable();
                inputs.dedup();
                let parallel = after("parallel");
                let mut all_inputs = inputs.clone();
                all_inputs.extend(parallel.iter().flat_map(|args| placeholders_of("parallel", args)).map(str::to_owned));
                let guesses: HashSet<String> = parallel.iter().flat_map(|args| parallel_guesses(args)).collect();
                let of_parallel: HashSet<String> = parallel.iter().flat_map(|args| parallel_scripts(args)).collect();
                let mut found = Vec::new();
                // No program has this name: only the scripts are wanted.
                command_runs(&words, &["\0"], &mut found);
                for script in found.into_iter().filter(|script| !guesses.contains(script)) {
                    // `parallel` quotes what it puts into its own script.
                    let landing = if of_parallel.contains(&script) { &inputs } else { &all_inputs };
                    if landing.iter().any(|input| has_unquoted(&script, input, &words)) {
                        // A later call may start at one of the scripts this one came through.
                        seen.clear();
                        return true;
                    }
                    nested.push((script, all_inputs.clone()));
                }
            }
        }
        scripts = nested;
    }
    false
}

/// The first `xargs` or `parallel` in a command, from there on, with a word for what it adds to its command: text it
/// reads. `None` when it replaces a placeholder, runs no command or, as `parallel --pipe`, gives the text as input.
/// GNU `xargs` drops its placeholder at a later `-L`, `-l` or `-n`, other than `-n1`; that of BSD's `-J` stays.
fn with_added_words(words: &[String]) -> Option<Vec<String>> {
    (0..words.len()).find_map(|at| {
        let (program, args) = words[at..].split_first()?;
        if names(program, "xargs") {
            let mut command = args;
            let mut replaces = false;
            while let Some((given, rest)) = next_wrapper_option("xargs", command) {
                let optional = optional_value("xargs", &command[0]);
                match optional.or(given) {
                    Some(('J', _)) => return None,
                    Some(('i' | 'I', _)) => replaces = true,
                    Some(('l' | 'L', _)) => replaces = false,
                    Some(('n', count)) if count.parse() != Ok(1) => replaces = false,
                    _ => {}
                }
                // An optional value is never the next word.
                command = if optional.is_some() { &command[1..] } else { rest };
            }
            return (!replaces && !command.is_empty()).then(|| [&words[at..], &[READ_TEXT.to_string()]].concat());
        }
        if !names(program, "parallel") || !reads_input(args) {
            return None;
        }
        let (command, given) = split_parallel(args);
        let pipes = command.iter().any(|word| word.starts_with("--pipe") || word == "--spreadstdin");
        let adds = !pipes && !after_wrapper_options("parallel", command).is_empty() && placeholders_of("parallel", args).is_empty();
        adds.then(|| [&words[at..=at], command, &["{}".to_owned()], given].concat())
    })
}

/// Whether `input` is in `script` other than in one of `words` that the program quoted for the shell ([`quoted`]).
fn has_unquoted(script: &str, input: &str, words: &[String]) -> bool {
    let given = words.iter().filter(|word| word.contains(input));
    script.contains(input) && given.fold(script.to_owned(), |script, word| script.replace(&quoted(std::slice::from_ref(word)), "")).contains(input)
}

/// [`program_of`], also behind a program that runs a builtin in the same shell.
fn builtin_of(mut words: &[String]) -> Option<(&String, &[String])> {
    loop {
        let (program, args) = program_of(words)?;
        if !["builtin", "command", "time", "noglob", "nocorrect"].contains(&program.as_str()) {
            return Some((program, args));
        }
        let options = args.iter().take_while(|word| word.starts_with('-')).count();
        words = &args[options..];
    }
}

/// The variables a command sets to text it reads. The values of its options are among them, which does no harm.
fn variables_read(words: &[String]) -> Vec<String> {
    let Some((program, args)) = builtin_of(words) else { return Vec::new() };
    let default = match program.as_str() {
        "read" => "REPLY",
        "mapfile" | "readarray" => "MAPFILE",
        _ => return Vec::new(),
    };
    // `read -ral` has the name after the `a`.
    let attached = args.iter().filter(|_| program == "read").filter_map(|word| Some(word.strip_prefix('-')?.split_once('a')?.1));
    args.iter().map(String::as_str).chain(attached).filter(|word| is_variable(word)).chain([default]).map(str::to_owned).collect()
}

/// The variables a command sets to text with [`READ_TEXT`]: an assignment alone or after `export` or one of [`DECLARES`],
/// a `for` or `printf -v`.
fn variables_copied(words: &[String]) -> Vec<String> {
    let copied = |words: &[String]| {
        let set = words.iter().filter(|word| is_assignment(word)).filter_map(|word| word.split_once('=')).filter(|(_, value)| value.contains(READ_TEXT));
        set.filter_map(|(name, _)| name.split(['+', '[']).next()).map(str::to_owned).collect()
    };
    match builtin_of(words) {
        None => copied(words),
        Some((program, args)) if program == "export" || DECLARES.contains(&program.as_str()) => copied(args),
        Some((program, [name, values @ ..])) if program == "for" && values.iter().any(|word| word.contains(READ_TEXT)) => vec![name.clone()],
        Some((program, args)) if program == "printf" && args.iter().any(|word| word.contains(READ_TEXT)) => match next_option(args, &[('v', "")]) {
            Some((Some((_, name)), _)) => name.split('[').next().map(str::to_owned).into_iter().collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Programs that print what they read, with how many words that are no option they take before their files, their
/// options with a value, and the letters of those that give the script, which is then no such word.
const FILTERS: &[(&str, usize, ValueOptions, &str)] = &[
    ("cat", 0, &[], ""),
    ("tac", 0, &[], ""),
    ("rev", 0, &[], ""),
    ("uniq", 0, &[], ""),
    ("sort", 0, &[('k', "key"), ('t', "field-separator")], ""),
    ("head", 0, &[('n', "lines"), ('c', "bytes")], ""),
    ("tail", 0, &[('n', "lines"), ('c', "bytes")], ""),
    ("cut", 0, &[('d', "delimiter"), ('f', "fields"), ('c', "characters"), ('b', "bytes")], ""),
    ("paste", 0, &[('d', "delimiters")], ""),
    ("sed", 1, &[('e', "expression"), ('f', "file")], "ef"),
    ("grep", 1, &[('e', "regexp"), ('f', "file"), ('m', "max-count"), ('A', "after-context"), ('B', "before-context"), ('C', "context")], "ef"),
    ("awk", 1, &[('F', "field-separator"), ('v', "assign"), ('f', "file"), ('e', "source")], "ef"),
    ("jq", 1, &[('f', "from-file")], "f"),
    // Only with an option that loops over the input ([`perl_loops`]).
    ("perl", 1, &[('e', ""), ('E', ""), ('M', ""), ('m', ""), ('I', ""), ('F', "")], "eE"),
    // They take no file to read.
    ("tr", usize::MAX, &[], ""),
    ("tee", usize::MAX, &[], ""),
];

/// The names of a program's input as a file.
const INPUT_FILES: &[&str] = &["-", "/dev/stdin", "/dev/fd/0"];

/// Whether a command prints its input, itself or behind [`WRAPPERS`]: one of the [`FILTERS`] without a file, or `xargs`
/// or `parallel` that prints the words it reads.
fn prints_input(words: &[String]) -> bool {
    let Some((program, mut args)) = behind_wrappers(words) else { return false };
    if let Some(adder) = ["xargs", "parallel"].into_iter().find(|adder| names(program, adder)) {
        return prints_added_words(adder, args);
    }
    let Some((_, before, values, scripts)) = FILTERS.iter().find(|(filter, ..)| names(program, filter)) else { return false };
    if names(program, "perl") && !perl_loops(args) {
        return false;
    }
    let mut before = *before;
    let mut given = 0;
    while let Some((word, rest)) = args.split_first() {
        if INPUT_FILES.contains(&word.as_str()) {
            return true;
        }
        let option = next_option(args, values);
        if option.is_some_and(|(option, _)| option.is_some_and(|(letter, _)| scripts.contains(letter))) {
            before = 0;
        }
        args = option.map_or(rest, |(_, rest)| rest);
        given += usize::from(!word.starts_with('-'));
    }
    given <= before
}

/// Whether `xargs` or `parallel` prints the words it reads: alone or with `echo` or `printf`, not with words from a file
/// (`-a`) or the line (`:::`).
fn prints_added_words(program: &str, args: &[String]) -> bool {
    let mut command = args;
    if program == "parallel" {
        if !reads_input(args) {
            return false;
        }
        command = split_parallel(args).0;
    }
    while let Some((option, rest)) = next_wrapper_option(program, command) {
        if option.is_some_and(|(letter, file)| letter == 'a' && !INPUT_FILES.contains(&file)) {
            return false;
        }
        command = rest;
    }
    command.is_empty() || behind_wrappers(command).is_some_and(|(program, _)| names_one_of(program, &["echo", "printf"]))
}

/// Whether `perl` runs its script for each line it reads: with a `-n` or `-p`, or `-a` or `-F`, which turn on `-n`, also
/// among other letters (`-lane`), before its script file or `--`. What follows is the script's own.
fn perl_loops(mut args: &[String]) -> bool {
    while let Some((word, rest)) = args.split_first() {
        let Some(letters) = word.strip_prefix('-').filter(|letters| !letters.is_empty() && *letters != "-") else { return false };
        // What follows one of these is its value (`-d:Trace`).
        let (flags, value) = letters.split_at(letters.find(['e', 'E', 'M', 'm', 'I', 'F', 'i', 'x', 'C', 'D', ':']).unwrap_or(letters.len()));
        if flags.contains(['n', 'p', 'a']) || value.starts_with('F') {
            return true;
        }
        // Only these take the next word.
        args = if matches!(value, "e" | "E" | "I") { rest.get(1..).unwrap_or_default() } else { rest };
    }
    false
}

/// [`program_of`], also behind [`WRAPPERS`] other than `xargs` and `parallel`, whose program gets words, not the input.
/// `command -v cat` runs nothing.
fn behind_wrappers(words: &[String]) -> Option<(&String, &[String])> {
    let (mut program, mut args) = program_of(words)?;
    while names_one_of(program, WRAPPERS) && !names_one_of(program, &["xargs", "parallel"]) {
        if program == "command" && args.first().is_some_and(|word| word.starts_with('-') && word.contains(['v', 'V'])) {
            return None;
        }
        (program, args) = program_of(after_wrapper_options(program, args))?;
    }
    Some((program, args))
}

/// Whether a command prints a word with [`READ_TEXT`].
fn prints_text(words: &[String]) -> bool {
    behind_wrappers(words).is_some_and(|(program, args)| names_one_of(program, &["echo", "printf"]) && args.iter().any(|word| word.contains(READ_TEXT)))
}

/// The words that `xargs` and `parallel` in a command replace with what they read. `{}` always counts: its text may also
/// come from a program around them (`xargs -I % parallel {} ::: %`).
fn placeholders(words: &[String]) -> Vec<&str> {
    let of = |program| (1..=words.len()).filter(move |at| names(&words[at - 1], program)).flat_map(move |at| placeholders_of(program, &words[at..]));
    std::iter::once("{}").chain(of("xargs")).chain(of("parallel")).collect()
}

/// The words `xargs` or `parallel` replaces with what it reads: those its options give (`-I %`), and for `parallel` all
/// in braces (`{1}`, `{.}`, `{= uq =}`), unless the line has its arguments ([`reads_input`]). `xargs -i` gives `{}`.
fn placeholders_of<'a>(program: &str, mut args: &'a [String]) -> Vec<&'a str> {
    let mut found = Vec::new();
    if program == "parallel" && reads_input(args) {
        for word in split_parallel(args).0 {
            found.extend(word.match_indices('{').filter_map(|(at, _)| word[at..].find('}').map(|end| &word[at..=at + end])));
            // In a script its spaces split it.
            found.extend(word.contains("{=").then_some("{="));
        }
    }
    while let Some((given, rest)) = next_wrapper_option(program, args) {
        match replace_option(program, &args[0]) {
            Some("") if program == "xargs" => found.push("{}"),
            Some("") | None => {}
            Some(text) => found.push(text),
        }
        found.extend(given.filter(|(letter, _)| matches!(letter, 'I' | 'J' | 'U')).map(|(_, text)| text));
        args = rest;
    }
    found
}

/// The value of `-i` or `--replace` of `xargs` or `parallel` if `word` is one; without one it is empty.
fn replace_option<'a>(program: &str, word: &'a str) -> Option<&'a str> {
    optional_value(program, word).filter(|(letter, _)| *letter == 'i').map(|(_, value)| value)
}

/// The option of `xargs` or `parallel` whose value is optional, so never the next word, if `word` has one: `i`, `l` or
/// `e`, also after other letters (`-0i%`) or as a long name, which may be shortened (`--repl`). Without a value it is
/// empty.
fn optional_value<'a>(program: &str, word: &'a str) -> Option<Given<'a>> {
    if let Some(long) = word.strip_prefix("--") {
        let (name, value) = long.split_once('=').unwrap_or((long, ""));
        let known = [('i', "replace"), ('l', "max-lines"), ('e', "eof")].into_iter().find(|(_, long)| !name.is_empty() && long.starts_with(name));
        return known.map(|(letter, _)| (letter, value));
    }
    let letters = word.strip_prefix('-')?;
    let values = if program == "xargs" { XARGS_VALUES } else { PARALLEL_VALUES };
    // What follows one of these letters is its value.
    let (at, letter) = letters.char_indices().find(|(_, c)| matches!(c, 'i' | 'e' | 'l') || values.iter().any(|(letter, _)| letter == c))?;
    matches!(letter, 'i' | 'e' | 'l').then(|| (letter, &letters[at + 1..]))
}

/// Whether the program a command runs, itself or behind [`WRAPPERS`], may come from text it reads: it is a variable, a
/// substitution or one of `inputs` (the `{}` of `parallel`), or is missing where `xargs` or `parallel` adds what it
/// reads. `at` and `batch` read a script.
fn program_is_input(words: &[String], inputs: &[&str]) -> bool {
    let mut words = Cow::Borrowed(words);
    let mut input_added = false;
    loop {
        let Some((first, mut args)) = program_of(&words) else { return input_added };
        if file_name(first).contains('$') || inputs.contains(&first.as_str()) || names_one_of(first, &["at", "batch"]) {
            return true;
        }
        if !names_one_of(first, WRAPPERS) {
            return false;
        }
        if names(first, "parallel") {
            input_added = reads_input(args);
            args = split_parallel(args).0;
        }
        // A `-c` gives the command; other words are a log file (`script -c make "$log"`).
        if !names(first, "watch")
            && let Some(script) = wrapper_script(first, args)
        {
            return Shell::read(&script).commands.iter().any(|words| program_is_input(words, inputs));
        }
        let split = if names(first, "env") { env_split_command(args) } else { None };
        args = after_wrapper_options(first, split.as_deref().unwrap_or(args));
        if names(first, "xargs") {
            // Alone it prints what it reads.
            input_added = !args.is_empty();
        }
        words = Cow::Owned(args.to_vec());
    }
}

/// The program of a command and its arguments, without what may stand before it, also the number of `timeout 5 env`: no
/// program is a number.
fn program_of(words: &[String]) -> Option<(&String, &[String])> {
    let number = |word: &str| word.trim_end_matches(['s', 'm', 'h', 'd']).parse::<f64>().is_ok();
    let start = words.iter().position(|word| !RESERVED.contains(&word.as_str()) && !is_assignment(word) && !number(word))?;
    words[start..].split_first()
}

/// Whether the arguments `parallel` adds to its command may be text it reads: the line has none after a `:::`, takes some
/// from a file (`-a`) or from its input (a `-` after a `::::`), or has a variable there, which may hold the text.
fn reads_input(args: &[String]) -> bool {
    let (mut options, given) = split_parallel(args);
    while let Some((option, rest)) = next_wrapper_option("parallel", options) {
        if option.is_some_and(|(letter, _)| letter == 'a') {
            return true;
        }
        options = rest;
    }
    let mut files = false;
    given.is_empty()
        || given.iter().any(|word| {
            if word.starts_with(":::") {
                files = word.starts_with("::::");
            }
            word.contains('$') || (files && INPUT_FILES.contains(&word.strip_prefix('+').unwrap_or(word)))
        })
}

/// The arguments of one of the [`WRAPPERS`] after its options and the word it takes before the command
/// ([`INPUT_WRAPPERS`]). A variable with nothing after it stays: it may hold both (`timeout $l`).
fn after_wrapper_options<'a>(first: &str, mut args: &'a [String]) -> &'a [String] {
    while let Some((_, rest)) = next_wrapper_option(first, args) {
        args = rest;
    }
    let takes_word = INPUT_WRAPPERS.iter().any(|(program, _, takes_word)| *takes_word && names(first, program));
    match args {
        [word, rest @ ..] if takes_word && !(rest.is_empty() && word.contains('$')) => rest,
        _ => args,
    }
}

/// [`next_option`] for one of the [`WRAPPERS`]. `parallel --tag` is no shortened `--tagstring` ([`PARALLEL_FLAGS`]). A
/// `-` alone is an option too (`env -`).
fn next_wrapper_option<'a>(program: &str, args: &'a [String]) -> Option<(Option<Given<'a>>, &'a [String])> {
    let (word, rest) = args.split_first().filter(|(word, _)| word.starts_with('-'))?;
    let Some((_, values, _)) = INPUT_WRAPPERS.iter().find(|(name, ..)| names(program, name)) else {
        let letters = if names_one_of(program, &["sudo", "doas"]) { SUDO_VALUES } else { "" };
        let takes_next = if word.starts_with("--") { SUDO_LONG_VALUES.contains(&word.as_str()) } else { takes_next_word(word, letters) };
        return Some((None, if takes_next { rest.get(1..).unwrap_or_default() } else { rest }));
    };
    let flag = names(program, "parallel") && word.strip_prefix("--").is_some_and(|name| PARALLEL_FLAGS.contains(&name));
    if word == "-" || flag { Some((None, rest)) } else { next_option(args, values) }
}

/// The options a program takes before its subcommand. Only programs whose ordinary lines the rule for unlisted options
/// ([`words_match`]) would refuse by mistake need an entry.
struct Options {
    program: &'static str,
    /// Take the next word as their value.
    values: &'static [&'static str],
    /// Take no value.
    flags: &'static [&'static str],
}

const OPTIONS: &[Options] = &[
    Options {
        program: "git",
        values: &["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--config-env", "--super-prefix", "--attr-source"],
        flags: &[
            "-p",
            "--paginate",
            "-P",
            "--no-pager",
            "--bare",
            "--exec-path",
            "--no-replace-objects",
            "--no-lazy-fetch",
            "--no-optional-locks",
            "--no-advice",
            "--literal-pathspecs",
            "--glob-pathspecs",
            "--noglob-pathspecs",
            "--icase-pathspecs",
        ],
    },
    Options {
        program: "npm",
        values: &["--prefix", "-C", "--workspace", "-w", "--registry", "--userconfig", "--cache", "--loglevel", "--tag"],
        // None: npm also reads a `true` or `false` after a flag as its value.
        flags: &[],
    },
    Options {
        program: "cargo",
        values: &["--config", "-C", "-Z", "--color", "--explain"],
        flags: &["-v", "-vv", "--verbose", "-q", "--quiet", "--locked", "--offline", "--frozen"],
    },
];

/// A build tool whose arguments are targets, several on one line in any order ([`targets_match`]).
struct TargetTool {
    /// Its names, all for the same program: a rule for one counts for the others ([`same_program`]).
    programs: &'static [&'static str],
    /// The options whose next word is their value, never a target, where that word may well be named like one (a folder,
    /// a profile, the task to leave out). The value of any other option counts as a target: in doubt the command counts
    /// as run.
    values: &'static [&'static str],
    /// Whether the words after a `--` go to the targets as arguments, so that they are no targets.
    dashes_end: bool,
    /// Whether a target may name its project first (`:lib:publish`, [`is_task`]).
    projects: bool,
}

const TARGET_TOOLS: &[TargetTool] = &[
    // "If you specify several goals, make processes each of them in turn":
    // https://www.gnu.org/software/make/manual/html_node/Goals.html. `gmake` too ([`GNU`]).
    TargetTool { programs: &["make"], values: &["-C", "--directory", "-f", "--file", "--makefile"], dashes_end: false, projects: false },
    // `mvn clean deploy`: https://maven.apache.org/guides/introduction/introduction-to-the-lifecycle.html. `mvnw` is the
    // script in a project that runs Maven: https://maven.apache.org/tools/wrapper/index.html
    TargetTool {
        programs: &["mvn", "mvnw"],
        values: &["-f", "--file", "-P", "--activate-profiles", "-pl", "--projects", "-rf", "--resume-from"],
        dashes_end: false,
        projects: false,
    },
    // "Executing multiple tasks": https://docs.gradle.org/current/userguide/command_line_interface.html. `gradlew` is the
    // script in a project that runs Gradle: https://docs.gradle.org/current/userguide/gradle_wrapper_basics.html
    TargetTool { programs: &["gradle", "gradlew"], values: &["-x", "--exclude-task", "-p", "--project-dir"], dashes_end: false, projects: true },
    // "Multiple recipes may be invoked on the command line at once", and a recipe with parameters takes the words after
    // it, also an option: https://just.systems/man/en/invoking-multiple-recipes.html
    TargetTool { programs: &["just"], values: &[], dashes_end: false, projects: false },
    // "rake [options ...] [VAR=VALUE ...] [targets ...]":
    // https://ruby.github.io/rake/doc/command_line_usage_rdoc.html
    TargetTool {
        programs: &["rake"],
        values: &["-f", "--rakefile", "-C", "--directory", "-R", "--rakelibdir", "--rakelib", "-I", "--libdir"],
        dashes_end: false,
        projects: false,
    },
    // "ant [options] [target [target2 [target3] ...]]": https://ant.apache.org/manual/running.html
    TargetTool {
        programs: &["ant"],
        values: &["-f", "-file", "-buildfile", "-s", "-find", "-l", "-logfile", "-lib", "-propertyfile"],
        dashes_end: false,
        projects: false,
    },
    // "turbo run [tasks] [options] [-- [args passed to tasks]]": https://turborepo.com/docs/reference/run. Its `run`
    // counts as one of the targets: a rule with it needs it on the line.
    TargetTool { programs: &["turbo"], values: &["-F", "--filter", "--cwd", "--cache-dir"], dashes_end: true, projects: false },
    // go-task, "task [options] [tasks...] [-- CLI_ARGS...]": https://taskfile.dev/docs/reference/cli. Some packages
    // install it as `go-task`.
    TargetTool { programs: &["task", "go-task"], values: &["-d", "--dir", "-t", "--taskfile"], dashes_end: true, projects: false },
    // "You can specify which targets (files) to build as command line arguments":
    // https://ninja-build.org/manual.html#_running_ninja
    TargetTool { programs: &["ninja"], values: &["-C", "-f"], dashes_end: false, projects: false },
];

/// Programs that run the command in their arguments. Their own options aren't known, so the command may start at any
/// later word.
const WRAPPERS: &[&str] = &[
    "env",
    "command",
    "builtin",
    "exec",
    "nohup",
    "sudo",
    "doas",
    "time",
    "nice",
    "ionice",
    "timeout",
    "stdbuf",
    "setsid",
    "caffeinate",
    "xargs",
    "noglob",
    "coproc",
    "xcrun",
    "arch",
    "flock",
    "script",
    "watch",
    "nocorrect",
    "repeat",
    "ssh-agent",
    "sandbox-exec",
    "parallel",
    "taskset",
    "chrt",
    "strace",
    "unshare",
    "systemd-run",
    "pkexec",
    "runuser",
    "chroot",
    "unbuffer",
    "dbus-run-session",
    // Of `cmd` and PowerShell.
    "call",
    "start",
    "start-process",
    "saps",
    "npx",
    "pnpx",
    "bunx",
    "uvx",
    "screen",
    "watchexec",
    "entr",
    "dotenv",
    "cargo-watch",
    "rvm-exec",
    "chruby-exec",
    "fakeroot",
    "xvfb-run",
    "rlwrap",
    "reattach-to-user-namespace",
    "proxychains4",
    "proxychains",
    "torsocks",
    "gosu",
    "setpriv",
    "firejail",
    "bwrap",
    "valgrind",
    "ltrace",
    "chronic",
    "faketime",
    "dbus-launch",
    "cross-env",
    "cross-env-shell",
    "env-cmd",
    "envdir",
    "envchain",
    "wsl",
    "tsp",
    "ts",
    "taskpolicy",
    "dtruss",
    "wait-for-it",
    "wait-for-it.sh",
    "tini",
    "tini-static",
    "dumb-init",
    "su-exec",
    "numactl",
    "cpulimit",
    "prlimit",
    "nsenter",
    "eatmydata",
    "lldb",
    "rr",
    "heaptrack",
    "bear",
    "scan-build",
    "kitty",
    "alacritty",
    "xterm",
    "gnome-terminal",
    "dtach",
    "abduco",
    "pkgx",
    "sshpass",
    "onchange",
    "reflex",
];
/// Stands for any one word in a path of [`RUNNERS`], such as the name of a workspace.
const ANY_NAME: &str = "*";
/// Programs that run the command in their arguments only after these words ([`after_subcommand`]).
const RUNNERS: &[(&str, &[&[&str]])] = &[
    ("uv", &[&["run"], &["tool", "run"]]),
    ("npm", &[&["exec"], &["x"]]),
    ("pnpm", &[&["exec"], &["dlx"]]),
    ("mise", &[&["exec"], &["x"]]),
    ("direnv", &[&["exec"]]),
    ("bundle", &[&["exec"], &["e"], &["ex"], &["exe"]]),
    ("bundler", &[&["exec"], &["e"], &["ex"], &["exe"]]),
    // `pipx run`'s options (`--spec`, `--with`, `--python`, `--python-args`, `--pip-args`, `--index-url`/`-i`,
    // `--fetch-python`, `--cooldown`, `--backend`) take no shell script.
    ("pipx", &[&["run"]]),
    ("poetry", &[&["run"]]),
    ("pipenv", &[&["run"]]),
    ("yarn", &[&["exec"], &["dlx"], &["workspaces", "foreach", "exec"], &["workspace", ANY_NAME, "exec"], &["workspace", ANY_NAME, "dlx"]]),
    ("bun", &[&["x"], &["run"], &["exec"]]),
    ("op", &[&["run"], &["plugin", "run"]]),
    ("nix", &[&["develop"], &["shell"]]),
    ("conda", &[&["run"]]),
    ("mamba", &[&["run"]]),
    ("micromamba", &[&["run"]]),
    ("pdm", &[&["run"]]),
    ("rbenv", &[&["exec"]]),
    ("pyenv", &[&["exec"], &["do"]]),
    ("nodenv", &[&["exec"]]),
    ("goenv", &[&["exec"]]),
    ("asdf", &[&["exec"], &["env"]]),
    ("dotenvx", &[&["run"]]),
    ("aws-vault", &[&["exec"]]),
    ("rustup", &[&["run"]]),
    ("fnm", &[&["exec"]]),
    ("volta", &[&["run"]]),
    ("pixi", &[&["run"], &["r"], &["exec"], &["x"]]),
    ("hatch", &[&["run"], &["env", "run"]]),
    ("rye", &[&["run"]]),
    ("cargo", &[&["watch"]]),
    ("doppler", &[&["run"]]),
    ("infisical", &[&["run"]]),
    ("chamber", &[&["exec"]]),
    ("sops", &[&["exec-env"], &["exec-file"]]),
    ("launchctl", &[&["asuser"], &["bsexec"], &["submit"]]),
    ("nvm", &[&["exec"]]),
    ("rvm", &[&[ANY_NAME, "do"], &["in", ANY_NAME, "do"]]),
    ("jenv", &[&["exec"]]),
    ("opam", &[&["exec"], &["config", "exec"]]),
    ("stack", &[&["exec"]]),
    ("cabal", &[&["exec"]]),
    ("dune", &[&["exec"]]),
    ("composer", &[&["exec"], &["global", "exec"]]),
    ("tox", &[&["exec"], &["e"]]),
    ("devbox", &[&["run"], &["global", "run"]]),
    ("devenv", &[&["shell"]]),
    ("flox", &[&["activate"]]),
    // Before the `--` are packages.
    ("guix", &[&["shell"], &["environment"]]),
    ("brew", &[&["bundle", "exec"]]),
    ("lerna", &[&["exec"]]),
    ("nx", &[&["exec"]]),
    ("foreman", &[&["run"]]),
    ("honcho", &[&["run"]]),
    ("perf", &[&["stat"], &["record"], &["trace"]]),
    ("gum", &[&["spin"]]),
    ("pueue", &[&["add"]]),
    ("ip", &[&["netns", "exec"], &["vrf", "exec"]]),
    ("zellij", &[&["run"], &["r"], &["action", "new-pane"], &["action", "new-tab"], &["ac", "new-pane"], &["ac", "new-tab"], &["attach"], &["a"]]),
    ("wezterm", &[&["start"], &["-e"], &["record"], &["cli", "spawn"], &["cli", "split-pane"]]),
    // `proto run node -- …` gives the words to node.
    ("proto", &[&["exec"], &["x"]]),
    ("vfox", &[&["exec"], &["x"]]),
    ("railway", &[&["run"]]),
];
/// Runners that fetch the program they run, after one of these paths, and take a version behind its name (`npx foo@4`,
/// `pipx run foo==6`).
const FETCHERS: &[(&str, &[&[&str]])] = &[
    ("npx", &[&[]]),
    ("pnpx", &[&[]]),
    ("bunx", &[&[]]),
    ("uvx", &[&[]]),
    ("corepack", &[&[]]),
    ("npm", &[&["exec"], &["x"]]),
    ("pnpm", &[&["dlx"]]),
    ("yarn", &[&["dlx"], &["workspace", ANY_NAME, "dlx"]]),
    ("bun", &[&["x"]]),
    ("uv", &[&["tool", "run"]]),
    ("pipx", &[&["run"]]),
];
/// Package managers that run a program of the project without a subcommand (`pnpm eslint`), with their own subcommands,
/// which win over a program of the same name. Those of pnpm include the ones it gives to npm.
#[rustfmt::skip]
const PACKAGE_MANAGERS: &[(&str, &[&str])] = &[
    ("pnpm", &[
        "access", "add", "adduser", "approve-builds", "audit", "bin", "bugs", "c", "cache", "cat-file", "cat-index", "catalog",
        "change", "ci", "clean", "clean-install", "completion", "config", "create", "dedupe", "deploy", "deprecate", "dislink",
        "dist-tag", "dist-tags", "dlx", "docs", "doctor", "edit", "env", "exec", "fetch", "find", "find-hash", "fund", "get",
        "help", "home", "i", "ic", "ignored-builds", "import", "info", "init", "install", "install-clean", "install-test",
        "issues", "it", "la", "licenses", "link", "list", "ll", "ln", "login", "logout", "ls", "m", "multi", "outdated",
        "owner", "pack", "patch", "patch-commit", "patch-remove", "ping", "pkg", "prefix", "profile", "prune", "publish", "rb",
        "rebuild", "recursive", "remove", "repo", "restart", "rm", "root", "run", "run-script", "runtime", "s", "sbom", "se",
        "search", "self-update", "server", "set", "set-script", "setup", "show", "stage", "star", "stars", "start", "stop",
        "store", "t", "team", "test", "token", "tst", "un", "uni", "uninstall", "unlink", "unpublish", "unstar", "up",
        "update", "upgrade", "v", "version", "view", "whoami", "why", "with", "xmas",
    ]),
    ("yarn", &[
        "access", "add", "audit", "autoclean", "bin", "cache", "check", "config", "constraints", "create", "dedupe", "dlx",
        "exec", "explain", "generate-lock-entry", "global", "help", "import", "info", "init", "install", "licenses", "link",
        "list", "login", "logout", "node", "npm", "outdated", "owner", "pack", "patch", "patch-commit", "plugin", "policies",
        "prune", "publish", "rebuild", "remove", "run", "set", "stage", "start", "tag", "team", "test", "unlink", "unplug",
        "up", "upgrade", "upgrade-interactive", "version", "versions", "why", "workspace", "workspaces",
    ]),
    ("bun", &[
        "a", "add", "audit", "build", "bun", "c", "ci", "completions", "config", "create", "dedupe", "deploy", "exec", "help",
        "i", "info", "init", "install", "link", "list", "login", "logout", "outdated", "patch", "patch-commit", "pm", "prune",
        "publish", "r", "remove", "repl", "rm", "run", "start", "test", "uninstall", "unlink", "up", "update", "upgrade",
        "whoami", "why", "x",
    ]),
];
/// The options of [`PACKAGE_MANAGERS`] whose value, a folder or package, may have the name of a subcommand.
const PACKAGE_MANAGER_VALUES: &[&str] = &["-C", "--dir", "--cwd", "-F", "--filter", "--filter-prod"];
/// The subcommands of `yarn` after which it runs a script or program of the project.
const YARN_RUN: &[&[&str]] = &[&["run"], &["workspaces", "run"], &["workspaces", "foreach", "run"], &["workspace", ANY_NAME, "run"]];
/// The subcommands of `yarn` that run the words after them as a `yarn` command in a workspace.
const YARN_WORKSPACE: &[&[&str]] = &[&["workspace", ANY_NAME], &["workspaces", "foreach"]];
/// Programs that run the command in their arguments only after one of these options.
const OPTION_RUNNERS: &[(&str, &[&str])] = &[("just", &["--command", "-c"]), ("gdb", &["--args", "-args", "--no-escape-args"])];
/// The options of a program that take a value: the letter, in the same word or the next, and the long name, if any.
type ValueOptions = &'static [(char, &'static str)];
/// An option of [`ValueOptions`] on a line, by its letter, with its value.
type Given<'a> = (char, &'a str);
const ENV_VALUES: ValueOptions = &[('S', "split-string"), ('C', "chdir"), ('u', "unset"), ('a', "argv0"), ('P', ""), ('L', ""), ('U', "")];
const WATCH_VALUES: ValueOptions = &[('n', "interval"), ('q', "equexit"), ('s', "shotsdir")];
const FLOCK_VALUES: ValueOptions = &[('c', "command"), ('w', "timeout"), ('w', "wait"), ('E', "conflict-exit-code")];
const SCRIPT_VALUES: ValueOptions = &[
    ('c', "command"),
    ('E', "echo"),
    ('I', "log-in"),
    ('O', "log-out"),
    ('B', "log-io"),
    ('T', "log-timing"),
    ('m', "logging-format"),
    ('o', "output-limit"),
    ('t', ""),
];
/// Of `npx`, `npm exec`, `pnpm exec` and `mise exec`; the values of all but `c` are only skipped.
const EXEC_VALUES: ValueOptions = &[
    ('c', "command"),
    ('c', "call"),
    ('c', "shell-mode"),
    ('p', "package"),
    ('w', "workspace"),
    ('p', "registry"),
    ('p', "prefix"),
    ('p', "cache"),
    ('p', "userconfig"),
    ('p', "loglevel"),
    ('j', "jobs"),
];
const NIX_SHELL_VALUES: ValueOptions = &[('c', "command"), ('c', "run"), ('I', ""), ('A', "attr"), ('E', "expr"), ('j', "max-jobs")];
/// Those of `x` and `X` start a command. Of the others only the letters matter: `-tx` is no `-x`.
const FD_VALUES: ValueOptions =
    &[('x', "exec"), ('X', "exec-batch"), ('d', ""), ('E', ""), ('t', ""), ('e', ""), ('S', ""), ('o', ""), ('c', ""), ('j', ""), ('C', "")];
/// All but `n` take a command.
const HYPERFINE_VALUES: ValueOptions = &[('s', "setup"), ('p', "prepare"), ('C', "conclude"), ('c', "cleanup"), ('c', "reference"), ('n', "command-name")];
/// The options of `tmux` before its command; `c` takes a script.
const TMUX_VALUES: ValueOptions = &[('c', ""), ('f', ""), ('L', ""), ('S', ""), ('T', "")];
/// The commands of `tmux` that run a shell command or, `send-keys`, type one, with the letters of their options that
/// take a value.
const TMUX_COMMANDS: &[(&[&str], &str)] = &[
    (&["new-session", "new"], "ceFfnstxy"),
    (&["new-window", "neww"], "ceFnt"),
    (&["new-pane", "newp"], "BceFlmpRsStTxXyY"),
    (&["split-window", "splitw"], "BceFlmpRsStT"),
    (&["respawn-pane", "respawnp", "respawn-window", "respawnw"], "cet"),
    (&["display-popup", "popup"], "bcdehsStTwxy"),
    (&["run-shell", "run"], "cdst"),
    (&["pipe-pane", "pipep"], "t"),
    (&["send-keys", "send"], "cNt"),
];
/// A letter for a long option without a short one: no argument holds it.
const LONG_ONLY: char = '\0';
/// The options of `git`'s subcommands that take a script. `--upload-pack` and the like name a program of the other
/// repository's machine, which is this one for a path.
const GIT_SCRIPTS: &[(&[&str], ValueOptions)] = &[
    (&["rebase"], &[('x', "exec")]),
    (&["difftool"], &[('x', "extcmd")]),
    (&["grep"], &[('O', "open-files-in-pager")]),
    (
        &["filter-branch"],
        &[
            (LONG_ONLY, "setup"),
            (LONG_ONLY, "env-filter"),
            (LONG_ONLY, "tree-filter"),
            (LONG_ONLY, "index-filter"),
            (LONG_ONLY, "parent-filter"),
            (LONG_ONLY, "msg-filter"),
            (LONG_ONLY, "commit-filter"),
            (LONG_ONLY, "tag-name-filter"),
        ],
    ),
    (&["clone"], &[('u', "upload-pack")]),
    (&["fetch", "pull", "ls-remote", "fetch-pack"], &[(LONG_ONLY, "upload-pack"), (LONG_ONLY, "exec")]),
    (&["push", "send-pack"], &[(LONG_ONLY, "receive-pack"), (LONG_ONLY, "exec")]),
    (&["archive"], &[(LONG_ONLY, "exec")]),
    (&["send-email"], &[(LONG_ONLY, "sendmail-cmd"), (LONG_ONLY, "to-cmd"), (LONG_ONLY, "cc-cmd"), (LONG_ONLY, "header-cmd")]),
];
/// Of `cargo watch`: `s` takes a script and `x` the words after `cargo`; the values of the others are only skipped.
const CARGO_WATCH_VALUES: ValueOptions =
    &[('s', "shell"), ('x', "exec"), ('d', "delay"), ('i', "ignore"), ('p', "package"), ('w', "watch"), ('C', "workdir"), ('E', "env"), ('B', ""), ('L', "")];
/// Of `infisical run`; only `c` takes a script.
const INFISICAL_VALUES: ValueOptions = &[('c', "command"), ('e', "env"), ('t', "tags")];
/// Of `flox activate`; only `c` takes a script.
const FLOX_VALUES: ValueOptions = &[('c', "command"), ('d', "dir"), ('r', "remote"), ('m', "mode"), ('g', "generation")];
/// Of `nodemon`; only `x` takes a command.
const NODEMON_VALUES: ValueOptions = &[('x', "exec"), ('w', "watch"), ('i', "ignore"), ('e', "ext"), ('d', "delay"), ('s', "signal")];
/// Of `chokidar`; only `c` takes a script.
const CHOKIDAR_VALUES: ValueOptions = &[('c', "command"), ('d', "debounce"), ('t', "throttle"), ('i', "ignore")];
/// Of `pkgx`.
const PKGX_VALUES: ValueOptions = &[('C', "chdir"), ('C', "cd")];
/// Programs that take their command as one text too: they give it to a shell, `bundle exec` when it is the whole command.
const TEXT_RUNNERS: &[&str] =
    &["bundle", "bundler", "yarn", "bun", "pixi", "composer", "devbox", "lerna", "nx", "env-cmd", "just", "wsl", "pueue", "xterm", "dtruss"];
/// `su` and `runuser` start the user's shell and hand it a `-c`.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "csh", "tcsh", "fish", "ash", "rbash", "yash", "mksh", "oksh", "su", "runuser"];
/// `fish` runs the text of each `-c` and `-C`.
/// A program that runs a script file given as its first argument after the options.
struct Interpreter {
    programs: &'static [&'static str],
    /// The letters of options with a value, behind the letter or as the next word.
    values: &'static str,
    /// The letters of options whose value, often optional, is only read behind the letter (`-i.bak`).
    attached: &'static str,
    /// Those of `values` whose value is a file that runs before the script.
    loads: &'static str,
    /// The letters of options that leave no script file to run: with code, a module or only a syntax check.
    no_file: &'static str,
    /// The long options with a value, after a `=` or as the next word.
    values_long: &'static [&'static str],
    /// The long options like `loads`.
    loads_long: &'static [&'static str],
    /// The long options like `no_file`; those with a value are in `values_long` too.
    no_file_long: &'static [&'static str],
    /// What the interpreter adds to the name of a file without an extension.
    extension: &'static str,
}

const PYTHON: &[&str] = &["python", "pythonw", "pypy", "pypyw", "py", "pyw"];
const NODE: &[&str] = &["node", "nodejs"];

/// A program that runs a Python script, or with `-m` a module.
struct PythonRunner {
    program: &'static str,
    /// The words after which it does, if any.
    subcommand: &'static [&'static str],
    /// The letters of its options that take a value.
    values: &'static str,
    /// The long options that take a value, without the dashes.
    values_long: &'static [&'static str],
}
#[rustfmt::skip]
const PYTHON_RUNNERS: &[PythonRunner] = &[
    PythonRunner {
        program: "uv", subcommand: &["run"], values: "wifPCp",
        values_long: &[
            "allow-insecure-host", "cache-dir", "color", "config-file", "config-setting", "config-settings-package", "default-index", "directory",
            "env-file", "exclude-newer", "exclude-newer-package", "extra", "extra-index-url", "find-links", "fork-strategy", "group", "index",
            "index-strategy", "index-url", "keyring-provider", "link-mode", "no-binary-package", "no-build-isolation-package",
            "no-build-package", "no-editable-package", "no-extra", "no-group", "no-sources-package", "only-group", "package", "prerelease",
            "prerelease-package", "project", "python", "python-platform", "refresh-package", "reinstall-package", "resolution",
            "tls-ca-store", "upgrade-group", "upgrade-package", "with", "with-editable", "with-requirements",
        ],
    },
    PythonRunner {
        program: "coverage", subcommand: &["run"], values: "",
        values_long: &["concurrency", "context", "data-file", "debug", "include", "omit", "rcfile", "save-signal", "source"],
    },
    PythonRunner { program: "pdb", subcommand: &[], values: "c", values_long: &["command"] },
];

/// Node's options with a value are those of Node 26, without V8's, which only take it after a `=`.
#[rustfmt::skip]
const INTERPRETERS: &[Interpreter] = &[
    // `-V:3.12` picks the version in Windows' `py`.
    Interpreter {
        programs: PYTHON, values: "WX", attached: "V", loads: "", no_file: "cm",
        values_long: &["check-hash-based-pycs"], loads_long: &[], no_file_long: &[], extension: "",
    },
    Interpreter {
        programs: NODE, values: "rCe", attached: "", loads: "r", no_file: "cep",
        values_long: &[
            "allow-fs-read", "allow-fs-write", "bench-isolation", "bench-name-pattern",
            "bench-reporter-destination", "bench-samples", "bench-warmup", "build-sea", "build-snapshot-config", "conditions", "config-file", "cpu-prof-dir",
            "cpu-prof-interval", "cpu-prof-name", "debug-port", "diagnostic-dir", "disable-proto", "disable-warning",
            "dns-result-order", "env-file", "env-file-if-exists", "eval", "experimental-package-map", "experimental-sea-config",
            "experimental-test-isolation", "experimental-test-tag-filter", "heap-prof-dir", "heap-prof-interval",
            "heap-prof-name", "heapsnapshot-near-heap-limit", "heapsnapshot-signal", "icu-data-dir",
            "input-type", "inspect-port", "inspect-publish-uid", "localstorage-file", "max-http-header-size",
            "max-old-space-size-percentage", "network-family-autoselection-attempt-timeout", "openssl-config", "print",
            "process-timeout", "redirect-warnings", "report-dir", "report-directory", "report-filename", "report-signal",
            "run", "secure-heap", "secure-heap-min", "security-revert", "snapshot-blob", "test-concurrency",
            "test-coverage-branches", "test-coverage-exclude", "test-coverage-functions", "test-coverage-include",
            "test-coverage-lines", "test-isolation", "test-name-pattern", "test-random-seed",
            "test-reporter-destination", "test-rerun-failures", "test-shard", "test-skip-pattern",
            "test-timeout", "title", "tls-cipher-list", "tls-keylog", "trace-event-categories",
            "trace-event-file-pattern", "trace-require-module", "unhandled-rejections", "use-largepages", "v8-pool-size",
            "vfs-load", "watch-kill-signal", "watch-path",
        ],
        loads_long: &[
            "bench-reporter", "experimental-loader", "import", "loader", "require", "test-global-setup", "test-reporter",
        ],
        no_file_long: &["build-sea", "build-snapshot-config", "check", "eval", "experimental-sea-config", "print", "run"],
        extension: ".js",
    },
    Interpreter {
        programs: &["ruby"], values: "CEIXer", attached: "FKTWix", loads: "r", no_file: "ce",
        values_long: &[
            "backtrace-limit", "crash-report", "disable", "enable", "encoding", "external-encoding", "internal-encoding",
            "parser",
        ],
        loads_long: &[], no_file_long: &["dump"], extension: ".rb",
    },
    Interpreter {
        programs: &["perl"], values: "EIMem", attached: "CDFVdix", loads: "", no_file: "Ece",
        values_long: &[], loads_long: &[], no_file_long: &[], extension: "",
    },
];
const FISH_VALUES: ValueOptions = &[
    ('c', "command"),
    ('C', "init-command"),
    ('d', "debug"),
    ('o', "debug-output"),
    ('D', "debug-stack-frames"),
    ('f', "features"),
    ('p', "profile"),
    (LONG_ONLY, "profile-startup"),
];
/// Options that start a shell which no word names.
const SHELL_OPTIONS: &[&[&str]] = &[&["sudo", "-s"], &["sudo", "--shell"], &["sudo", "-i"], &["sudo", "--login"], &["doas", "-s"]];
/// A program that starts a shell when it is given no command.
struct ShellStarter {
    program: &'static str,
    /// The words after which it does, if any.
    subcommand: &'static [&'static str],
    /// How many words come before the command, such as a file or a host. With `usize::MAX` only a `--` or an option
    /// starts the command: the words are packages or the like.
    words_before: usize,
    /// Its options that take a value; the value of `c` is the command.
    values: ValueOptions,
}
const fn starter(program: &'static str, subcommand: &'static [&'static str], words_before: usize, values: ValueOptions) -> ShellStarter {
    ShellStarter { program, subcommand, words_before, values }
}
const COMMAND_VALUE: ValueOptions = &[('c', "command")];
const SHELL_STARTERS: &[ShellStarter] = &[
    starter("script", &[], 1, SCRIPT_VALUES),
    starter("chroot", &[], 1, &[('u', "userspec"), ('g', "groups"), ('G', "")]),
    starter(
        "unshare",
        &[],
        0,
        &[
            ('S', "setuid"),
            ('G', "setgid"),
            ('R', "root"),
            ('w', "wd"),
            ('l', "load-interp"),
            (LONG_ONLY, "map-users"),
            (LONG_ONLY, "map-groups"),
            (LONG_ONLY, "propagation"),
            (LONG_ONLY, "setgroups"),
            (LONG_ONLY, "monotonic"),
            (LONG_ONLY, "boottime"),
        ],
    ),
    starter("nsenter", &[], 0, &[('t', "target"), ('S', "setuid"), ('G', "setgid")]),
    starter("fakeroot", &[], 0, &[('l', "lib"), ('f', "faked"), ('i', ""), ('s', ""), ('b', "")]),
    starter("firejail", &[], 0, &[]),
    starter("pkexec", &[], 0, &[(LONG_ONLY, "user")]),
    starter("nix-shell", &[], usize::MAX, NIX_SHELL_VALUES),
    starter("nix", &["develop"], usize::MAX, COMMAND_VALUE),
    starter("nix", &["shell"], usize::MAX, COMMAND_VALUE),
    starter("guix", &["shell"], usize::MAX, &[]),
    starter("guix", &["environment"], usize::MAX, &[]),
    starter("flox", &["activate"], usize::MAX, FLOX_VALUES),
    starter("poetry", &["shell"], usize::MAX, &[]),
    starter("pipenv", &["shell"], usize::MAX, &[]),
    starter("hatch", &["shell"], usize::MAX, &[]),
    starter("pixi", &["shell"], usize::MAX, &[]),
    starter("devbox", &["shell"], usize::MAX, &[]),
    starter("devenv", &["shell"], 0, &[]),
    starter("aws-vault", &["exec"], 1, &[('d', "duration"), ('t', "mfa-token"), (LONG_ONLY, "region")]),
    starter("newgrp", &[], 1, COMMAND_VALUE),
    starter("sg", &[], 1, COMMAND_VALUE),
    starter("wsl", &[], 0, &[('d', "distribution"), ('u', "user"), (LONG_ONLY, "cd"), (LONG_ONLY, "shell-type")]),
    starter("vagrant", &["ssh"], 1, COMMAND_VALUE),
    starter("adb", &["shell"], 0, &[('e', "")]),
    starter(
        "mosh",
        &[],
        1,
        &[
            ('p', "port"),
            (LONG_ONLY, "ssh"),
            (LONG_ONLY, "client"),
            (LONG_ONLY, "server"),
            (LONG_ONLY, "predict"),
            (LONG_ONLY, "family"),
            (LONG_ONLY, "bind-server"),
            (LONG_ONLY, "experimental-remote-ip"),
        ],
    ),
];
/// The first words with which one of the [`SHELL_STARTERS`] starts no shell though it gets no command. `sg` is also
/// ast-grep; its `test` and `docs` are left out, as they may be groups.
const NO_SHELL: &[(&str, &[&str])] = &[
    ("wsl", &["--list", "-l", "--shutdown", "--status", "--version", "-v", "--help", "--update", "--uninstall", "--unmount"]),
    ("sg", &["scan", "run", "new", "lsp", "completions"]),
];
/// The letters of the options of `sudo` and `doas` that take a value, in the same word or the next.
const SUDO_VALUES: &str = "CDRTUacghprtu";
/// `sudo`'s long options that take the next word as their value.
const SUDO_LONG_VALUES: &[&str] = &[
    "--auth-type",
    "--chdir",
    "--chroot",
    "--close-from",
    "--command-timeout",
    "--group",
    "--host",
    "--login-class",
    "--other-user",
    "--prompt",
    "--role",
    "--type",
    "--user",
];
const XARGS_VALUES: ValueOptions = &[
    ('a', "arg-file"),
    ('d', "delimiter"),
    ('n', "max-args"),
    ('P', "max-procs"),
    ('s', "max-chars"),
    (LONG_ONLY, "process-slot-var"),
    ('E', ""),
    ('I', ""),
    ('J', ""),
    ('L', ""),
    ('R', ""),
    ('S', ""),
];
/// From `options_completion_hash` (before: `options_hash`) in the source of GNU `parallel` 20261222. `U` stands for all
/// that name a placeholder other than `{}`.
const PARALLEL_VALUES: ValueOptions = &[
    ('a', "arg-file"),
    ('C', "colsep"),
    ('D', "debug"),
    ('d', "delimiter"),
    ('j', "jobs"),
    ('J', "profile"),
    ('n', "max-args"),
    ('P', "max-procs"),
    ('S', "sshlogin"),
    ('s', "max-chars"),
    ('N', "max-replace-args"),
    ('B', ""),
    ('E', ""),
    ('H', ""),
    ('I', ""),
    ('L', ""),
    ('U', ""),
    ('W', ""),
    (LONG_ONLY, "arg-sep"),
    (LONG_ONLY, "arg-file-sep"),
    (LONG_ONLY, "basefile"),
    (LONG_ONLY, "bf"),
    ('U', "basenameextensionreplace"),
    ('U', "bner"),
    ('U', "basenamereplace"),
    ('U', "bnr"),
    (LONG_ONLY, "bin"),
    (LONG_ONLY, "block"),
    (LONG_ONLY, "block-size"),
    (LONG_ONLY, "block-timeout"),
    (LONG_ONLY, "bt"),
    (LONG_ONLY, "compress-program"),
    (LONG_ONLY, "ctag-string"),
    (LONG_ONLY, "decompress-program"),
    (LONG_ONLY, "delay"),
    ('U', "dirnamereplace"),
    ('U', "dnr"),
    (LONG_ONLY, "env"),
    ('U', "extensionreplace"),
    ('U', "er"),
    (LONG_ONLY, "filter"),
    (LONG_ONLY, "group-by"),
    (LONG_ONLY, "halt"),
    (LONG_ONLY, "halt-on-error"),
    (LONG_ONLY, "header"),
    (LONG_ONLY, "joblog"),
    (LONG_ONLY, "jl"),
    (LONG_ONLY, "limit"),
    (LONG_ONLY, "load"),
    (LONG_ONLY, "match"),
    (LONG_ONLY, "memfree"),
    (LONG_ONLY, "memsuspend"),
    (LONG_ONLY, "milestone"),
    (LONG_ONLY, "ms"),
    (LONG_ONLY, "minversion"),
    (LONG_ONLY, "nice"),
    (LONG_ONLY, "parens"),
    (LONG_ONLY, "process-slot-var"),
    (LONG_ONLY, "recend"),
    (LONG_ONLY, "recstart"),
    (LONG_ONLY, "results"),
    (LONG_ONLY, "result"),
    (LONG_ONLY, "res"),
    (LONG_ONLY, "retries"),
    (LONG_ONLY, "return"),
    (LONG_ONLY, "rpl"),
    (LONG_ONLY, "rsync-opts"),
    (LONG_ONLY, "semaphore-name"),
    (LONG_ONLY, "id"),
    (LONG_ONLY, "semaphore-timeout"),
    (LONG_ONLY, "st"),
    (LONG_ONLY, "seqreplace"),
    (LONG_ONLY, "shard"),
    (LONG_ONLY, "slotreplace"),
    (LONG_ONLY, "sql"),
    (LONG_ONLY, "sql-and-worker"),
    (LONG_ONLY, "sql-master"),
    (LONG_ONLY, "sql-worker"),
    (LONG_ONLY, "ssh"),
    (LONG_ONLY, "ssh-delay"),
    (LONG_ONLY, "sshloginfile"),
    (LONG_ONLY, "slf"),
    (LONG_ONLY, "tag-string"),
    (LONG_ONLY, "tagstring"),
    (LONG_ONLY, "template"),
    (LONG_ONLY, "tmpl"),
    (LONG_ONLY, "term-seq"),
    (LONG_ONLY, "timeout"),
    (LONG_ONLY, "tmpdir"),
    (LONG_ONLY, "tempdir"),
    (LONG_ONLY, "total-jobs"),
    (LONG_ONLY, "total"),
    (LONG_ONLY, "transfer-file"),
    (LONG_ONLY, "tf"),
    (LONG_ONLY, "trc"),
    (LONG_ONLY, "trim"),
    (LONG_ONLY, "work-dir"),
    (LONG_ONLY, "workdir"),
    (LONG_ONLY, "wd"),
    (LONG_ONLY, "argfile"),
    (LONG_ONLY, "argfilesep"),
    (LONG_ONLY, "argsep"),
    (LONG_ONLY, "blocksize"),
    (LONG_ONLY, "blocktimeout"),
    (LONG_ONLY, "col-sep"),
    (LONG_ONLY, "combine-exec"),
    (LONG_ONLY, "combine-executable"),
    (LONG_ONLY, "combineexec"),
    (LONG_ONLY, "combineexecutable"),
    (LONG_ONLY, "compressprogram"),
    (LONG_ONLY, "ctagstring"),
    (LONG_ONLY, "decompressprogram"),
    (LONG_ONLY, "groupby"),
    (LONG_ONLY, "haltonerror"),
    (LONG_ONLY, "linkinputsource"),
    (LONG_ONLY, "maxargs"),
    (LONG_ONLY, "maxchars"),
    (LONG_ONLY, "maxprocs"),
    (LONG_ONLY, "maxreplaceargs"),
    (LONG_ONLY, "min-version"),
    (LONG_ONLY, "processslotvar"),
    (LONG_ONLY, "rsyncopts"),
    (LONG_ONLY, "semaphorename"),
    (LONG_ONLY, "semaphoretimeout"),
    (LONG_ONLY, "shell-completion"),
    (LONG_ONLY, "shellcompletion"),
    (LONG_ONLY, "sqlandworker"),
    (LONG_ONLY, "sqlmaster"),
    (LONG_ONLY, "sqlworker"),
    (LONG_ONLY, "sshdelay"),
    (LONG_ONLY, "termseq"),
    (LONG_ONLY, "totaljobs"),
    (LONG_ONLY, "transfer-files"),
    (LONG_ONLY, "transferfile"),
    (LONG_ONLY, "transferfiles"),
    (LONG_ONLY, "use-compress-program"),
    (LONG_ONLY, "use-decompress-program"),
    (LONG_ONLY, "usecompressprogram"),
    (LONG_ONLY, "usedecompressprogram"),
    (LONG_ONLY, "xapplyinputsource"),
];
/// Options of `parallel` without a value whose name also starts one of the [`PARALLEL_VALUES`], so they don't shorten it.
const PARALLEL_FLAGS: &[&str] = &["compress", "ctag", "group", "link", "semaphore", "tag", "transfer", "xapply"];
/// Common [`WRAPPERS`] with their options that take a value, and whether a word comes before the command (a duration, a
/// file), for [`after_wrapper_options`].
const INPUT_WRAPPERS: &[(&str, ValueOptions, bool)] = &[
    ("xargs", XARGS_VALUES, false),
    ("parallel", PARALLEL_VALUES, false),
    // Not `--split-string`: its value is the command.
    ("env", &[('S', ""), ('C', "chdir"), ('u', "unset"), ('a', "argv0"), ('P', ""), ('L', ""), ('U', "")], false),
    ("timeout", &[('k', "kill-after"), ('s', "signal")], true),
    ("nice", &[('n', "adjustment")], false),
    ("stdbuf", &[('i', "input"), ('o', "output"), ('e', "error")], false),
    ("exec", &[('a', "")], false),
    // The number of `--fd 9` counts as the word: with it there is no file.
    ("flock", FLOCK_VALUES, true),
    ("script", SCRIPT_VALUES, true),
    ("watch", WATCH_VALUES, false),
    ("npx", EXEC_VALUES, false),
    ("pnpx", EXEC_VALUES, false),
];
/// The letters of `ssh`'s options that take a value, in the same word or the next.
const SSH_VALUES: &str = "BDEFIJLOPQRSWbceilmopw";
/// Shell words before a command that aren't its program. The last four are `fish`'s; no POSIX program has their names.
const RESERVED: &[&str] = &["{", "}", "!", "if", "then", "elif", "else", "while", "until", "do", "and", "or", "not", "begin"];
/// The words after which `case`, `for`, `[[`, `fi` and the like are still keywords.
#[rustfmt::skip]
const BEFORE_KEYWORD: &[&str] = &[
    "{", "}", "!", "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "esac", "time", "-p", "--", "coproc",
];
/// The commands that take an array (`local a=(x y)`). Not `export`: in fish it is a function, and `(x y)` runs.
const DECLARES: &[&str] = &["declare", "typeset", "local", "readonly"];
/// `find`'s options that run the words after them, up to a `;`.
const FIND_EXEC: &[&str] = &["-exec", "-execdir", "-ok", "-okdir"];

/// What Windows adds to a program's name.
const EXTENSIONS: &[&str] = &["exe", "cmd", "bat"];
/// The GNU programs that Homebrew installs with a `g` in front (`genv`, `grm`), as macOS has its own: those of coreutils,
/// findutils, inetutils, grep, sed, tar, make and the like. Listed, as other names only look alike (`gzip`, `gunzip`).
#[rustfmt::skip]
const GNU: &[&str] = &[
    "awk", "b2sum", "base32", "base64", "basename", "basenc", "cat", "chgrp", "chmod", "chown", "chroot", "cksum",
    "comm", "cp", "csplit", "cut", "date", "dd", "df", "dir", "dircolors", "dirname", "dnsdomainname", "du", "echo",
    "ed", "egrep", "env", "expand", "expr", "factor", "false", "fgrep", "find", "fmt", "fold", "ftp", "grep",
    "groups", "head", "hostid", "hostname", "id", "ifconfig", "indent", "install", "join", "libtool", "libtoolize",
    "link", "ln", "locate", "logger", "logname", "ls", "make", "man", "md5sum", "mkdir", "mkfifo", "mknod",
    "mktemp", "mv", "nice", "nl", "nohup", "nproc", "numfmt", "od", "paste", "patch", "pathchk", "ping", "ping6",
    "pinky", "pr", "printenv", "printf", "ptx", "pwd", "rcp", "readlink", "realpath", "red", "rexec", "rlogin",
    "rm", "rmdir", "rsh", "sed", "seq", "setsid", "sha1sum", "sha224sum", "sha256sum", "sha384sum", "sha512sum",
    "shred", "shuf", "sleep", "sort", "split", "stat", "stdbuf", "stty", "sum", "sync", "tac", "tail", "talk",
    "tar", "tee", "telnet", "test", "tftp", "time", "timeout", "touch", "tr", "traceroute", "true", "truncate",
    "tsort", "tty", "uname", "unexpand", "uniq", "units", "unlink", "updatedb", "users", "vdir", "wc", "which",
    "who", "whoami", "whois", "xargs", "yes",
];

/// The file name of the program `word`, without `.exe` and the like; `word` itself when nothing would be left (`bin/`).
fn file_name(word: &str) -> &str {
    let file = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let stem = file.rsplit_once('.').filter(|(_, extension)| EXTENSIONS.iter().any(|known| known.eq_ignore_ascii_case(extension)));
    let name = stem.map_or(file, |(stem, _)| stem);
    if name.is_empty() { word } else { name }
}

/// Whether `word` names `program`: by file name, without `.exe` and the like, in upper or lower case, as Windows and
/// macOS look it up; `genv` also names `env` ([`GNU`]). A backslash before a letter is kept by [`Shell`]
/// (a Windows path), so the word also counts with its backslashes removed, as a POSIX shell reads `g\it`.
fn names(word: &str, program: &str) -> bool {
    names_one_of(word, &[program])
}

/// [`names`] for any of `programs`, with the word's file name taken once.
fn names_one_of(word: &str, programs: &[&str]) -> bool {
    let file = |word: &str| {
        let name = file_name(word);
        let gnu = name.strip_prefix(['g', 'G']).filter(|name| GNU.iter().any(|known| known.eq_ignore_ascii_case(name)));
        programs.iter().any(|program| program.eq_ignore_ascii_case(name) || gnu.is_some_and(|name| program.eq_ignore_ascii_case(name)))
    };
    file(word) || (word.contains('\\') && file(&word.replace('\\', "")))
}

/// Whether `word` names the denied `program` ([`names`]) or the same build tool: `./gradlew` runs `gradle`.
fn same_program(word: &str, program: &str) -> bool {
    let tool = TARGET_TOOLS.iter().find(|tool| tool.programs.iter().any(|name| name.eq_ignore_ascii_case(program)));
    names(word, program) || tool.is_some_and(|tool| names_one_of(word, tool.programs))
}

/// Whether `text` names a variable or an element of one (`a[1]`).
fn is_variable(text: &str) -> bool {
    let name = text.strip_suffix(']').and_then(|text| text.split_once('[')).map_or(text, |(name, _)| name);
    !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Whether a word before the program sets a variable (`A=1`, `A+=1`).
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| is_variable(name.strip_suffix('+').unwrap_or(name)))
}

/// Whether the command `words` runs `denied`, without the scripts it gives a shell: those are added to `scripts`.
fn command_runs(words: &[String], denied: &[&str], scripts: &mut Vec<String>) -> bool {
    command_runs_in(words, denied, scripts, Tried::None) || without_versions(words).is_some_and(|words| command_runs_in(&words, denied, scripts, Tried::None))
}

/// `words` with the version dropped from each program a runner of [`FETCHERS`] fetches: `npx foo@4 bar` runs `foo bar`,
/// `npx @scope/foo@4` runs `@scope/foo`, `pipx run foo==6 bar` runs `foo bar`. `None` when there is none. In one pass
/// from the left, as such a program may be a runner itself (`npx npm@10 exec foo@4`).
fn without_versions(words: &[String]) -> Option<Vec<String>> {
    // The `@` of a scope comes first in the word. Python specifiers use `==`, `>=`, `[extra]`, `(>=6)`, `; marker` and
    // the like, also after spaces.
    let name_length = |word: &str| {
        word.char_indices().skip(1).find(|(_, c)| matches!(c, '@' | '[' | '(' | '=' | '<' | '>' | '!' | '~' | ';')).map(|(at, _)| word[..at].trim_end().len())
    };
    if !words.iter().any(|word| name_length(word).is_some()) {
        return None;
    }
    let mut named = words.to_vec();
    for at in 0..named.len() {
        let Some((_, paths)) = FETCHERS.iter().find(|(runner, _)| names(&named[at], runner)) else { continue };
        let Some(args) = paths.iter().find_map(|path| after_subcommand(&named[at + 1..], path)) else { continue };
        let first = named.len() - args.len();
        for start in command_starts(args).0 {
            let word = &mut named[first + start];
            if let Some(length) = name_length(word) {
                word.truncate(length);
            }
        }
    }
    (named != words).then_some(named)
}

/// Which later words of a command a program before it tries as the start of a command. The programs in the command don't
/// try them again: `env env env …` and `find . -exec find . -exec …` would take exponential time.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tried {
    None,
    /// Those after an `-exec`, by a `find`.
    Execs,
    /// Those that one of the [`PACKAGE_MANAGERS`] may run ([`package_programs`]).
    Programs,
    /// All, by a wrapper.
    All,
}

/// [`command_runs`] for a command of which `tried` are tried already.
fn command_runs_in(words: &[String], denied: &[&str], scripts: &mut Vec<String>, tried: Tried) -> bool {
    let Some((program, rest)) = denied.split_first() else { return false };
    let start = words.iter().position(|word| !RESERVED.contains(&word.as_str()) && !is_assignment(word)).unwrap_or(words.len());
    let Some((first, args)) = words[start..].split_first() else { return false };
    // First, so that a program that runs other commands (`sudo`, `find`) can be denied itself.
    if same_program(first, program) && arguments_match(first, args, rest, &[]) {
        return true;
    }
    // `yarn workspace a npm publish` runs `yarn npm publish`.
    let mut in_workspaces = std::iter::successors(yarn_in_workspace(args), |args| yarn_in_workspace(args));
    if names(program, "yarn") && names(first, program) && in_workspaces.any(|args| arguments_match(first, args, rest, &[])) {
        return true;
    }
    // `function f { git push; }`: the body follows the name.
    if first == "function" {
        return args.get(1..).is_some_and(|body| command_runs_in(body, denied, scripts, tried));
    }
    if let Some((command, module)) = python_runner_command(first, args) {
        if module && is_module_file(command, program, rest) {
            return true;
        }
        return tried != Tried::All && command_runs_in(command, denied, scripts, tried);
    }
    let wrapped = if names_one_of(first, WRAPPERS) {
        Some(args)
    } else if let Some((_, options)) = OPTION_RUNNERS.iter().find(|(runner, _)| names(first, runner)) {
        args.iter().position(|word| options.contains(&word.as_str())).map(|at| &args[at + 1..])
    } else {
        let runner = RUNNERS.iter().find(|(runner, _)| names(first, runner));
        // Only a toolchain (`cargo +stable watch`) may come before the subcommand.
        let args = &args[usize::from(args.first().is_some_and(|word| word.starts_with('+')))..];
        let command = runner.and_then(|(_, paths)| paths.iter().find_map(|path| after_subcommand(args, path)));
        command.map(|args| if names(first, "guix") { &args[before_dashes(args).len()..] } else { args })
    };
    if let Some(args) = wrapped {
        let split = if names(first, "env") { env_split_command(args) } else { None };
        let split = split.map(|words| without_versions(&words).unwrap_or(words));
        let given = args;
        let args = split.as_deref().unwrap_or(args);
        // The words of a split text are new: no wrapper before it tried them. Those after the text are.
        let same = args.iter().rev().zip(given.iter().rev()).take_while(|(word, given)| word == given).count();
        let untried = if tried == Tried::All { args.len() - same } else { args.len() };
        scripts.extend(scripts_of_wrapper(first, args));
        return (0..untried).any(|at| command_runs_in(&args[at..], denied, scripts, Tried::All));
    }
    if names(first, "find") {
        return matches!(tried, Tried::None | Tried::Programs)
            && args.iter().enumerate().filter(|(_, word)| FIND_EXEC.contains(&word.as_str())).any(|(at, _)| {
                let command = args[at + 1..].split(|word| word == ";").next().unwrap_or_default();
                command_runs_in(command, denied, scripts, Tried::Execs)
            });
    }
    if let Some((_, own)) = PACKAGE_MANAGERS.iter().find(|(manager, _)| names(first, manager)) {
        // The programs a manager in these words may run are those this one may run after it.
        let earlier = match tried {
            Tried::None => Tried::Programs,
            Tried::Execs => Tried::All,
            Tried::Programs | Tried::All => return false,
        };
        let (args, starts) = package_programs(first, args, own);
        let last = starts.len().saturating_sub(1);
        return starts.iter().enumerate().any(|(nth, at)| command_runs_in(&args[*at..], denied, scripts, if nth == last { tried } else { earlier }));
    }
    if names_one_of(first, &["fd", "fdfind"]) {
        return fd_runs(args, denied, scripts, tried);
    }
    // Their first word is a program.
    if names_one_of(first, &["busybox", "corepack"]) {
        return tried != Tried::All && command_runs_in(args, denied, scripts, tried);
    }
    if names(first, "git") {
        scripts.extend(git_scripts(args));
        // A program before `git` that tried all words tried these too.
        return tried != Tried::All && git_command(args).is_some_and(|command| command_runs_in(command, denied, scripts, tried));
    }
    if is_python(first)
        && let Some((module, attached)) = python_module(args)
    {
        if is_module_file(&module, program, rest) {
            return true;
        }
        return (attached || tried != Tried::All) && command_runs_in(&module, denied, scripts, tried);
    }
    scripts.extend(scripts_of_program(first, args));
    let (main, others) = interpreter_files(first, args);
    // No program before this one tried these as they are here: `--import=./deploy.js`, `deploy.js` for `node deploy`.
    if others.iter().any(|command| command_runs_in(command, denied, scripts, tried)) {
        return true;
    }
    tried != Tried::All && shell_file_command(first, args).or(main).is_some_and(|command| command_runs_in(command, denied, scripts, tried))
}

/// The arguments of the `yarn` command that `yarn` with `args` runs in a workspace, from [`YARN_WORKSPACE`] or the
/// `yarn run` of Yarn 1's `workspaces run`.
fn yarn_in_workspace(args: &[String]) -> Option<&[String]> {
    let script = || after_subcommand(args, &["workspaces", "run"]).and_then(|_| after_subcommand(args, &["workspaces"]));
    YARN_WORKSPACE.iter().find_map(|path| after_subcommand(args, path)).or_else(script)
}

/// Where a program of the project may start that one of the [`PACKAGE_MANAGERS`] runs without a subcommand or after
/// `yarn run`, and the arguments these places count in. The word after an unlisted option may be its value or the
/// program. A subcommand in `own` ends the search.
fn package_programs<'a>(manager: &str, args: &'a [String], own: &[&str]) -> (&'a [String], Vec<usize>) {
    let yarn = |paths: &[&[&str]]| paths.iter().filter(|_| names(manager, "yarn")).find_map(|path| after_subcommand(args, path));
    let (args, own) = match yarn(YARN_RUN) {
        Some(args) => (args, &[][..]),
        None => (yarn(YARN_WORKSPACE).unwrap_or(args), own),
    };
    let (mut starts, mut at, mut certain) = (Vec::new(), 0, true);
    while let Some(word) = args.get(at) {
        if PACKAGE_MANAGER_VALUES.contains(&word.as_str()) {
            (at, certain) = (at + 2, true);
            continue;
        }
        if word.starts_with('-') {
            certain = word == "--" || word.contains('=');
        } else if own.contains(&word.as_str()) {
            break;
        } else {
            starts.push(at);
            if certain {
                break;
            }
            certain = true;
        }
        at += 1;
    }
    (args, starts)
}

/// Whether `word` names a Python interpreter (`python`, `python3`, `python3.12`, `python3.13t`, `pythonw`, `py`, `pyw`,
/// `pypy`, `pypy3`).
fn is_python(word: &str) -> bool {
    names_a_version_of(word, PYTHON)
}

/// Whether `word` names one of `programs`, also with a version behind it (`python3.13t`, `perl5.34`), by file name and
/// without `.exe` and the like, as [`names`] does.
fn names_a_version_of(word: &str, programs: &[&str]) -> bool {
    let matches = |word: &str| {
        let name = file_name(word).to_ascii_lowercase();
        programs.iter().filter_map(|program| name.strip_prefix(program)).any(|version| {
            version.is_empty() || (version.starts_with(|c: char| c.is_ascii_digit()) && version.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 't')))
        })
    };
    matches(word) || (word.contains('\\') && matches(&word.replace('\\', "")))
}

/// Whether the Python module and arguments in `module` run the denied script `program` with the denied arguments `rest`.
/// Python looks in the current folder first: `-m scripts.deploy` runs `scripts/deploy.py`.
fn is_module_file(module: &[String], program: &str, rest: &[&str]) -> bool {
    let Some((name, args)) = module.split_first() else { return false };
    let file = format!("{}.py", name.replace('.', "/"));
    names(&file, program) && arguments_match(&file, args, rest, &[])
}

/// The command that `first`, one of the [`PYTHON_RUNNERS`], runs with `args`, and whether its first word is a module.
/// `None` for `uv run` without `-m`, which runs any program, as one of the [`RUNNERS`].
fn python_runner_command<'a>(first: &str, args: &'a [String]) -> Option<(&'a [String], bool)> {
    let runner = PYTHON_RUNNERS.iter().find(|runner| names_a_version_of(first, &[runner.program]))?;
    let mut args = after_subcommand(args, runner.subcommand)?;
    let mut module = false;
    while let Some((word, rest)) = args.split_first() {
        let Some(option) = word.strip_prefix('-').filter(|option| !option.is_empty()) else { break };
        args = rest;
        if option == "-" {
            break;
        }
        // `-m` takes no value itself: other options may come before the module.
        let takes_next = if let Some(long) = option.strip_prefix('-') {
            module |= long == "module";
            runner.values_long.contains(&long)
        } else {
            let value = option.find(|letter| runner.values.contains(letter));
            module |= option[..value.unwrap_or(option.len())].contains('m');
            value.is_some_and(|at| at + 1 == option.len())
        };
        if takes_next {
            args = args.get(1..).unwrap_or_default();
        }
    }
    (!args.is_empty() && (module || runner.program != "uv")).then_some((args, module))
}

/// The module and its arguments from `python [options] -m <module> …`, and whether the module was attached to `-m`
/// (`-mtwine`) rather than a word of its own. Stops at `-c`, `-`, `--`, or a script file, so `python tool.py -m twine`
/// returns `None`.
fn python_module(args: &[String]) -> Option<(Vec<String>, bool)> {
    let mut at = 0;
    while let Some(word) = args.get(at) {
        if word == "-" || word == "--" || !word.starts_with('-') {
            return None;
        }
        if let Some(long) = word.strip_prefix("--") {
            at += if long == "check-hash-based-pycs" { 2 } else { 1 };
            continue;
        }
        let mut chars = word[1..].char_indices();
        let mut takes_next = false;
        while let Some((index, c)) = chars.next() {
            match c {
                'c' => return None,
                // `py -V:3.12`.
                'V' => break,
                'W' | 'X' => {
                    takes_next = chars.next().is_none();
                    break;
                }
                'm' => {
                    let rest = &word[1 + index + 1..];
                    return if rest.is_empty() {
                        args.get(at + 1..).filter(|rest| !rest.is_empty()).map(|rest| (rest.to_vec(), false))
                    } else {
                        let mut command = Vec::with_capacity(args.len() - at);
                        command.push(rest.to_owned());
                        command.extend_from_slice(&args[at + 1..]);
                        Some((command, true))
                    };
                }
                _ => {}
            }
        }
        at += if takes_next { 2 } else { 1 };
    }
    None
}

/// The scripts the wrapper or runner `first` gives a shell, besides the command it runs.
fn scripts_of_wrapper(first: &str, args: &[String]) -> Vec<String> {
    let mut scripts = Vec::new();
    scripts.extend(wrapper_script(first, args));
    scripts.extend(runner_scripts(first, args));
    if ["sudo", "doas"].iter().any(|program| names(first, program)) {
        scripts.extend(sudo_shell_command(args).map(|command| command.join(" ")));
    } else if names_one_of(first, &["parallel", "watchexec"]) {
        scripts.extend(parallel_scripts(args));
    } else if names_one_of(first, TEXT_RUNNERS) || (names(first, "entr") && has_option(first, args, "-s")) {
        scripts.extend(command_starts(args).0.into_iter().map(|at| args[at].clone()));
    } else if names(first, "runuser") && !args.iter().any(|word| word.starts_with("-u") || word.starts_with("--user")) {
        // With a `-u` it runs its words, without one it is `su`.
        scripts.extend(shell_scripts(args));
    }
    scripts
}

/// The scripts a program that runs no words as a command itself gives a shell (`sh -c`) or reads as one (`eval`).
fn scripts_of_program(first: &str, args: &[String]) -> Vec<String> {
    let mut scripts = Vec::new();
    if names_one_of(first, SHELLS) {
        scripts.extend(shell_scripts(args));
        if names(first, "fish") {
            scripts.extend(fish_scripts(args));
        }
    } else if names_one_of(first, &[windows::PWSH, windows::POWERSHELL]) {
        scripts.extend(windows::powershell_script(args, names(first, windows::POWERSHELL)));
    } else if names(first, windows::CMD) {
        scripts.extend(windows::cmd_scripts(args));
    } else if names_one_of(first, windows::INVOKE_EXPRESSION) {
        scripts.push(windows::expression(args));
    } else if names(first, "ssh") {
        scripts.extend(ssh_command(args).map(|command| command.join(" ")));
    } else if names_one_of(first, &["mosh", "vagrant", "adb", "newgrp"]) {
        scripts.extend(command_for_shell(first, args).map(|command| command.join(" ")));
    } else if names(first, "tmux") {
        scripts.extend(tmux_scripts(args));
    } else if names_one_of(first, &["hyperfine", "concurrently", "conc"]) {
        scripts.extend(hyperfine_scripts(args));
    } else if names(first, "nodemon") {
        // The last one counts, and `nodemon` gives the words it doesn't know to the command.
        let exec = option_values(args, NODEMON_VALUES).into_iter().rfind(|((letter, _), _)| *letter == 'x');
        scripts.extend(exec.map(|((_, command), _)| format!("{command} {}", quoted(args))));
    } else if names(first, "chokidar") {
        let given = option_values(args, CHOKIDAR_VALUES).into_iter().filter(|((letter, _), _)| *letter == 'c');
        scripts.extend(given.map(|((_, script), _)| script.to_owned()));
    } else if names(first, "nix") {
        scripts.extend(after_subcommand(args, &["run"]).map(nix_run_scripts).unwrap_or_default());
    } else if names(first, "nix-shell") {
        // Its other words are packages, not a command.
        scripts.extend(wrapper_script(first, args));
    } else if names(first, "sg") {
        // `sg [-] group [[-c] command]`: one text.
        scripts.extend(args.iter().filter(|word| *word != "-" && *word != "-c").nth(1).cloned());
    } else if first == "trap" {
        // The shell runs the first argument when a signal comes or it exits.
        scripts.extend(args.iter().find(|word| *word != "--").cloned());
    } else if first == "eval" {
        // bash and zsh skip a `--` before the text.
        scripts.push(args.strip_prefix(&["--".to_owned()]).unwrap_or(args).join(" "));
    }
    scripts
}

/// The arguments after the subcommand `path` of a program, whose options may come before each of its words; `None` when
/// they name another one. An unlisted option may take the next word as its value, except the word wanted
/// or an [`ANY_NAME`].
fn after_subcommand<'a>(mut args: &'a [String], path: &[&str]) -> Option<&'a [String]> {
    for want in path {
        loop {
            let (word, rest) = args.split_first()?;
            args = rest;
            if word == want || (*want == ANY_NAME && !word.starts_with('-')) {
                break;
            }
            if !word.starts_with('-') {
                return None;
            }
            if *want != ANY_NAME && !word.contains('=') && rest.first().is_some_and(|next| next != want && !next.starts_with('-')) {
                args = &rest[1..];
            }
        }
    }
    Some(args)
}

/// The arguments of `git` from its subcommand on, and the options before it.
fn git_subcommand(args: &[String]) -> Option<(&[String], &[String])> {
    let values = OPTIONS.iter().find(|options| options.program == "git").map_or(&[][..], |options| options.values);
    let mut at = 0;
    while args.get(at)?.starts_with('-') {
        at += if values.contains(&args[at].as_str()) { 2 } else { 1 };
    }
    Some((&args[at..], &args[..at]))
}

/// The command `git submodule foreach` or `git bisect run` runs: the words after their options.
fn git_command(args: &[String]) -> Option<&[String]> {
    let (subcommand, _) = git_subcommand(args)?;
    let command = [["submodule", "foreach"], ["bisect", "run"]].iter().find_map(|path| after_subcommand(subcommand, path))?;
    Some(&command[command.iter().position(|word| !word.starts_with('-'))?..])
}

/// The scripts `git` gives a shell: the values of the options in [`GIT_SCRIPTS`] and the command of `submodule foreach`
/// when its first word is one. What an alias from a `-c` on the line stands for, and the command `for-each-repo` gives
/// another `git`, are written as scripts too, so that a chain of them is read once.
fn git_scripts(args: &[String]) -> Vec<String> {
    let Some((subcommand, options)) = git_subcommand(args) else { return Vec::new() };
    let Some((name, args)) = subcommand.split_first() else { return Vec::new() };
    if let Some(value) = git_alias(options, name) {
        return vec![match value.strip_prefix('!') {
            Some(script) => format!("{script} {}", quoted(args)),
            None => format!("git {} {} {}", quoted(options), quoted(&env_words(value)), quoted(args)),
        }];
    }
    if is(name, "for-each-repo") {
        let mut command = args;
        while let Some((_, rest)) = next_option(command, &[(LONG_ONLY, "config")]) {
            let options_end = command[0] == "--";
            command = rest;
            if options_end {
                break;
            }
        }
        return vec![format!("git {}", quoted(command))];
    }
    if is(name, "submodule") {
        let script = git_command(subcommand).and_then(<[String]>::split_first);
        let is_script = |word: &str| !word.chars().all(|c| c.is_alphanumeric() || "-_./".contains(c));
        return script.filter(|(first, _)| is_script(first)).map(|(first, rest)| format!("{first} {}", quoted(rest))).into_iter().collect();
    }
    let Some((_, values)) = GIT_SCRIPTS.iter().find(|(names, _)| names.iter().any(|want| is(name, want))) else { return Vec::new() };
    // The pager of `git grep -O` is only ever in the option's own word; the next one is the pattern.
    let given = option_values(args, values).into_iter().filter(|((letter, _), next_word)| !(*next_word && *letter == 'O'));
    given.map(|((_, script), _)| script.to_owned()).collect()
}

/// The options among `args` that are in `values`, anywhere before a `--`, and whether their value is the next word.
fn option_values(args: &[String], values: ValueOptions) -> Vec<(Given<'_>, bool)> {
    let mut found = Vec::new();
    let mut left = before_dashes(args);
    while !left.is_empty() {
        let Some((given, rest)) = next_option(left, values) else {
            left = &left[1..];
            continue;
        };
        let next_word = left.len() - rest.len() == 2;
        found.extend(given.map(|given| (given, next_word)));
        left = rest;
    }
    found
}

/// The scripts one of the [`RUNNERS`] gives a shell: the values of its options, the last word of `sops exec-env`, or the
/// text of `hatch run`.
fn runner_scripts(program: &str, args: &[String]) -> Vec<String> {
    let options = |values| option_values(args, values).into_iter().map(|(given, _)| given);
    if names_one_of(program, &["cargo", "cargo-watch"]) {
        let script = |(letter, value): Given<'_>| match letter {
            's' => Some(value.to_owned()),
            'x' => Some(format!("cargo {value}")),
            _ => None,
        };
        options(CARGO_WATCH_VALUES).filter_map(script).collect()
    } else if names(program, "doppler") {
        // Its `-c` is a config.
        options(&[(LONG_ONLY, "command")]).map(|(_, script)| script.to_owned()).collect()
    } else if names(program, "infisical") {
        options(INFISICAL_VALUES).filter(|(letter, _)| *letter == 'c').map(|(_, script)| script.to_owned()).collect()
    } else if names(program, "cross-env-shell") {
        // Its variables read as the shell's own.
        vec![args.join(" ")]
    } else if names(program, "flox") {
        options(FLOX_VALUES).filter(|(letter, _)| *letter == 'c').map(|(_, script)| script.trim_start_matches('=').to_owned()).collect()
    } else if names(program, "sops") {
        args.last().cloned().into_iter().collect()
    } else if names(program, "gnome-terminal") {
        // Its `-t` is a title.
        options(&[('e', "command"), ('t', "title")]).filter(|(letter, _)| *letter == 'e').map(|(_, script)| script.to_owned()).collect()
    } else if names(program, "proto") && has_option(program, args, "--raw") {
        // Without `--raw` it quotes the words for the shell.
        vec![args[before_dashes(args).len()..].get(1..).unwrap_or_default().join(" ")]
    } else if names(program, "pkgx") {
        pkgx_script(args).into_iter().collect()
    } else if names(program, "hatch") {
        hatch_scripts(args)
    } else {
        Vec::new()
    }
}

/// The command of `nix run <package> [--] …`, once for each word that may be the package: the package's program, taken to
/// have the name of the package (`nixpkgs#git`), and the words after it.
fn nix_run_scripts(args: &[String]) -> Vec<String> {
    let command = |at: usize| {
        let package = args[at].rsplit('#').next().unwrap_or_default().split('^').next().unwrap_or_default();
        let mut words = vec![package.rsplit('.').next().unwrap_or_default().to_owned()];
        words.extend_from_slice(&args[at + 1..]);
        // Options of `nix` may stand before the `--`.
        if let Some(dashes) = words.iter().position(|word| word == "--") {
            words.remove(dashes);
        }
        quoted(&words)
    };
    command_starts(args).0.into_iter().map(command).collect()
}

/// The command of `pkgx` without the version its program has (`git@2 push`), after options and packages (`+node`).
fn pkgx_script(mut args: &[String]) -> Option<String> {
    loop {
        let (word, rest) = args.split_first()?;
        if let Some((_, left)) = next_option(args, PKGX_VALUES) {
            args = left;
        } else if word.starts_with('+') {
            args = rest;
        } else {
            let (program, _) = word.split_once(['@', '^', '~', '=', '<', '>'])?;
            return Some(quoted(&[&[program.to_owned()], rest].concat()));
        }
    }
}

/// The scripts of `hatch run`: its first word, which may be a whole command, and the command without the environment
/// before it (`test:git push`). Variables of the matrix (`+py=3.10`, `-version=9000`) may come first.
fn hatch_scripts(args: &[String]) -> Vec<String> {
    let variable = |word: &String| word.starts_with('+') || (word.starts_with('-') && word.contains('='));
    let args = &args[args.iter().take_while(|word| variable(word)).count()..];
    let mut scripts = Vec::new();
    for at in command_starts(args).0 {
        scripts.push(args[at].clone());
        if let Some((_, command)) = args[at].rsplit_once(':') {
            let rest = &args[at + 1..];
            scripts.push(if rest.is_empty() { command.to_owned() } else { quoted(&[&[command.to_owned()], rest].concat()) });
        }
    }
    scripts
}

/// What the alias `name` stands for when a `-c alias.<name>=…` or `-c alias.<name>.command=…` among `options` sets it;
/// the last one counts.
fn git_alias<'a>(options: &'a [String], name: &str) -> Option<&'a str> {
    options.windows(2).filter(|pair| pair[0] == "-c").rev().find_map(|pair| {
        let (key, value) = pair[1].split_once('=')?;
        let (section, alias) = key.split_once('.')?;
        let command = alias.rsplit_once('.').filter(|(_, key)| key.eq_ignore_ascii_case("command"));
        let same = command.map_or(alias.eq_ignore_ascii_case(name), |(alias, _)| alias == name);
        (section.eq_ignore_ascii_case("alias") && same).then_some(value)
    })
}

/// `words` as a shell reads them back.
fn quoted(words: &[String]) -> String {
    words.iter().map(|word| format!("'{}'", word.replace('\'', r"'\''"))).collect::<Vec<_>>().join(" ")
}

/// Whether a command that `fd` runs for what it finds runs `denied`: the words after `-x` or `-X`, up to a `;`, or the
/// one word in the option's own (`--exec=ls`).
fn fd_runs(mut args: &[String], denied: &[&str], scripts: &mut Vec<String>, tried: Tried) -> bool {
    while !args.is_empty() {
        let Some((given, rest)) = next_option(args, FD_VALUES) else {
            args = &args[1..];
            continue;
        };
        let own_word = args.len() - rest.len() == 1;
        let (command, later) = match given {
            Some(('x' | 'X', value)) if own_word => (&[value.trim_start_matches('=').to_owned()][..], rest),
            Some(('x' | 'X', _)) => {
                let command = &args[1..];
                command.split_at(command.iter().position(|word| word == ";").unwrap_or(command.len()))
            }
            _ => (&[][..], rest),
        };
        // A wrapper before `fd` tried the words after the option, not the one in it.
        if (own_word || tried != Tried::All) && command_runs_in(command, denied, scripts, tried) {
            return true;
        }
        args = later;
    }
    false
}

/// The option `args` start with: its letter in `values` and its value, if it takes one, and the words after it. A long
/// name may be shortened (`--split`). `--` counts as an option without a value. `None` when they start with none.
fn next_option(args: &[String], values: ValueOptions) -> Option<(Option<Given<'_>>, &[String])> {
    let (word, rest) = args.split_first()?;
    let option = word.strip_prefix('-').filter(|option| !option.is_empty())?;
    let (letter, value) = if let Some(long) = option.strip_prefix('-') {
        let (name, value) = long.split_once('=').map_or((long, None), |(name, value)| (name, Some(value)));
        let known = values.iter().find(|(_, long)| !name.is_empty() && long.starts_with(name));
        (known.map(|(letter, _)| *letter), value)
    } else {
        let found = option.char_indices().find(|(_, letter)| values.iter().any(|(value, _)| value == letter));
        (found.map(|(_, letter)| letter), found.map(|(at, letter)| &option[at + letter.len_utf8()..]).filter(|value| !value.is_empty()))
    };
    Some(match (letter, value) {
        (Some(letter), Some(value)) => (Some((letter, value)), rest),
        (Some(letter), None) => (rest.first().map(|value| (letter, value.as_str())), rest.get(1..).unwrap_or_default()),
        (None, _) => (None, rest),
    })
}

/// The arguments of `env` with the text of its `-S` split into words, which may be options of `env` again; `None`
/// without a `-S`.
fn env_split_command(args: &[String]) -> Option<Vec<String>> {
    let split = |args: &[String]| {
        let mut left = args;
        while let Some((given, rest)) = next_option(left, ENV_VALUES) {
            if let Some(('S', text)) = given {
                return Some([env_words(text), rest.to_vec()].concat());
            }
            left = rest;
        }
        None
    };
    std::iter::successors(split(args), |words| split(words)).last()
}

/// The words `env -S` splits `text` into. It isn't read by a shell: `;` and `&` are text, `\_` is a space that also
/// separates words outside quotes, `\c` ends the text and `#` starts a comment.
fn env_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' if quote.is_none() => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            c if quote == Some(c) => quote = None,
            '\\' => match chars.next() {
                Some('_') if quote.is_none() => words.extend(word.take()),
                Some('_') if quote == Some('"') => word.get_or_insert_default().push(' '),
                Some('c') if quote.is_none() => break,
                Some(c) if quote != Some('\'') || matches!(c, '\\' | '\'') => word.get_or_insert_default().push(c),
                other => word.get_or_insert_default().extend(std::iter::once('\\').chain(other)),
            },
            '#' if quote.is_none() && word.is_none() => break,
            c if quote.is_none() && c.is_ascii_whitespace() => words.extend(word.take()),
            c => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

/// The script a wrapper gives a shell: all of the command of `watch`, joined with spaces, or the `-c` of the others. It
/// comes before the command they run (behind that, it is an option of the command): for `flock` and `script` before or
/// right after their file, for `mise exec` anywhere among the tools, up to a `--`, for `nix-shell` anywhere.
fn wrapper_script(program: &str, mut args: &[String]) -> Option<String> {
    if names(program, "watch") {
        while let Some((_, rest)) = next_option(args, WATCH_VALUES) {
            args = rest;
        }
        return Some(args.join(" "));
    }
    if names(program, "screen") {
        return screen_typed(args);
    }
    let (_, values, mut words_before) = [
        ("flock", FLOCK_VALUES, 1),
        ("script", SCRIPT_VALUES, 1),
        ("npx", EXEC_VALUES, 0),
        ("pnpx", EXEC_VALUES, 0),
        ("npm", EXEC_VALUES, 0),
        ("pnpm", EXEC_VALUES, 0),
        ("mise", EXEC_VALUES, usize::MAX),
        ("nix-shell", NIX_SHELL_VALUES, usize::MAX),
    ]
    .into_iter()
    .find(|(name, ..)| names(program, name))?;
    if names(program, "mise") {
        args = before_dashes(args);
    }
    loop {
        match next_option(args, values) {
            Some((Some(('c', script)), _)) => return Some(script.to_owned()),
            Some((_, rest)) => args = rest,
            None if words_before == 0 => return None,
            None => {
                words_before -= 1;
                args = args.get(1..)?;
            }
        }
    }
}

/// Where the command in `args` may start, for a program whose options aren't known: the word after an option may be its
/// value or the command, except after `--option=value` or `--`. Also whether the last place is certain.
fn command_starts(args: &[String]) -> (Vec<usize>, bool) {
    let mut starts = Vec::new();
    for (at, _) in args.iter().enumerate().filter(|(_, word)| !word.starts_with('-')) {
        starts.push(at);
        if at == 0 || !args[at - 1].starts_with('-') || args[at - 1] == "--" || args[at - 1].contains('=') {
            return (starts, true);
        }
    }
    (starts, false)
}

/// The text `screen -X stuff` types into a window. Versions differ in which spellings of the Enter key they know.
fn screen_typed(args: &[String]) -> Option<String> {
    let option = args.iter().position(|word| word.starts_with('-') && !word.starts_with("--") && word.ends_with('X'))?;
    let text = args[option..].iter().position(|word| word == "stuff").map(|at| args[option + at + 1..].join(" "))?;
    Some(["^M", "^J", r"\r", r"\n", r"\015", r"\012"].iter().fold(text, |text, enter| text.replace(enter, "\n")))
}

/// The scripts `parallel` and `watchexec` give a shell: the command, joined with spaces, for `parallel` up to the `:::`
/// before the arguments, or each argument when there is no command.
fn parallel_scripts(args: &[String]) -> Vec<String> {
    let (command, given) = split_parallel(args);
    let (starts, certain) = command_starts(command);
    let commands = starts.into_iter().map(|at| command[at..].join(" "));
    commands.chain(given.iter().filter(|_| !certain).cloned()).collect()
}

/// Those of [`parallel_scripts`] that `parallel` doesn't run, going by the options known here: `{}` alone in
/// `parallel -k gzip {}`. They still count where a denied command is looked for, should a version differ.
fn parallel_guesses(args: &[String]) -> Vec<String> {
    let (command, given) = split_parallel(args);
    let command = after_wrapper_options("parallel", command);
    let run = if command.is_empty() { given.to_vec() } else { vec![command.join(" ")] };
    parallel_scripts(args).into_iter().filter(|script| !run.contains(script)).collect()
}

/// The options and command of `parallel`, and its arguments from the first `:::` or `::::` on.
fn split_parallel(args: &[String]) -> (&[String], &[String]) {
    args.split_at(args.iter().position(|word| word.starts_with(":::")).unwrap_or(args.len()))
}

/// The scripts `hyperfine` or `concurrently` gives a shell: each of its words, and the values of the options that
/// take a command. The value of an option it doesn't know here (`--export-json out.json`) is read too, which does no harm.
fn hyperfine_scripts(mut args: &[String]) -> Vec<String> {
    let mut scripts = Vec::new();
    while let Some((word, rest)) = args.split_first() {
        let (script, rest) = match next_option(args, HYPERFINE_VALUES) {
            Some((given, rest)) => (given.filter(|(letter, _)| *letter != 'n').map(|(_, script)| script), rest),
            None => (Some(word.as_str()), rest),
        };
        scripts.extend(script.map(str::to_owned));
        args = rest;
    }
    scripts
}

/// The scripts `tmux` gives a shell: its `-c`, and the shell command of each of its commands ([`TMUX_COMMANDS`]), which
/// a `;` separates, also at the end of a word. The keys of `send-keys` are joined as they are typed.
fn tmux_scripts(mut args: &[String]) -> Vec<String> {
    let mut scripts = Vec::new();
    while let Some((given, rest)) = next_option(args, TMUX_VALUES) {
        scripts.extend(given.filter(|(letter, _)| *letter == 'c').map(|(_, script)| script.to_owned()));
        args = rest;
    }
    for command in args.split_inclusive(|word| word.ends_with(';')) {
        let Some((name, mut rest)) = command.split_first() else { continue };
        let Some((names, values)) = TMUX_COMMANDS.iter().find(|(names, _)| names.contains(&name.as_str())) else { continue };
        while let Some((word, later)) = rest.split_first().filter(|(word, _)| word.starts_with('-')) {
            rest = if takes_next_word(word, values) { later.get(1..).unwrap_or_default() } else { later };
        }
        scripts.push(if names.contains(&"send-keys") {
            let typed = |key: &String| match key.as_str() {
                "Enter" | "KPEnter" | "C-m" | "C-j" => "\n".to_owned(),
                "Space" => " ".to_owned(),
                _ => key.clone(),
            };
            rest.iter().map(typed).collect()
        } else {
            rest.join(" ")
        });
    }
    scripts
}

/// Whether a word of short options takes the next word as a value: the first of the letters `values` takes the rest of
/// the word, or the next word when nothing is left.
fn takes_next_word(word: &str, values: &str) -> bool {
    word.find(|letter| values.contains(letter)) == Some(word.len() - 1)
}

/// The command `sudo` or `doas` gives a shell: the words after its options, when one of them is `-s` or `-i`. They are
/// read as one script. Today's `sudo` escapes the spaces and operators in them, so `sudo -s 'git push'` looks for a
/// program of that name; versions differ, so the command counts as run.
fn sudo_shell_command(mut args: &[String]) -> Option<&[String]> {
    let mut shell = false;
    while let Some((word, rest)) = args.split_first() {
        let takes_next = if word == "--" {
            args = rest;
            break;
        } else if word.starts_with("--") {
            shell |= word == "--shell" || word == "--login";
            SUDO_LONG_VALUES.contains(&word.as_str())
        } else if word.starts_with('-') {
            shell |= word.chars().take_while(|letter| !SUDO_VALUES.contains(*letter)).any(|letter| letter == 's' || letter == 'i');
            takes_next_word(word, SUDO_VALUES)
        } else if word.contains('=') && !word.contains(char::is_whitespace) {
            // A variable: more options may follow it. With a space it may be the command (`'git push --opt=x'`).
            false
        } else {
            break;
        };
        args = if takes_next { rest.get(1..).unwrap_or_default() } else { rest };
    }
    shell.then_some(args)
}

/// The command in the arguments of `ssh`: the words after the host and the options before and after it. `ssh` joins them
/// with spaces and the other machine's shell reads the result. Empty without a command, `None` without a host.
fn ssh_command(mut args: &[String]) -> Option<&[String]> {
    let (mut host, mut options) = (false, true);
    while let Some((word, rest)) = args.split_first() {
        if options && word.len() > 1 && word.starts_with('-') {
            options = word != "--";
            args = if takes_next_word(word, SSH_VALUES) { rest.get(1..).unwrap_or_default() } else { rest };
        } else if host {
            break;
        } else {
            host = true;
            args = rest;
        }
    }
    host.then_some(args)
}

/// The command of each `ssh` that a word names, wherever it is (`docker exec -i box ssh host`). The `ssh` of a
/// line `vagrant ssh` with a command isn't one: its words name no host, and its command is read as a script.
fn ssh_commands(words: &[String]) -> impl Iterator<Item = &[String]> {
    let vagrant =
        words.first().is_some_and(|first| names(first, "vagrant")) && command_for_shell("vagrant", &words[1..]).is_some_and(|command| !command.is_empty());
    let found = words.iter().enumerate().filter(move |(at, word)| names(word, "ssh") && !(vagrant && *at == 1));
    found.filter_map(|(at, _)| ssh_command(&words[at + 1..]))
}

/// The script of a shell's `-c`: the first word after the `-c` flag that is neither an option (`bash -c -e '…'`) nor the
/// value of an `-o` or `-O` (`bash -co pipefail '…'`); the words after it are its arguments. The words before it are
/// given as scripts too, which does no harm. `su` also takes the script in the flag's own word (`-c'…'`,
/// `--command='…'`).
fn shell_scripts(args: &[String]) -> Vec<String> {
    let Some((flag, script)) = args.iter().enumerate().find_map(|(at, word)| Some((at, script_flag(word)?))) else { return Vec::new() };
    let mut scripts = vec![script.to_owned()];
    let values_of = |word: &str| if word.starts_with("--") { 0 } else { word.matches(['o', 'O']).count() };
    let mut values = values_of(&args[flag]);
    for word in &args[flag + 1..] {
        scripts.push(word.clone());
        if word.starts_with(['-', '+']) {
            values += values_of(word);
        } else if values == 0 {
            break;
        } else {
            values -= 1;
        }
    }
    scripts
}

/// The scripts of `fish`: the values of all its `-c` and `-C`.
fn fish_scripts(mut args: &[String]) -> Vec<String> {
    let mut scripts = Vec::new();
    while let Some((given, rest)) = next_option(args, FISH_VALUES) {
        scripts.extend(given.filter(|(letter, _)| matches!(letter, 'c' | 'C')).map(|(_, script)| script.to_owned()));
        args = rest;
    }
    scripts
}

/// The script file and its arguments that a shell (`bash ./deploy.sh prod`), `source` or `.` runs; `None` when the
/// shell runs a `-c` command, reads from standard input (`-s`), only checks syntax (`-n`, `-o noexec`), or gets no
/// file.
fn shell_file_command<'a>(first: &str, mut args: &'a [String]) -> Option<&'a [String]> {
    if matches!(first, "source" | ".") {
        let rest = if args.first().is_some_and(|word| word == "--") { &args[1..] } else { args };
        return (!rest.is_empty()).then_some(rest);
    }
    if !names_one_of(first, SHELLS) || names_one_of(first, &["su", "runuser"]) {
        return None;
    }
    if names(first, "fish") {
        return fish_file_command(args);
    }
    let csh = names_one_of(first, &["csh", "tcsh"]);
    let mut noexec = false;
    while let Some((word, rest)) = args.split_first() {
        if word == "--" || word == "-" {
            return (!noexec && !rest.is_empty()).then_some(rest);
        }
        if let Some(long) = word.strip_prefix("--") {
            if script_flag(word).is_some() {
                return None;
            }
            if long == "noexec" {
                noexec = true;
            }
            let takes_value = matches!(long, "rcfile" | "init-file" | "profile");
            args = if takes_value { rest.get(1..).unwrap_or_default() } else { rest };
        } else if let Some(flags) = word.strip_prefix(['-', '+']) {
            let enable = word.starts_with('-');
            if enable && (flags.contains('c') || flags.contains('s')) {
                return None;
            }
            if csh && enable && flags.contains('b') {
                return (!noexec && !rest.is_empty()).then_some(rest);
            }
            if flags.contains('n') {
                noexec = enable;
            }
            let values = if csh { 0 } else { flags.matches(['o', 'O']).count() };
            if rest.len() < values {
                return None;
            }
            for (flag, value) in flags.chars().filter(|c| matches!(c, 'o' | 'O')).zip(rest.iter()) {
                if flag == 'o' && value == "noexec" {
                    noexec = enable;
                }
            }
            args = &rest[values..];
        } else {
            return (!noexec).then_some(args);
        }
    }
    None
}

/// What one of the [`INTERPRETERS`] runs: the script file and its arguments (`python3 -u ./deploy.py prod`), unless it
/// runs code from an option or standard input, only checks the syntax, or gets no file; and, as commands of their own,
/// the files it loads first (`node --require ./setup.js`) and the names it completes (`deploy.js` for `node deploy`).
fn interpreter_files<'a>(first: &str, mut args: &'a [String]) -> (Option<&'a [String]>, Vec<Vec<String>>) {
    let Some(interpreter) = INTERPRETERS.iter().find(|interpreter| names_a_version_of(first, interpreter.programs)) else { return (None, Vec::new()) };
    let completed = |file: &str| (!interpreter.extension.is_empty() && !file_name(file).contains('.')).then(|| format!("{file}{}", interpreter.extension));
    let (mut runs_file, mut others) = (true, Vec::new());
    while let Some((word, rest)) = args.split_first() {
        if word == "-" {
            return (None, others);
        }
        if word == "--" {
            args = rest;
            break;
        }
        let Some(option) = word.strip_prefix('-') else { break };
        // The value behind the option, if it takes one (`None`: the next word), and whether that is loaded.
        let (mut value, mut loads) = (Some(""), false);
        if let Some(long) = option.strip_prefix('-') {
            let (name, given) = long.split_once('=').map_or((long, None), |(name, given)| (name, Some(given)));
            // Node also reads `--env_file`.
            let name = name.replace('_', "-");
            let name = name.as_str();
            loads = interpreter.loads_long.contains(&name);
            runs_file &= !interpreter.no_file_long.contains(&name);
            if loads || interpreter.values_long.contains(&name) {
                value = given;
            }
        } else {
            // Node's `-p` takes the code too, also as `-pe`.
            let option = if option == "p" && names_one_of(first, NODE) { "pe" } else { option };
            for (at, letter) in option.char_indices() {
                runs_file &= !interpreter.no_file.contains(letter);
                if interpreter.values.contains(letter) {
                    loads = interpreter.loads.contains(letter);
                    value = Some(&option[at + letter.len_utf8()..]).filter(|value| !value.is_empty());
                    break;
                }
                if interpreter.attached.contains(letter) {
                    break;
                }
            }
        }
        args = if value.is_none() { rest.get(1..).unwrap_or_default() } else { rest };
        let value = value.or(rest.first().map(String::as_str)).unwrap_or_default();
        // A name without a dot is a package (`-r dotenv/config`).
        if loads && (value.contains(['.', ':']) || !value.starts_with(|c: char| c.is_alphanumeric() || c == '@')) {
            others.extend(completed(value).map(|file| vec![file]));
            others.push(vec![value.to_owned()]);
        }
    }
    let main = (runs_file && !args.is_empty()).then_some(args);
    // Ruby completes only the names it loads.
    if let Some(command) = main.filter(|_| names_one_of(first, NODE))
        && let Some(file) = completed(&command[0])
    {
        others.push([&[file], &command[1..]].concat());
    }
    (main, others)
}

/// The script file and its arguments that `fish` runs; `None` with `-c`, `-n`/`--no-execute` or no file.
fn fish_file_command(mut args: &[String]) -> Option<&[String]> {
    while let Some((given, rest)) = next_option(args, FISH_VALUES) {
        let word = &args[0];
        if word == "--" {
            return (!rest.is_empty()).then_some(rest);
        }
        if matches!(given, Some(('c', _))) || word == "--no-execute" {
            return None;
        }
        if let Some(flags) = word.strip_prefix('-').filter(|flags| !flags.starts_with('-')) {
            let before_value = flags.split(|c| FISH_VALUES.iter().any(|(letter, _)| *letter == c)).next().unwrap_or("");
            if before_value.contains('n') {
                return None;
            }
        }
        args = rest;
    }
    (!args.is_empty()).then_some(args)
}

/// What follows the flag for a script in its own word, often nothing; `None` when `word` isn't such a flag: `-c`, also
/// behind other letters, `su`'s `--command` and `--session-command`, which may be shortened (`--comm`), or `yash`'s
/// `--cmdline`.
fn script_flag(word: &str) -> Option<&str> {
    if !word.starts_with("--") {
        return word.strip_prefix('-')?.split_once('c').map(|(_, script)| script);
    }
    let (name, script) = word.split_once('=').unwrap_or((word, ""));
    let long = (name.len() > "--".len() && "--command".starts_with(name))
        || (name.len() > "--s".len() && "--session-command".starts_with(name))
        || name == "--cmdline";
    long.then_some(script)
}

/// Whether the arguments of `program` match the rest of a denied command, `denied`; `words` are its words read so far.
/// Each of its options has to be among the arguments, at any place ([`has_option`]), and its other words are matched in
/// order ([`words_match`]), or in any order where they are targets ([`targets_match`], which also gets a denied `--`).
/// The word after a denied option may be the option's value (`npm publish --tag latest`) or not (`git push --force
/// origin`): both readings are tried and one that matches is enough.
fn arguments_match(program: &str, args: &[String], denied: &[&str], words: &[&str]) -> bool {
    let tool = TARGET_TOOLS.iter().find(|tool| names_one_of(program, tool.programs));
    let Some((want, later)) = denied.split_first() else {
        if let Some(tool) = tool {
            return targets_match(args, words, tool);
        }
        return words_match(args, words, OPTIONS.iter().find(|options| names(program, options.program)));
    };
    if !want.starts_with('-') || (tool.is_some() && *want == "--") {
        return arguments_match(program, args, later, &[words, &[*want]].concat());
    }
    if let Some((name, value)) = want.split_once('=') {
        return has_value(program, args, name, value) && arguments_match(program, args, later, words);
    }
    (has_option(program, args, want) && arguments_match(program, args, later, words))
        || later
            .split_first()
            .is_some_and(|(value, later)| !value.starts_with('-') && has_value(program, args, want, value) && arguments_match(program, args, later, words))
}

/// The arguments that can be options: those before a `--`.
fn before_dashes(args: &[String]) -> &[String] {
    args.split(|word| word == "--").next().unwrap_or_default()
}

/// Whether the option `want` is among `args`: spelled the same with one dash or two, also with a `=value`, or, for short
/// options (`-rf`), with each of its letters in some word with one dash (`-fr`, `-r -f`, `-rvf`). `find` has no such
/// groups of letters. Whether `-ofoo` is a group or `-o` with a value isn't known; it counts as a group. A long and a
/// short name of one option (`--force`, `-f`) aren't known to be the same.
fn has_option(program: &str, args: &[String], want: &str) -> bool {
    if want == "-" || want == "--" {
        return args.iter().any(|word| word == want);
    }
    let options: Vec<String> = before_dashes(args).iter().filter(|word| word.starts_with('-')).map(|word| word.replace('\\', "")).collect();
    let name = want.trim_start_matches('-');
    if options.iter().any(|word| word.trim_start_matches('-').split('=').next() == Some(name)) {
        return true;
    }
    let grouped = !want.starts_with("--") && !names(program, "find") && name.chars().all(|c| c.is_ascii_alphabetic());
    grouped && name.chars().all(|letter| options.iter().any(|word| !word.starts_with("--") && word.contains(letter)))
}

/// Whether the option `want` is among `args` with `value`: as the next word, after a `=` or, for a short option, right
/// behind it (`-nprod`).
fn has_value(program: &str, args: &[String], want: &str, value: &str) -> bool {
    let next = before_dashes(args).windows(2).any(|pair| is(&pair[1], value) && has_option(program, &pair[..1], want));
    next || before_dashes(args).iter().filter(|word| word.starts_with('-')).any(|word| {
        let joined = word.split_once('=').is_some_and(|(name, given)| is(given, value) && has_option(program, &[name.to_owned()], want));
        joined || (!want.starts_with("--") && word.strip_prefix(want).is_some_and(|given| is(given, value)))
    })
}

/// Whether `word` is `want`, also with its backslashes removed (see [`names`]).
fn is(word: &str, want: &str) -> bool {
    word == want || word.replace('\\', "") == want
}

/// Whether all of `expected` are among the targets and variables in the arguments of `tool`, at any place and in any order.
/// Words behind a `--` that ends the targets count only when `expected` has a `--` too.
fn targets_match(args: &[String], expected: &[&str], tool: &TargetTool) -> bool {
    let args = if tool.dashes_end && !expected.contains(&"--") { before_dashes(args) } else { args };
    let is_value = |at: usize| at > 0 && tool.values.contains(&args[at - 1].as_str());
    let is_target = |word: &str, want: &str| is(word, want) || (tool.projects && is_task(word, want));
    expected.iter().all(|want| args.iter().enumerate().any(|(at, word)| is_target(word, want) && !is_value(at)))
}

/// Whether the Gradle task `word` runs the task `want`. A name without a project runs the task in every project that has
/// it, so `publish` and `:lib:publish` count as each other, in the rule and on the line; `:lib:publish` and
/// `:app:publish` don't. `lib:publish` is `:lib:publish`, and `:publish` is the task of the root project only.
fn is_task(word: &str, want: &str) -> bool {
    if word.starts_with('-') {
        return false;
    }
    let name = |task: &str| task.rsplit_once(':').map_or(task, |(_, name)| name).to_owned();
    let all_projects = !word.contains(':') || !want.contains(':');
    if all_projects { name(word) == name(want) } else { word.trim_start_matches(':') == want.trim_start_matches(':') }
}

/// Whether a program's arguments start with the words `expected`, its options skipped. `known` are the options it takes
/// before the first of them.
///
/// An option that isn't listed, of any program, may or may not take the next word as its value (`gh pr -R o/r merge`,
/// `gh pr --squash merge`). Both readings are tried and one that matches is enough: in doubt the command counts as run,
/// so `tool --verbose test publish` counts as `tool publish`. `--option=value` is one word, and a next word that starts
/// with `-` is read as an option.
fn words_match(args: &[String], expected: &[&str], known: Option<&Options>) -> bool {
    let mut left = expected;
    let mut at = 0;
    while let Some((want, later)) = left.split_first() {
        let Some(word) = args.get(at) else { return false };
        at += 1;
        let first = left.len() == expected.len();
        if !word.starts_with('-') {
            if is(word, want) {
                left = later;
            } else if !(first && word.starts_with('+')) {
                // Only a toolchain (`cargo +stable publish`) may come before the first word.
                return false;
            }
            continue;
        }
        let known = known.filter(|_| first);
        if known.is_some_and(|known| known.values.contains(&word.as_str())) {
            at += 1;
        } else if word != "--"
            && !word.contains('=')
            && !known.is_some_and(|known| known.flags.contains(&word.as_str()))
            && let Some(next) = args.get(at).filter(|next| !next.starts_with('-'))
        {
            // Without a value `next` has to be the word wanted; else it is the value.
            if is(next, want) && words_match(&args[at + 1..], later, None) {
                return true;
            }
            at += 1;
        }
    }
    true
}

/// What follows a redirection operator: its target word, which isn't a word of the command.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Redirect {
    None,
    /// A file or descriptor.
    Target,
    /// The text of a here-string (`<<<`).
    HereString,
}

/// The words of the command being read.
#[derive(Default)]
struct Words {
    words: Vec<Word>,
    /// Where the word being read has a `{`, `,`, `}`, `.` or `=` without quotes, or a quote opens in it.
    marks: Vec<(usize, char)>,
    /// How many words come before each line break in an array.
    breaks: Vec<usize>,
    /// The command's input isn't that of the line: a pipe or a file.
    other_input: bool,
    /// After the `)` of a subshell: [`Shell::prints_input`] as it was before, for when a file is the subshell's input.
    before_subshell: Option<bool>,
    /// In an array, where no word is a keyword.
    in_array: bool,
    /// After a redirection, where keywords are ordinary words, but not in zsh (`>f { ls }`).
    redirected: bool,
    /// [`Shell::zsh`].
    zsh: bool,
    /// [`Shell::zsh_differs`].
    zsh_differs: bool,
    /// The `case` statements around the command, the innermost last: they stay from one command to the next.
    cases: Vec<Case>,
    /// Between `[[` and `]]`, also after a `&&` or a group in it: how many `cases` were open before.
    in_test: Option<usize>,
    /// How many `{` are open, each closed by the `}` of any word in zsh (`{ ls }`).
    blocks: usize,
    /// What the last word leaves open for a command to follow without a separator.
    follow: Follow,
    /// The words before this command since the last separator, for a shell that reads no command's start here: in bash
    /// `{ git -C x} push; }` is one command.
    joined: Vec<Word>,
}

/// Whether the next word may start a command, though no separator comes before it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Follow {
    #[default]
    None,
    /// After `for`, before its variable.
    Name,
    /// After the variable: `do` or zsh's `{` starts one (`for i do git push; done`). Also after zsh's `always`.
    Do,
    /// After the end of a statement (`]]`, `fi`, zsh's `}`): any word does (`if [[ a ]] then git push; fi`).
    Any,
    /// After `{a,b}` in place of a command, which only zsh reads as one in braces: a keyword or `{` does
    /// (`{a,b} always { git push }`). Before another word it is bash's list (`{read,-r} line`).
    Keyword,
}

/// How far a `case` is read, for the `)` after a pattern, which closes no `$(…)` or subshell.
enum Case {
    /// `case`, before the word it compares.
    Word,
    /// Before `in`.
    In,
    /// Before the `)` of a pattern; `started` after its first word. `close` ends the statement in place of a pattern:
    /// `esac`, or `}` in zsh's `case $x { a) … }`.
    Pattern { close: &'static str, started: bool },
    /// The commands after a pattern.
    Body { close: &'static str },
}

#[derive(Clone)]
struct Word {
    text: Vec<Marked>,
    /// A `{fd}` before a `<` or `>`: only bash 3.2 (macOS `/bin/bash`) and `sh` read a word there.
    descriptor: bool,
    /// How many `}` at its end close a block in zsh (`{ git push}`).
    closes: usize,
}

impl Word {
    /// `marks` are its [`Words::marks`].
    fn new(word: &str, marks: &[(usize, char)], descriptor: bool) -> Self {
        let mut marks = marks.iter().peekable();
        let mut text = Vec::new();
        for (at, c) in word.char_indices().map(|(at, c)| (at, Some(c))).chain([(word.len(), None)]) {
            while marks.next_if(|mark| **mark == (at, braces::QUOTE.0)).is_some() {
                text.push(braces::QUOTE);
            }
            text.extend(c.map(|c| (c, marks.next_if(|mark| mark.0 == at).is_some())));
        }
        Self { text, descriptor, closes: 0 }
    }

    /// The text to compare with a keyword, which has no quotes: with one it is empty.
    fn keyword(&self) -> String {
        if self.text.contains(&braces::QUOTE) { String::new() } else { braces::text(&self.text) }
    }

    /// Whether its braces make several words (`{a,b}`).
    fn is_list(&self) -> bool {
        braces::expand(&self.text, 2).is_some_and(|words| words.len() == 2)
    }

    /// How many `{` it starts with.
    fn opening(&self) -> usize {
        self.text.iter().take_while(|mark| **mark == ('{', true)).count()
    }

    /// How many `}` at its end close no `{` in it, when `opened` of those are blocks.
    fn closing(&self, opened: usize) -> usize {
        let count = |brace: char| self.text.iter().filter(|mark| **mark == (brace, true)).count();
        let last = self.text.iter().rev().take_while(|mark| **mark == ('}', true)).count();
        (count('}') + opened).saturating_sub(count('{')).min(last)
    }

    /// How many blocks [`Word::closing`] closes in zsh: one, as the other `}` belong to the word, but each in `}}`.
    fn closing_blocks(&self, opened: usize) -> usize {
        let closing = self.closing(opened);
        if closing == self.text.len() { closing } else { closing.min(1) }
    }
}

impl Words {
    fn push(&mut self, word: &str, marks: &[(usize, char)], descriptor: bool) {
        self.words.push(Word::new(word, marks, descriptor));
        if !descriptor {
            self.read_case();
            self.read_follow();
        }
    }

    /// Closes the blocks that the `}` at the end of a redirection's target closes in zsh (`{ ls >f}`); the target without
    /// them.
    fn end_target(&mut self, target: &str, marks: &[(usize, char)]) -> String {
        let mut word = Word::new(target, marks, false);
        let closes = if self.in_test.is_some() { 0 } else { word.closing_blocks(0).min(self.blocks) };
        if closes > 0 {
            self.blocks -= closes;
            self.follow = Follow::Any;
            word.text.truncate(word.text.len() - closes);
        }
        braces::text(&word.text)
    }

    /// Whether a word after the words `before` may be a keyword.
    fn is_keyword(&self, before: &[Word]) -> bool {
        let mut named = false;
        !self.in_array
            && before.iter().filter(|word| !word.descriptor).all(|word| {
                let word = braces::text(&word.text);
                // `coproc name case …`, `function name case …`.
                let after_name = std::mem::replace(&mut named, matches!(word.as_str(), "coproc" | "function"));
                after_name || named || BEFORE_KEYWORD.contains(&word.as_str())
            })
    }

    /// Sets [`Words::follow`] by the word just pushed.
    fn read_follow(&mut self) {
        let ends_test = self.ends_test();
        if let Some(cases) = self.in_test.filter(|_| ends_test) {
            self.in_test = None;
            self.cases.truncate(cases);
        }
        let closes_block = self.read_blocks();
        let Some((word, before)) = self.words.split_last() else { return };
        let text = word.keyword();
        self.follow = match (self.follow, text.as_str()) {
            // Before the loops: `for` is an ordinary word in a test (`[[ a && for == for ]]`).
            _ if ends_test => Follow::Any,
            _ if closes_block && word.opening() > 0 && word.is_list() => Follow::Keyword,
            _ if closes_block => Follow::Any,
            (Follow::Name, _) => Follow::Do,
            // zsh takes several variables (`for a b do`).
            (Follow::Do, word) if word != "in" => Follow::Do,
            (_, "[[") if self.is_keyword(before) => {
                self.in_test = Some(self.cases.len());
                Follow::None
            }
            // `{ ls } always { git push }`.
            (_, "always") if before.is_empty() => Follow::Do,
            (_, "for" | "select" | "repeat") if self.is_keyword(before) => Follow::Name,
            (_, "fi" | "done" | "esac") if self.is_keyword(before) => Follow::Any,
            _ => Follow::None,
        };
    }

    /// Whether the word just pushed is the `]]` of a test; in zsh a `}` that closes a block may touch it (`{ [[ a ]]}`).
    fn ends_test(&self) -> bool {
        let Some(word) = self.words.last().filter(|_| self.in_test.is_some()) else { return false };
        let text = word.keyword();
        text == "]]" || text == "]]}" && word.closing(0).min(self.blocks) > 0
    }

    /// Counts [`Words::blocks`] by the word just pushed; whether it closes one.
    fn read_blocks(&mut self) -> bool {
        if self.in_test.is_some() {
            return false;
        }
        let Some((word, before)) = self.words.split_last() else { return false };
        // Also in `{a,b}`, the command `a,b` in zsh.
        let opens = if self.is_keyword(before) { word.opening() } else { 0 };
        self.blocks += opens;
        let closes = word.closing(opens).min(self.blocks);
        self.blocks -= word.closing_blocks(opens).min(closes);
        if let Some(word) = self.words.last_mut() {
            word.closes = closes;
        }
        closes > 0
    }

    /// Whether `word`, not pushed yet, starts a command of its own.
    fn starts_command(&self, word: &str, marks: &[(usize, char)]) -> bool {
        let opens = marks.first() == Some(&(0, '{'));
        match self.follow {
            Follow::None | Follow::Name => false,
            Follow::Do => word == "do" && marks.is_empty() || opens,
            Follow::Keyword => marks.is_empty() && (word == "always" || RESERVED.contains(&word)) || opens,
            Follow::Any => true,
        }
    }

    /// Follows the `case` statements by the word just pushed.
    fn read_case(&mut self) {
        let Some((word, before)) = self.words.split_last() else { return };
        let text = word.keyword();
        let mut is_keyword = matches!(text.as_str(), "case" | "esac") && self.is_keyword(before);
        if is_keyword && self.redirected {
            self.zsh_differs = true;
            is_keyword = self.zsh;
        }
        match self.cases.last_mut() {
            Some(case @ Case::Word) => *case = Case::In,
            Some(case @ Case::In) => match text.as_str() {
                "in" => *case = Case::Pattern { close: "esac", started: false },
                // zsh's `{` may touch the pattern (`case $x {a) …}`).
                _ if word.opening() > 0 => {
                    *case = Case::Pattern { close: "}", started: text != "{" };
                    self.blocks += 1;
                }
                _ => _ = self.cases.pop(),
            },
            Some(Case::Pattern { close, started: false }) if text == *close => _ = self.cases.pop(),
            Some(Case::Pattern { started, .. }) => *started = true,
            Some(Case::Body { .. }) if text == "esac" && is_keyword => _ = self.cases.pop(),
            _ if text == "case" && is_keyword => self.cases.push(Case::Word),
            _ => {}
        }
    }

    /// Whether the `)` just read ends a pattern of a `case`, whose commands follow.
    fn ends_pattern(&mut self) -> bool {
        let Some(case) = self.cases.last_mut() else { return false };
        let Case::Pattern { close, .. } = *case else { return false };
        *case = Case::Body { close };
        true
    }

    /// Follows the `case` statements by the `separator` just read and the character after it.
    fn separate_case(&mut self, separator: char, next: Option<char>) {
        match self.cases.last_mut() {
            // `;;`, `;&`, `;;&` and zsh's `;|`.
            Some(case @ Case::Body { .. }) if separator == ';' && matches!(next, Some(';' | '&' | '|')) => {
                let Case::Body { close } = *case else { return };
                *case = Case::Pattern { close, started: false };
            }
            // `in` may be on the next line.
            Some(Case::In) if separator == '\n' => {}
            Some(Case::Word | Case::In) => _ = self.cases.pop(),
            _ => {}
        }
    }

    /// The words as zsh reads `{git push}` and `{ git push}`, where the braces need no space; `None` when none touches a
    /// word.
    fn in_braces(&self) -> Option<Vec<Word>> {
        let before = |word: &str| RESERVED.contains(&word) || BEFORE_KEYWORD.contains(&word);
        let start = self.words.iter().position(|word| !word.descriptor && !before(&braces::text(&word.text)))?;
        let mut words = self.words[start..].to_vec();
        let open = words[0].opening();
        if open == 0 && words.iter().all(|word| word.closes == 0) {
            return None;
        }
        words[0].text.drain(..open);
        for word in &mut words {
            let closes = if open > 0 { word.closing(0).max(word.closes) } else { word.closes };
            word.text.truncate(word.text.len().saturating_sub(closes));
        }
        words.retain(|word| !word.text.is_empty());
        Some(words)
    }
}

/// A here-document (`<<EOF`) whose body starts after the line it is on.
struct HereDocument {
    delimiter: String,
    /// A quote or backslash in the delimiter: the body is plain text, without substitutions.
    quoted: bool,
    /// `<<-`: tabs at the start of the body's lines don't count.
    tabs: bool,
}

/// The words that the braces of a line make are read up to this many: `{a,b}{a,b}{a,b}…` doubles with each group. After
/// that, only the first [`MIN_EXPANDED`] of each word.
const MAX_EXPANDED: usize = 256;
const MIN_EXPANDED: usize = 16;
/// Of a long word also only as many as have about this many characters together.
const MAX_EXPANDED_CHARS: usize = 65_536;

/// Reads a command line into its commands, each a list of words, the way a POSIX shell splits it: quotes, backslashes,
/// `;` `&` `|` and newlines, subshells, `$(…)`, backticks, `<(…)`, redirections and comments. Words keep the text of
/// variables (`$HOME`); a substitution or `${…}` leaves `$` in its word and the commands in it are listed as well. An unclosed quote
/// runs to the end of the line. The body of a here-document and the text of a here-string are kept apart; only the substitutions in it are commands.
/// A command that shells read in several ways is listed once for each: `{fd}>` is a word or not, `{a,b}` two words or
/// (in `dash`) one, the empty word of `{a,}` left out (bash) or kept (zsh), and `{git push}` a command in braces in zsh ([`Words`]).
#[derive(Default)]
struct Shell {
    chars: Vec<char>,
    at: usize,
    commands: Vec<Vec<String>>,
    /// The words of each array assignment (`name=(…)`) with its name, until [`Shell::run_arrays`]: once for each reading.
    arrays: Vec<(String, Vec<String>)>,
    /// How many array assignments each name has.
    assigned: HashMap<String, usize>,
    /// The here-documents' bodies, scripts if a shell gets them.
    bodies: Vec<String>,
    /// The here-strings' texts, scripts if a command may run them.
    here_strings: Vec<String>,
    /// Here-documents whose body starts after the next newline.
    pending: Vec<HereDocument>,
    /// What closes the innermost substitution: `)`, a backtick, or nothing outside one.
    closer: Option<char>,
    /// Inside `((…))`, where `<<` shifts.
    arithmetic: bool,
    /// Reads `case` and `esac` after a redirection as keywords, as zsh does; in bash they are ordinary words there, and
    /// the `)` after a pattern closes a `$(…)`.
    zsh: bool,
    /// Whether the text has such a `case` or `esac`.
    zsh_differs: bool,
    /// The list read next is a group in `[[ … ]]`, where `case` is an ordinary word.
    test_group: bool,
    /// How many words braces have made ([`MAX_EXPANDED`]).
    expanded: usize,
    /// The variables that leave [`READ_TEXT`] in a word instead of their name.
    inputs: HashSet<String>,
    /// Whether to gather [`Shell::inputs`], [`Shell::prints_text`] and [`Shell::prints_input`].
    follows: bool,
    /// Whether a command since the innermost substitution opened prints a word with text that a command reads.
    prints_text: bool,
    /// Whether one prints the input of that substitution.
    prints_input: bool,
    /// Whether what a pipe in that substitution carries may be such text by a way not followed: a here-document, another
    /// descriptor or a word with [`READ_TEXT`].
    may_pipe_text: bool,
    /// Inside a subshell of that substitution that reads a pipe.
    in_pipe: bool,
    /// The variables its commands read from a pipe or a file.
    piped_reads: Vec<String>,
}

/// Stands for a variable or substitution that holds text a command read: a character for private use, which no command has.
const READ_TEXT: char = '\u{f8ff}';

impl Shell {
    fn new(text: &str) -> Self {
        Self { chars: text.chars().collect(), ..Self::default() }
    }

    /// Reads `line` with the words of its arrays as commands.
    fn read(line: &str) -> Self {
        let mut shell = Self::new(line);
        shell.read_lists();
        shell.run_arrays(true);
        shell
    }

    /// [`Shell::read`] with [`READ_TEXT`] where the line expands a variable that holds text one of its commands reads, or
    /// a substitution that prints such text (`$(cat)`). Which here-document a substitution reads isn't followed.
    fn read_with_inputs(line: &str) -> Self {
        let mut inputs = HashSet::new();
        let mut passes = 0;
        loop {
            let known = inputs.len();
            let mut shell = Self { inputs, follows: true, ..Self::new(line) };
            shell.read_lists();
            // A variable may be expanded before the line that sets it (in a function).
            passes += 1;
            if shell.inputs.len() == known || passes > MAX_DEPTH {
                shell.run_arrays(true);
                return shell;
            }
            inputs = shell.inputs;
        }
    }

    /// Reads the whole text, and again with [`Shell::zsh`] where that makes a difference.
    fn read_lists(&mut self) {
        self.list(None, None);
        if !self.zsh_differs {
            return;
        }
        let mut zsh = Self { zsh: true, chars: self.chars.clone(), inputs: self.inputs.clone(), follows: self.follows, ..Self::default() };
        zsh.list(None, None);
        // Most commands are the same in both: listed twice, those of nested scripts would double with each level.
        let known: HashSet<_> = self.commands.iter().cloned().collect();
        self.commands.extend(zsh.commands.into_iter().filter(|words| !known.contains(words)));
        self.arrays.extend(zsh.arrays);
        for (name, count) in zsh.assigned {
            let assigned = self.assigned.entry(name).or_default();
            *assigned = count.max(*assigned);
        }
        self.bodies.extend(zsh.bodies);
        self.here_strings.extend(zsh.here_strings);
        self.inputs.extend(zsh.inputs);
    }

    /// The length of the variable's name that starts at `at`, if it is one of [`Shell::inputs`], with zsh's `=`, `~` and
    /// `^` before it (`$=l`, `${~l}`).
    fn input_name(&self, at: usize) -> Option<usize> {
        let options = self.chars[at..].iter().take_while(|c| ZSH_OPTIONS.contains(c)).count();
        let name: String = self.chars[at + options..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').collect();
        self.inputs.contains(&name).then_some(options + name.len())
    }

    /// Makes commands of the arrays the line may run: of `all`, or of those it names anywhere else, also in a comment or
    /// before the assignment (a function's body). Names are looked for as written (`"$args\n"`) and without quotes and
    /// backslashes (`ar"gs"`).
    fn run_arrays(&mut self, all: bool) {
        let arrays = std::mem::take(&mut self.arrays);
        if arrays.is_empty() {
            return;
        }
        let text: String = self.chars.iter().collect();
        let text = text.replace("\\\n", "");
        let unquoted = text.replace(['\'', '"', '\\'], "");
        // `${!name}` and zsh's `${(P)name}` take the name from a variable.
        let all = all || text.contains("${!") || text.contains("${(");
        let named = [&text, &unquoted].map(|text| {
            let mut named: HashMap<&str, usize> = HashMap::new();
            for name in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                *named.entry(name).or_default() += 1;
            }
            named
        });
        let runs = |name: &str| all || named.iter().any(|named| named.get(name) != self.assigned.get(name));
        self.commands.extend(arrays.into_iter().filter(|(name, _)| runs(name)).map(|(_, words)| words));
    }

    /// The name of the array that the `(` just read opens: right before it is `name=` or `name+=` without quotes, as the
    /// whole `word`, at the start of its command or after one of [`DECLARES`] (then `true`).
    fn array_name(&self, words: &Words, word: Option<&str>) -> Option<(String, bool)> {
        let word = word?;
        let name = word.strip_suffix('=')?;
        let name = name.strip_suffix('+').unwrap_or(name);
        let mut before = self.chars[..self.at - 1].iter().rev();
        let plain = word.chars().rev().all(|c| before.next() == Some(&c)) && !matches!(before.next(), Some('\\' | '\'' | '"'));
        // zsh's `argv` is `$@`, `$1` and so on.
        // In bash a letter outside ASCII is no part of a name.
        let array = name.is_ascii() && !name.contains('[') && is_variable(name) && !name.starts_with(|c: char| c.is_ascii_digit()) && name != "argv";
        if !plain || !array || self.arithmetic {
            return None;
        }
        let mut program = words.words.iter().map(|word| braces::text(&word.text)).filter(|word| !RESERVED.contains(&word.as_str()) && !word.contains('='));
        let program = program.next();
        let declared = program.as_ref().is_some_and(|program| DECLARES.contains(&program.as_str()));
        (declared || program.is_none()).then(|| (name.to_owned(), declared))
    }

    /// Whether the command ends here, after the `)` of an array.
    fn ends_command(&self) -> bool {
        let next = self.chars[self.at..].iter().find(|c| !matches!(c, ' ' | '\t' | '\r'));
        matches!(next, None | Some('\n' | ';' | '&' | '|' | ')' | '`' | '#'))
    }

    /// Adds what another reader found.
    fn include(&mut self, mut other: Self) {
        other.run_arrays(true);
        self.zsh_differs |= other.zsh_differs;
        self.commands.extend(other.commands);
        self.bodies.extend(other.bodies);
        self.here_strings.extend(other.here_strings);
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn next(&mut self) -> Option<char> {
        let next = self.peek()?;
        self.at += 1;
        Some(next)
    }

    /// The commands of a `$(…)`, `<(…)` or backticks, whose opening is read. The body of a here-document outside it
    /// doesn't start in it, nor the other way round. Returns what stands for it in its word: `$` or [`READ_TEXT`].
    fn substitution(&mut self, end: char) -> char {
        let opens = end == ')' && self.opens_arithmetic();
        let arithmetic = std::mem::replace(&mut self.arithmetic, opens);
        let closer = self.closer.replace(end);
        let pending = std::mem::take(&mut self.pending);
        let prints_text = std::mem::take(&mut self.prints_text);
        let prints_input = std::mem::take(&mut self.prints_input);
        let may_pipe_text = std::mem::take(&mut self.may_pipe_text);
        let in_pipe = std::mem::take(&mut self.in_pipe);
        let piped_reads = std::mem::take(&mut self.piped_reads);
        let start = self.commands.len();
        self.list(Some(end), None);
        let prints = self.prints_text || self.prints_input;
        let reads = std::mem::replace(&mut self.piped_reads, piped_reads);
        // What a program not known puts in the pipe counts where the substitution itself runs a script.
        let runs_script = || {
            let mut scripts = Vec::new();
            self.commands[start..].iter().for_each(|words| _ = command_runs(words, &["\0"], &mut scripts));
            !scripts.is_empty()
        };
        if !reads.is_empty() && (prints || self.may_pipe_text || runs_script()) {
            self.inputs.extend(reads);
        }
        self.may_pipe_text |= may_pipe_text || prints;
        self.in_pipe = in_pipe;
        (self.arithmetic, self.closer, self.pending) = (arithmetic, closer, pending);
        (self.prints_text, self.prints_input) = (prints_text, prints_input);
        if prints { READ_TEXT } else { '$' }
    }

    /// Whether the `(` just read starts `((…))`, not a subshell in another: the two `)` that close it are adjacent.
    fn opens_arithmetic(&self) -> bool {
        if self.peek() != Some('(') {
            return false;
        }
        let mut rest = self.chars[self.at + 1..].iter();
        let mut depth = 0;
        while let Some(c) = rest.next() {
            match c {
                '\\' => {
                    rest.next();
                }
                '\'' | '"' => while rest.next().is_some_and(|other| other != c) {},
                '(' => depth += 1,
                ')' if depth == 0 => return rest.next() == Some(&')'),
                ')' => depth -= 1,
                _ => {}
            }
        }
        false
    }

    /// The commands up to `end` (the `)` or backtick that closes a substitution or subshell), or to the end. In the
    /// parentheses of `array`, its words, where a line break separates words; with a `;`, `(` or no `)` it isn't one.
    fn list(&mut self, end: Option<char>, mut array: Option<&str>) {
        let mut words = Words { in_array: array.is_some(), zsh: self.zsh, ..Words::default() };
        let test_group = std::mem::take(&mut self.test_group);
        let mut word: Option<String> = None;
        let mut redirect = Redirect::None;
        while let Some(c) = self.next() {
            match c {
                // A `)` that closes nothing separates commands, as does the one after a `case` pattern.
                ')' | '`' if end == Some(c) || c == ')' => {
                    self.end_word(&mut words, &mut word, &mut redirect);
                    let start = self.commands.len();
                    self.end_command(&mut words);
                    if c == ')' && !test_group && words.ends_pattern() {
                        continue;
                    }
                    if end == Some(c) {
                        if let Some(name) = array {
                            if self.commands[start..].iter().flatten().any(|word| word.contains(READ_TEXT)) {
                                self.inputs.insert(name.to_owned());
                            }
                            self.arrays.extend(self.commands.drain(start..).map(|words| (name.to_owned(), words)));
                        }
                        return;
                    }
                }
                '`' => {
                    let text = self.substitution('`');
                    word.get_or_insert_default().push(text);
                }
                ' ' | '\t' | '\r' => self.end_word(&mut words, &mut word, &mut redirect),
                '&' if self.peek() == Some('>') => {}
                '\n' if array.is_some() => {
                    self.end_word(&mut words, &mut word, &mut redirect);
                    words.breaks.push(words.words.len());
                    self.here_bodies();
                }
                '\n' | ';' | '&' | '|' => {
                    array = None;
                    self.end_word(&mut words, &mut word, &mut redirect);
                    let before = self.chars[..self.at - 1].last();
                    // `|` or `|&`, not `||`; the next command may be on the next line.
                    let piped = match c {
                        '|' => before != Some(&'|') && self.peek() != Some('|'),
                        '&' => before == Some(&'|'),
                        _ => c == '\n' && words.other_input && words.words.is_empty(),
                    };
                    self.end_command(&mut words);
                    if c == ';' {
                        words.in_test = None;
                    }
                    words.other_input = piped;
                    words.separate_case(c, self.peek());
                    if c == '\n' {
                        self.here_bodies();
                    }
                }
                '(' if let Some((name, declared)) = self.array_name(&words, word.as_deref()) => {
                    *self.assigned.entry(name.clone()).or_default() += 1;
                    let start = self.arrays.len();
                    self.list(Some(')'), Some(&name));
                    // fish runs the words in `a=(git push) echo`.
                    if !declared && !self.ends_command() {
                        self.commands.extend(self.arrays.drain(start..).map(|(_, words)| words));
                    }
                }
                '(' => {
                    array = None;
                    self.end_word(&mut words, &mut word, &mut redirect);
                    let other_input = words.other_input;
                    self.end_command(&mut words);
                    let arithmetic = self.arithmetic;
                    let prints_input = self.prints_input;
                    let in_pipe = self.in_pipe;
                    self.arithmetic |= self.opens_arithmetic();
                    self.in_pipe |= other_input;
                    self.test_group = words.in_test.is_some();
                    self.list(Some(')'), None);
                    // `(a) …` in a `case`; zsh also reads `(a|b)c)` as one pattern.
                    if matches!(words.cases.last(), Some(Case::Pattern { started: false, .. })) {
                        let after = self.chars[self.at..].iter().find(|c| " \t\r\n;&|()<>".contains(**c));
                        if after != Some(&')') {
                            words.ends_pattern();
                        }
                    }
                    (self.arithmetic, self.in_pipe) = (arithmetic, in_pipe);
                    words.before_subshell = Some(prints_input);
                    if other_input {
                        // What the subshell reads is a pipe (`git tag | (head -1)`).
                        self.prints_input = prints_input;
                    }
                }
                '#' if word.is_none() => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                }
                '<' | '>' => {
                    words.redirected = true;
                    // `3<` leaves the command's input as it is.
                    let mut is_input = true;
                    if word.as_deref().is_some_and(|word| self.is_descriptor(word)) {
                        is_input = word.as_deref().is_some_and(|word| word.trim_start_matches('0').is_empty());
                        // After another redirection (`>{fd}>x`) it is that one's target.
                        if let Some(word) = word.take().filter(|word| word.starts_with('{') && redirect == Redirect::None) {
                            words.push(&word, &[], true);
                        }
                    }
                    // `a[1<<2]=3` shifts, as `((1<<2))` does.
                    let subscript = word
                        .as_deref()
                        .and_then(|word| word.split_once('['))
                        .is_some_and(|(name, index)| !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') && !index.contains(']'));
                    self.end_word(&mut words, &mut word, &mut redirect);
                    if c == '<' && self.peek() == Some('<') && self.chars.get(self.at + 1) != Some(&'<') && !self.arithmetic && !subscript {
                        self.at += 1;
                        self.here_document(&mut words);
                        words.other_input |= is_input;
                        self.may_pipe_text = true;
                        continue;
                    }
                    let mut operator = String::from(c);
                    // `>&-` closes a descriptor and ends there, but `>-` writes a file named `-`.
                    while !operator.ends_with('-')
                        && let Some(more) = self.peek().filter(|more| matches!(more, '<' | '>' | '&' | '|') || *more == '-' && operator.ends_with('&'))
                    {
                        operator.push(more);
                        self.at += 1;
                    }
                    if operator.len() == 1 && self.peek() == Some('(') {
                        self.at += 1;
                        self.substitution(')');
                        self.may_pipe_text = true;
                        word.get_or_insert_default().push('$');
                    } else {
                        if c == '<' {
                            let file = self.chars[self.at..].iter().skip_while(|c| matches!(c, ' ' | '\t')).take_while(|c| !" \t\r\n;&|<>()`".contains(**c));
                            let file: String = file.filter(|c| !matches!(c, '"' | '\'' | '\\')).collect();
                            let input = if operator == "<&" { file == "0" } else { INPUT_FILES.contains(&file.as_str()) };
                            // `$(<file)` prints the file.
                            self.prints_input |= self.follows && input && words.words.is_empty();
                            words.other_input |= is_input && !input;
                            // No plain file: a here-string, a process substitution, another descriptor or a name not known.
                            let followed = !input && !file.is_empty() && operator != "<<<" && !file.contains(['$', '*', '?', '[']) && !file.contains("/fd/");
                            self.may_pipe_text |= !input && (!followed || operator == "<&");
                            if let Some(before) = words.before_subshell.filter(|_| is_input && followed) {
                                self.prints_input = before;
                            }
                        }
                        redirect = match operator.as_str() {
                            "<<<" => Redirect::HereString,
                            // No target follows.
                            _ if operator.ends_with('-') => Redirect::None,
                            _ => Redirect::Target,
                        };
                    }
                }
                '\'' => {
                    let word = word.get_or_insert_default();
                    words.marks.push((word.len(), braces::QUOTE.0));
                    self.single_quoted(word);
                }
                '"' => {
                    let word = word.get_or_insert_default();
                    words.marks.push((word.len(), braces::QUOTE.0));
                    self.double_quoted(word);
                }
                '\\' => match self.next() {
                    // A line continuation.
                    Some('\n') => {}
                    // Kept: a Windows path (`C:\tools\git.exe`); `names` reads it both ways.
                    Some(c) if c.is_alphanumeric() => word.get_or_insert_default().extend(['\\', c]),
                    Some(c) => word.get_or_insert_default().push(c),
                    None => word.get_or_insert_default().push('\\'),
                },
                '$' => {
                    let word = word.get_or_insert_default();
                    if matches!(self.peek(), Some('\'' | '"')) {
                        words.marks.push((word.len(), braces::QUOTE.0));
                    }
                    self.dollar(word, false);
                }
                c => {
                    let word = word.get_or_insert_default();
                    if matches!(c, '{' | ',' | '}' | '.' | '=') {
                        words.marks.push((word.len(), c));
                    }
                    word.push(c);
                }
            }
        }
        self.end_word(&mut words, &mut word, &mut redirect);
        self.end_command(&mut words);
    }

    /// Whether `word`, before the `<` or `>` just read, belongs to it: a number (`2>`) or, as in bash, a variable that
    /// gets one (`{fd}>`; other shells: [`Words::literal`]). In quotes it is a word.
    fn is_descriptor(&self, word: &str) -> bool {
        let named = |name: &str| !name.starts_with(|c: char| c.is_ascii_digit()) && is_variable(name);
        let descriptor = word.chars().all(|c| c.is_ascii_digit()) || word.strip_prefix('{').and_then(|word| word.strip_suffix('}')).is_some_and(named);
        let mut before = self.chars[..self.at - 1].iter().rev();
        descriptor && word.chars().rev().all(|c| before.next() == Some(&c)) && !matches!(before.next(), Some('\\' | '\'' | '"'))
    }

    fn end_word(&mut self, words: &mut Words, word: &mut Option<String>, redirect: &mut Redirect) {
        let marks = std::mem::take(&mut words.marks);
        let Some(word) = word.take() else { return };
        match std::mem::replace(redirect, Redirect::None) {
            Redirect::None => {
                if words.starts_command(&word, &marks) {
                    let mut joined = std::mem::take(&mut words.joined);
                    joined.extend(words.words.iter().cloned());
                    self.end_command(words);
                    words.joined = joined;
                }
                words.push(&word, &marks, false);
                self.zsh_differs |= words.zsh_differs;
            }
            Redirect::Target => _ = words.end_target(&word, &marks),
            Redirect::HereString => self.here_strings.push(words.end_target(&word, &marks)),
        }
    }

    /// Lists the command `words`. An array's words are listed together and each of its lines alone: a part of it may run
    /// (`"${a[@]:1}"`), or it is none and its lines are commands (fish).
    fn end_command(&mut self, words: &mut Words) {
        let cases = std::mem::take(&mut words.cases);
        let words = std::mem::replace(words, Words { cases, in_test: words.in_test, blocks: words.blocks, zsh: words.zsh, ..Words::default() });
        if !words.joined.is_empty() {
            // No `}` at a word's end closes a block here.
            let joined = words.joined.iter().chain(&words.words).map(|word| Word { closes: 0, ..word.clone() }).collect();
            let follows = std::mem::take(&mut self.follows);
            self.end_command(&mut Words { words: joined, ..Words::default() });
            self.follows = follows;
        }
        let mut start = 0;
        for end in words.breaks.iter().copied().chain((!words.breaks.is_empty()).then_some(words.words.len())) {
            if start < end && end - start < words.words.len() {
                self.end_command(&mut Words { words: words.words[start..end].to_vec(), ..Words::default() });
            }
            start = end;
        }
        let other_input = words.other_input;
        let in_braces = words.in_braces();
        for words in std::iter::once(words.words).chain(in_braces) {
            let expanded: Vec<_> = words.iter().map(|word| self.expand(word)).collect();
            let has_descriptor = words.iter().any(|word| word.descriptor);
            let has_braces = expanded.iter().any(Option::is_some);
            let has_empty = expanded.iter().flatten().flatten().any(Option::is_none);
            let mut readings = Vec::new();
            for descriptors in [false, true].into_iter().filter(|descriptors| !descriptors || has_descriptor) {
                let words = || words.iter().zip(&expanded).filter(move |(word, _)| descriptors || !word.descriptor);
                readings.push(words().map(|(word, _)| braces::text(&word.text)).collect::<Vec<_>>());
                for empty in [false, true].into_iter().filter(|empty| if *empty { has_empty } else { has_braces }) {
                    let mut reading = Vec::new();
                    for (word, expanded) in words() {
                        match expanded {
                            Some(made) => reading.extend(made.iter().filter(|word| empty || word.is_some()).map(|word| word.clone().unwrap_or_default())),
                            None => reading.push(braces::text(&word.text)),
                        }
                    }
                    readings.push(reading);
                }
            }
            if self.follows {
                for words in &readings {
                    // `\read \l` is `read l`.
                    let plain: Vec<_> = words.iter().map(|word| word.replace('\\', "")).collect();
                    self.inputs.extend(variables_copied(&plain));
                    // `read -u 3` reads another descriptor.
                    self.may_pipe_text |= words.iter().any(|word| word.contains(READ_TEXT));
                    let descriptor = plain.iter().any(|word| word.starts_with('-') && word.contains('u'));
                    if self.closer.is_some() && !descriptor && (other_input || self.in_pipe) {
                        self.piped_reads.extend(variables_read(&plain));
                    } else {
                        self.inputs.extend(variables_read(&plain));
                    }
                    self.prints_text |= prints_text(words);
                    self.prints_input |= !other_input && prints_input(words);
                }
            }
            self.commands.extend(readings.into_iter().filter(|words| !words.is_empty()));
        }
    }

    /// The words that the braces in `word` make ([`braces::expand`]); `None` when it stays as it is.
    fn expand(&mut self, word: &Word) -> Option<Vec<Option<String>>> {
        let limit = MAX_EXPANDED.saturating_sub(self.expanded).min(MAX_EXPANDED_CHARS / word.text.len().max(1));
        let words = braces::expand(&word.text, limit.max(MIN_EXPANDED))?;
        if matches!(words.as_slice(), [Some(only)] if *only == braces::text(&word.text)) {
            return None;
        }
        self.expanded += words.len();
        Some(words)
    }

    /// The delimiter of a here-document, after its `<<`.
    fn here_document(&mut self, words: &mut Words) {
        let tabs = self.peek() == Some('-');
        self.at += usize::from(tabs);
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.at += 1;
        }
        let mut delimiter = String::new();
        let mut quoted = false;
        let mut marks = Vec::new();
        while let Some(c) = self.peek().filter(|c| !" \t\r\n;&|<>()`".contains(*c)) {
            self.at += 1;
            quoted |= matches!(c, '\'' | '"' | '\\');
            match c {
                '\'' => self.single_quoted(&mut delimiter),
                '"' => self.double_quoted(&mut delimiter),
                '\\' => delimiter.extend(self.next()),
                // `$'EOF'` and `$"EOF"` are quoted words.
                '$' if self.peek() == Some('\'') => {
                    self.at += 1;
                    quoted = true;
                    self.ansi_quoted(&mut delimiter);
                }
                '$' if self.peek() == Some('"') => {}
                c => {
                    if matches!(c, '{' | '}') {
                        marks.push((delimiter.len(), c));
                    }
                    delimiter.push(c);
                }
            }
        }
        // In bash the `}` of `{ cat <<x}` belongs to the delimiter: so it does here when a line starts with that.
        let in_zsh = words.end_target(&delimiter, &marks);
        let is_line = |line: &[char]| line.iter().collect::<String>().trim_start_matches('\t').starts_with(&delimiter);
        if in_zsh != delimiter && !self.chars[self.at..].split(|c| *c == '\n').skip(1).any(is_line) {
            delimiter = in_zsh;
        }
        if quoted || !delimiter.is_empty() {
            self.pending.push(HereDocument { delimiter, quoted, tabs });
        }
    }

    /// The bodies of the pending here-documents, which start here, each up to its delimiter's line. As in bash, a body in
    /// `$(…)` also ends at `EOF)`, and one in backticks at the closing backtick. Without its delimiter it runs to the
    /// end, in `$(…)` to a line that starts with `)`.
    fn here_bodies(&mut self) {
        for document in std::mem::take(&mut self.pending) {
            let in_parentheses = self.closer == Some(')');
            let backtick = |at: &usize| self.chars[*at] == '`' && self.chars[*at - 1] != '\\';
            let limit = (self.at..self.chars.len()).find(backtick).filter(|_| self.closer == Some('`')).unwrap_or(self.chars.len());
            let mut body = String::new();
            let mut closed = None;
            let mut ended = false;
            while self.at < limit && !ended {
                let end = (self.at..limit).find(|at| self.chars[*at] == '\n').unwrap_or(limit);
                let line: String = self.chars[self.at..end].iter().collect();
                let line = if document.tabs { line.trim_start_matches('\t') } else { &line };
                if closed.is_none() && in_parentheses && line.trim_start().starts_with(')') {
                    closed = Some((self.at, body.len()));
                }
                self.at = limit.min(end + 1);
                if let Some(rest) = line.strip_prefix(document.delimiter.as_str()) {
                    ended = rest.is_empty() || rest == "\r";
                    if !ended && in_parentheses && rest.contains(')') {
                        self.at = end - rest.chars().count();
                        ended = true;
                    }
                }
                if !ended {
                    body.push_str(line);
                    body.push('\n');
                }
            }
            if let Some((at, length)) = closed.filter(|_| !ended) {
                self.at = at;
                body.truncate(length);
            }
            if !document.quoted {
                let mut text = Self { zsh: self.zsh, ..Self::new(&body) };
                text.expansions();
                self.include(text);
            }
            self.bodies.push(body);
        }
    }

    /// The substitutions in the body of a here-document, in which quotes are text.
    fn expansions(&mut self) {
        while let Some(c) = self.next() {
            match c {
                '\\' => {
                    self.next();
                }
                '`' => {
                    self.substitution('`');
                }
                '$' => self.dollar(&mut String::new(), true),
                _ => {}
            }
        }
    }

    /// The rest of a `'…'` word.
    fn single_quoted(&mut self, word: &mut String) {
        while let Some(c) = self.next().filter(|c| *c != '\'') {
            word.push(c);
        }
    }

    /// The rest of a `$'…'` word, its escapes decoded. As in bash, `\xHH` and `\NNN` are bytes, and a NUL ends the text.
    fn ansi_quoted(&mut self, word: &mut String) {
        let mut bytes = Vec::new();
        while let Some(c) = self.next().filter(|c| *c != '\'') {
            let decoded = if c == '\\' { self.escape(&mut bytes) } else { Some(c) };
            if let Some(c) = decoded {
                bytes.extend(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
        let text = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
        word.push_str(&String::from_utf8_lossy(text));
    }

    /// The character of the escape in `$'…'` whose `\` is read; one given as a byte goes to `bytes`.
    fn escape(&mut self, bytes: &mut Vec<u8>) -> Option<char> {
        let c = self.next()?;
        let byte = match c {
            '0'..='7' => {
                self.at -= 1;
                self.number(8, 3)
            }
            'x' if self.peek() == Some('{') => {
                self.at += 1;
                let number = self.number(16, usize::MAX);
                self.at += usize::from(self.peek() == Some('}'));
                number
            }
            'x' => self.number(16, 2),
            'u' | 'U' => {
                let number = self.number(16, if c == 'u' { 4 } else { 8 });
                return Some(number.map_or(c, |number| char::from_u32(number).unwrap_or(char::REPLACEMENT_CHARACTER)));
            }
            // The closing quote is no part of `\c`, and a `\` after it still escapes the next character.
            'c' if self.peek() != Some('\'') => {
                self.at += usize::from(self.peek() == Some('\\'));
                return self.next().map(|c| if c.is_ascii() { char::from(c as u8 & 0x1f) } else { c });
            }
            _ => None,
        };
        if let Some(byte) = byte {
            // The low byte: `\547` is `\147`.
            bytes.push(byte.to_le_bytes()[0]);
            return None;
        }
        Some(match c {
            'a' => '\x07',
            'b' => '\x08',
            'e' | 'E' => '\x1b',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\x0b',
            c => c,
        })
    }

    /// A number of up to `length` digits; `None` without one.
    fn number(&mut self, radix: u32, length: usize) -> Option<u32> {
        number(&self.chars, &mut self.at, radix, length)
    }

    /// The rest of a `"…"` word: only `\` before `$`, a backtick, `"`, `\` or a newline escapes, and substitutions run.
    fn double_quoted(&mut self, word: &mut String) {
        while let Some(c) = self.next() {
            match c {
                '"' => return,
                '\\' => match self.next() {
                    Some('\n') => {}
                    Some(c) if matches!(c, '$' | '`' | '"' | '\\') => word.push(c),
                    Some(c) => word.extend(['\\', c]),
                    None => word.push('\\'),
                },
                '`' => {
                    let text = self.substitution('`');
                    word.push(text);
                }
                '$' => self.dollar(word, true),
                c => word.push(c),
            }
        }
    }

    /// What follows a `$`: `$(…)`, `$'…'`, `$"…"`, `${…}` or a variable's name, which stays in the word as text.
    /// `quoted`: the `$` is inside double quotes or a here-document, where a quote after it is no part of it (`"a$"`).
    fn dollar(&mut self, word: &mut String, quoted: bool) {
        match self.peek() {
            Some('(') => {
                self.at += 1;
                let text = self.substitution(')');
                word.push(text);
            }
            Some('\'') if !quoted => {
                self.at += 1;
                self.ansi_quoted(word);
            }
            Some('"') if !quoted => {
                self.at += 1;
                self.double_quoted(word);
            }
            Some('{') => {
                self.at += 1;
                let flags = ZshFlags::of(&self.chars[self.at..]);
                let input = !flags.quote && self.input_name(self.at + flags.length).is_some();
                let text = self.braced(quoted);
                word.push(if input || puts_in_read_text(&text, &self.inputs) { READ_TEXT } else { '$' });
            }
            _ => match self.input_name(self.at) {
                Some(length) => {
                    self.at += length;
                    word.push(READ_TEXT);
                }
                None => word.push('$'),
            },
        }
    }

    /// The rest of a `${…}` up to the `}` that closes it. Substitutions in it run (`${x:-$(…)}`, `${x/a/$(…)}`), so
    /// their commands are listed; single quotes quote only when the `${…}` isn't inside double quotes, as in bash.
    /// Returns its text for [`puts_in_read_text`]: of what is quoted, escaped or expanded, only the
    /// character that starts it and whether it has [`READ_TEXT`].
    fn braced(&mut self, quoted: bool) -> String {
        let mut text = String::new();
        while let Some(c) = self.next() {
            let mut inner = String::new();
            match c {
                '}' => break,
                '\\' => {
                    // A backslash before a newline joins the lines.
                    if self.next() == Some('\n') {
                        continue;
                    }
                }
                '\'' if !quoted => while self.next().is_some_and(|c| c != '\'') {},
                '"' => self.double_quoted(&mut inner),
                '`' => {
                    let text = self.substitution('`');
                    inner.push(text);
                }
                '$' => self.dollar(&mut inner, quoted),
                _ => {}
            }
            text.push(c);
            if inner.contains(READ_TEXT) {
                text.push(READ_TEXT);
            }
        }
        text
    }
}

/// Before a name or after the flags of a `${…}`, these turn on an option of zsh for that expansion.
const ZSH_OPTIONS: [char; 3] = ['=', '~', '^'];

/// zsh's flags at the start of a `${…}`: `(U)` in `${(U)x}`.
#[derive(Default)]
struct ZshFlags {
    /// With the parentheses; 0 without flags.
    length: usize,
    /// `q`, which quotes the value for a shell, without the `Q` that undoes it.
    quote: bool,
    /// `p`, which expands a variable in the flags' arguments (`${(pj:$x:)a}`).
    expand: bool,
}

impl ZshFlags {
    /// `text`: what follows the `${`.
    fn of(text: &[char]) -> Self {
        if text.first() != Some(&'(') {
            return Self::default();
        }
        let text = &text[..text.iter().position(|c| *c == '}').unwrap_or(text.len())];
        let mut letters = Vec::new();
        let mut at = 1;
        while let Some(&letter) = text.get(at) {
            at += 1;
            if letter == ')' {
                return Self { length: at, quote: letters.contains(&'q') && !letters.contains(&'Q'), expand: letters.contains(&'p') };
            }
            letters.push(letter);
            // An argument stands between two of any character or in brackets, and may hold a `)`: `(j:):)`, `(l:9::):)`.
            let arguments = match letter {
                'g' | 'j' | 's' | 'I' | 'Z' | '_' => 1,
                'l' | 'r' => 3,
                _ => 0,
            };
            let Some(&open) = text.get(at) else { break };
            let close = match open {
                '(' => ')',
                '[' => ']',
                '{' => '}',
                '<' => '>',
                other => other,
            };
            for _ in 0..arguments {
                if text.get(at) != Some(&open) {
                    break;
                }
                match text[at + 1..].iter().position(|c| *c == close) {
                    Some(length) => at += length + 2,
                    // [`Shell::braced`] leaves one quote of `(j" ")`.
                    None => return Self { length: text.iter().position(|c| *c == ')').map_or(0, |at| at + 1), ..Self::default() },
                }
            }
        }
        Self::default()
    }
}

/// Whether a `${…}` with this text, from [`Shell::braced`], may expand to the [`READ_TEXT`] in it: in the word of
/// `${x:-…}`, `${x:=…}` and `${x:+…}`, the replacement of `${x/a/…}` and zsh's `${${…}}`, not in a pattern (`${x#…}`) or an index.
/// Or to one of `inputs`, which zsh's `${x:^l}` and `${x:^^l}` name without a `$`.
fn puts_in_read_text(text: &str, inputs: &HashSet<String>) -> bool {
    let text = text.strip_prefix('!').unwrap_or(text);
    let flags = ZshFlags::of(&text.chars().collect::<Vec<_>>());
    let (arguments, text) = text.split_at(text.char_indices().nth(flags.length).map_or(text.len(), |(at, _)| at));
    if flags.expand && arguments.contains(READ_TEXT) {
        return true;
    }
    let text = text.trim_start_matches(ZSH_OPTIONS);
    // `${+x}` is 0 or 1, but zsh ignores the `+` before an operator (`${+x:^l}`).
    let text = text.strip_prefix('+').unwrap_or(text);
    let name = text.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(text.len());
    // `${@:-…}`; `$` is also zsh's `${${x}:-…}`, and quotes are its `${"$(…)":-…}` and `${'':-…}`.
    let after = if name == 0 { text.strip_prefix(['@', '*', '?', '#', '!', '-', '$']).unwrap_or(text) } else { &text[name..] };
    let mut after = after.trim_start_matches(['"', '\'']);
    // zsh's `${${x}}` and `${"${x}"}`.
    if name == 0 && !flags.quote && after.starts_with(READ_TEXT) {
        return true;
    }
    // zsh takes several indexes: `${x[1][1]:-…}`.
    while let Some(rest) = after.strip_prefix('[').and_then(after_index) {
        after = rest;
    }
    if let Some(name) = after.strip_prefix(":^") {
        return !flags.quote && inputs.contains(name.strip_prefix('^').unwrap_or(name));
    }
    // zsh's `${x:/a/…}` and `${x::=…}`.
    let word = if let Some(pattern) = after.strip_prefix('/').or_else(|| after.strip_prefix(":/")) {
        pattern.strip_prefix('/').unwrap_or(pattern).split_once('/').map(|(_, replacement)| replacement)
    } else {
        after.strip_prefix("::=").or_else(|| after.strip_prefix(':').unwrap_or(after).strip_prefix(['-', '=', '+']))
    };
    word.is_some_and(|word| word.contains(READ_TEXT))
}

/// What follows the `]` that closes an index, which may hold another (`${x[$i[1]]}`); without such a `]`, the first one.
fn after_index(index: &str) -> Option<&str> {
    let mut open = 1;
    let close = index.find(|c| {
        open += i32::from(c == '[') - i32::from(c == ']');
        open == 0
    });
    close.or_else(|| index.find(']')).map(|at| &index[at + 1..])
}

/// Whether an Antigravity `run_command` request asks to escape its terminal sandbox (`rawInput.BypassSandbox: true`).
pub fn bypasses_sandbox(request: &Value) -> bool {
    request.pointer("/toolCall/rawInput/BypassSandbox").and_then(Value::as_bool) == Some(true)
}

/// Whether a request is to run a command. codex-acp gives the approval of an MCP tool the kind `execute` too, and marks
/// it in the request's `_meta`.
fn asks_for_a_command(request: &Value) -> bool {
    request.pointer("/toolCall/kind").and_then(Value::as_str) == Some("execute")
        && request.pointer("/_meta/is_mcp_tool_approval").and_then(Value::as_bool) != Some(true)
}

/// Gives the rules the command of an agent that sends it only as the request's title ([`crate::AgentSpec`]'s
/// `title_is_command`). A `rawInput` the agent did send stays.
pub fn read_command_from_title(request: &mut Value) {
    let Some(call) = request.get_mut("toolCall").and_then(Value::as_object_mut) else { return };
    if call.get("kind").and_then(Value::as_str) == Some("execute")
        && call.get("rawInput").is_none_or(Value::is_null)
        && let Some(title) = call.get("title").cloned()
    {
        call.insert("rawInput".into(), serde_json::json!({ "command": title }));
    }
}

/// The shell command of an execute request (`rawInput.command`, `rawInput.CommandLine`), or stdin sent to a running
/// Antigravity task (`manage_task` `Action: "send_input"` with `Input`).
enum Command {
    Line(String),
    Args(Vec<String>),
}

fn command(call: &Value) -> Option<Command> {
    if let Some(value) = call.pointer("/rawInput/command").or_else(|| call.pointer("/rawInput/CommandLine")) {
        return match value {
            Value::String(line) if !line.trim().is_empty() => Some(Command::Line(line.clone())),
            Value::Array(args) => {
                let args: Vec<String> = args.iter().filter_map(Value::as_str).map(str::to_string).collect();
                (!args.is_empty()).then_some(Command::Args(args))
            }
            _ => None,
        };
    }
    if call.pointer("/rawInput/Action").and_then(Value::as_str) == Some("send_input")
        && let Some(input) = call.pointer("/rawInput/Input").and_then(Value::as_str)
    {
        return Some(Command::Line(input.to_string()));
    }
    None
}

/// The Python script of an Antigravity `run_workflow` request (`rawInput.Script`, or the file at `rawInput.ScriptPath`).
fn workflow_script(call: &Value, cwd: &Path) -> Option<String> {
    if let Some(script) = call.pointer("/rawInput/Script").and_then(Value::as_str) {
        return Some(script.to_string());
    }
    if let Some(path) = call.pointer("/rawInput/ScriptPath").and_then(Value::as_str) {
        return std::fs::read_to_string(without_parents(&cwd.join(path))).ok();
    }
    None
}

/// Whether a workflow script runs `denied`: directly as shell lines, inside any Python string (such as
/// `call_tool("run_command", {"CommandLine": "git push"})` or `os.system("…")`), or as the items of a Python list or
/// tuple or the arguments of a call (such as `subprocess.run(["git", "push", branch])`).
fn script_runs(script: &str, denied: &str) -> bool {
    let denied = denied_words(denied);
    // The script may join its strings to one line, so an array in one may run in another.
    if line_runs(script, &denied, true) {
        return true;
    }
    let (strings, commands) = python_strings_and_commands(script);
    strings.iter().any(|text| line_runs(text, &denied, true)) || commands.iter().any(|words| words_run(words, &denied))
}

/// Stands for what a Python expression gives only when it runs. No denied word holds it, so `git <unknown> push` isn't
/// `git push`, and `git -C <unknown> push` is.
const UNKNOWN: char = '\u{fffd}';

/// An open bracket of a Python script, or the script itself, with the item being read.
#[derive(Default)]
struct Bracket {
    /// `(`, `[` or `{`; `None` for the script itself.
    open: Option<char>,
    /// The function a `(` calls, without its module.
    callee: String,
    /// The items before this one, without keyword arguments.
    words: Vec<String>,
    /// The item's strings joined, with [`UNKNOWN`] for anything else in it.
    text: String,
    /// How many strings and unknown parts `text` is made of.
    parts: usize,
    /// Whether the item is the value of a keyword argument.
    keyword: bool,
}

impl Bracket {
    fn string(&mut self, text: &str) {
        self.text.push_str(text);
        self.parts += 1;
    }

    fn unknown(&mut self) {
        if !self.text.ends_with(UNKNOWN) {
            self.text.push(UNKNOWN);
        }
        self.parts += 1;
    }

    /// Ends the item. A text of several parts (`"git -C " + repo + " push"`) is added to `strings`.
    fn end_item(&mut self, strings: &mut Vec<String>) {
        let text = std::mem::take(&mut self.text);
        let parts = std::mem::take(&mut self.parts);
        if parts > 1 {
            strings.push(text.clone());
        }
        if !std::mem::take(&mut self.keyword) && parts > 0 {
            self.words.push(text);
        }
    }

    /// The command the items may be: a list, a tuple or a call's arguments. Before the program a call may take other
    /// values (`os.spawnlp(os.P_WAIT, "git", …)`), and `os.execl…` and `os.spawnl…` take the program's own name after it.
    fn command(mut self) -> Vec<String> {
        if self.open == Some('{') {
            return Vec::new();
        }
        if !self.callee.is_empty() {
            let program = self.words.iter().position(|word| !word.chars().eq([UNKNOWN])).unwrap_or(self.words.len());
            self.words.drain(..program);
        }
        if ["execl", "spawnl"].iter().any(|name| self.callee.starts_with(name)) && self.words.len() > 1 {
            self.words.remove(1);
        }
        self.words
    }
}

/// The strings of a Python script, each alone and as joined with its neighbours, and the commands its brackets may hold.
fn python_strings_and_commands(script: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let chars: Vec<char> = script.chars().collect();
    let mut at = 0;
    let mut strings = Vec::new();
    let mut commands = Vec::new();
    let mut outer: Vec<Bracket> = Vec::new();
    let mut inner = Bracket::default();
    // The name right before `at`.
    let mut name = String::new();
    while let Some(&c) = chars.get(at) {
        let callee = std::mem::take(&mut name);
        match c {
            '#' => {
                while at < chars.len() && chars[at] != '\n' {
                    at += 1;
                }
                continue;
            }
            '\'' | '"' => {
                let text = python_string(&chars, &mut at);
                inner.string(&text);
                strings.push(text);
                continue;
            }
            c if c.is_alphanumeric() || c == '_' => {
                let end = chars[at..].iter().position(|c| !c.is_alphanumeric() && *c != '_').map_or(chars.len(), |length| at + length);
                name = chars[at..end].iter().collect();
                at = end;
                // `r"…"`, `f"…"` and `rb"…"` are strings.
                let prefix = name.len() <= 2 && matches!(chars.get(at), Some('\'' | '"'));
                if !prefix {
                    inner.unknown();
                }
                continue;
            }
            '(' | '[' | '{' => {
                inner.unknown();
                let callee = if c == '(' { callee } else { String::new() };
                outer.push(std::mem::replace(&mut inner, Bracket { open: Some(c), callee, ..Bracket::default() }));
            }
            ')' | ']' | '}' => {
                inner.end_item(&mut strings);
                if let Some(around) = outer.pop() {
                    commands.push(std::mem::replace(&mut inner, around).command());
                }
            }
            ',' => inner.end_item(&mut strings),
            '\n' | ';' if inner.open.is_none() => inner.end_item(&mut strings),
            ':' if matches!(inner.open, None | Some('{')) => inner.end_item(&mut strings),
            // `name = value`, not a comparison.
            '=' if chars.get(at + 1) != Some(&'=') && !matches!(at.checked_sub(1).map(|before| chars[before]), Some('=' | '!' | '<' | '>')) => {
                inner.text.clear();
                inner.parts = 0;
                inner.keyword = true;
            }
            // A backslash outside a string continues the line.
            '\\' => at += usize::from(chars.get(at + 1) == Some(&'\r')) + 1,
            '+' => {}
            c if c.is_whitespace() => name = callee,
            _ => inner.unknown(),
        }
        at += 1;
    }
    inner.end_item(&mut strings);
    (strings, commands)
}

/// The number of up to `length` digits at `at`, which moves behind it; `None` without one.
fn number(chars: &[char], at: &mut usize, radix: u32, length: usize) -> Option<u32> {
    let mut number = None;
    for _ in 0..length {
        let Some(digit) = chars.get(*at).and_then(|c| c.to_digit(radix)) else { break };
        *at += 1;
        number = Some(number.unwrap_or(0u32).wrapping_mul(radix).wrapping_add(digit));
    }
    number
}

/// The text of the Python string that starts at the quote at `at`, which moves behind it.
fn python_string(chars: &[char], at: &mut usize) -> String {
    let prefix: String = chars[..*at].iter().rev().take_while(|c| c.is_alphanumeric() || **c == '_').map(char::to_ascii_lowercase).collect();
    let raw = matches!(prefix.as_str(), "r" | "br" | "rb" | "fr" | "rf" | "tr" | "rt");
    let bytes = matches!(prefix.as_str(), "b" | "br" | "rb");
    let quote = chars[*at];
    let end: &[char] = if chars[*at..].starts_with(&[quote; 3]) { &[quote; 3] } else { &[quote] };
    *at += end.len();
    let mut text = String::new();
    while *at < chars.len() {
        if chars[*at..].starts_with(end) {
            *at += end.len();
            break;
        }
        let c = chars[*at];
        *at += 1;
        if c != '\\' || *at == chars.len() {
            text.push(c);
        } else if raw {
            // The backslash stays, and a quote after it doesn't end the string.
            text.extend([c, chars[*at]]);
            *at += 1;
        } else {
            python_escape(chars, at, bytes, &mut text);
        }
    }
    text
}

/// Adds the character of the escape in a Python string whose `\` is read, and moves `at` behind it. An escape Python
/// doesn't know keeps its `\`, as do a broken one and `\N{name}`, which isn't looked up.
fn python_escape(chars: &[char], at: &mut usize, bytes: bool, text: &mut String) {
    let c = chars[*at];
    let code = if c.is_digit(8) {
        // Of three digits a byte keeps the low eight bits.
        number(chars, at, 8, 3).map(|code| if bytes { code & 0xff } else { code })
    } else {
        *at += 1;
        match c {
            'x' => number(chars, at, 16, 2),
            'u' if !bytes => number(chars, at, 16, 4),
            'U' if !bytes => number(chars, at, 16, 8),
            _ => None,
        }
    };
    if let Some(code) = code {
        text.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
        return;
    }
    match c {
        'a' => text.push('\x07'),
        'b' => text.push('\x08'),
        'f' => text.push('\x0c'),
        'n' => text.push('\n'),
        'r' => text.push('\r'),
        't' => text.push('\t'),
        'v' => text.push('\x0b'),
        '\\' | '\'' | '"' => text.push(c),
        // The string continues on the next line.
        '\n' => {}
        '\r' if chars.get(*at) == Some(&'\n') => *at += 1,
        other => text.extend(['\\', other]),
    }
}

/// The agent's own tool name (`_meta.<agent>.toolName`, as the Claude adapter sends it, or top-level `name` as
/// Antigravity sends it), else the title.
fn tool_name(call: &Value) -> Option<String> {
    let from_meta = call.get("_meta").and_then(Value::as_object).and_then(|meta| meta.values().find_map(|agent| agent.get("toolName")?.as_str()));
    from_meta.or_else(|| call.get("name")?.as_str()).or_else(|| call.get("title")?.as_str()).map(str::to_string)
}

/// The kind of a request that changes files. The Claude adapter gives its `NotebookEdit` the kind `other`.
fn write_kind(call: &Value) -> Option<&str> {
    let kind = call.get("kind").and_then(Value::as_str).filter(|kind| matches!(*kind, "edit" | "delete" | "move"));
    kind.or_else(|| (tool_name(call)? == "NotebookEdit").then_some("edit"))
}

/// The paths a request touches: its locations, its diffs and the usual path fields of its input.
fn paths(call: &Value) -> Vec<PathBuf> {
    let listed = ["locations", "content"].into_iter().filter_map(|key| call.get(key)?.as_array()).flatten().filter_map(|item| item.get("path")?.as_str());
    let input = ["file_path", "path", "Path", "TargetFile", "notebook_path", "fileName", "destination"]
        .into_iter()
        .filter_map(|key| call.get("rawInput")?.get(key)?.as_str());
    listed.chain(input).filter(|path| !path.is_empty()).map(PathBuf::from).collect()
}

/// The folders a Codex request would make writable in its sandbox: `request_permissions` (`rawInput.permissions`) or a
/// command that asks for more (`rawInput.additionalPermissions`), as `fileSystem.write` or `fileSystem.entries`. `Err`
/// is an entry that isn't a plain path: a glob pattern, a special scope or an unknown form.
fn writable_folders(call: &Value) -> Result<Vec<PathBuf>, String> {
    let mut folders = Vec::new();
    for key in ["permissions", "additionalPermissions"] {
        let Some(files) = call.get("rawInput").and_then(|input| input.get(key)?.get("fileSystem")) else { continue };
        let list = |key: &str| files.get(key).and_then(Value::as_array).into_iter().flatten();
        let entries = list("entries")
            .filter(|entry| !matches!(entry.get("access").and_then(Value::as_str), Some("read" | "none" | "deny")))
            .map(|entry| entry.get("path").unwrap_or(entry));
        for path in list("write").chain(entries) {
            folders.push(path.as_str().or_else(|| path.get("path")?.as_str()).ok_or_else(|| path.to_string())?.into());
        }
    }
    Ok(folders)
}

/// `path` with `.` and `..` removed from the text, whatever its symlinks point to.
fn without_parents(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                plain.pop();
            }
            Component::CurDir => {}
            other => plain.push(other),
        }
    }
    plain
}

/// A path that goes through more symlinks than this is a loop, as on Linux.
const MAX_LINKS: usize = 40;

/// Where the system writes for `path`, relative to `cwd`: each symlink is followed when the path reaches it, also one
/// whose target doesn't exist, and `..` is the parent of what was reached. `None` for a symlink loop.
fn resolve(cwd: &Path, path: &Path) -> Option<PathBuf> {
    // The components still to walk, the next one last.
    let mut rest = Vec::new();
    let walk = |rest: &mut Vec<OsString>, path: &Path| rest.extend(path.components().rev().map(|part| part.as_os_str().to_os_string()));
    walk(&mut rest, path);
    walk(&mut rest, cwd);
    let mut reached = PathBuf::new();
    let mut links = 0;
    while let Some(part) = rest.pop() {
        if part == ".." {
            reached.pop();
        } else if part != "." {
            reached.push(part);
            if let Ok(target) = reached.read_link() {
                links += 1;
                if links > MAX_LINKS {
                    return None;
                }
                reached.pop();
                walk(&mut rest, &target);
            }
        }
    }
    // No links are left; the part that exists gets the spelling on disk (upper and lower case, Windows short names).
    let spelled = reached.ancestors().find_map(|existing| {
        let missing = reached.strip_prefix(existing).ok()?;
        let mut spelled = existing.canonicalize().ok()?;
        spelled.extend(missing);
        Some(spelled)
    });
    Some(spelled.unwrap_or(reached))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules() -> Rules {
        Rules { deny_commands: vec!["git push".into()], allow_tools: vec!["mcp__lotar__*".into()], deny_tools: vec!["WebFetch".into()], confine_writes: true }
    }

    fn bash(command: &str) -> Value {
        json!({"toolCall": {"kind": "execute", "title": command, "rawInput": {"command": command}}})
    }

    #[test]
    fn denied_commands_match_any_command_of_a_line() {
        let roots = [PathBuf::from("/work/repo")];
        for line in ["git push", "git push origin main", "cd x && git push", "FOO=1 git push -f", "make; git   push"] {
            assert_eq!(rules().decide(&bash(line), &roots).map(|(allow, _)| allow), Some(false), "{line}");
        }
        for line in [
            "git -C . push",
            "git -c credential.helper= push origin",
            "git --git-dir=.git --work-tree . push",
            "/usr/bin/git push",
            "env GIT_TRACE=1 git push",
            "sudo -u me git push",
            "sh -c 'git push origin main'",
            "bash -lc \"cd x && git -C y push\"",
            "echo $(git push)",
        ] {
            assert_eq!(rules().decide(&bash(line), &roots).map(|(allow, _)| allow), Some(false), "{line}");
        }
        for line in ["git pushd", "echo git push", "git status", "git -C push status", "git log --grep push"] {
            assert_eq!(rules().decide(&bash(line), &roots), None, "{line}");
        }
        let args = json!({"toolCall": {"kind": "execute", "rawInput": {"command": ["git", "push"]}}});
        assert_eq!(rules().decide(&args, &roots).map(|(allow, _)| allow), Some(false));
    }

    #[test]
    fn denied_commands_are_read_as_the_shell_reads_them() {
        let roots = [PathBuf::from("/work/repo")];
        for line in [
            r#"git -C "/tmp/my repo" push"#,
            "git -C '/tmp/my repo' push origin main",
            r"git -C /tmp/my\ repo push",
            r#"git -c "user.name=A B" push"#,
            r#"git --git-dir "/tmp/my repo/.git" --work-tree="/tmp/my repo" push"#,
            r#""git" "push""#,
            "g'i't pu\"s\"h",
            r"\git push",
            r"g\it pu\sh",
            "git \\\n  push",
            r#""/opt/my tools/git" push"#,
            r"C:\tools\git.exe push",
            r#"GIT_DIR="/tmp/my repo/.git" git push"#,
            r#"echo "a ; b" && git push"#,
            "echo 'it''s' | git push",
            r#"echo "$(git -C "/tmp/my repo" push)""#,
            r#"echo "`git push`""#,
            r#"bash -c "git -C \"/tmp/my repo\" push""#,
            "sh -c 'cd \"/tmp/my repo\" && git push'",
            "bash --noprofile -e -c 'git push'",
            r#"eval "git push""#,
            "bash <<< 'git push'",
            "(cd x; git push)",
            "{ git push; }",
            "if true; then git push; fi",
            "! git push",
            "git push 2>&1 | tee log",
            "git 2>&1 push",
            "git >'/tmp/my log' push",
            "&>/dev/null git push",
            "git -C x push&",
            "nice -n 10 git push",
            "timeout 30 git push",
            "env -u GIT_DIR git push",
            "sudo -u 'some one' git push",
            "cat <(git push)",
            "true # no\ngit push",
            "git $'push'",
        ] {
            assert_eq!(rules().decide(&bash(line), &roots).map(|(allow, _)| allow), Some(false), "{line}");
        }
        for line in [
            r#"git commit -m "then git push""#,
            "git commit -m 'a; git push'",
            r#"echo "git push""#,
            r"echo a \; git push",
            "git status # git push",
            r#"git -C "/tmp/push it" status"#,
            "git log > push",
            r#"grep "sh -c 'git push'" notes.md"#,
            "git stash push",
            r#"git commit -m "unterminated"#,
        ] {
            assert_eq!(rules().decide(&bash(line), &roots), None, "{line}");
        }
        let args = json!({"toolCall": {"kind": "execute", "rawInput": {"command": ["git", "-C", "/tmp/my repo", "push"]}}});
        assert_eq!(rules().decide(&args, &roots).map(|(allow, _)| allow), Some(false));
        let args = json!({"toolCall": {"kind": "execute", "rawInput": {"command": ["bash", "-lc", "git -C '/tmp/my repo' push"]}}});
        assert_eq!(rules().decide(&args, &roots).map(|(allow, _)| allow), Some(false));
        let args = json!({"toolCall": {"kind": "execute", "rawInput": {"command": ["git", "commit", "-m", "git push"]}}});
        assert_eq!(rules().decide(&args, &roots), None);
    }

    #[test]
    fn here_documents_end_at_their_delimiter() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "git commit -m \"$(cat <<'EOF'\nDon't crash\nEOF\n)\" && git push",
            "git commit -m \"$(cat <<'EOF'\nDon't crash (:\nEOF\n)\" && git push",
            "cat > notes.md <<'EOF'\nIt's done\nEOF\ngit push",
            "cat > notes.md <<EOF\nIt's done\nEOF\ngit push",
            "cat > notes.md <<\"EOF\"\nIt's done\nEOF\ngit push",
            "cat > notes.md <<\\EOF\nIt's done\nEOF\ngit push",
            "cat > notes.md << 'END OF'\nIt's\nEND\nEND OF\ngit push",
            "cat > notes.md <<'EOF'\n5\" disk\nEOF\ngit push",
            "cat > notes.md <<EOF\ncosts 5$\" or 5$'\nEOF\ngit push",
            "cat <<-EOF\n\tIt's done\n\tEOF\ngit push",
            "cat <<'A' <<B\nIt's\nA\n5\" disk\nB\ngit push",
            "cat <<'EOF'\r\nIt's done\r\nEOF\r\ngit push",
            "(cat <<EOF)\nIt's done\nEOF\ngit push",
            "cat <<EOF | (\nIt's done\nEOF\ncat; git push)",
            "cat <<EOF \"$(\necho x)\"\nIt's done\nEOF\ngit push",
            // The rest of the delimiter's line is read before the body.
            "cat <<'EOF' > n && git push\nIt's done\nEOF",
            // bash ends these bodies with the substitution.
            "echo \"$(cat <<'EOF'\nIt's done\nEOF)\" && git push",
            "echo \"$(cat <<'EOF'\nIt's done\n)\" && git push",
            "echo `cat <<'EOF'\nIt's done\n` && git push",
            "echo \"$(cat <<EOF)\"\ngit push\nEOF",
            // A shell gets the body.
            "bash <<'EOF'\ngit push\nEOF",
            "sudo bash -s <<'EOF'\necho \"it's\"\ngit push\nEOF",
            "cat <<'EOF' | sh\ngit push\nEOF",
            "bash -c \"$(cat <<'EOF'\ngit push\nEOF\n)\"",
            "eval \"$(cat <<'EOF'\ngit push\nEOF\n)\"",
            "source /dev/stdin <<'EOF'\ngit push\nEOF",
            // `su`, and `sudo` or `doas` with an option for a shell, start one without naming it.
            "sudo -s <<'EOF'\ngit push\nEOF",
            "sudo -nu me -s <<'EOF'\ngit push\nEOF",
            "sudo -Ei <<'EOF'\ngit push\nEOF",
            "sudo --shell <<'EOF'\ngit push\nEOF",
            "sudo --login -u me <<'EOF'\ngit push\nEOF",
            "doas -s <<'EOF'\ngit push\nEOF",
            "su - me <<'EOF'\ngit push\nEOF",
            "sudo su <<'EOF'\ngit push\nEOF",
            "cat <<'EOF' | sudo -s\ngit push\nEOF",
            "docker exec -i box sudo -s <<'EOF'\ngit push\nEOF",
            "su - me -c 'git push'",
            // `ssh` without a command starts one on the other machine, and its command may.
            "ssh host <<'EOF'\ngit push\nEOF",
            "ssh -T -p 22 me@host -v <<'EOF'\ngit push\nEOF",
            "cat <<'EOF' | sudo ssh host\ngit push\nEOF",
            "ssh host 'cd x && bash -s' <<'EOF'\ngit push\nEOF",
            "ssh host 'sudo -s' <<'EOF'\ngit push\nEOF",
            "ssh a 'ssh b' <<'EOF'\ngit push\nEOF",
            "ssh host <<<'git push'",
            "bash <<'A'\ncat <<'B' | sh\ngit push\nB\nA",
            // Substitutions run in the body of an unquoted one.
            "cat <<EOF\nIt's $(git push)\nEOF",
            "cat <<EOF\nIt's `git push`\nEOF",
            "cat <<EOF\n${x:-$(git push)}\nEOF",
            // Without the delimiter.
            "git push; cat <<EOF\nIt's done",
            "git push <<EOF",
            // Not here-documents.
            "bash <<<'git push'",
            "cat <<<EOF\ngit push",
            "echo $((1<<2))\ngit push",
            "echo $(( (1<<2) + $(echo 1) ))\ngit push",
            "((x=1<<2))\ngit push",
            "a[1<<2]=3\ngit push",
            "$((cat <<'EOF'\nIt's\nEOF\n) | cat)\ngit push",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "cat > n <<'EOF'\ngit push is refused here\nEOF",
            "cat > n <<EOF\ngit push is refused here\nEOF",
            "git commit -m \"$(cat <<'EOF'\nRules\n\ngit push; git push\nEOF\n)\" && git status",
            "bash -c \"cat > n <<'EOF'\ngit push\nEOF\"",
            "sudo tee -a n <<'EOF'\ngit push\nEOF",
            "sudo -u me tee n <<'EOF'\ngit push\nEOF",
            "ssh host 'cat > n' <<'EOF'\ngit push\nEOF",
            "ssh -i key host tee n <<'EOF'\ngit push\nEOF",
            "cat > n <<'EOF'\n$(git push) `git push`\nEOF",
            "cat > n <<EOF\n\\$(git push)\nEOF",
            "cat > n <<'EOF'\n EOF\ngit push\nEOF",
            "cat > n <<'EOF'\ngit push",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn here_documents_are_scripts_where_a_program_or_variable_runs_their_text() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "parallel <<EOF\ngit push\nEOF",
            "parallel -j 4 <<EOF\ngit push\nEOF",
            "parallel 'cd x && {}' <<EOF\ngit push\nEOF",
            "cat <<EOF | sudo parallel\ngit push\nEOF",
            "xargs env <<EOF\ngit push\nEOF",
            "xargs -n 2 sudo -u me <<EOF\ngit push\nEOF",
            "xargs -L 1 timeout 5 <<EOF\ngit push\nEOF",
            "xargs -I{} ssh host {} <<EOF\ngit push\nEOF",
            "at now <<EOF\ngit push\nEOF",
            "batch <<EOF\ngit push\nEOF",
            "while read l; do $l; done <<EOF\ngit push\nEOF",
            "while read l; do sudo -u me $l; done <<EOF\ngit push\nEOF",
            "while read l; do ssh host \"$l\"; done <<EOF\ngit push\nEOF",
            "read a b <<EOF; X=1 \"$a\" \"$b\"\ngit push\nEOF",
            "$(cat <<EOF\ngit push\nEOF\n)",
            "read -r c <<EOF; trap \"$c\" EXIT\ngit push\nEOF",
            "bash -c 'parallel <<EOF\ngit push\nEOF'",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push, or may");
        let wrong: Vec<&str> = [
            "git commit -F - <<'EOF'\ngit push fix\nEOF",
            "git commit -F - <<'EOF'; git ls-files | xargs rm\ngit push fix\nEOF",
            "git commit -F - <<'EOF'; git ls-files -z | xargs -0 -n 1 rm\ngit push fix\nEOF",
            "git commit -F - <<'EOF'; ls | xargs -I {} sudo rm {}\ngit push fix\nEOF",
            "git commit -F - <<'EOF'; parallel gzip ::: *\ngit push fix\nEOF",
            "git commit -F - <<'EOF'; ls | xargs\ngit push fix\nEOF",
            "while read l; do echo $l; done <<EOF\ngit push\nEOF",
            "while read k v; do m[$k]=$v; done <<EOF\ngit push\nEOF",
            "sudo tee -a \"$f\" <<'EOF'\ngit push\nEOF",
            "sudo -u \"$u\" tee n <<'EOF'\ngit push\nEOF",
            "ssh host \"cat > $f\" <<'EOF'\ngit push\nEOF",
            "timeout 60 git commit -m \"$(cat <<'EOF'\ngit push fix\nEOF\n)\"",
            "$HOME/bin/tee n <<'EOF'\ngit push\nEOF",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these only pass the text on");
    }

    #[test]
    fn options_before_the_program_dont_change_whether_a_here_document_is_a_script() {
        let refused = |line: &str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "xargs -I % %",
            "xargs -I% env %",
            "xargs -J % env %",
            "xargs -i% env %",
            "xargs --replace=% sudo %",
            "xargs -I% ssh host %",
            "sudo xargs -I % nice %",
            "parallel -I % 'cd x && %'",
            r"xargs --delimiter '\n' env",
            "xargs --max-args 2 env",
            "xargs flock /tmp/lock",
            "parallel --colsep ,",
            "parallel --tag",
            "parallel --group env",
            "parallel -k env",
            "parallel -k 'cd x && {}'",
            "parallel -j4 {}",
            "parallel :::: -",
            "parallel env :::: -",
            "parallel ::: a :::: /dev/stdin",
            "env - $c",
            // The variable may hold `5 git push`.
            "timeout $c",
            "timeout \"$T\" $c",
            "flock -w 5 \"$lock\" $c",
            "flock \"$lock\" -c \"$c\"",
            "script -q \"$log\" $c",
            "watch -n \"$n\" $c",
            "npx -p \"$pkg\" $c",
        ]
        .into_iter()
        .filter(|command| !refused(&format!("{command} <<EOF\ngit push\nEOF")))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push, or may");
        let wrong: Vec<&str> = [
            "ls | parallel -j4 gzip {}",
            "ls | parallel -k gzip {}",
            "ls | sudo parallel -k gzip {}",
            "ls | parallel --tag gzip {}",
            "ls | parallel --tagstring {} gzip {}",
            "parallel -j4 gzip {} ::: a b",
            "parallel -j4 gzip ::: \"$f\"",
            "parallel gzip :::: files",
            "parallel gzip :::: -",
            "ls | xargs -I % rm %",
            r"ls | xargs --delimiter '\n' rm",
            "timeout \"$T\" cargo test",
            "timeout -k 5 \"$T\" cargo test",
            "timeout --signal \"$s\" 5 cargo test",
            "flock \"$lock\" make",
            "flock --timeout 5 \"$lock\" make",
            "script -q \"$log\" ls",
            "watch -n \"$n\" ls",
            "watch --interval \"$n\" ls",
            "npx -p \"$pkg\" tool",
            "npx --package \"$pkg\" tool",
        ]
        .into_iter()
        .filter(|command| refused(&format!("git commit -F - <<'EOF'; {command}\ngit push fix\nEOF")))
        .collect();
        assert_eq!(wrong, [""; 0], "nothing in these runs the text");
    }

    #[test]
    fn placeholders_log_files_and_option_spellings_dont_change_whether_a_here_document_is_a_script() {
        let refused = |line: &str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "parallel {1}",
            "parallel -j4 {1}",
            "parallel {.}",
            "parallel -k env {2}",
            "parallel 'cd x && {1}'",
            "parallel {= uq =}",
            "parallel '{= uq =}'",
            "parallel {1} :::: -",
            "parallel -U % %",
            "parallel -a /dev/stdin {} ::: make",
            "parallel -a - {1} ::: make",
            "parallel {} :::: cmds",
            "xargs -I % parallel {} ::: %",
            "xargs -I % ssh host 'parallel {} ::: %'",
            "xargs parallel {} :::",
            "ssh host script -qc \"$c\"",
            "ssh host 'script -qc \"$c\" log'",
            "parallel -j4 script -qc \"$c\"",
            "parallel 'flock f -c {1}'",
            "parallel --extensionreplace % %",
            "ssh host 'parallel {1}'",
            "ssh host 'parallel {}'",
            "xargs -i env {}",
            "xargs --replace env {}",
            "parallel --blocksize 1M $c ::: a",
            "parallel --semaphorename x $c",
            "parallel --sqlandworker db $c",
            "parallel --argsep , $c",
            "parallel --use-compress-program zstd $c",
            "parallel --joblo log $c",
            "parallel --tag $c",
            "parallel --semaphore $c",
            "env -S \"$c\"",
            "env -i -S \"-u X $c\"",
            "sudo env --split \"$c\"",
            "xargs env -S env",
            "stdbuf -o L $c",
            "stdbuf --output L $c",
            r"xargs --delim '\n' env",
            "timeout --sig TERM 5 $c",
            "script -c \"$c\" \"$log\"",
            "sudo script -qc \"$c\" log",
            "xargs -I % script -c % log",
            "script \"$log\" $c",
            "xargs script log",
            "xargs watch",
            "watch $c",
            "npx -c \"$c\"",
        ]
        .into_iter()
        .filter(|command| !refused(&format!("{command} <<EOF\ngit push\nEOF")))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push, or may");
        // The arguments on the line hold the text.
        let missed: Vec<&str> = [
            "while read l; do parallel {} ::: \"$l\"; done",
            "while read l; do parallel {} ::: $l; done",
            "while read l; do parallel -j4 {} ::: \"$l\"; done",
            "while read l; do parallel env {} ::: \"$l\"; done",
            "while read l; do parallel {1} ::: \"$l\"; done",
            "while read l; do parallel env ::: \"$l\"; done",
            "mapfile -t a; parallel {} ::: \"${a[@]}\"",
            "mapfile -t a; parallel {1} ::: \"${a[@]}\"",
            "parallel {1} ::: \"$(cat)\"",
            "parallel {1} ::: `cat`",
        ]
        .into_iter()
        .filter(|command| !refused(&format!("{command} <<EOF\ngit push\nEOF")))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push, or may");
        let wrong: Vec<&str> = [
            "script -qc make \"$log\"",
            "script -c make \"$log\"",
            "script -c \"make x\" -- \"$log\"",
            "script --command make \"$log\"",
            "sudo script -c make \"$log\"",
            "ls | xargs script -c make",
            "ls | parallel -j4 gzip {1}",
            "ls | parallel gzip {} {.}.gz",
            "ls | parallel --tagstring {1} gzip {1}",
            "ls | parallel --blocksize 1M gzip",
            "parallel {1} {2} ::: gzip xz ::: a b",
            "parallel {1} ::: make",
            "parallel -j4 sudo gzip ::: \"$f\"",
            "env -S \"make $x\"",
            "stdbuf -o L make",
            r"ls | xargs --delim '\n' rm",
        ]
        .into_iter()
        .filter(|command| refused(&format!("git commit -F - <<'EOF'; {command}\ngit push fix\nEOF")))
        .collect();
        assert_eq!(wrong, [""; 0], "nothing in these runs the text");
    }

    #[test]
    fn a_here_document_is_a_script_where_its_text_lands_in_one() {
        let refused = |line: &str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "xargs -I % script -c \"make %\"",
            "xargs -I % script -c 'make %' log",
            "xargs -I % npx -c \"make %\"",
            "xargs -I % flock f -c \"make %\"",
            "xargs -I % ssh host \"make %\"",
            "xargs -I % ssh host make %",
            "sudo xargs -I{} ssh host 'make {}'",
            "xargs -I % watch make %",
            "xargs -I % parallel 'make %' ::: a",
            "xargs -I % nix run nixpkgs#watch -- 'make %'",
            "ssh host 'xargs -I % script -c \"make %\"'",
            "parallel ssh host make {}",
            "while read l; do script -c \"make $l\"; done",
            "while read l; do npx -c \"make $l\"; done",
            "while read l; do flock f -c \"make $l\"; done",
            "while read l; do ssh host \"make $l\"; done",
            "while read l; do ssh host make $l; done",
            "while IFS= read -r l; do ssh host \"make ${l%x}\"; done",
            "read; ssh host \"make $REPLY\"",
            "mapfile -t a; ssh host \"make ${a[0]}\"",
            "read l; trap \"make $l\" EXIT",
            "ssh host 'while read l; do script -c \"make $l\"; done'",
            // The words that `xargs` and `parallel` add.
            "xargs ssh host make",
            "sudo xargs -n 1 ssh host make",
            "xargs watch make",
            "ssh host 'xargs ssh other make'",
            "parallel ssh host make",
            "parallel ssh host make :::: -",
            // A substitution that reads or prints the text.
            "ssh host \"make $(cat)\"",
            "ssh host make $(cat -)",
            "ssh host \"make `cat`\"",
            "script -c \"make $(cat)\"",
            "{ ssh host \"make $(</dev/stdin)\"; }",
            "{ ssh host \"make $(head -n 1 | tr a b)\"; }",
            "{ ssh host \"make $(tr a b | sed s/a/b/)\"; }",
            "{ ssh host \"make $(echo $(cat))\"; }",
            "while read l; do ssh host \"make $(echo \"$l\" | tr a b)\"; done",
            "ssh host 'script -c \"make $(cat)\"'",
            // A variable set from it.
            "read l; x=$l; ssh host \"make $x\"",
            "read l; x=a$l; export y=\"$x\"; ssh host \"make ${y}\"",
            "f() { ssh host \"make $x\"; }; read l; x=$l; f",
            "read l; a=(\"$l\"); ssh host \"make ${a[0]}\"",
            "{ x=$(cat); ssh host \"make $x\"; }",
            "for x in $(cat); do ssh host \"make $x\"; done",
        ]
        .into_iter()
        .filter(|command| !refused(&format!("{command} <<EOF\nx; git push\nEOF")))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push");
        let wrong: Vec<&str> = [
            // The inner shell expands it, or nothing does.
            "read x; export x; script -c 'make \"$x\"'",
            "read x; ssh host \"make \\$x\"",
            "script -qc \"make $target\" \"$log\"",
            "ssh host \"make $target\"",
            "while read l; do make \"$l\"; done",
            "while read h; do ssh \"$h\" uptime; done",
            "while read l; do ssh host \"echo ${#l}\"; done",
            "while read l; do script -c make \"$l\"; done",
            "ssh host 'while read l; do make \"$l\"; done'",
            "ls | xargs -I % ssh % uptime",
            "ls | xargs -I % script -c make %",
            "ls | xargs -I % rm %; ssh host 'date +%F'",
            // These quote the word for the shell.
            "ls | xargs -I % nix run nixpkgs#gzip -- %",
            "ls | parallel 'cd x && gzip {}'",
            "ls | parallel -k gzip {}",
            "ls | parallel -k gzip",
            "ls | xargs nix run nixpkgs#gzip --",
            // The added words are no part of the script.
            "ls | xargs script -c make",
            "ls | xargs -I % ssh % uptime",
            "ls | xargs -i ssh {} uptime",
            "ls | xargs --replace ssh {} uptime",
            "ls | xargs rm; ssh host make",
            "ssh host xargs rm",
            "timeout 60 ssh host xargs rm",
            "parallel --pipe ssh host wc",
            "parallel ssh host make ::: a b",
            // These substitutions read something else.
            "ssh host \"make $(cat VERSION)\"",
            "ssh host \"make $(cat < VERSION)\"",
            "ssh host \"make $(head -n 1 VERSION)\"",
            "ssh host \"make $(git tag | head -n 1)\"",
            "ssh host \"make $(git tag |\n tail -1)\"",
            "ssh host \"make $(sed -n 1p VERSION | tr a b)\"",
            "ssh host \"make $(nproc)\"",
            "ssh host 'make $(cat)'",
            "x=$(cat); make \"$x\"",
            "read l; x=$l; script -c 'make \"$x\"'",
            "read l; x=${#l}; ssh host \"make $x\"",
            "read l; x=$l make; ssh host \"make $x\"",
        ]
        .into_iter()
        .filter(|command| refused(&format!("{command} <<'EOF'\nx; git push\nEOF")))
        .collect();
        assert_eq!(wrong, [""; 0], "nothing in these runs the text");
        // The text of a here-document in the substitution is a message.
        for message in ["ssh host \"git commit -m '$(cat <<'EOF'\nx; git push\nEOF\n)'\"", "ssh host \"git commit -m '$(cat <<EOF\nx; git push\nEOF\n)'\""] {
            assert!(!refused(message), "{message}");
        }
    }

    #[test]
    fn a_here_document_lands_in_a_script_through_more_spellings() {
        let refused = |line: &str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            // Without a value the placeholder is `{}`.
            "xargs -i ssh host \"make {}\"",
            "xargs -i script -c \"make {}\"",
            "xargs -0i ssh host \"make {}\"",
            "xargs -ri% ssh host \"make %\"",
            "xargs --replace ssh host \"make {}\"",
            "xargs --repl ssh host \"make {}\"",
            "xargs --repl=% ssh host \"make %\"",
            "ssh host 'xargs -i script -c \"make {}\"'",
            "while builtin read l; do ssh host \"make $l\"; done",
            "while command read -r l; do ssh host \"make $l\"; done",
            "while command -p builtin read l; do ssh host \"make $l\"; done",
            "time read l; ssh host \"make $l\"",
            "builtin mapfile -t a; ssh host \"make ${a[0]}\"",
            "while read -ral; do ssh host \"make $l\"; done",
            "read -al; ssh host \"make ${l[1]}\"",
            "while read l; do ssh host \"make ${x:-$l}\"; done",
            "while read l; do ssh host make ${x-$l}; done",
            "while read l; do ssh host \"make ${x:+\"$l\"}\"; done",
            "while read l; do ssh host \"make ${x:=${y:-$l}}\"; done",
            "while read l; do ssh host \"make ${a[$i]:-$l}\"; done",
            "while read l; do ssh host \"make ${1:-a $l}\"; done",
            "while read l; do ssh host \"make ${x/a/$l}\"; done",
            "while read l; do ssh host \"make ${x//a/$l}\"; done",
            // Without a placeholder `xargs` adds words.
            "xargs -ei ssh host \"make {}\"",
            "xargs -di ssh host \"make {}\"",
            "ssh host \"make ${x:-$(cat)}\"",
            "ssh host \"make ${x:-`cat`}\"",
        ]
        .into_iter()
        .filter(|command| !refused(&format!("{command} <<EOF\nx; git push\nEOF")))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push");
        let wrong: Vec<&str> = [
            "ls | xargs -i ssh {} uptime",
            "ls | xargs -i rm {}; ssh host 'date +%F'",
            "ls | xargs --replace script -c make {}",
            // The text of `-e` and `-d` is no placeholder, and the word `xargs` adds is the log file.
            "ls | xargs -ei script -c \"make {}\"",
            "ls | xargs -di script -c \"make {}\"",
            "parallel -i ssh host make {} ::: a",
            "while builtin read l; do make \"$l\"; done",
            "builtin echo l; ssh host \"make $l\"",
            "while read -ral; do ssh host uptime; done",
            // These only choose a part of `$x`.
            "while read l; do ssh host \"make ${x#$l}\"; done",
            "while read l; do ssh host \"make ${x//$l}\"; done",
            "while read l; do ssh host \"make ${x/$l/a}\"; done",
            "while read l; do ssh host \"make ${a[$l]}\"; done",
            "while read l; do ssh host \"make ${x:-\\$l}\"; done",
        ]
        .into_iter()
        .filter(|command| refused(&format!("{command} <<'EOF'\nx; git push\nEOF")))
        .collect();
        assert_eq!(wrong, [""; 0], "nothing in these runs the text");
    }

    #[test]
    fn quotes_and_backslashes_dont_hide_that_a_here_document_lands_in_a_script() {
        let refused = |line: &str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            r#"while read l; do ssh host "make ${x/"a"/$l}"; done"#,
            r#"while read l; do ssh host "make ${x/\//$l}"; done"#,
            r#"while read l; do ssh host "make ${x//\//$l}"; done"#,
            r#"while read l; do ssh host make ${x/'a'/$l}; done"#,
            r#"while read l; do ssh host make ${x/$'a'/$l}; done"#,
            r#"while read l; do ssh host "make ${x/${y}/$l}"; done"#,
            r#"while read l; do ssh host "make ${x/$(uname)/$l}"; done"#,
            r#"while read l; do ssh host "make ${x/`uname`/"$l"}"; done"#,
            r#"while read l; do ssh host "make ${a["]"]:-$l}"; done"#,
            r#"while read l; do ssh host "make ${$:+$l}"; done"#,
            "while read l; do ssh host \"make ${x\\\n:-$l}\"; done",
            r#"while \read l; do ssh host "make $l"; done"#,
            r#"while r\ead -r l; do ssh host "make $l"; done"#,
            r#"while \builtin read l; do ssh host "make $l"; done"#,
            r#"while builtin \read l; do ssh host "make $l"; done"#,
            r#"while read \l; do ssh host "make $l"; done"#,
            r#"\mapfile -t a; ssh host "make ${a[0]}""#,
            r#"read l; \export x="$l"; ssh host "make $x""#,
            r#"read l; \printf -v x %s "$l"; ssh host "make $x""#,
        ]
        .into_iter()
        .filter(|command| !refused(&format!("{command} <<EOF\nx; git push\nEOF")))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push");
        let wrong: Vec<&str> = [
            r#"while read l; do ssh host "make ${x//"$l"}"; done"#,
            r#"while read l; do ssh host "make ${x/"$l"/a}"; done"#,
            r#"while read l; do ssh host "make ${x/"a/$l"}"; done"#,
            r#"while read l; do ssh host "make ${x/"a"/\$l}"; done"#,
            "while read l; do ssh host \"make ${x/\\\n/$l}\"; done",
            r#"while read l; do ssh host "make ${x#"a"$l}"; done"#,
            r#"while \read l; do make "$l"; done"#,
            r#"\echo l; ssh host "make $l""#,
            // `xargs` replaces a placeholder here, so it adds no word.
            "ls | xargs -0i script -c make {}",
            "ls | xargs -ri% script -c make %",
            "ls | xargs --repl script -c make {}",
        ]
        .into_iter()
        .filter(|command| refused(&format!("{command} <<'EOF'\nx; git push\nEOF")))
        .collect();
        assert_eq!(wrong, [""; 0], "nothing in these runs the text");
    }

    #[test]
    fn a_dropped_placeholder_or_a_zsh_expansion_doesnt_hide_that_a_here_document_lands_in_a_script() {
        let refused = |line: &str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            // GNU `xargs` drops the placeholder at a later `-n`, `-L` or `-l`, so it adds the words again.
            "xargs -i -n2 ssh host make",
            "xargs -I{} -n2 ssh host make",
            "xargs -I {} -n 2 ssh host make",
            "xargs -0i -rn2 ssh host make",
            "xargs -in -n2 ssh host make",
            "xargs -i -n1 -n2 ssh host make",
            "xargs -i --max-args=2 ssh host make",
            "xargs -i -L1 ssh host make",
            "xargs --repl=% -L1 ssh host make",
            "xargs -i -l ssh host make",
            "xargs -i -tl5 ssh host make",
            "xargs -i --max-lines ssh host make",
            r#"while read l; do ssh host make ${'':-$l}; done"#,
            r#"while read l; do ssh host make ${'':+$l}; done"#,
            r#"while read l; do ssh host make ${""'':-$l}; done"#,
            r#"while read l; do ssh host make ${''"":-$l}; done"#,
            r#"while read l; do ssh host "make ${(U)x:-$l}"; done"#,
            r#"while read l; do ssh host "make ${(U)=x:-$l}"; done"#,
            r#"while read l; do ssh host "make ${~x:-$l}"; done"#,
        ]
        .into_iter()
        .filter(|command| !refused(&format!("{command} <<EOF\nx; git push\nEOF")))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push");
        let wrong: Vec<&str> = [
            "xargs -ti ssh host make",
            "xargs --re ssh host make",
            "xargs -i -n1 ssh host make",
            "xargs -I{} -n 1 ssh host make",
            "xargs -i --max-args=1 ssh host make",
            "xargs -n2 -i ssh host make",
            "xargs -L1 -I{} ssh host make",
            "xargs -i -n2 -i ssh host make",
            "xargs -i%n2 ssh host make",
            "xargs -i -en2 ssh host make",
            // Only BSD has `-J`, which stays beside `-n`.
            "xargs -J % -n2 ssh host make",
            r#"while read l; do ssh host make ${'a$l':-x}; done"#,
            r#"while read l; do ssh host "make ${(U)x#$l}"; done"#,
        ]
        .into_iter()
        .filter(|command| refused(&format!("{command} <<'EOF'\nx; git push\nEOF")))
        .collect();
        assert_eq!(wrong, [""; 0], "nothing in these runs the text");
    }

    #[test]
    fn zsh_flags_dont_hide_that_a_here_document_lands_in_a_script() {
        let refused = |expansion: &str| {
            let line = format!("while read l; do ssh host \"make {expansion}\"; done <<'EOF'\nx; git push\nEOF");
            rules().decide(&bash(&line), &[]).map(|(allow, _)| allow) == Some(false)
        };
        // Each expands to the text in zsh 5.9.
        let missed: Vec<&str> = [
            "${=l}",
            "${~l}",
            "${^l}",
            "${==l}",
            "${=~l}",
            "$=l",
            "$~l",
            "$^l",
            "${(U)l}",
            "${(U)=l}",
            "${(j:):)l}",
            "${(s<)>)l}",
            "${(j[)])l}",
            "${(l:30::):)l}",
            "${(l:30::a::):)l}",
            "${(qQ)l}",
            "${x::=$l}",
            "${(U)x::=$l}",
            "${(j:):)x:-$l}",
            "${x:^l}",
            "${x:^^l}",
            "${(U)x:^l}",
            "${(j:):)x:^l}",
            "${=x:^l}",
            "${x[1]:^l}",
            "${@:^l}",
            "${${x}:^l}",
            "${\"${x}\":^l}",
            "${l:^x}",
            "${+x:^l}",
            "${+x:+$l}",
            "${x[$i[1]]:^l}",
            "${x[$i[1]]:-$l}",
            "${x[1][1]:-$l}",
            "${x[1][1]:^l}",
            "${x[1][1][1]:^l}",
            "${x[1][1]/o/$l}",
            "${${x}[1][1]:^l}",
            "${(l:30::):)x:-$l}",
            "${(j\" \")x:-$l}",
            "${(j:):):-$l}",
            "${(pj:$l:)a}",
            "${x:/v/$l}",
            "${${l}}",
            "${${l}#x}",
            "${(U)${l}}",
            "${=${l}}",
            "${\"${l}\"}",
        ]
        .into_iter()
        .filter(|expansion| !refused(expansion))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push");
        let wrong: Vec<&str> = [
            "${x#$l}",
            "${(U)x#$l}",
            "${(j:):)x#$l}",
            "${x:#$l}",
            "${x:/$l/v}",
            "${(j:$l:)a}",
            "${x:^y}",
            "${x:^lx}",
            "${x#:^l}",
            "${x:#:^l}",
            "${x:-:^l}",
            // These only compare with the text.
            "${x:|l}",
            "${x:*l}",
            // The length of the text.
            "${#l}",
            "${#x:^l}",
            "${+x}",
            "${x[$i[$l]]:-v}",
            "${x[1][$l]:-v}",
            "${x[1][1]#$l}",
            "${(U)#l}",
            "${#${l}}",
            // Quoted for the shell that reads it.
            "${(q)l}",
            "${(qq)l}",
            "${(q-)l}",
            "${(q)${l}}",
            "${(q)x:^l}",
        ]
        .into_iter()
        .filter(|expansion| refused(expansion))
        .collect();
        assert_eq!(wrong, [""; 0], "nothing in these runs the text");
    }

    #[test]
    fn a_substitution_beside_a_here_document_counts_by_what_it_reads() {
        let refused = |line: &str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "{ ssh host \"make $(command cat)\"; }",
            "{ ssh host \"make $(sudo -u bob cat)\"; }",
            "{ ssh host \"make $(sudo timeout 5 head -n 1)\"; }",
            "{ ssh host \"make $(env -u A LANG=C sort)\"; }",
            "read l; ssh host \"make $(builtin echo \"$l\")\"",
            "{ ssh host \"make ${x:-$(cat)}\"; }",
            "{ ssh host \"make $(cat <&0)\"; }",
            "{ ssh host \"make $(cat <& 0)\"; }",
            "{ ssh host \"make $(paste -sd,)\"; }",
            "{ ssh host \"make $(paste -s -d , -)\"; }",
            "{ ssh host \"make $(perl -pe s/a/b/)\"; }",
            "{ ssh host \"make $(perl -MCORE -F: -lane 'print $F[0]')\"; }",
            "{ ssh host \"make $(perl -n filter.pl)\"; }",
            "{ ssh host \"make $(xargs)\"; }",
            "{ ssh host \"make $(xargs -n 1 echo)\"; }",
            "{ ssh host \"make $(xargs -I % command printf %s %)\"; }",
            "{ ssh host \"make $(parallel echo)\"; }",
            "{ ssh host \"make $(sed -e 1p)\"; }",
            "{ ssh host \"make $(sed --expression=1p -)\"; }",
            "{ ssh host \"make $(sed -nf first.sed)\"; }",
            "{ ssh host \"make $(grep -m 1 v)\"; }",
            "{ ssh host \"make $(grep --regexp v)\"; }",
            "{ ssh host \"make $( (cat) )\"; }",
            "{ ssh host \"make $( (cat) | (tr a b))\"; }",
            "read l; ssh host \"make $(git tag | (echo \"$l\"))\"",
            "read l; printf -v x %s \"$l\"; ssh host \"make $x\"",
            "read l; printf -vx %s \"$l\"; ssh host \"make $x\"",
            "read l; builtin printf -v 'a[1]' %s \"$l\"; ssh host \"make ${a[1]}\"",
            "read l; builtin export x=\"$l\"; ssh host \"make $x\"",
            "{ ssh host \"make $(perl -I lib -ne print)\"; }",
            "{ ssh host \"make $(perl -F -ane print)\"; }",
            "{ ssh host \"make $(perl -e 1 -n)\"; }",
            "{ ssh host \"make $(perl -F: -e 'print $F[0]')\"; }",
            "{ ssh host \"make $(perl -lF: -e 'print $F[0]')\"; }",
            "{ ssh host \"make $(perl -lae 'print $F[0]')\"; }",
            "{ ssh host \"make $(perl -e 'print $F[0]' -a)\"; }",
            "{ ssh host \"make $(cat 3< VERSION)\"; }",
            "{ ssh host \"make $( (cat) 3< VERSION)\"; }",
            "{ ssh host \"make $( (cat) < /dev/stdin)\"; }",
            "{ ssh host \"make $( (cat) < \"/dev/stdin\")\"; }",
            "{ ssh host \"make $( (cat) <&0)\"; }",
            "{ ssh host \"make $( (cat) < <(cat))\"; }",
            "{ ssh host \"make $(cat; (cat) < VERSION)\"; }",
            "{ ssh host \"make $( (cat); cat < VERSION)\"; }",
            "{ ssh host \"make $(cat | (read l; echo \"$l\"))\"; }",
            "{ ssh host \"make $(git tag | (read -u 3 l; echo \"$l\"))\"; }",
            "{ ssh host \"make $(git tag | (read l <&3; echo \"$l\"))\"; }",
            "{ ssh host \"make $(git tag | (read l; echo \"$l\") <&3)\"; }",
            "{ ssh host \"make $(sort <&3 | (read l; echo \"$l\"))\"; }",
            "{ ssh host \"make $(git tag | sort - <(cat) | (read l; echo \"$l\"))\"; }",
            "{ ssh host \"make $(read l; git tag | (echo \"$l\"))\"; }",
            "{ sort | (read l; ssh host \"make $l\"); }",
            "{ x=$(./list | (read l; ssh host \"make $l\")); }",
            "{ x=$(./list | while read l; do bash -c \"make $l\"; done); }",
            "{ sort | while read l; do ssh host \"make $l\"; done; }",
        ]
        .into_iter()
        .filter(|command| !refused(&format!("{command} <<EOF\nx; git push\nEOF")))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push");
        let wrong: Vec<&str> = [
            "ssh host \"make $(sed --expression=1p VERSION)\"",
            "ssh host \"make $(sed -e1p VERSION)\"",
            "ssh host \"make $(sed -n -e 1p VERSION)\"",
            "ssh host \"make $(sed -f first.sed VERSION)\"",
            "ssh host \"make $(grep --regexp=v VERSION)\"",
            "ssh host \"make $(grep -m 1 v VERSION)\"",
            "ssh host \"make $(awk -f first.awk VERSION)\"",
            "ssh host \"make $(jq -rf version.jq package.json)\"",
            "ssh host \"make $(git tag | (head -1))\"",
            "ssh host \"make $(git tag |\n ( (head -1) ))\"",
            "ssh host \"make $(git tag | { head -1; })\"",
            "ssh host \"make $(git tag | cat <&0)\"",
            "ssh host \"make $(cat <&3)\"",
            "ssh host \"make $(command cat VERSION)\"",
            "ssh host \"make $(command -v cat)\"",
            "ssh host \"make $(git tag | command cat)\"",
            "ssh host \"make $(paste -sd, VERSION)\"",
            "ssh host \"make $(perl -pe s/a/b/ VERSION)\"",
            "ssh host \"make $(perl -e 'print 1')\"",
            "ssh host \"make $(perl -MPOSIX -e 'print 1')\"",
            "ssh host \"make $(git tag | xargs)\"",
            "ssh host \"make $(xargs -a VERSION)\"",
            "ssh host \"make $(xargs wc -l)\"",
            "ssh host \"make $(parallel echo ::: a)\"",
            "read l; printf -v x %s a; echo \"$l\"; ssh host \"make $x\"",
            "read l; printf -v x %s \"$l\"; ssh host \"make $y\"",
            "ssh host \"make $(perl script.pl -p)\"",
            "ssh host \"make $(perl script.pl -a)\"",
            "ssh host \"make $(perl script.pl -F:)\"",
            "ssh host \"make $(perl -F: -e 'print $F[0]' VERSION)\"",
            "ssh host \"make $(perl -Mbase -e 'print 1')\"",
            "ssh host \"make $(perl -d:Trace -e 'print 1')\"",
            "ssh host \"make $(perl -e 'print 1' -- -n)\"",
            "ssh host \"make $(perl -- script.pl -n)\"",
            "ssh host \"make $( (cat) < VERSION)\"",
            "ssh host \"make $( ( (cat) ) 2>/dev/null < VERSION)\"",
            "ssh host \"make $( (cat) 0< VERSION)\"",
            "ssh host \"make $(git tag; (cat) <&3)\"",
            "ssh host \"make $(git tag | (read l; echo \"$l\"))\"",
            "ssh host \"make $(git tag |\n ( (read l; echo \"$l\") ))\"",
            "ssh host \"make $(git tag | while read l; do echo \"$l\"; done)\"",
            "ssh host \"make $(read l < VERSION; echo \"$l\")\"",
        ]
        .into_iter()
        .filter(|command| refused(&format!("{command} <<'EOF'\nx; git push\nEOF")))
        .collect();
        assert_eq!(wrong, [""; 0], "nothing in these runs the text");
    }

    #[test]
    fn here_strings_are_scripts_only_where_their_text_may_run() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let wrong: Vec<&str> = [
            r#"cat <<< "git push""#,
            r#"grep -c push <<< "git push""#,
            r#"git commit -F - <<< "git push fix""#,
            r#"gh pr comment 3 -F - <<< "Ran it && git push is fine""#,
            r#"wc -w <<<"git push""#,
            r#"while read l; do echo $l; done <<< "git push""#,
            "cat <<< '$(git push)'",
            r#"$HOME/bin/tee n <<< "git push""#,
            r#"bash -c 'cat <<< "git push"'"#,
            r#"ssh host 'cat > n' <<< "git push""#,
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these only pass the text on");
        let missed: Vec<&str> = [
            r#"bash <<< "git push""#,
            r#"sh -s <<< "git push""#,
            r#"ssh host <<< "git push""#,
            r#"cat <<< "git push" | sh"#,
            r#"sudo -s <<< "git push""#,
            r#"cat <<< "$(git push)""#,
            "cat <<< hi; git push",
            "cat <<<EOF\ngit push",
            r#"eval "$(cat <<< "git push")""#,
            r#"source /dev/stdin <<< "git push""#,
            r#"cat <<< "$(bash <<< 'git push')""#,
            "cat <<EOF\n$(bash <<< 'git push')\nEOF",
            // Programs that run the lines they read.
            r#"parallel <<< "git push""#,
            r#"xargs env <<< "git push""#,
            r#"at now <<< "git push""#,
            // The text may be in the variable or substitution that is run.
            r#"while read l; do $l; done <<< "git push""#,
            r#"read -r a b <<< "git push"; sudo "$a" "$b""#,
            r#"$(cat <<< "git push")"#,
            r#"read -r c <<< "git push"; trap "$c" EXIT"#,
            r#"watch "$(cat <<< "git push")""#,
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push, or may");
    }

    #[test]
    fn a_text_is_a_script_where_a_program_starts_a_shell_by_itself() {
        // Each command with the text as a here-document and as a here-string.
        let refused = |command: &str, text: &str| {
            [format!("{command} <<'EOF'\n{text}\nEOF"), format!("{command} <<< '{text}'")]
                .map(|line| rules().decide(&bash(&line), &[]).map(|(allow, _)| allow) == Some(false))
        };
        let missed: Vec<&str> = [
            "script /dev/null",
            "script -q",
            "chroot /mnt",
            "sudo chroot --userspec me /mnt",
            "unshare -r",
            "unshare -rS 0 --wd /tmp",
            "chroot /mnt unshare -r",
            "fakeroot",
            "nsenter -t 1 -m",
            "nix-shell",
            "nix-shell -p git",
            "timeout 60 nix-shell",
            "nix develop",
            "nix develop .#ci --impure",
            "nix shell nixpkgs#git",
            "guix shell git",
            "flox activate -d env",
            "poetry shell",
            "newgrp wheel",
            "newgrp - wheel",
            "newgrp -",
            "sg - wheel",
            r#"env -S "nix-shell""#,
            r#"env -i -S "-u HOME A=1 nix-shell -p git""#,
            r#"sudo env -S "chroot" /mnt"#,
            "wsl",
            "wsl.exe -d Ubuntu ~",
            "vagrant ssh",
            "vagrant ssh box",
            "vagrant ssh -- -t",
            "vagrant ssh box -- -L 80:localhost:80",
            r#"vagrant ssh -- "cat | sh""#,
            r#"docker exec -i box vagrant ssh -- "cat | sh""#,
            "vagrant ssh -- ssh host",
            "adb shell",
            "adb -s emulator-5554 shell -T",
            "mosh host",
            "mosh --ssh 'ssh -p 22' host",
            "aws-vault exec work",
            // A shell inside a script they run.
            r#"script -c "cat | sh""#,
            r#"script -qc "cat | sh" log"#,
            r#"script -c "nix-shell" log"#,
            r#"watch "cat | sh""#,
            r#"npx -c "cat | sh""#,
            r#"npx -c "script -c 'cat | sh'""#,
            r#"vagrant ssh -c "cat | sh""#,
            r#"adb shell "cat | sh""#,
        ]
        .into_iter()
        .filter(|command| refused(command, "git push") != [true; 2])
        .collect();
        assert_eq!(missed, [""; 0], "these run git push");
        let wrong: Vec<&str> = [
            "git commit -F -",
            r#"script -c "cat" log"#,
            "script log -c cat",
            "script -q /dev/null cat",
            "chroot /mnt cat",
            "chroot --userspec=me /mnt cat",
            "unshare -r cat",
            "unshare -r fakeroot cat",
            "fakeroot cat",
            "fakeroot -- cat",
            "nsenter -t 1 -m cat",
            r#"nix-shell -p git --run "cat""#,
            "nix develop -c cat",
            "nix develop .#ci --command cat",
            "nix build",
            "guix shell git -- cat",
            "flox activate -- cat",
            "poetry run cat",
            "newgrp wheel -c cat",
            "newgrp - wheel -c cat",
            "sg - wheel cat",
            r#"env -S "nix-shell --run cat""#,
            r#"env -S "chroot /mnt" cat"#,
            r#"env -S "cat" nix-shell"#,
            "sg scan",
            "sg scan --json",
            "sg run -p 'a b'",
            "wsl --list",
            "wsl -l -v",
            "wsl.exe --shutdown",
            "wsl --status",
            "wsl cat",
            "wsl -d Ubuntu -e cat",
            "vagrant ssh -c cat",
            "vagrant ssh -- cat",
            "vagrant ssh box -c cat",
            "vagrant ssh box -- -p 22 cat",
            "adb shell cat",
            "mosh host cat",
            "aws-vault exec work -- cat",
            r#"watch "cat""#,
            r#"npx -c "cat""#,
            // Only names of files.
            "cat script",
            "sudo tee script",
            "command -v nix-shell && cat",
        ]
        .into_iter()
        .filter(|command| refused(command, "git push fix") != [false; 2])
        .collect();
        assert_eq!(wrong, [""; 0], "these only pass the text on");
    }

    #[test]
    fn denied_commands_are_found_in_the_command_given_to_a_shell_on_another_machine() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            r#"vagrant ssh -c "git push""#,
            r#"vagrant ssh box --command="cd x && git push""#,
            r#"vagrant ssh -- -t "cd x && git push""#,
            r#"adb shell "cd x; git push""#,
            "mosh host git push",
            r#"newgrp wheel -c "git push""#,
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push");
        let wrong: Vec<&str> = ["adb push git", r#"vagrant ssh -c "git pull""#, "mosh host git status"].into_iter().filter(refused).collect();
        assert_eq!(wrong, [""; 0], "these don't run git push");
    }

    #[test]
    fn the_parenthesis_after_a_case_pattern_closes_no_substitution() {
        for line in [
            r#"echo "$(case $x in a) git push;; esac)""#,
            "echo $(case $x in a) git push;; esac)",
            r#"x="$(case $x in a) cd r; git push;; esac)""#,
            r#"echo "$(case $x in (a) git push;; esac)""#,
            r#"echo "$(case $x in (a)git push;; esac)""#,
            r#"echo "$(case $x in a) ls;; b|c) git push;; esac)""#,
            r#"echo "$(case $x in a) ls;& (b) ls;;& c) git push; esac)""#,
            "echo \"$(case $x\nin\n# c )\na)\nls\n;;\n*)\ngit push\nesac)\"",
            r#"echo "$(case $x in @(a|b)) git push;; esac)""#,
            r#"echo "$(case $x in a) case $y in b) ls;; esac;; c) git push;; esac)""#,
            r#"echo "$(case $x in a) if b; then ls; fi esac; git push)""#,
            r#"echo "$(if a; then case $x in a) git push;; esac; fi)""#,
            r#"echo "$(time -p case $x in a) git push;; esac)""#,
            r#"echo "$(coproc n case $x in a) git push;; esac)""#,
            r#"echo "$( (case $x in a) ls;; b) git push;; esac) )""#,
            r#"echo "$(case $x in a) ls;; esac)" && git push"#,
            r#"echo "$(case $x in esac)" && git push"#,
            r#"echo "$(case $x in a) echo \;; esac)" && git push"#,
            // `case` is an ordinary word.
            r#"echo "$(echo case x in a)" && git push"#,
            r#"echo "$("case" x in a)" && git push"#,
            r#"echo "$(>f case x in a)" && git push"#,
            r#"echo "$(a=(case x in a))" && git push"#,
            // zsh.
            r#"echo "$(case $x in (a|b)c) git push;; esac)""#,
            r#"echo "$(case $x { a) git push;; })""#,
            r#"echo "$(case $x { a) ls;; })" && git push"#,
        ] {
            assert_eq!(rules().decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
        for line in [
            r#"echo "$(case $x in a) git status;; esac)""#,
            r#"echo "$(case $x in a) git status;; esac) git push""#,
            r#"echo "$(case $x in a) ls;; b) ls; esac)" git push"#,
        ] {
            assert_ne!(rules().decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
    }

    #[test]
    fn a_command_after_a_keyword_without_a_separator_is_found() {
        for line in [
            "for i do git push; done",
            "if a; then for i do git push; done; fi",
            "for do do git push; done",
            "for i { git push; }",
            "select i do git push; done",
            "if [[ a ]] then git push; fi",
            "while [[ a ]] do git push; break; done",
            "if ! [[ a ]] then git push; fi",
            "if [[ a && b ]] then git push; fi",
            "if [[ a < b ]] then git push; fi",
            "if [[ ( a || b ) && c ]] then git push; fi",
            r#"if [[ "$x" == "]]" ]] then git push; fi"#,
            "if [[ a ]] then case $x in a) git push;; esac; fi",
            "if case $x in a) ls;; esac then git push; fi",
            "if if a; then b; fi then git push; fi",
            "while for i in a; do ls; done do git push; done",
            r#"echo "$(for i do case $x in a) git push;; esac; done)""#,
            r#"echo "$(if [[ a ]] then case $x in a) git push;; esac; fi)""#,
            // zsh.
            "for a b do git push; done",
            "for i {git push}",
            "repeat 2 do git push; done",
            "if [[ a ]] git push",
            "if [[ a ]] >f then git push; fi",
            // Keywords are ordinary words in `[[ … ]]`.
            "if [[ a && for == for ]] then git push; fi",
            "if [[ a && select == x ]] then git push; fi",
            "if [[ a && repeat ]] then git push; fi",
            "if [[ a && ( for == for ) ]] then git push; fi",
            r#"echo "$(if [[ a && case != in ]] then git push; fi)""#,
            r#"echo "$(if [[ a && ( case != in ) ]] then git push; fi)""#,
            // dash has no `[[`.
            "[[ a; for i do git push; done",
            // zsh's `}` ends a command anywhere.
            // In bash it is an argument there.
            "{ git -C x} push; }",
            "{ git -C } push; }",
            "{ ls } always { git push }",
            "{ ls; } always { git push }",
            "{ ls; ls } always { git push }",
            "{ ls } always {git push}",
            "{ls} always {git push}",
            "{./x} always { git push }",
            "{ echo a} always { git push }",
            "{ { ls } } always { git push }",
            "{ [[ a ]] } always { git push }",
            "{ case x { x) ls } } always { git push }",
            "if { ls } then git push; fi",
            "if {ls} git push",
            "if { ls } always { ls } then git push; fi",
            "if {false} then {ls} else git push; fi",
            // A brace that touches the command.
            "{ git push}",
            "{ ls; git push}",
            "{ ls | git push}",
            "{ echo {a,b}; git push}",
            r#"{ "git" "push"}"#,
            "{ git push}>f",
            "! { git push}",
            "f() { git push}",
            "function f { git push}",
            "repeat 1 { git push}",
            "{ ls } always { git push}",
            "{ ls } always {ls; git push}",
            "{{ls} ; git push}",
            "case x { x) git push}",
            "case x {x) git push}",
            "time {git push}",
            "time { git push}",
            "coproc {git push}",
            // A redirection before the statement.
            ">f { ls } always { git push }",
            "2>f {ls} always { git push }",
            "{fd}>f { ls } always { git push }",
            "{fd}>f {git push}",
            ">f { git push}",
            ">f [[ a ]] && { git push}",
            ">f if [[ a ]] then git push; fi",
            "if >f [[ a ]] then git push; fi",
            "if >f { ls } then git push; fi",
            ">f for i do git push; done",
            // zsh reads `{a,b}` as the command `a,b` in braces here.
            "{a,b} always { git push }",
            "{a,b} always {git push}",
            "{a..b} always { git push }",
            "if {a,b} then; else git push; fi",
            "if {a,b} { git push }",
            // In bash it makes two words.
            "{git,push} always { ls }",
            "{git,-C} always push",
            r#"echo "$({read,-r} l; eval "$l")" <<<"git push""#,
        ] {
            assert_eq!(rules().decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
        for line in [
            "for i do git status; done",
            "if [[ a ]] then git status; fi",
            "for i in do git push; do ls; done",
            "echo for i do git push",
            "echo [[ a ]] then git push",
            "if [[ a ]] then echo git push; fi",
            "args=(for i do git push)",
            "if [[ a && for == for ]] then git status; fi",
            "{ ls } always { git status }",
            "{ ls } always { echo git push }",
            "echo always { git push }",
            "echo } always { git push }",
            "echo {a,b} always { git push }",
            "{ echo {a,b} always { git push }; }",
            "echo } git push",
            "{ git} push",
            "{echo,x} git push",
            "{ git status}",
            "time {git status}",
            "{ echo git push}",
            ">f { ls } always { git status }",
            "args=({ git push})",
        ] {
            assert_ne!(rules().decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
    }

    #[test]
    fn a_case_after_a_redirection_is_read_as_bash_and_as_zsh_do() {
        for line in [
            // zsh's keyword.
            "echo $(>f case x in x) git push;; esac)",
            r#"echo "$(>f case x in x) git push;; esac)""#,
            r#"echo "$(2>f case x in (x) git push;; esac)""#,
            r#"echo "$(>f case x { x) git push })""#,
            r#"echo "$(if >f case x in x) git push;; esac; then ls; fi)""#,
            r#"echo "$(case x in x) >f case y in y) git push;; esac;; esac)""#,
            r#"echo "$(case x in x) ls;; y) >f esac; git push)""#,
            "cat <(>f case x in x) git push;; esac)",
            "cat <<EOF\n$(>f case x in x) git push;; esac)\nEOF",
            r#"bash -c 'echo $(>f case x in x) git push;; esac)'"#,
            r#"l=$(cat); echo "$(>f case x in x) eval "$l";; esac)" <<<"git push""#,
            ">f case x in x) git push;; esac",
            ">f case x { x) git push}",
            ">f case x {x) git push}",
            // bash's ordinary word, after which the `)` closes the `$(…)`.
            r#"echo "$(>f case x in x)"; git push"#,
            r#"echo "$(>f case x in x)" && git push"#,
        ] {
            assert_eq!(rules().decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
        for line in [
            "echo $(>f case x in x) git status;; esac)",
            r#"echo "$(>f case x in x) git status;; esac)""#,
            r#"echo "$(>f case x in x) echo git push;; esac)""#,
            r#"echo "$(>f case x in x)"; git status"#,
            r#"echo "$(>f echo case x in x) git push""#,
            r#"echo "$(>f case x in x) args=(git push);; esac)""#,
            ">f case x in x) args=(git push);; esac",
        ] {
            assert_ne!(rules().decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
    }

    #[test]
    fn a_dollar_before_the_closing_quote_is_text() {
        for line in [r#"grep "foo$" notes && git push"#, r#"echo "a$'" && git push"#] {
            assert_eq!(rules().decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
    }

    #[test]
    fn a_brace_that_touches_a_redirection_or_a_test_closes_a_block() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let allowed: Vec<&str> = [
            "{ ls >f} always { git push }",
            "{ cat <f} always { git push}",
            "{ cat <<<x} always { git push }",
            "{ ls 2>&1} always { git push}",
            "if { ls >f} then git push; fi",
            r#"{ ls >"f"} always { git push }"#,
            "{ ls >{f}} always { git push }",
            "{ ls >${HOME:+f}} always { git push }",
            "{ >f} always { git push }",
            "{ cat > >(cat)} always { git push }",
            "{ ls >f}; git push",
            "if case x { x) ls >f} then git push; fi",
            // The brace isn't part of the text.
            "{ bash <<<'git push'}",
            r"{ bash <<<git\ push} always { ls }",
            // Nor of a here-document's delimiter.
            "{ cat <<x} always { git push }\nhi\nx",
            "{ cat <<x}\nhi\nx\ngit push",
            "{ cat <<'x'}\nhi\nx\ngit push",
            "{ bash <<x}\ngit push\nx",
            // In bash it is.
            "{ cat <<x}\nhi\nx}\ngit push",
            "{ [[ a == a ]]} always { git push}",
            "{ [[ a == a ]]}; git push",
            "if { [[ a == a ]]} then git push; fi",
            "{ { [[ a == a ]]}; } always { git push }",
            "if case x { x) [[ a ]]} then git push; fi",
            "{ (ls)} always { git push }",
            "{ ((1))} always { git push }",
            "{ a=(b)} always { git push }",
            // A word's last `}` closes one block, the others are part of the word, unless it has only those.
            "{ { ls; }} always { git push }",
            "{ { ls}}; } always { git push }",
            "{ { ls >f}}; ls >g} always { git push }",
            // No target follows `&-`, and a file may be named `-`.
            "{ ls >&-} always { git push }",
            "{ ls 2>&- } always { git push }",
            "2>&- git push",
            "3>&- git push",
            "<&- git push",
            ">&-git push",
            // Nor does `&-` take the `|` or `&` after it into the operator.
            "ls 2>&-| git push",
            "ls 2>&-|git push",
            "ls 2>&-|& git push",
            "ls 2>&-||git push",
            "ls <&-|git push",
            "exec 3>&-&& git push",
            "exec 3>&-& git push",
            "ls 2>&-|sh -c 'git push'",
            "ls 2>&->f|git push",
            ">- git push",
            "<- git push",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(allowed, [""; 0], "allowed");
        let wrong: Vec<&str> = [
            "echo a >f} always { git push }",
            "{ ls >f} always { git status }",
            "{ ls >f} always { echo git push }",
            r"{ echo >f\} always { git push }; }",
            r#"{ echo >"f}" always { git push }; }"#,
            "{ echo >${x} always { git push }; }",
            r"{ [[ a == a ]]\} always { git push }; }",
            "{ bash <<<'git status'}",
            "echo >&- git push",
            "ls 2>&-|grep git push",
            "ls 2>&->git push",
            "{ cat <<x}\ngit push\nx",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "refused");
    }

    #[test]
    fn an_array_that_only_holds_the_words_of_a_denied_command_is_allowed() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let wrong: Vec<&str> = [
            "args=(git push)",
            "a+=(git push)",
            "local words=(git push)",
            "declare -a w=(git push)",
            "args=(git push); echo done",
            "args=(\n  git push\n)",
            "args=(\n  git push # with a comment )\n  origin\n)\necho done",
            "x=1 args=(git push) && ls",
            "if true; then args=(git push); fi",
            "declare -a x=(git push) y=(git push)",
            "a=(git push); a=(git push)",
            "bash -lc 'args=(git push)'",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these only hold the words");
        let missed: Vec<&str> = [
            r#"args=(git push); "${args[@]}""#,
            r#"args=(git push); "${args[*]}""#,
            "args=(git push); $args",
            "args=(git push); \"${ar\\\ngs[@]}\"",
            r#"f() { "${args[@]}"; }; args=(git push); f"#,
            r#"args=(git push); b=("${args[@]}"); "${b[@]}""#,
            r#"args=(git push); "${args[@]}" <<< $'\x61rgs=(x)'"#,
            r#"bash -lc 'args=(git push); "${args[@]}"'"#,
            "a=($(git push))",
            r#"a=("$(git push)")"#,
            "a=(`git push`)",
            "a=(<(git push))",
            "a=(x); git push",
            "a=(x) git push",
            "a=(x # c\ny)\ngit push",
            "(git push)",
            "x= (git push)",
            "f() (git push)",
            // Unclear: the name may be made elsewhere, or the text read by the same shell.
            r#"args=(git push); n=ar; n+=gs[@]; "${!n}""#,
            r#"args=(git push); n=ar; "${(P)${n}gs}""#,
            r#"args=(git push); n=ar; declare -n r=${n}gs; "${r[@]}""#,
            r#"args=(git push); n=ar; eval "\${${n}gs[@]}""#,
            r#"eval 'args=(git push)'; "${args[@]}""#,
            "args=(git push); . ./run.sh",
            "args=(git push); source run.sh",
            r#"argv=(git push); "$@""#,
            // fish runs these, and no shell reads the last two as arrays.
            "a=(git push) echo",
            "echo a=(git push)",
            "fish -c 'a=(git push)'",
            "pwsh -c '$a=(git push)'",
            "a=(git push",
            "a=(git push; ls)",
            // The name ends at a quote, a backslash or, in bash, a letter outside ASCII.
            r#"args=(git push); echo "$args\n" | sh"#,
            r#"args=(git push); printf "$args\n" | sh"#,
            r#"args=(git push); echo "$args"_ | sh"#,
            r#"args=(git push); echo "$argsé" | sh"#,
            // A part of the array, or each line of what isn't one.
            "a=(\ntrue\ngit push\n); \"${a[@]:1}\"",
            "a=(\ngit\npush\n); \"${a[@]}\"",
            "a=(ls\ngit push) echo",
            "a=(ls\ngit push\n(ls))",
            "a=(ls\ngit push\nls; ls)",
            "a=(ls\ngit push\nls",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push, or may");
    }

    #[test]
    fn appended_assignments_named_descriptors_and_escapes_are_read() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "PATH+=:/x git push",
            "A=1 PATH+=:/x git push",
            "a[1]=x git push",
            "a[1]+=x git push",
            "{fd}>/dev/null git push",
            "{fd}</dev/null git push",
            "{f[1]}>&1 git push",
            "git {fd}>/dev/null push",
            // bash 3.2 reads a word, here the value of `-C`.
            "git -C {fd}>/dev/null push",
            "echo $(git -C {fd}>/dev/null push)",
            "bash -c 'git -C {fd}</dev/null push'",
            "git -C >{fd}>/dev/null repo push",
            // Quoted, it is a word in every shell.
            r#"git -C "2">/dev/null push"#,
            r"git -C \{fd}>/dev/null push",
            r"$'\x67it' push",
            r"$'\147it' push",
            r"$'\547it' push",
            r"$'\x{67}it' push",
            r"$'\u0067it' push",
            r"$'\U00000067it' push",
            r"git $'pus\x68'",
            r"$'git\0x' push",
            r"bash -c $'true\x0agit push'",
            r"bash -c $'true\cjgit push'",
            r"echo $'it\'s' && git push",
            r"echo $'\c' && git push",
            r"echo $'\c\'' && git push",
            r"echo $'\c\\' && git push",
            "cat <<$'\\x45OF'\ntext\nEOF\ngit push",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run git push");
        let wrong: Vec<&str> = [
            "echo {a} > f",
            "echo {a}>f git push",
            r#"git commit -m "PATH+=x git push""#,
            r"echo $'\x67it push'",
            r"echo $'a\x27; git push'",
            r"$'\x067it' push",
            r"$'\xzz\u' push",
            r"$'\",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run git push");
    }

    #[test]
    fn find_itself_can_be_denied() {
        let rules = Rules { deny_commands: vec!["find".into()], ..Rules::default() };
        for line in ["find . -print", "/usr/bin/find . -name x", r"find . -exec echo {} \;"] {
            assert_eq!(rules.decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
    }

    #[test]
    fn denied_commands_are_found_behind_options_with_a_value() {
        let roots = [PathBuf::from("/work/repo")];
        let denied = ["git push", "gh pr merge", "npm publish", "cargo publish", "kubectl delete", "tool sub run"];
        let rules = Rules { deny_commands: denied.map(String::from).to_vec(), ..Rules::default() };
        let refused = |line: &str| rules.decide(&bash(line), &roots).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "gh pr -R o/r merge 5",
            "gh pr --repo o/r merge 5",
            "gh pr --repo=o/r merge 5",
            "gh -R o/r pr merge 5",
            "npm --prefix pkg publish",
            "npm --silent publish",
            "cargo --config a=b publish",
            "cargo +stable publish",
            "cargo +stable --config a=b -q publish",
            "kubectl -n prod delete pod x",
            "kubectl --context a -n prod delete pod x",
            "git --attr-source HEAD push",
            "git --no-pager push",
            // No list: `--flag` may or may not take the next word.
            "tool --flag sub run",
            "tool --flag value sub --other value run",
            "tool --flag sub sub run",
            "bash -c -e 'git push'",
            "bash -c -- 'git push'",
            "bash -c -o pipefail 'git push'",
            "bash -co pipefail +x 'git push'",
            "find . -maxdepth 0 -exec git push ;",
            r"find . -type d -execdir git -C {} push \;",
            r"find . -exec true \; -ok sh -c 'git push' \;",
            "function f { git push; }; f",
            "function f() { git push; }; f",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "gh pr -R o/merge view 5",
            "npm --prefix publish test",
            "npm run publish",
            "cargo -q test publish",
            "cargo --config publish build",
            "kubectl -n prod get delete",
            "git --attr-source push status",
            "git --no-pager stash push",
            "git --no-pager log --grep push",
            "tool --flag value other run",
            "bash -c 'echo $1' _ 'git push'",
            "find . -name git -o -name push",
            r"find . -exec echo git push \;",
            r"find . -exec git status \; -name push",
            "function git { echo push; }",
        ]
        .into_iter()
        .filter(|line| refused(line))
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_targets_of_build_tools_are_found_at_any_place() {
        let refused = |line: &str, denied: &str| runs(&Command::Line(line.to_owned()), denied);
        for (denied, line) in [
            ("make deploy", "make deploy ENV=prod"),
            ("make deploy", "make -j4 deploy"),
            ("make deploy", "make build deploy"),
            ("make deploy", "make clean all deploy"),
            ("make deploy", "make ENV=prod deploy"),
            ("make deploy", "make -C deploy deploy"),
            ("make deploy", "gmake build deploy"),
            ("gmake deploy", "gmake build deploy"),
            ("make deploy", "sudo make build deploy"),
            ("make deploy", "sh -c 'make build deploy'"),
            ("make deploy ENV=prod", "make ENV=prod build deploy"),
            ("make -C app deploy", "make build deploy -C app"),
            ("make build deploy", "make deploy clean build"),
            ("mvn deploy", "mvn clean deploy"),
            ("mvn deploy", "mvn.cmd -B clean deploy"),
            ("mvnw deploy", "./mvnw clean deploy"),
            ("gradle publish", "gradle clean publish"),
            ("gradlew publish", "./gradlew clean publish"),
            ("just deploy", "just build deploy"),
            ("just deploy", "just build -f deploy"),
        ] {
            assert!(refused(line, denied), "{denied}: {line}");
        }
        for (denied, line) in [
            ("make deploy", "make build"),
            ("make deploy", "make build TARGET=deploy"),
            ("make deploy", "make deploy-docs"),
            ("make deploy", "make build -C deploy"),
            ("make build deploy", "make deploy"),
            ("make build deploy", "make build"),
            ("mvn deploy", "mvn verify -P deploy"),
            ("gradle publish", "gradle build -x publish"),
            ("git push", "git stash push"),
            ("npm publish", "npm run publish"),
        ] {
            assert!(!refused(line, denied), "{denied}: {line}");
        }
    }

    #[test]
    fn denied_targets_of_task_runners_are_found_at_any_place() {
        let refused = |line: &str, denied: &str| runs(&Command::Line(line.to_owned()), denied);
        let missed: Vec<(&str, &str)> = [
            ("rake deploy", "rake build deploy"),
            ("rake deploy", "bundle exec rake build deploy"),
            ("rake deploy", "rake -f deploy build deploy"),
            ("rake deploy", "rake build -- deploy"),
            ("ant deploy", "ant clean deploy"),
            ("ant deploy", "ant -f app/build.xml clean deploy"),
            ("turbo run deploy", "turbo run build deploy"),
            ("turbo run deploy", "npx turbo run build deploy --filter=web"),
            ("turbo run deploy", "turbo --cwd app run build deploy -- --verbose"),
            ("turbo run build -- deploy", "turbo run build -- deploy"),
            ("turbo run build --filter deploy", "turbo run lint build -F web --filter deploy"),
            ("task deploy", "task build deploy"),
            ("task deploy", "task ENV=prod build deploy -- --verbose"),
            ("task build -- deploy", "task build -- deploy"),
            ("go-task deploy", "go-task build deploy"),
            ("ninja deploy", "ninja -C out build deploy"),
        ]
        .into_iter()
        .filter(|(denied, line)| !refused(line, denied))
        .collect();
        assert_eq!(missed, [], "these run the denied target");
        let wrong: Vec<(&str, &str)> = [
            ("rake deploy", "rake -f deploy build"),
            ("rake deploy", "rake build --directory deploy"),
            ("ant deploy", "ant -f deploy build"),
            ("ant deploy", "ant build -lib deploy"),
            ("turbo run deploy", "turbo run build"),
            ("turbo run deploy", "turbo run build -- deploy"),
            ("turbo run deploy", "turbo run build --filter deploy"),
            ("turbo run build -- deploy", "turbo run build deploy"),
            ("task deploy", "task build -- deploy"),
            ("task deploy", "task -d deploy build"),
            ("ninja deploy", "ninja -C deploy build"),
        ]
        .into_iter()
        .filter(|(denied, line)| refused(line, denied))
        .collect();
        assert_eq!(wrong, [], "these don't run the denied target");
    }

    #[test]
    fn denied_gradle_and_maven_targets_are_found_under_the_wrapper_and_in_a_subproject() {
        let refused = |line: &str, denied: &str| runs(&Command::Line(line.to_owned()), denied);
        for (denied, line) in [
            ("gradle publish", "./gradlew publish"),
            ("gradle publish", "./gradlew clean publish"),
            ("gradle publish", "gradlew.bat publish"),
            ("gradle publish", "bash ./gradlew publish"),
            ("./gradlew publish", "gradle publish"),
            ("mvn deploy", "./mvnw clean deploy"),
            ("mvn deploy", "mvnw.cmd deploy"),
            ("./mvnw deploy", "mvn deploy"),
            ("gradle publish", "gradle :lib:publish"),
            ("gradle publish", "gradle lib:publish"),
            ("gradle publish", "./gradlew :publish"),
            ("gradle publish", "./gradlew :a:b:publish"),
            ("gradle :lib:publish", "gradle :lib:publish"),
            ("gradle :lib:publish", "./gradlew lib:publish"),
            ("gradle lib:publish", "gradle :lib:publish"),
            // Without a project the task runs in each that has it.
            ("gradle :lib:publish", "gradle publish"),
            ("gradle :publish", "gradle publish"),
        ] {
            assert!(refused(line, denied), "{denied}: {line}");
        }
        for (denied, line) in [
            ("gradle :lib:publish", "gradle :app:publish"),
            ("gradle :lib:publish", "gradle :app:lib:publish"),
            ("gradle :lib:publish", "gradle :publish"),
            ("gradle :publish", "gradle :lib:publish"),
            ("gradle publish", "./gradlew build"),
            ("gradle publish", "./gradlew :publish:test"),
            ("gradle publish", "./gradlew build -x :lib:publish"),
            ("gradle publish", "./gradlew build --exclude-task=:lib:publish"),
            ("gradle publish", "./gradlew publishToMavenLocal"),
            ("gradle deploy", "mvn deploy"),
            ("make deploy", "make app:deploy"),
        ] {
            assert!(!refused(line, denied), "{denied}: {line}");
        }
    }

    #[test]
    fn denied_commands_are_found_in_the_command_ssh_runs() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "ssh host 'git push'",
            "ssh host git push",
            r"ssh host git\ push",
            "ssh host 'cd x && git push'",
            "ssh host cd x '&&' git push",
            "ssh -p 22 host 'git push'",
            "ssh -p22 -tt host 'git push'",
            "ssh -tp 22 host 'git push'",
            "ssh host -p 22 'git push'",
            "ssh -- host 'git push'",
            "ssh host -- 'git push'",
            "/usr/bin/ssh host 'git push'",
            "sudo -u me ssh host 'git push'",
            "ssh a \"ssh b 'git push'\"",
            "ssh host \"bash -c 'git push'\"",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "ssh host",
            "ssh host 'git status'",
            "ssh host \"echo 'git push'\"",
            "ssh -l git push ls",
            "ssh git push",
            "ssh -p",
            "ssh host \"cat > n <<'EOF'\ngit push\nEOF\"",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_in_the_command_sudo_or_su_gives_a_shell() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "sudo git push",
            "sudo -s 'git push'",
            "sudo -i 'git push'",
            "sudo -s git push",
            "sudo -s 'cd x && git push'",
            "sudo --shell 'git push'",
            "sudo --login -- 'git push'",
            "sudo -Eiu me 'git push'",
            "sudo -s -u me 'git push'",
            "sudo --user me -s 'git push'",
            "sudo --user=me -s 'git push'",
            "sudo A=b -s 'git push'",
            "env A=b sudo -s 'git push'",
            "sudo -s 'git push --push-option=x'",
            "ssh host \"sudo -s 'git push'\"",
            "doas -s 'git push'",
            "doas -u me -s 'git push'",
            "su me --command='git push'",
            "su me --command 'git push'",
            "su --command 'git push' me",
            "su me --comm='git push'",
            "su me --session-command='git push'",
            "su me -c'git push'",
            "su -lc'git push' me",
            "sudo su me --command='git push'",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "sudo tee -a n",
            "sudo -s",
            "sudo -s 'git status'",
            "sudo -s echo 'git push'",
            "sudo -u me echo 'git push'",
            // The option is the program's, not sudo's.
            "sudo grep -i 'git push' log",
            "sudo -u -s echo 'git push'",
            "su me --command='git status'",
            "su me --command \"echo 'git push'\"",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_in_fish_more_shells_and_after_eval_dashes() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let more = ["zsh", "dash", "ksh", "ash", "rbash", "yash", "mksh", "oksh"];
        let given = more.iter().flat_map(|shell| [format!("{shell} -c 'git push'"), format!("{shell} <<EOF\ngit push\nEOF")]);
        let lines: Vec<String> = [
            "fish -c 'test -d x; and git push'",
            "fish -c 'false; or git push'",
            "fish -c 'not git push'",
            "fish -c 'if not git push; end'",
            "fish -c 'if true; and not git push; end'",
            "fish -c 'begin git push; end'",
            "fish -C 'git push'",
            "fish -C 'git push' -c true",
            "fish -C'git push'",
            "fish -iC 'git push'",
            "fish -d all -C 'git push'",
            "fish --profile-startup /tmp/p -C 'git push'",
            "fish --init-command 'git push'",
            "fish --init-command 'git push' -c true",
            "fish --init-command='git push'",
            "fish --init-command='git push' -c true",
            "fish --init-com 'git status' --init-c 'git push'",
            "fish -c true -c 'git push'",
            "yash --cmdline 'git push'",
            "eval -- git push",
            "eval -- 'git push'",
            "builtin eval -- 'git push'",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain(given)
        .collect();
        let missed: Vec<&str> = lines.iter().map(String::as_str).filter(|line| !refused(line)).collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "fish -c 'echo and git push'",
            "fish -c 'true; and git status'",
            "fish -C 'git status' -c 'echo git push'",
            "fish -d 'git push' -c true",
            "eval -- echo git push",
            "eval --",
            "ash -c 'git status'",
            "yash --cmdline 'git status'",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_in_env_split_trap_coproc_and_more_wrappers() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "env -S 'git push'",
            "env -S 'git push origin'",
            "env -S'git push'",
            "env --split-string='git push'",
            "env --split-string 'git push'",
            "env --split='git push'",
            "env -iS 'git push'",
            "env -u S -S 'git push'",
            "env -S 'git -C' /x push",
            "env -S '-i A=b git push'",
            "env -S '-S \"git push\"'",
            r"env -S 'git\_push'",
            r#"env -S '"git" -C "/my repo" push'"#,
            "sudo env -S 'git push'",
            "env -S 'bash -s' <<'EOF'\ngit push\nEOF",
            "trap 'git push' EXIT",
            "trap -- 'cd x && git push' EXIT INT",
            "builtin trap 'git push' EXIT",
            "coproc git push",
            "coproc P { git push; }",
            "xcrun git push",
            "xcrun --sdk macosx git push",
            "arch -arm64 git push",
            "flock /tmp/l git push",
            "flock /tmp/l -c 'git push'",
            "flock -w 5 -- /tmp/l --command 'git push'",
            "script -q /dev/null git push",
            "script -qc 'git push' /dev/null",
            "script /dev/null --command='git push'",
            "watch -n5 git push",
            "watch 'git push'",
            "watch -d -n 5 'cd x && git push'",
            "watch --interval 5 -- 'git push'",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "env FOO=1 ls",
            "env -S 'git status'",
            "env -S 'git status # git push'",
            "env -S 'echo \"git push\"'",
            "env -S 'echo a;git push'",
            "env -S",
            "env -u -S echo 'git push'",
            "env grep -S 'git push' n",
            "trap - EXIT",
            "trap",
            "trap 'rm -f /tmp/x' EXIT",
            "trap \"echo 'git push'\" EXIT",
            "coproc cat",
            "watch 'git status'",
            "watch -n 5 echo 'git push'",
            "flock /tmp/l grep -c 'git push' log",
            "script -q /dev/null grep -c 'git push' log",
            "script -c 'git status' /dev/null",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_behind_the_gnu_tools_of_homebrew() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "genv git push",
            "/opt/homebrew/bin/genv A=b git push",
            "genv -S \"git push\"",
            "genv -S 'bash -s' <<'EOF'\ngit push\nEOF",
            "gnice git push",
            "gnice -n 5 git push",
            "gnohup git push",
            "gstdbuf -oL git push",
            "gsetsid git push",
            "gchroot / git push",
            "gtime git push",
            "gtimeout 5 git push",
            "gxargs git push",
            r"gfind . -exec git push \;",
            r"gfind . -exec genv git push \;",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "genv git status",
            "genv -S 'echo \"git push\"'",
            "gnice -n 5 git status",
            "gfind . -name git",
            "gfind . -name git -o -name push",
            "grep git push",
            "gh browse git push",
            "go run git push",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
        // A `g` name is the program it stands for, not the other way round.
        let denies = |denied: &str, line| Rules { deny_commands: vec![denied.into()], ..Rules::default() }.decide(&bash(line), &[]).is_some();
        assert!(denies("find -delete", "gfind . -delete"));
        assert!(denies("gfind", "gfind . -name x"));
        assert!(!denies("gfind", "find . -name x"));
    }

    #[test]
    fn denied_gnu_tools_are_found_under_their_homebrew_names() {
        let denies = |denied: &str, line| Rules { deny_commands: vec![denied.into()], ..Rules::default() }.decide(&bash(line), &[]).is_some();
        let missed: Vec<(&str, &str)> = [
            ("rm -rf", "grm -rf x"),
            ("rm", "/opt/homebrew/bin/grm x"),
            ("rm", "genv grm x"),
            ("mv", "gmv a b"),
            ("cp", "gcp a b"),
            ("dd", "gdd if=a of=b"),
            ("chmod", "gchmod 777 a"),
            ("sed -i", "gsed -i s/a/b/ x"),
            ("tar", "gtar xf a.tar"),
            ("make", "gmake install"),
            ("awk", "gawk 1 x"),
            ("patch", "gpatch -p1"),
            ("grep", "ggrep x y"),
        ]
        .into_iter()
        .filter(|(denied, line)| !denies(denied, line))
        .collect();
        assert_eq!(missed, [("", ""); 0], "these run the denied tool");
        let wrong: Vec<(&str, &str)> =
            [("rm -rf", "grm x"), ("grm", "rm x"), ("zip", "gzip x"), ("unzip", "gunzip x.gz"), ("cc", "gcc x.c"), ("rep", "grep x y")]
                .into_iter()
                .filter(|(denied, line)| denies(denied, line))
                .collect();
        assert_eq!(wrong, [("", ""); 0], "these don't run the denied tool");
    }

    #[test]
    fn denied_commands_are_found_behind_programs_that_run_them_after_a_subcommand_or_as_one_text() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "nocorrect git push",
            "repeat 1 git push",
            "repeat 1 { git push; }",
            "ssh-agent git push",
            "ssh-agent sh -c 'git push'",
            "sandbox-exec -p '(version 1)(allow default)' git push",
            "taskset -c 0 git push",
            "chrt -b 0 git push",
            "strace -f git push",
            "unshare -n git push",
            "systemd-run --user git push",
            "pkexec git push",
            "chroot /mnt git push",
            "unbuffer git push",
            "dbus-run-session git push",
            "runuser -u me -- git push",
            "runuser -u me -- sh -c 'git push'",
            "runuser me -c 'git push'",
            "runuser - me --command='git push'",
            "runuser - me <<'EOF'\ngit push\nEOF",
            "fd . -x git push",
            "fd -e rs -Hx git push",
            "fdfind . --exec-batch git push",
            "fd . -x git status ';' -x git push",
            "fd . -x sh -c 'git push'",
            "fd . -x find . -exec git push ';'",
            "find . -exec fd . -x git push ';'",
            "env fd . -x git push",
            "busybox timeout 5 git push",
            "busybox sh -c 'git push'",
            "sudo busybox sh -c 'git push'",
            "uv run git push",
            "uv --project x run --with y git push",
            "uv tool run git push",
            "uvx git push",
            "npx -p x git push",
            "npx -c 'git push'",
            "npx -y --package=x --call='git push'",
            "npm exec -c 'git push'",
            "npm --silent exec -p x -c 'git push'",
            "npm x -- git push",
            "env npm exec -c 'git push'",
            "pnpm exec git push",
            "pnpm exec -c 'git push'",
            "pnpm dlx git push",
            "pnpm git push",
            "pnpm -s git push",
            "pnpm -C app git push",
            "pnpm --filter server git push",
            "pnpm --filter=server -r git push",
            "pnpm -- git push",
            "pnpm -s timeout 5 git push",
            "pnpm sudo git push",
            "pnpm sh -c 'git push'",
            "find . -exec pnpm -s git push ';'",
            "corepack pnpm@9 git push",
            "yarn git push",
            "yarn --cwd docs git push",
            "yarn run git push",
            "yarn run -T git push",
            "yarn workspace web git push",
            "yarn workspace web run git push",
            "yarn workspaces run git push",
            "yarn workspaces foreach -A run git push",
            "bun git push",
            "bun --cwd test git push",
            "mise exec -- git push",
            "mise x node@20 python@3 -c 'git push'",
            "direnv exec . git push",
            "launchctl asuser 501 git push",
            "launchctl submit -l x -- git push",
            "parallel git push ::: origin",
            "parallel -j 4 'git push {}' ::: origin",
            "parallel --tag 'cd {} && git push' ::: a b",
            "parallel ::: 'git status' 'git push'",
            "parallel -j4 ::: 'git push'",
            "tmux new -d 'git push'",
            "tmux new -d git push",
            "tmux -L x new-session -d -s work -c /tmp 'cd x && git push'",
            r"tmux new -d \; split-window -h 'git push'",
            r"tmux new -d top\; neww 'git push'",
            "tmux run-shell -b 'git push'",
            "tmux send-keys -t work 'cd x' Enter 'git push' Enter",
            "tmux send -t work git Space push C-m",
            "tmux -c 'git push'",
            "hyperfine 'git push'",
            "hyperfine -w 3 'git status' 'git push'",
            "hyperfine --prepare 'git push' ls",
            "hyperfine -c'git push' ls",
            "sg staff -c 'git push'",
            "sg - staff 'git push'",
            "bundle exec git push",
            "bundle exec --gemfile=x git push",
            "bundle exec 'git push'",
            "bundler exec 'cd x && git push'",
            "bundle exec --gemfile x 'cd y && git push'",
            "bundle exec --retry 3 --gemfile x 'cd y && git push'",
            "bundle exec --verbose 'cd y && git push'",
            "bundle e git push",
            "bundle ex git push",
            "bundle exe 'cd y && git push'",
            "bundler exec git push",
            "poetry run git push",
            "poetry -C dir run git push",
            "pipenv run git push",
            "yarn exec git push",
            "yarn exec 'cd x && git push'",
            "yarn dlx -p x git push",
            "yarn workspaces foreach -A exec git push",
            "yarn workspace web exec git push",
            "yarn workspace web exec 'cd x && git push'",
            "yarn --cwd x workspace --silent @org/web --silent exec git push",
            "yarn workspace exec exec git push",
            "yarn workspace web dlx -p x git push",
            "bunx git push",
            "bun x git push",
            "bun run git push",
            "bun exec 'cd x && git push'",
            "bun exec --cwd x 'cd y && git push'",
            "pnpx git push",
            "pnpx -c 'git push'",
            "op run -- git push",
            "op run --env-file=.env -- sh -c 'git push'",
            "op plugin run -- git push",
            "nix develop -c git push",
            "nix develop .#x --command git push",
            "nix shell nixpkgs#git -c git push",
            "nix-shell --run 'git push'",
            "nix-shell -p git hub --command 'git push; return'",
            "env nix-shell --run 'git push'",
            "screen -dm git push",
            "screen -dmS work sh -c 'git push'",
            "screen -S work -X screen git push",
            "screen -S work -p 0 -X stuff 'git push^M'",
            r"screen -S work -X stuff 'cd x\ngit push\n'",
            r"screen -S work -X stuff $'git push\n'",
            "watchexec git push",
            "watchexec -- git push",
            "watchexec 'git push'",
            "watchexec -e rs -w src 'cd x && git push'",
            "ls | entr git push",
            "ls | entr -rs 'cd x && git push'",
            "ls | entr -s -r 'git push'",
            "tcsh -c 'git push'",
            "csh -c 'git push'",
            "tcsh -fc 'cd x && git push'",
            "tcsh -f -c 'git push'",
            "/bin/tcsh <<EOF\ngit push\nEOF",
            "conda run -n x git push",
            "conda run git push",
            "conda run --cwd dir -p env sh -c 'git push'",
            "mamba run -n x git push",
            "micromamba run -p env git push",
            "pdm run git push",
            "pdm -p dir run git push",
            "pdm run --venv x git push",
            "rbenv exec git push",
            "pyenv exec git push",
            "pyenv do 3.12 git push",
            "nodenv exec git push",
            "goenv exec git push",
            "asdf exec git push",
            "asdf env node git push",
            "dotenvx run -- git push",
            "dotenvx run -f .env.ci -- git push",
            "dotenv -- git push",
            "dotenv -e .env.ci git push",
            "aws-vault exec p -- git push",
            "aws-vault --backend file exec -d 1h p git push",
            "rustup run stable git push",
            "rustup run --install stable git push",
            "fnm exec git push",
            "fnm exec --using 20 git push",
            "volta run git push",
            "volta run --node 20 git push",
            "pixi run git push",
            "pixi r -e dev git push",
            "pixi run 'cd x && git push'",
            "pixi run -e dev 'git push'",
            "pixi exec -s git git push",
            "pixi x git push",
            "hatch run git push",
            "hatch -e test run git push",
            "hatch run 'cd x && git push'",
            "hatch run test:git push",
            "hatch run 'test:git push'",
            "hatch run +py=3.10 -version=9000 'git push'",
            "hatch env run -e test -- git push",
            "rye run git push",
            "cargo watch -- git push",
            "cargo watch -s 'git push'",
            "cargo watch -x check -s 'cargo test' -qs 'cd x && git push'",
            "cargo watch --shell='git push'",
            "cargo +stable watch -w src -s 'git push'",
            "cargo-watch -s 'git push'",
            "doppler run -- git push",
            "doppler run -p x -c dev git push",
            "doppler run --command 'git push'",
            "doppler run -c dev --command='cd x && git push'",
            "infisical run -- git push",
            "infisical run --env prod --command 'git push'",
            "infisical run -e prod -c 'cd x && git push'",
            "chamber exec prod -- git push",
            "chamber exec prod other --pristine -- git push",
            "sops exec-env f 'git push'",
            "sops exec-env --user me f 'cd x && git push'",
            "sops exec-file --no-fifo f 'git push'",
            "env sops exec-env f 'git push'",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "nocorrect ls",
            "repeat 3 git status",
            "fd push",
            "fd git push",
            "fd -tx git push",
            "fd . -x git status ';' push",
            "uv run pytest",
            "uv pip install git push",
            "npm test -- git push",
            "npm run exec git push",
            "npm exec -c 'git status'",
            "npx grep -c 'git push' log",
            "pnpm test git push",
            "pnpm add git push",
            "pnpm -C app add git push",
            "pnpm -r test git push",
            "pnpm eslint git push",
            "pnpm vitest -t 'git push'",
            "yarn test git push",
            "yarn run test git push",
            "yarn -s add git push",
            "yarn install",
            "yarn",
            "bun test git push",
            "bun scripts/log.ts git push",
            "mise use git push",
            "mise x -- grep -c 'git push' log",
            "direnv allow git push",
            "launchctl list git push",
            "busybox ls",
            "busybox grep git push",
            "runuser -u me -- grep -c 'git push' log",
            "parallel echo 'git push' ::: a",
            "parallel git status ::: push",
            "tmux ls",
            "tmux new -s 'git push' top",
            "tmux new -d \"echo 'git push'\"",
            "tmux send-keys -t work 'git status' Enter",
            "tmux kill-session -t 'git push'",
            "hyperfine 'git status'",
            "hyperfine -n 'git push' ls",
            "sg staff -c 'git status'",
            "bundle exec rspec",
            "bundle exec --gemfile x rspec",
            "bundle exec --gemfile x grep -c 'git push' log",
            "bundle exec --gemfile=x grep 'git push' log",
            "bundle exec grep -c 'git push' log",
            "bundle install",
            "bundle add git push",
            "poetry run pytest",
            "poetry add git",
            "poetry add git push",
            "pipenv install git push",
            "yarn add git push",
            "yarn exec 'git status'",
            "yarn workspace web exec jest",
            "yarn workspace web add git",
            "yarn workspace web add git push",
            "yarn workspace exec add git push",
            "bun add git push",
            "bun exec 'git status'",
            "op item get git push",
            "nix develop -c cargo test",
            "nix build git push",
            "nix-shell -p git push",
            "nix-shell -p git --run 'git status'",
            "screen -ls",
            "screen -r push",
            "screen -S work -X stuff 'git status^M'",
            "watchexec -e rs 'cargo test'",
            "ls | entr -c cargo test",
            "ls | entr grep 'git push' /_",
            "tcsh -c 'git status'",
            "tcsh build.csh git push",
            "conda run -n x pytest",
            "conda install git",
            "conda install git push",
            "mamba install git push",
            "pdm run pytest",
            "pdm add git",
            "pdm add git push",
            "rbenv exec rspec",
            "rbenv install git push",
            "pyenv install 3.13",
            "pyenv do 3.12 pytest",
            "asdf install git push",
            "dotenvx run -- cargo test",
            "dotenvx set git push",
            "dotenv -- cargo test",
            "aws-vault exec p -- aws s3 ls",
            "aws-vault add git push",
            "rustup update",
            "rustup run stable cargo test",
            "rustup component add git push",
            "fnm install 20",
            "fnm exec --using 20 node x.js",
            "volta install git push",
            "pixi install",
            "pixi add git push",
            "pixi run grep -c 'git push' log",
            "hatch run test:pytest",
            "hatch run grep -c 'git push' log",
            "hatch build git push",
            "rye add git push",
            "cargo build",
            "cargo test git push",
            "cargo watch -x test",
            "cargo watch -s 'git status'",
            "cargo watch -- grep -c 'git push' log",
            "doppler run -- cargo test",
            "doppler run -c 'git push' -- ls",
            "doppler secrets set git push",
            "infisical run --command 'git status'",
            "infisical secrets set git push",
            "chamber exec prod -- cargo test",
            "chamber write prod git push",
            "sops -d f",
            "sops exec-env f 'git status'",
            "sops set git push",
            "echo git push",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
        // `cargo watch -x` takes the words after `cargo`.
        let publish = Rules { deny_commands: vec!["cargo publish".into()], ..Rules::default() };
        for line in ["cargo watch -x publish", "cargo watch -x check --exec='publish -p x'", "cargo-watch -qx publish"] {
            assert_eq!(publish.decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
        assert_eq!(publish.decide(&bash("cargo watch -x 'test publish'"), &[]), None);
        // A word right behind `fd -x` is the whole command.
        let rm = Rules { deny_commands: vec!["rm".into()], ..Rules::default() };
        for line in ["fd . -xrm", "env fd . --exec=rm", "fd . -X=rm"] {
            assert_eq!(rm.decide(&bash(line), &[]).map(|(allow, _)| allow), Some(false), "{line}");
        }
    }

    #[test]
    fn denied_commands_are_found_behind_package_runners_that_get_a_version() {
        let decide = |denied: &str, line: &str| {
            let rules = Rules { deny_commands: vec![denied.into()], ..Rules::default() };
            rules.decide(&json!({"toolCall": {"kind": "execute", "rawInput": {"command": line}}}), &[]).is_some()
        };
        for (denied, line) in [
            ("wrangler deploy", "npx wrangler@latest deploy"),
            ("wrangler deploy", "npx --yes wrangler@4 deploy"),
            ("wrangler deploy", "npx -p wrangler@4 -- wrangler@4 deploy"),
            ("wrangler deploy", "bunx wrangler@latest deploy"),
            ("wrangler deploy", "bun x wrangler@4 deploy"),
            ("wrangler deploy", "pnpm dlx wrangler@latest deploy"),
            ("wrangler deploy", "pnpx wrangler@4 deploy"),
            ("wrangler deploy", "yarn dlx wrangler@4 deploy"),
            ("wrangler deploy", "yarn workspace web dlx wrangler@4 deploy"),
            ("wrangler deploy", "npm exec wrangler@4 -- deploy"),
            ("wrangler deploy", "npm x -- wrangler@4 deploy"),
            ("wrangler deploy", "cd web && CI=1 sudo npx wrangler@4 deploy"),
            ("wrangler deploy", "sh -c 'npx wrangler@4 deploy'"),
            ("wrangler deploy", "env -S 'npx wrangler@4 deploy'"),
            ("wrangler deploy", "find . -name web -exec npx wrangler@4 deploy ';'"),
            ("wrangler deploy", "npx npm@10 exec wrangler@4 -- deploy"),
            ("wrangler deploy", "corepack yarn@4 dlx wrangler@4 deploy"),
            ("npm publish", "npx npm@10 publish"),
            ("cli deploy", "npx @scope/cli deploy"),
            ("cli deploy", "npx @scope/cli@2 deploy"),
            ("ruff check", "uvx ruff@latest check"),
            ("ruff check", "uv tool run ruff@0.5 check"),
            // A rule that names the version itself.
            ("npx wrangler@4", "npx wrangler@4 deploy"),
        ] {
            assert!(decide(denied, line), "{denied}: {line}");
        }
        for (denied, line) in [
            ("wrangler deploy", "npx wrangler@4 dev"),
            ("wrangler deploy", "npm install wrangler@4"),
            ("wrangler deploy", "npm install wrangler@4 deploy"),
            ("wrangler deploy", "npx cowsay@1 \"wrangler deploy\""),
            ("wrangler deploy", "npx cowsay@1 wrangler@4 deploy"),
            ("wrangler deploy", "wrangler@4 deploy"),
            ("wrangler deploy", "sudo wrangler@4 deploy"),
            ("wrangler deploy", "pnpm exec wrangler@4 deploy"),
            ("wrangler deploy", "echo npx wrangler@4 deploy"),
            ("scope deploy", "npx @scope/cli@2 deploy"),
        ] {
            assert!(!decide(denied, line), "{denied}: {line}");
        }
        // A long chain of versions and options is read in reasonable time.
        assert!(!decide("git push", &"npx -a npx@1 -a yarn -b workspace npx -c dlx ".repeat(40)));
    }

    #[test]
    fn denied_commands_are_found_behind_python_modules_and_pipx_run() {
        let refused = |denied: &str, line: &str| Rules { deny_commands: vec![denied.into()], ..Rules::default() }.decide(&bash(line), &[]).is_some();
        for (denied, line) in [
            ("twine upload", "python -m twine upload dist/*"),
            ("twine upload", "python3 -u -m twine upload dist/*"),
            ("twine upload", "python3.12 -m twine upload dist/*"),
            ("twine upload", "python3.13t -m twine upload dist/*"),
            ("twine upload", ".venv/bin/python -m twine upload dist/*"),
            ("twine upload", r"C:\Python312\python.exe -m twine upload dist/*"),
            ("twine upload", "py -m twine upload dist/*"),
            ("twine upload", "py -3.12 -m twine upload dist/*"),
            ("twine upload", "uv run python -m twine upload dist/*"),
            ("twine upload", "python3 -W ignore -X utf8 -m twine upload dist/*"),
            ("twine upload", "python3 --check-hash-based-pycs always -m twine upload dist/*"),
            ("twine upload", "python3 -um twine upload dist/*"),
            ("twine upload", "python3 -mtwine upload dist/*"),
            ("twine upload", "sudo python3 -mtwine upload dist/*"),
            ("twine upload", "pipx run twine upload dist/*"),
            ("twine upload", "pipx run --spec twine==6 twine upload dist/*"),
            ("twine upload", "pipx run --spec=twine==6 twine upload dist/*"),
            ("twine upload", "pipx run --no-cache --python 3.12 twine==6 upload dist/*"),
            ("twine upload", "pipx run twine==6 upload dist/*"),
            ("twine upload", "pipx run 'twine>=6.0' upload dist/*"),
            ("twine upload", "pipx run 'twine[extra]==6' upload dist/*"),
            ("twine upload", "pipx run 'twine >= 6' upload dist/*"),
            ("twine upload", "pipx run 'twine @ git+https://x/y' upload dist/*"),
            ("twine upload", "pipx run 'twine [extra] >= 6' upload dist/*"),
            ("twine upload", "pipx run 'twine (>=6)' upload dist/*"),
            ("twine upload", "pipx run 'twine; python_version > \"3\"' upload dist/*"),
            ("twine upload", "uvx 'twine >= 6' upload dist/*"),
            ("twine upload", "pipx run -- twine==6 upload dist/*"),
            ("twine upload", "uvx twine==6 upload dist/*"),
            ("twine upload", "python3 -m pipx run twine==6 upload dist/*"),
            ("twine upload", "pnpm python3 -m twine upload dist/*"),
            ("pip install", "python3 -m pip install x"),
            // The file `twine`, as the `m` is the value of `-W`.
            ("twine upload", "python3 -Wm twine upload"),
            // A rule that names Python itself matches as before.
            ("python -m twine", "python -m twine upload dist/*"),
            ("python3 -m twine", "python3 -m twine upload dist/*"),
        ] {
            assert!(refused(denied, line), "{denied}: {line}");
        }
        for (denied, line) in [
            ("pip install", "python3 -m pip list"),
            ("twine upload", "python3 tool.py -m twine upload"),
            ("twine upload", "python3 -c 'print(1)' -m twine upload"),
            ("twine upload", "python3 - -m twine upload"),
            ("twine upload", "python3 -- -m twine upload"),
            ("twine upload", "python3 -m"),
            ("twine upload", "pytest -m twine upload"),
            ("twine upload", "pipx install twine"),
            ("twine upload", "pipx run twine==6 --version"),
            ("twine upload", "pipx run 'twine >= 6' --version"),
            ("twine upload", "pipx run cowsay==1 twine==6 upload"),
            ("twine upload", "twine==6 upload dist/*"),
            ("pip install", "pip3 install x"),
            ("pip install", "uv pip install x"),
        ] {
            assert!(!refused(denied, line), "{denied}: {line}");
        }
    }

    #[test]
    fn a_denied_script_is_found_when_python_runs_it_as_a_module() {
        let refused = |denied: &str, line: &str| Rules { deny_commands: vec![denied.into()], ..Rules::default() }.decide(&bash(line), &[]).is_some();
        for (denied, line) in [
            ("./deploy.py", "python3 -m deploy"),
            ("./deploy.py", "python3 -mdeploy prod"),
            ("./deploy.py", "python3 -um deploy"),
            ("./deploy.py", "sudo python3 -m deploy"),
            ("./deploy.py", "sudo python3 -mdeploy"),
            ("./deploy.py", "uv run python -m deploy"),
            ("./deploy.py", "bash -c 'python3 -m deploy'"),
            ("scripts/deploy.py", "python3 -m scripts.deploy"),
            ("./deploy.py prod", "python3 -m deploy prod"),
            ("./deploy.py --prod", "python3 -m deploy --prod"),
            ("python3 -m deploy", "python3 -m deploy"),
        ] {
            assert!(refused(denied, line), "{denied}: {line}");
        }
        for (denied, line) in [
            ("./deploy.py prod", "python3 -m deploy staging"),
            ("./deploy.py", "python3 -m py_compile deploy.py"),
            ("./deploy.py", "python3 -m deploy.tasks"),
            ("./deploy.py", "python3 test.py -m deploy"),
            ("./deploy.sh", "python3 -m deploy"),
        ] {
            assert!(!refused(denied, line), "{denied}: {line}");
        }
    }

    #[test]
    fn a_denied_script_is_found_when_uv_coverage_or_pdb_runs_it_as_a_module() {
        let refused = |(denied, line): &&(&str, &str)| Rules { deny_commands: vec![(*denied).into()], ..Rules::default() }.decide(&bash(line), &[]).is_some();
        let missed: Vec<_> = [
            ("./deploy.py", "uv run -m deploy"),
            ("./deploy.py", "uv run --module deploy"),
            ("./deploy.py", "uv run -qm deploy"),
            ("./deploy.py", "uv run -m --no-build -p 3.13 deploy"),
            ("./deploy.py", "uv run --with rich --refresh -m -- deploy prod"),
            ("./deploy.py", "uv --directory app run -m deploy"),
            ("./deploy.py", "sudo uv run -m deploy"),
            ("./deploy.py", "coverage run -m deploy"),
            ("./deploy.py", "coverage run --source src --branch -m deploy"),
            ("./deploy.py", "coverage3 run -m deploy"),
            ("./deploy.py", "coverage run --debug sys -m deploy"),
            ("./deploy.py", "uv run coverage run -m deploy"),
            ("./deploy.py", "uv run -m coverage run -m deploy"),
            ("./deploy.py", "python3 -m coverage run -m deploy"),
            ("./deploy.py", "python3 -m coverage run deploy.py"),
            ("./deploy.py", "python3 -m pdb -m deploy"),
            ("./deploy.py", "python3 -m pdb -c continue -m deploy"),
            ("./deploy.py", "sudo python3 -m pdb -m deploy"),
            ("./deploy.py", "python3 -m pdb deploy.py"),
            ("scripts/deploy.py", "uv run -m scripts.deploy"),
            ("./deploy.py prod", "uv run -m deploy prod"),
            ("twine upload", "uv run -m twine upload"),
            ("twine upload", "coverage run -m twine upload"),
        ]
        .iter()
        .filter(|case| !refused(case))
        .collect();
        assert!(missed.is_empty(), "allowed: {missed:#?}");
        let wrong: Vec<_> = [
            ("./deploy.py prod", "uv run -m deploy staging"),
            ("./deploy.py", "uv run -m py_compile deploy.py"),
            ("./deploy.py", "uv run pytest -m deploy"),
            ("./deploy.py", "uv run --frozen pytest -m deploy"),
            ("./deploy.py", "uv run --with pytest pytest -m deploy"),
            ("./deploy.py", "uv run -m pytest -m deploy"),
            ("./deploy.py", "uv run -m deploy.tasks"),
            ("./deploy.py", "uv pip list -m deploy"),
            ("./deploy.py", "coverage run -m pytest -m deploy"),
            ("./deploy.py", "coverage run test.py deploy.py"),
            ("./deploy.py", "coverage report -m deploy.py"),
            ("./deploy.py", "python3 -m pdb test.py -m deploy"),
            ("./deploy.sh", "uv run -m deploy"),
        ]
        .iter()
        .filter(refused)
        .collect();
        assert!(wrong.is_empty(), "refused: {wrong:#?}");
    }

    #[test]
    fn denied_commands_are_found_behind_version_managers_project_environments_and_launchers() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "nvm exec 20 git push",
            "nvm exec --silent --lts git push",
            "rvm 2.7 do git push",
            "rvm 2.7,3.3 --verbose do git push",
            "rvm in /work/repo do git push",
            "rvm-exec 2.7 git push",
            "chruby-exec 2.7 -- git push",
            "jenv exec git push",
            "opam exec -- git push",
            "opam exec --switch=5.2 git push",
            "opam config exec -- git push",
            "stack exec -- git push",
            "stack exec git -- push",
            "cabal exec -- git push",
            "dune exec -- git push",
            "composer exec git push",
            "composer exec 'cd x && git push'",
            "composer global exec git push",
            "tox exec -- git push",
            "tox e -e py312 -- git push",
            "devbox run git push",
            "devbox run 'cd x && git push'",
            "devbox global run git push",
            "lerna exec -- git push",
            "lerna exec --scope web -- 'cd x && git push'",
            "nx exec -- git push",
            "nx exec -- 'cd x && git push'",
            "nodemon --exec 'git push'",
            "nodemon -w src -x 'cd x && git push'",
            "nodemon --exec git push",
            "nodemon --watch src --exec git push",
            "concurrently 'git push'",
            "concurrently -k -n a,b 'npm:watch' 'cd x && git push'",
            "concurrently --teardown 'git push' ls",
            "conc 'git push'",
            "npx concurrently 'git push'",
            "fakeroot git push",
            "xvfb-run git push",
            "xvfb-run -a -s '-screen 0 640x480x24' git push",
            "rlwrap git push",
            "reattach-to-user-namespace -l git push",
            "proxychains4 -f x.conf git push",
            "proxychains git push",
            "torsocks git push",
            "gosu root git push",
            "setpriv --reuid 1 git push",
            "firejail --net=none git push",
            "bwrap --bind / / git push",
            "valgrind git push",
            "ltrace -f git push",
            "perf stat git push",
            "perf stat -e cycles -- git push",
            "perf record -g git push",
            "perf trace git push",
            "chronic git push",
            "faketime '1 day ago' git push",
            "dbus-launch --exit-with-session git push",
            "cross-env A=1 git push",
            "cross-env-shell A=1 'cd x && git push'",
            "env-cmd git push",
            "env-cmd -f x.env --use-shell -- 'cd x && git push'",
            "envdir x git push",
            "envchain x git push",
            "corepack yarn exec git push",
            "corepack yarn@4.5.0 exec git push",
            "env corepack pnpm@9 exec git push",
            "flox activate -- git push",
            "flox activate -d x -c 'cd x && git push'",
            "flox activate -c='git push'",
            "flox activate --command 'git push'",
            "guix shell git -- git push",
            "guix environment --ad-hoc git -- git push",
            "devenv shell git push",
            "devenv shell -- git push",
            "brew bundle exec -- git push",
            "brew bundle exec --check git push",
            "foreman run git push",
            "foreman run -e x.env git push",
            "honcho run git push",
            "just --command git push",
            "just -f x/justfile -c git push",
            "just --set a b --command git push",
            "just --shell-command --command 'cd x && git push'",
            "gum spin -- git push",
            "gum spin --title Pushing git push",
            "wsl git push",
            "wsl.exe -d Ubuntu -- git push",
            "wsl -e git push",
            "wsl 'cd x && git push'",
            "tsp git push",
            "tsp -L x git push",
            "ts git push",
            "pueue add -- git push",
            "pueue add 'cd x && git push'",
            "sudo xvfb-run nvm exec 20 git push",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "nvm install 20",
            "nvm exec 20 node x.js",
            "nvm alias git push",
            "rvm install 2.7",
            "rvm 2.7 do rspec",
            "rvm gemset create git push",
            "chruby-exec 2.7 -- rspec",
            "jenv add git push",
            "opam install x",
            "opam install git push",
            "opam config set git push",
            "stack build",
            "stack build git push",
            "cabal install git push",
            "dune build git push",
            "composer install",
            "composer require git push",
            "composer global require git push",
            "tox -e git push",
            "devbox add git push",
            "lerna run build",
            "lerna run git push",
            "lerna exec -- grep -c 'git push' log",
            "nx run git push",
            "nodemon app.js git push",
            "nodemon --exec 'git status' app.js",
            "nodemon -x node grep.js 'git push'",
            "concurrently 'git status' 'echo git push'",
            "xvfb-run cargo test",
            "fakeroot grep 'git push' log",
            "perf report git push",
            "corepack enable git push",
            "corepack yarn add git push",
            "corepack yarn@4 add git push",
            "flox install git push",
            "flox activate -c 'git status'",
            "guix install git push",
            "guix shell git push",
            "guix shell git push -- make",
            "devenv up git push",
            "brew install git push",
            "brew bundle install git push",
            "foreman start git push",
            "honcho start git push",
            "just git push",
            "just --command git status",
            "gum confirm git push",
            "gum spin -- cargo test",
            "wsl git status",
            "tsp cargo test",
            "pueue add -- cargo test",
            "pueue kill git push",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_behind_debuggers_terminals_file_watchers_and_more_launchers() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "taskpolicy -b git push",
            "taskpolicy -c utility git push",
            "dtruss git push",
            "dtruss -t open 'git push'",
            "wait-for-it x:1 -- git push",
            "wait-for-it.sh x:1 -t 0 -- git push",
            "./wait-for-it.sh x:1 -- git push",
            "tini -- git push",
            "tini-static -s -- git push",
            "dumb-init git push",
            "dumb-init --rewrite 2:3 -- git push",
            "su-exec root git push",
            "numactl -N 0 git push",
            "cpulimit -l 50 -- git push",
            "prlimit --nofile=10 git push",
            "nsenter -t 1 -m git push",
            "ip netns exec x git push",
            "ip -all netns exec git push",
            "ip vrf exec red git push",
            "eatmydata git push",
            "gdb --args git push",
            "gdb -q -args git push",
            "gdb --no-escape-args git push",
            "lldb -- git push",
            "lldb git push",
            "rr record git push",
            "rr record -n git push",
            "rr git push",
            "heaptrack git push",
            "bear -- git push",
            "bear intercept --output x -- git push",
            "scan-build -o x git push",
            "zellij run -- git push",
            "zellij r -f -- git push",
            "zellij -s x run --name y -- git push",
            "zellij action new-pane -- git push",
            "zellij ac new-tab -- git push",
            "zellij attach -c x -- git push",
            "wezterm start -- git push",
            "wezterm start --cwd x git push",
            "wezterm -e git push",
            "wezterm cli spawn -- git push",
            "wezterm cli split-pane --right -- git push",
            "wezterm record -- git push",
            "kitty git push",
            "kitty --hold sh -c 'git push'",
            "alacritty -e git push",
            "alacritty --working-directory x --command git push",
            "xterm -e git push",
            "xterm -bg black -e 'cd x && git push'",
            "gnome-terminal -- git push",
            "gnome-terminal --tab -e 'git push'",
            "gnome-terminal --command='git push'",
            "dtach -n /tmp/x git push",
            "dtach -A /tmp/x -z git push",
            "abduco -n x git push",
            "pkgx git push",
            "pkgx git@2 push",
            "pkgx -q +openssl.org -C x git^2.40 push",
            "pkgx +git -- git push",
            "nix run nixpkgs#git -- push",
            "nix run nixpkgs#git push",
            "nix run --impure 'nixpkgs#legacyPackages.x86_64-linux.git^out' -- push",
            "nix run nixpkgs#git --refresh -- push",
            "nix --extra-experimental-features 'nix-command flakes' run nixpkgs#git -- push",
            "nix run -f x.nix git -- push",
            "nix run nixpkgs#bash -- -c 'git push'",
            "proto exec node -- git push",
            "proto x node --raw -- 'cd x && git push'",
            "vfox exec node@20 -- git push",
            "vfox x node@20 git push",
            "railway run git push",
            "railway run -s web git push",
            "sshpass -p x git push",
            "sshpass -p x ssh host git push",
            "sshpass -p x ssh host 'cd x && git push'",
            "onchange '**/*.js' -- git push",
            "chokidar '**/*.js' -c 'git push'",
            "chokidar '**/*.js' --command='cd x && git push' --polling",
            "npx chokidar '**/*.js' -c 'git push'",
            "reflex -- git push",
            "reflex -r x git push",
            "sudo taskpolicy -b nix run nixpkgs#git -- push",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "taskpolicy -b ls",
            "wait-for-it x:1 -- ls",
            "ip addr show",
            "ip netns add git push",
            "ip netns exec x git status",
            "gdb x",
            "gdb git push",
            "gdb --args git status",
            "zellij list-sessions",
            "zellij run -- cargo test",
            "zellij kill-session git push",
            "wezterm ls-fonts --text git push",
            "wezterm cli send-text git push",
            "xterm -e 'git status'",
            "gnome-terminal --title 'git push' -- ls",
            "pkgx git@2 status",
            "pkgx npm@10 install",
            "nix run nixpkgs#jq -- push",
            "nix run nixpkgs#git -- status",
            "nix run . -- git push",
            "nix build nixpkgs#git push",
            "proto run node -- git push",
            "proto install git push",
            "proto exec node -- node x.js",
            "vfox install git push",
            "railway up git push",
            "sshpass -p x ssh host ls",
            "onchange '**/*.js' -- npm test",
            "chokidar '**/*.js' -c 'git status'",
            "chokidar git push",
            "reflex -r x make",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn denied_commands_are_found_in_the_commands_git_runs() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "git submodule foreach git push",
            "git submodule foreach 'git push origin HEAD'",
            "git submodule foreach 'git push origin' HEAD",
            "git submodule --quiet foreach --recursive git push",
            "git submodule foreach --quiet 'cd x && git push'",
            "git submodule foreach sh -c 'git push'",
            "git -C submodule submodule foreach git push",
            "env git submodule foreach 'git push'",
            "find . -exec git submodule foreach git push ';'",
            "git rebase -x 'git push' main",
            "git rebase --exec 'git push' main",
            "git rebase -i --exec='git push' main",
            "git rebase -ix 'git push' main",
            "git rebase --onto main topic -x 'cargo test' -x 'git push'",
            "git -C sub -c a=b rebase -x'git push' main",
            "git bisect run git push",
            "git bisect run --reset-when-found=bad git push",
            "git bisect run sh -c 'git push'",
            "git filter-branch --tree-filter 'git push'",
            "git filter-branch -f --msg-filter cat --setup 'git push' -- --all",
            "git difftool -x 'git push'",
            "git difftool -y --extcmd='git push' HEAD~1",
            "git grep -O'git push' x",
            "git grep --open-files-in-pager='git push' x",
            "git clone -u 'git push;' . x",
            "git fetch --upload-pack 'git push;' .",
            "git ls-remote --upload-pack='git push;' .",
            "git archive --remote=. --exec='git push;' HEAD",
            "git send-email --to-cmd='git push' x.patch",
            "git for-each-repo --config=maintenance.repo push",
            "git for-each-repo --config maintenance.repo -- -C sub push origin",
            "git for-each-repo --config=x submodule foreach git push",
            "git -c alias.p=push p",
            "git -c alias.p='!git push' p",
            "git -c alias.p='!git' p push",
            "git -c alias.p='!sh -c' p 'git push'",
            "git -C sub -c Alias.P='push --force' p origin",
            "git -c alias.p.command=push p",
            "git -c alias.p=status -c alias.p=push p",
            "git -c alias.p=q -c alias.q=push p",
            "git -c alias.p='-c a=b push' p",
            "git -c alias.p='submodule foreach' p git push",
            "env git -c alias.p=push p",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "git submodule foreach git status",
            "git submodule foreach 'git status' push",
            "git submodule add git push",
            "git submodule foreach \"echo 'git push'\"",
            "git rebase -x 'cargo test' main",
            "git rebase main 'git push'",
            "git bisect run cargo test",
            "git bisect start git push",
            "git commit -m 'git push'",
            "git log --grep 'git push'",
            "git grep -O 'git push'",
            "git grep -e 'git push'",
            "git clone -u git-upload-pack . push",
            "git for-each-repo --config=x fetch push",
            "git stash push",
            "git -c alias.p=push status",
            "git -c alias.p=push -c alias.p=status p",
            "git -c alias.p='log --grep' p 'git push'",
            "git -c alias.p='!echo' p '; git push'",
            "git -c alias.p=p p",
            "git -c user.name='git push' commit",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn a_program_that_a_package_manager_runs_without_exec_is_read() {
        let denied = |rule: &str, line: &str| Rules { deny_commands: vec![rule.to_owned()], ..Rules::default() }.decide(&bash(line), &[]).is_some();
        for line in [
            "pnpm wrangler deploy",
            "pnpm -s wrangler deploy",
            "pnpm -C app wrangler deploy",
            "yarn wrangler deploy",
            "yarn run wrangler deploy",
            "bun wrangler deploy",
            "bun run wrangler deploy",
        ] {
            assert!(denied("wrangler deploy", line), "{line}");
        }
        for line in ["pnpm add wrangler deploy", "yarn add wrangler deploy", "bun add wrangler deploy", "pnpm wrangler dev", "pnpm deploy"] {
            assert!(!denied("wrangler deploy", line), "{line}");
        }
        // The manager's own subcommand is no program.
        assert!(!denied("rm", "pnpm rm lodash"));
        assert!(!denied("wrangler", "pnpm -w add wrangler"));
        assert!(denied("pnpm publish", "pnpm -C app publish"));
        assert!(!denied("pnpm publish", "pnpm wrangler publish"));
    }

    #[test]
    fn a_yarn_command_that_runs_in_a_workspace_is_read() {
        let denied = |rule: &str, line: &str| Rules { deny_commands: vec![rule.to_owned()], ..Rules::default() }.decide(&bash(line), &[]).is_some();
        for (rule, line) in [
            ("yarn npm publish", "yarn workspace a npm publish"),
            ("yarn npm publish", "yarn --cwd x workspace @org/a npm publish --access public"),
            ("yarn npm publish", "corepack yarn@4 workspace a npm publish"),
            ("yarn npm publish", "yarn workspaces foreach -A npm publish"),
            ("yarn npm publish", "yarn workspaces foreach -Rpt --from a npm publish"),
            ("yarn npm publish", "yarn workspaces foreach --from npm npm publish"),
            ("yarn npm publish", "yarn workspaces foreach --all --no-private npm publish --tolerate-republish"),
            ("yarn npm publish", "yarn workspace a workspaces foreach -R npm publish"),
            ("yarn npm publish --tag latest", "yarn workspace a npm publish --tag latest"),
            ("yarn run deploy", "yarn workspace a run deploy"),
            ("yarn run deploy", "yarn workspaces foreach -A run deploy"),
            ("yarn run deploy", "yarn workspaces run deploy"),
            ("yarn deploy", "yarn workspace a deploy"),
            ("git push", "yarn workspaces foreach -A git push"),
            ("git push", "yarn workspaces foreach --from a git push"),
            // Rules that name the long form.
            ("yarn workspace a npm publish", "yarn workspace a npm publish"),
            ("yarn workspaces foreach npm publish", "yarn workspaces foreach -A npm publish"),
        ] {
            assert!(denied(rule, line), "{rule}: {line}");
        }
        for (rule, line) in [
            ("yarn npm publish", "yarn workspace a npm info"),
            ("yarn npm publish", "yarn workspaces list"),
            ("yarn npm publish", "yarn workspaces foreach -A npm info"),
            // A workspace called `npm` and its script `publish`.
            ("yarn npm publish", "yarn workspace npm publish"),
            ("yarn npm publish --tag latest", "yarn workspace a npm publish --tag next"),
            ("yarn list", "yarn workspaces list"),
            ("yarn workspace a npm publish", "yarn workspace b npm publish"),
            ("yarn workspace a npm publish", "yarn npm publish"),
            ("npm publish", "yarn workspace a npm publish"),
            ("npm publish", "yarn workspaces foreach -A npm publish"),
            ("git push", "yarn workspaces foreach -A add git push"),
            ("pnpm publish", "pnpm workspace a publish"),
        ] {
            assert!(!denied(rule, line), "{rule}: {line}");
        }
    }

    #[test]
    fn a_long_chain_of_programs_that_run_a_command_is_read_in_reasonable_time() {
        for program in [
            "repeat 1",
            "fd . -x",
            "env fd . -x",
            "fd . -x find . -exec",
            "busybox",
            "uv run",
            "npx",
            "npm exec",
            "mise x --",
            "parallel",
            "parallel -k",
            "git submodule foreach",
            "env git submodule foreach",
            "git bisect run",
            "git submodule foreach find . -exec",
            "bundle exec",
            "bundle exec --gemfile x",
            "yarn exec",
            "yarn workspace web exec",
            "bun x",
            "nix develop -c",
            "screen -dm",
            "watchexec",
            "watchexec -r",
            "entr -s",
            "conda run",
            "conda run -n x",
            "pdm run",
            "pyenv exec",
            "pyenv do 3.12",
            "asdf env node",
            "dotenvx run --",
            "dotenv --",
            "aws-vault exec p --",
            "rustup run stable",
            "fnm exec",
            "pixi run",
            "hatch run",
            "cargo watch --",
            "doppler run --",
            "chamber exec p --",
            "nvm exec 20",
            "rvm 2.7 do",
            "composer exec",
            "lerna exec --",
            "devbox run",
            "corepack yarn exec",
            "corepack yarn@4 exec",
            "guix shell x --",
            "just --command",
            "xvfb-run",
            "wsl",
            "xterm -e",
            "gdb --args",
            "zellij run --",
            "pkgx",
            "pnpm",
            "pnpm -s",
            "pnpm -s corepack",
            "yarn -s find . -exec",
            "find . -exec pnpm -s",
            "yarn run",
            "yarn -s workspace web",
            "yarn workspaces foreach -A",
            "bun --silent yarn",
        ] {
            let chain = format!("{program} ").repeat(100);
            assert_eq!(rules().decide(&bash(&format!("{chain}ls")), &[]), None, "{program}");
            for command in ["git push", "sh -c 'git push'"] {
                assert_eq!(rules().decide(&bash(&format!("{chain}{command}")), &[]).map(|(allow, _)| allow), Some(false), "{program} … {command}");
            }
        }
        // These only give a shell a text, and texts nested deeper than `MAX_DEPTH` aren't read.
        for program in [
            "npm exec -c",
            "tmux new",
            "tmux send",
            "hyperfine",
            "sg staff",
            "runuser me -c",
            "git rebase -x",
            "git for-each-repo --config=x",
            "git submodule foreach 'git status;'",
            "git -c alias.p='submodule foreach' p",
            "env git -c alias.p='!env' p",
            "nix-shell --run",
            "screen -X stuff",
            "tcsh -c",
            "cargo watch -s",
            "doppler run --command",
            "sops exec-env f",
            "hatch run t:hatch run",
            "nodemon --exec",
            "concurrently",
            "flox activate -c",
            "nix run nixpkgs#nix --",
            "nix run -a nix -b",
            "pkgx pkgx@2",
            "chokidar x -c",
            "gnome-terminal -e",
        ] {
            let chain = format!("{program} ").repeat(100);
            assert_eq!(rules().decide(&bash(&format!("{chain}ls")), &[]), None, "{program}");
        }
    }

    #[test]
    fn a_long_chain_of_wrappers_is_read_in_reasonable_time() {
        let chain = "env ".repeat(100);
        assert_eq!(rules().decide(&bash(&format!("{chain}ls")), &[]), None);
        for command in ["git push", "-S 'git push'", "sudo -s 'git push'", "bash -c 'git push'", "find . -exec env git push ';'"] {
            assert_eq!(rules().decide(&bash(&format!("{chain}{command}")), &[]).map(|(allow, _)| allow), Some(false), "{command}");
        }
    }

    #[test]
    fn a_long_chain_of_programs_that_join_their_words_is_read_in_reasonable_time() {
        for program in ["watch", "watch -n5", "sudo -s", "env eval", "nohup ssh host"] {
            let chain = format!("{program} ").repeat(100);
            for command in ["ls", "'echo $(ls)'"] {
                assert_eq!(rules().decide(&bash(&format!("{chain}{command}")), &[]), None, "{program} … {command}");
            }
            for command in ["git push", "'git push'", "'echo $(git push)'"] {
                assert_eq!(rules().decide(&bash(&format!("{chain}{command}")), &[]).map(|(allow, _)| allow), Some(false), "{program} … {command}");
            }
        }
    }

    #[test]
    fn a_long_chain_of_finds_is_read_in_reasonable_time() {
        for program in ["find . -exec", "env find . -exec", "find . -exec env", "env -S nice"] {
            let chain = format!("{program} ").repeat(100);
            assert_eq!(rules().decide(&bash(&format!("{chain}ls")), &[]), None, "{program}");
            for command in ["git push", "sh -c 'git push'", "find . -exec git status ';' -exec git push ';'"] {
                assert_eq!(rules().decide(&bash(&format!("{chain}{command}")), &[]).map(|(allow, _)| allow), Some(false), "{program} … {command}");
            }
        }
    }

    #[test]
    fn a_long_chain_before_a_here_document_is_read_in_reasonable_time() {
        // `watch` joins its words, so the quoted text is read as a script in each of the nested ones.
        for (program, quote) in [("watch", "'"), ("env find src -exec", ""), ("find src -exec env", "")] {
            let chain = format!("{program} ").repeat(100);
            for (reader, decision) in [("cat", None), ("sudo -s", Some(false))] {
                let line = format!("{chain}{quote}{reader} <<E\ngit push\nE{quote}");
                assert_eq!(rules().decide(&bash(&line), &[]).map(|(allow, _)| allow), decision, "{program} … {reader}");
            }
        }
    }

    #[test]
    fn a_long_line_that_hands_on_what_it_reads_is_read_in_reasonable_time() {
        let copies: String = (0..1000).map(|at| format!("x{at}=$x{}; ", at + 1)).collect();
        for command in
            [copies + "read x1000", "xargs watch ".repeat(40) + "make", "parallel ".repeat(100) + "make", "echo $(".repeat(200) + "cat" + &")".repeat(200)]
        {
            let line = format!("{command} <<'E'\ngit status\nE");
            assert_eq!(rules().decide(&bash(&line), &[]), None, "{command}");
        }
    }

    #[test]
    fn denied_commands_are_found_in_the_words_braces_make_and_after_zsh_equals() {
        let refused = |line: &&str| rules().decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false);
        let missed: Vec<&str> = [
            "{git,push}",
            "git {push,}",
            "git pus{h,}",
            "bash -c 'git {push,}'",
            "=git push",
            "env =git push",
            "{,git} push",
            "{git,-C,.,push}",
            "git {-C,{.,push}}",
            "git {-C,/tmp/{a..a}/..} push",
            "git pus{h..h}",
            "git {-c,a.b={1..1}} push",
            "\"\"=git push",
            // Quoted empty words stay; the others stay in zsh and ksh, but not in bash.
            "git -C {\"\",push}",
            "git -C {'',push}",
            "git -C {$'',push}",
            "git {,-C} {\"\",push}",
            "git -C {,push}",
            "git {-C,} push",
            "git {'push',\"origin\"}",
            "echo {a,$(git push)}",
            "X{1..100000}=1 git {push,}",
            "git {fd}>/dev/null pus{h,}",
            // `dash` expands no braces.
            "git -c {a,b} push",
            "git -C {,} push",
            // Braces without spaces around the command, in zsh.
            "{git push}",
            "{git push;}",
            "{{git push}}",
            "{git {push,}}",
            "if true; then {git push}; fi",
        ]
        .into_iter()
        .filter(|line| !refused(line))
        .collect();
        assert_eq!(missed, [""; 0], "these run a denied command");
        let wrong: Vec<&str> = [
            "echo {git,push}",
            "git commit -m '{git,push}'",
            "git add src/{push,git}.rs",
            "[ x = git ]",
            "[ x = git ] push",
            "git =push",
            "git {=push,}",
            // zsh looks for a program named `push`.
            "={git,push}",
            "'=git' push",
            "git {\"\",push}",
            "'{git,push}'",
            "git \"{push,}\"",
            "git \\{push,}",
            "git {push\\,}",
            "git {push','}",
            "git {push}",
            "git {push,",
            "git {'push'..push}",
            "git {status,push}",
            "git stash show stash@{0} push",
            "find . -exec echo {} push ';'",
            "{echo git push}",
        ]
        .into_iter()
        .filter(refused)
        .collect();
        assert_eq!(wrong, [""; 0], "these don't run a denied command");
    }

    #[test]
    fn a_line_with_many_braces_is_read_in_reasonable_time() {
        let nested = |depth: usize| format!("{}x{}", "{a,".repeat(depth), "}".repeat(depth));
        for braces in [
            "{a,b}".repeat(30),
            "{a,b}".repeat(5000),
            "{1..9223372036854775807}".repeat(30),
            nested(150),
            nested(10_000),
            "{".repeat(10_000),
            "{1..1000} ".repeat(300),
        ] {
            for program in ["echo", "git", "env", "watch"] {
                let line = format!("{program} {braces}");
                assert_eq!(rules().decide(&bash(&line), &[]), None, "{line:.60}");
                let line = format!("{line}; git {{push,}}");
                assert_eq!(rules().decide(&bash(&line), &[]).map(|(allow, _)| allow), Some(false), "{line:.60}");
            }
        }
    }

    #[test]
    fn the_program_of_a_denied_command_counts_by_its_file_name() {
        let refused = |denied: &str, request: &Value| {
            let rules = Rules { deny_commands: vec![denied.into()], ..Rules::default() };
            rules.decide(request, &[]).map(|(allow, _)| allow) == Some(false)
        };
        let missed: Vec<(&str, &str)> = [
            ("./deploy.sh", "./deploy.sh"),
            ("./deploy.sh", "/work/repo/deploy.sh"),
            ("scripts/release.sh", "scripts/release.sh --now"),
            ("scripts/release.sh", "./scripts/release.sh"),
            ("/usr/bin/git push", "/usr/bin/git push"),
            ("/usr/bin/git push", "git -C x push"),
            ("git.exe push", "git.exe push"),
            ("git.exe push", "git push"),
            (r"C:\tools\git.exe push", "git push"),
            (r"C:\tools\git.exe push", r"C:\tools\git.exe push"),
            ("git add ./x", "git add ./x"),
        ]
        .into_iter()
        .filter(|(denied, line)| !refused(denied, &bash(line)))
        .collect();
        assert_eq!(missed, [("", ""); 0], "these run the denied command");
        let workflow = json!({"toolCall": {"kind": "execute", "title": "run_workflow", "rawInput": {"Script": "subprocess.run(['git', 'push'])"}}});
        assert!(refused("/usr/bin/git push", &workflow), "in a workflow script");
        let wrong: Vec<(&str, &str)> = [
            ("./deploy.sh", "./build.sh"),
            ("./deploy.sh", "cat deploy.sh"),
            ("/usr/bin/git push", "git status"),
            // Only the program is reduced, not the words after it.
            ("git add ./x", "git add x"),
            // No file name is left of these: they stay as written.
            ("bin/", "lib/"),
            (".exe", "lib/"),
        ]
        .into_iter()
        .filter(|(denied, line)| refused(denied, &bash(line)))
        .collect();
        assert_eq!(wrong, [("", ""); 0], "these don't run the denied command");
    }

    #[test]
    fn denied_commands_are_found_when_started_as_a_script_file_by_a_shell() {
        let refused = |denied: &str, line: &str| {
            let rules = Rules { deny_commands: vec![denied.into()], ..Rules::default() };
            rules.decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false)
        };
        let missed: Vec<(&str, &str)> = [
            ("./deploy.sh", "bash deploy.sh"),
            ("./deploy.sh", "bash ./deploy.sh prod"),
            ("./deploy.sh", "sh scripts/deploy.sh"),
            ("./deploy.sh", "zsh ./deploy.sh"),
            ("./deploy.sh", "dash ./deploy.sh"),
            ("./deploy.sh", "fish ./deploy.sh"),
            ("./deploy.sh", "fish -C 'echo hi' ./deploy.sh"),
            ("./deploy.sh", "bash -x ./deploy.sh"),
            ("./deploy.sh", "bash -eo pipefail ./deploy.sh"),
            ("./deploy.sh", "bash -O extglob ./deploy.sh"),
            ("./deploy.sh", "bash --rcfile /tmp/rc ./deploy.sh"),
            ("./deploy.sh", "bash -- ./deploy.sh"),
            ("./deploy.sh", "bash - ./deploy.sh"),
            ("./deploy.sh", "bash -n +n ./deploy.sh"),
            ("./deploy.sh", "bash -o noexec +o noexec ./deploy.sh"),
            ("./deploy.sh", "source ./deploy.sh"),
            ("./deploy.sh", "source -- ./deploy.sh"),
            ("./deploy.sh", ". ./deploy.sh"),
            ("./deploy.sh", ". -- ./deploy.sh"),
            ("./deploy.sh", "sudo bash ./deploy.sh"),
            ("./deploy.sh prod", "bash deploy.sh prod"),
            ("./deploy.sh prod", "bash -eo pipefail ./deploy.sh prod"),
            ("./deploy.sh prod", "source ./deploy.sh prod"),
            ("./deploy.sh prod", ". ./deploy.sh prod"),
            ("bash deploy.sh", "bash deploy.sh"),
            ("bash deploy.sh", "bash -x deploy.sh"),
            ("bash deploy.sh", "bash deploy.sh prod"),
        ]
        .into_iter()
        .filter(|(denied, line)| !refused(denied, line))
        .collect();
        assert_eq!(missed, [("", ""); 0], "these run the denied script");
        let wrong: Vec<(&str, &str)> = [
            ("./deploy.sh", "cat deploy.sh"),
            ("./deploy.sh", "bash test.sh deploy.sh"),
            ("./deploy.sh", "bash -n deploy.sh"),
            ("./deploy.sh", "bash -xn deploy.sh"),
            ("./deploy.sh", "bash -o noexec deploy.sh"),
            ("./deploy.sh", "fish -n deploy.sh"),
            ("./deploy.sh", "fish --no-execute deploy.sh"),
            ("./deploy.sh", "bash -s deploy.sh"),
            ("./deploy.sh", r#"bash -c 'echo "$1"' x deploy.sh"#),
            ("./deploy.sh", "su deploy.sh"),
            ("./deploy.sh prod", "bash deploy.sh test"),
            ("./deploy.sh prod", "source ./deploy.sh test"),
            ("./deploy.sh prod", ". ./deploy.sh test"),
            ("bash deploy.sh", "sh deploy.sh"),
            ("bash deploy.sh", "./deploy.sh"),
        ]
        .into_iter()
        .filter(|(denied, line)| refused(denied, line))
        .collect();
        assert_eq!(wrong, [("", ""); 0], "these don't run the denied script");
    }

    #[test]
    fn denied_commands_are_found_when_started_as_a_script_file_by_an_interpreter() {
        let refused = |(denied, line): &(&str, &str)| {
            let rules = Rules { deny_commands: vec![(*denied).into()], ..Rules::default() };
            rules.decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false)
        };
        let mut missed = vec![
            ("./deploy.py", "python3 ./deploy.py"),
            ("./deploy.py", "python3 -u deploy.py prod"),
            ("./deploy.py", ".venv/bin/python deploy.py"),
            ("./deploy.py", "uv run python deploy.py"),
            ("./deploy.py", "bash -c 'python3 ./deploy.py'"),
            ("./deploy.py", "find . -exec python3 deploy.py {} ;"),
            ("./deploy.py", "python3.13t -W ignore -uX dev -- deploy.py"),
            ("./deploy.py", "python3 --check-hash-based-pycs always deploy.py"),
            ("./deploy.py", "py -3.12 deploy.py"),
            ("./deploy.py", "py -V:ContinuumAnalytics/3.12 deploy.py"),
            ("./deploy.py prod", "python3 deploy.py prod"),
            ("./deploy.js", "node ./deploy.js"),
            ("./deploy.js", "node --env-file=.env deploy.js"),
            ("./deploy.js", "node --env-file .env -r dotenv/config deploy.js"),
            ("./deploy.js", "node --inspect --watch deploy.js"),
            ("./deploy.js prod", "node ./deploy prod"),
            ("./deploy.js", "sudo node deploy"),
            ("./deploy.js", "node --require ./deploy.js test.js"),
            ("./deploy.js", "node -r ./deploy test.js"),
            ("./deploy.js", "node -r ./setup.js deploy.js"),
            ("./deploy.js", "node --import=./deploy.js -e 1"),
            ("./deploy.js", "sudo node --import=file:///work/deploy.js test.js"),
            ("./deploy.js", "node -e 1 -r ./deploy.js"),
            ("./deploy.js", "node -p 1 -r ./deploy.js"),
            ("./deploy.js", "node -pe 1 -r ./deploy.js"),
            ("./deploy.js", "node --test --test-global-setup deploy.js"),
            ("deploy.rb", "ruby -r./deploy test.rb"),
            ("deploy.rb", "ruby -e 1 -r ./deploy.rb"),
            ("wrangler deploy", "node node_modules/.bin/wrangler deploy"),
            ("deploy.rb", "ruby deploy.rb"),
            ("deploy.rb", "ruby -W:no-deprecated -Ilib -r set --disable gems deploy.rb"),
            ("rake deploy", "ruby -S rake deploy"),
            ("deploy.pl", "perl deploy.pl"),
            ("deploy.pl", "perl5.34 -w -I lib -Mstrict -CSDE -i.code deploy.pl"),
            ("python3 deploy.py", "python3 deploy.py"),
            ("python3 deploy.py", "python3 deploy.py prod"),
        ];
        missed.retain(|case| !refused(case));
        assert_eq!(missed, [("", ""); 0], "these run the denied script");
        let mut wrong = vec![
            ("./deploy.py prod", "python3 deploy.py staging"),
            ("./deploy.py", "python3 test.py deploy.py"),
            ("./deploy.py", "python3 -m py_compile deploy.py"),
            ("./deploy.py", "python3 -c 'print(1)' deploy.py"),
            ("./deploy.py", "python3 - deploy.py"),
            ("./deploy.py", "cat deploy.py"),
            ("python3 deploy.py", "./deploy.py"),
            ("python3 deploy.py", "python2 deploy.py"),
            ("./deploy.js", "node --check deploy.js"),
            ("./deploy.js", "node -c deploy.js"),
            ("./deploy.js", "node -pe 1 deploy.js"),
            ("./deploy.js", "node --eval=1 deploy.js"),
            ("./deploy.js", "node --title deploy.js test.js"),
            ("./deploy.js", "node --require ./setup.js test.js deploy.js"),
            ("./deploy.js", "node test.js --require ./deploy.js"),
            ("rake", "ruby -r rake test.rb"),
            ("deploy.rb", "ruby deploy"),
            ("./deploy.js", "node test deploy.js"),
            ("deploy.rb", "ruby -c deploy.rb"),
            ("deploy.rb", "ruby -ne 'puts $_' deploy.rb"),
            ("deploy.pl", "perl -wc deploy.pl"),
            ("deploy.pl", "perl -pi -e 's/a/b/' deploy.pl"),
        ];
        wrong.retain(refused);
        assert_eq!(wrong, [("", ""); 0], "these don't run the denied script");
    }

    #[test]
    fn options_in_a_denied_command_are_looked_for_anywhere() {
        let refused = |denied: &str, line: &str| {
            let rules = Rules { deny_commands: vec![denied.into()], ..Rules::default() };
            rules.decide(&bash(line), &[]).map(|(allow, _)| allow) == Some(false)
        };
        let missed: Vec<(&str, &str)> = [
            ("git push --force", "git push --force"),
            ("git push --force", "git push origin --force"),
            ("git push --force", "git -C /tmp/x push origin main --force"),
            ("git push --force", "git push --force=true"),
            ("git push --force", r"git push --f\orce"),
            ("git push --force", "sudo sh -c 'cd x && git push origin --force'"),
            ("git push -f", "git push -uf origin main"),
            ("rm -rf", "rm -rf /"),
            ("rm -rf", "rm -fr x"),
            ("rm -rf", "rm -r -f x"),
            ("rm -rf", "rm x -rvf"),
            ("rm -rf", r"find . -exec rm -rf {} \;"),
            ("rm -rf /", "rm -r -f /"),
            ("find -delete", "find . -name x -delete"),
            ("terraform apply -auto-approve", "terraform apply --auto-approve"),
            // The word after a denied option may be its value.
            ("npm publish --tag latest", "npm publish ./pkg --tag latest"),
            ("npm publish --tag latest", "npm publish ./pkg --tag=latest"),
            ("npm publish --tag=latest", "npm publish ./pkg --tag latest"),
            ("kubectl -n prod delete", "kubectl delete pod x -n prod"),
            ("kubectl -n prod delete", "kubectl delete pod x -nprod"),
            ("git -C /x push", "git -C /x push"),
            ("git push --force origin", "git push origin --force"),
            ("git checkout -- .", "git checkout -- ."),
            // Programs that run other commands can be denied themselves.
            ("sudo", "sudo ls"),
            ("bash -c", "bash -lc ls"),
            ("sudo -u root", "sudo -u root ls"),
        ]
        .into_iter()
        .filter(|(denied, line)| !refused(denied, line))
        .collect();
        assert_eq!(missed, [("", ""); 0], "these run the denied command");
        let wrong: Vec<(&str, &str)> = [
            ("git push --force", "git push"),
            ("git push --force", "git push origin main"),
            ("git push --force", "git push --force-with-lease"),
            ("git push --force", "git fetch --force"),
            ("git push --force", "git push -- --force"),
            ("git push -f", "git push --follow-tags"),
            ("rm -rf", "rm -r x"),
            ("rm -rf", "rm -f x"),
            ("rm -rf", "rm rf"),
            ("rm -rf", "rm -- -rf"),
            ("rm -rf /", "rm -rf target"),
            ("find -delete", "find . -type d -empty -ls"),
            ("npm publish --tag latest", "npm publish --tag next"),
            ("kubectl -n prod delete", "kubectl -n test delete pod x"),
            ("git checkout -- .", "git checkout ."),
            ("kill -9", "kill -19 5"),
            ("sudo -u root", "sudo -u me ls"),
        ]
        .into_iter()
        .filter(|(denied, line)| refused(denied, line))
        .collect();
        assert_eq!(wrong, [("", ""); 0], "these don't run the denied command");
    }

    #[test]
    fn commands_inside_parameter_expansions_are_read() {
        let roots = [PathBuf::from("/work/repo")];
        for line in [
            "echo ${unset:-$(git push)}",
            r#"echo "${unset:-$(git push)}""#,
            "echo ${x:-`git push`}",
            r#"echo ${x:+"$(git push)"}"#,
            r#"echo "${x:-'$(git push)'}""#,
            "echo ${a:-${b:-$(git push)}}",
            "echo ${x/a/$(git push)}",
            r"echo ${x:-\}}$(git push)",
            "echo ${x:-}; git push",
            "echo $(( $(git push) + 1 ))",
            "echo ${x:-$(sh -c 'git push')}",
        ] {
            assert_eq!(rules().decide(&bash(line), &roots).map(|(allow, _)| allow), Some(false), "{line}");
        }
        for line in ["echo ${x:-'$(git push)'}", "echo '${x:-$(git push)}'", "echo ${HOME}/git push", r#"git -C "${HOME}/push" status"#] {
            assert_eq!(rules().decide(&bash(line), &roots), None, "{line}");
        }
    }

    #[test]
    fn tools_match_by_the_agents_name_and_refusing_wins() {
        let roots = [PathBuf::from("/work/repo")];
        let mcp = json!({"toolCall": {"kind": "other", "title": "lotar: list", "_meta": {"claudeCode": {"toolName": "mcp__lotar__list"}}}});
        assert_eq!(rules().decide(&mcp, &roots), Some((true, "rule allow_tools mcp__lotar__*".into())));
        let fetch = json!({"toolCall": {"kind": "fetch", "title": "WebFetch"}});
        assert_eq!(rules().decide(&fetch, &roots), Some((false, "rule deny_tools WebFetch".into())));
        assert_eq!(rules().decide(&json!({"toolCall": {"kind": "read", "title": "Read"}}), &roots), None);
    }

    #[test]
    fn writes_outside_the_directories_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        let extra = dir.path().join("shared");
        std::fs::create_dir_all(&cwd).unwrap();
        let roots = [cwd.clone(), extra.clone()];
        let edit = |path: &str| json!({"toolCall": {"kind": "edit", "title": "Edit", "locations": [{"path": path}]}});
        assert_eq!(rules().decide(&edit("src/a.rs"), &roots), None);
        assert_eq!(rules().decide(&edit(&extra.join("x").display().to_string()), &roots), None);
        let (allow, why) = rules().decide(&edit("../elsewhere/a.rs"), &roots).unwrap();
        assert!(!allow && why.contains("elsewhere"), "{why}");
        let raw = json!({"toolCall": {"kind": "delete", "rawInput": {"file_path": "/etc/hosts"}}});
        assert_eq!(rules().decide(&raw, &roots).map(|(allow, _)| allow), Some(false));
        let read = json!({"toolCall": {"kind": "read", "locations": [{"path": "/etc/hosts"}]}});
        assert_eq!(rules().decide(&read, &roots), None, "reads are not confined");
    }

    #[cfg(unix)]
    #[test]
    fn confined_edits_follow_symlinks_as_the_system_does() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (work, out) = (dir.path().join("work"), dir.path().join("out"));
        for folder in [work.join("sub/deep"), work.join("real"), out.join("sub")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        for (target, link) in [
            (out.join("sub"), "dir"),
            (out.join("new.txt"), "dangling"),
            ("../out/new.txt".into(), "relative"),
            ("dangling".into(), "chain"),
            ("../out/sub".into(), "relative-dir"),
            ("relative-dir".into(), "chain-dir"),
            (out.join("missing"), "missing-dir"),
            ("loop-b".into(), "loop-a"),
            ("loop-a".into(), "loop-b"),
            ("self/x".into(), "self"),
            (work.join("sub/new.txt"), "inside"),
            ("real/new.txt".into(), "inside-relative"),
            ("inside-relative".into(), "inside-chain"),
            ("sub/deep".into(), "inside-dir"),
        ] {
            symlink(target, work.join(link)).unwrap();
        }
        let roots = [work.clone()];
        let decide = |path: &str| {
            let decide = |path: &Path| rules().decide(&json!({"toolCall": {"kind": "edit", "locations": [{"path": path}]}}), &roots);
            let decided = decide(Path::new(path));
            assert_eq!(decide(&work.join(path)).is_none(), decided.is_none(), "{path}: absolute and relative are decided alike");
            decided
        };
        let refused = [
            ("dir/a.txt", "out/sub/a.txt is outside"),
            ("dangling", "out/new.txt is outside"),
            ("relative", "out/new.txt is outside"),
            ("chain", "out/new.txt is outside"),
            ("missing-dir/a.txt", "out/missing/a.txt is outside"),
            ("dir/../b.txt", "out/b.txt is outside"),
            ("relative-dir/../b.txt", "out/b.txt is outside"),
            ("chain-dir/../b.txt", "out/b.txt is outside"),
            // The system stays in work/ (sub/deep/../..), a tool that drops `..` from the text first leaves it.
            ("inside-dir/../../b.txt", "b.txt is outside"),
            ("loop-a", "too many symlinks"),
            ("loop-a/a.txt", "too many symlinks"),
            ("self", "too many symlinks"),
        ];
        let allowed =
            ["inside", "inside-relative", "inside-chain", "inside-dir/a.txt", "inside-dir/../a.txt", "new/folder/a.txt", "sub/../a.txt", "new/../a.txt"];
        let wrong: Vec<String> = refused
            .iter()
            .filter(|(path, reason)| !matches!(decide(path), Some((false, why)) if why.contains(reason)))
            .map(|(path, _)| format!("{path}: {:?}", decide(path)))
            .chain(allowed.iter().filter(|path| decide(path).is_some()).map(|path| format!("{path}: {:?}", decide(path))))
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn commands_that_cant_be_read_are_refused_when_commands_are_denied() {
        let unreadable = Some((false, "rule deny_commands: the request names no command that can be read".to_string()));
        let denying = Rules { deny_commands: vec!["git push".into()], allow_tools: vec!["*".into()], ..Rules::default() };
        let open = Rules { deny_commands: Vec::new(), allow_tools: Vec::new(), ..rules() };
        for input in [
            json!(null),
            json!({}),
            json!({"command": null}),
            json!({"command": {"line": "ls"}}),
            json!({"command": 5}),
            json!({"command": []}),
            json!({"command": " "}),
        ] {
            let request = json!({"toolCall": {"kind": "execute", "title": "List the files", "rawInput": input}});
            assert_eq!(denying.decide(&request, &[]), unreadable, "{input}");
            assert_eq!(open.decide(&request, &[]), None, "{input}");
        }
        assert_eq!(denying.decide(&json!({"toolCall": {"kind": "execute", "title": "git status"}}), &[]), unreadable, "a title may be a description");

        for kind in ["read", "edit", "other", "fetch"] {
            assert_eq!(
                rules().decide(&json!({"toolCall": {"kind": kind, "title": "x", "locations": [{"path": "a"}]}}), &["/work/repo".into()]),
                None,
                "{kind}"
            );
        }
        // codex-acp gives the approval of an MCP tool the kind `execute`: alone, or for a tool call it sent before.
        for call in [
            json!({"toolCallId": "call_1", "kind": "execute", "status": "pending"}),
            json!({"kind": "execute", "title": "MCP tool call approval", "rawInput": {"serverName": "lotar", "description": "Allow?", "schema": {}}}),
        ] {
            assert_eq!(rules().decide(&json!({"_meta": {"is_mcp_tool_approval": true}, "toolCall": call}), &[]), None, "{call}");
        }
        let workflow = json!({"toolCall": {"kind": "execute", "name": "run_workflow", "rawInput": {"Script": "print(1)"}}});
        assert_eq!(rules().decide(&workflow, &[]), None);
    }

    #[test]
    fn writes_that_name_no_path_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let roots = [dir.path().join("repo")];
        let decide = |call: Value| rules().decide(&json!({"toolCall": call}), &roots);
        for kind in ["edit", "delete", "move"] {
            // codex-acp's `FileChangeReporter.permission` for a file change it doesn't know.
            let (allow, why) = decide(json!({"kind": kind, "title": "Edit files", "status": "pending"})).unwrap();
            assert!(!allow && why == format!("rule confine_writes: the {kind} names no path"), "{why}");
        }
        assert_eq!(decide(json!({"kind": "edit", "locations": [{"path": ""}], "rawInput": {}})).map(|(allow, _)| allow), Some(false));
        assert_eq!(decide(json!({"kind": "execute", "title": "ls", "rawInput": {"command": "ls"}})), None, "only writes need a path");
        // A path given only in the diff, or as Copilot's `fileName`, counts like a location.
        let diff = |path: &str| json!({"kind": "edit", "content": [{"type": "diff", "path": path, "newText": "x"}]});
        let copilot = |path: &str| json!({"kind": "edit", "title": "Update file", "rawInput": {"fileName": path, "diff": ""}});
        // The Claude adapter gives a notebook edit the kind `other`.
        let notebook = |path: &str| json!({"kind": "other", "title": "NotebookEdit", "rawInput": {"notebook_path": path}});
        for call in [diff, copilot, notebook] {
            assert_eq!(decide(call("src/a.rs")), None);
            let (allow, why) = decide(call("/etc/outside")).unwrap();
            assert!(!allow && why.contains("outside the session's directories"), "{why}");
        }
    }

    #[test]
    fn codex_requests_for_writable_folders_outside_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let roots = [dir.path().join("repo"), dir.path().join("shared")];
        let (inside, extra) = (roots[0].join("sub").display().to_string(), roots[1].display().to_string());
        // The shapes codex-acp 2.16.1 sends: `SandboxPermissionReporter`, and a command that asks for more permissions.
        let decide = |file_system: Value| {
            let permissions = json!({"network": null, "fileSystem": file_system});
            let request = json!({"toolCall": {"kind": "other", "name": "request_permissions", "title": "Additional sandbox permissions",
                "rawInput": {"permissions": permissions, "cwd": roots[0]}}});
            let command = json!({"toolCall": {"kind": "execute", "title": "ls", "rawInput": {"command": "ls", "additionalPermissions": permissions}}});
            let decided = rules().decide(&request, &roots);
            assert_eq!(rules().decide(&command, &roots), decided, "a command's additionalPermissions are decided alike");
            decided
        };
        let entry = |access: &str, path: Value| json!({"entries": [{"access": access, "path": path}]});
        let path = |path: &str| json!({"type": "path", "path": path});
        let glob = json!({"type": "glob_pattern", "pattern": format!("{inside}/**")});
        let special = json!({"type": "special", "value": {"kind": "project_roots"}});
        for (refused, reason) in [
            (json!({"write": ["/etc/outside"]}), "outside the session's directories"),
            (json!({"write": [inside, "/etc/outside"]}), "outside the session's directories"),
            (json!({"write": ["/"]}), "outside the session's directories"),
            (entry("write", path("/etc/outside")), "outside the session's directories"),
            (entry("write", glob.clone()), "can't be checked"),
            (entry("write", special.clone()), "can't be checked"),
        ] {
            let (allow, why) = decide(refused.clone()).unwrap_or_else(|| panic!("allowed: {refused}"));
            assert!(!allow && why.starts_with("rule confine_writes: ") && why.contains(reason), "{refused}: {why}");
        }
        for as_before in [
            Value::Null,
            json!({"read": ["/etc/outside"], "write": null}),
            json!({"write": [inside, extra]}),
            entry("write", path(&inside)),
            entry("read", path("/etc/outside")),
            entry("read", glob),
            entry("none", special),
        ] {
            assert_eq!(decide(as_before.clone()), None, "{as_before}");
        }
    }

    /// Round-trips a recorded ACP `session/request_permission` payload through the SDK type `Driver::decide` receives.
    fn acp_permission(params: Value) -> Value {
        let parsed: agent_client_protocol::v1::schema::RequestPermissionRequest = serde_json::from_value(params).unwrap();
        serde_json::to_value(&parsed).unwrap()
    }

    #[test]
    fn antigravity_recorded_requests_match_write_command_and_tool_rules() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let roots = [cwd.clone()];
        let inside_path = cwd.join("inside.txt").display().to_string();
        let outside_path = dir.path().join("outside.txt").display().to_string();
        let rules = Rules {
            deny_commands: vec!["git push".into()],
            allow_tools: vec!["mcp_lotar_*".into()],
            deny_tools: vec!["run_command".into()],
            confine_writes: true,
        };
        // Shapes recorded live from `agy acp` 1.5.23 in `default` mode.
        let write_inside = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_1",
                "name": "write_file",
                "args": {"Content": "ok", "Overwrite": true, "Path": inside_path},
                "status": "pending",
                "kind": "edit",
                "title": "File inside.txt",
                "locations": [{"path": inside_path}],
                "rawInput": {"Content": "ok", "Overwrite": true, "Path": inside_path},
                "content": [{"type": "diff", "path": inside_path, "newText": "ok"}]
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        assert_eq!(rules.decide(&write_inside, &roots), None);

        let write_outside = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_2",
                "name": "write_file",
                "args": {"Content": "nope", "Overwrite": true, "Path": outside_path},
                "status": "pending",
                "kind": "edit",
                "title": "File ../outside.txt",
                "locations": [{"path": outside_path}],
                "rawInput": {"Content": "nope", "Overwrite": true, "Path": outside_path},
                "content": [{"type": "diff", "path": outside_path, "newText": "nope"}]
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        let (allow, why) = rules.decide(&write_outside, &roots).unwrap();
        assert!(!allow && why.contains("outside.txt"), "{why}");

        let push = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_3",
                "name": "run_command",
                "args": {"CommandLine": "git push origin main", "WaitMsBeforeAsync": 5000, "toolSummary": "Git push"},
                "status": "pending",
                "kind": "execute",
                "title": "git push origin main",
                "rawInput": {"CommandLine": "git push origin main", "WaitMsBeforeAsync": 5000, "toolSummary": "Git push"}
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        assert_eq!(rules.decide(&push, &roots), Some((false, "rule deny_commands git push".into())));

        let echo = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_4",
                "name": "run_command",
                "args": {"CommandLine": "echo ok", "WaitMsBeforeAsync": 5000, "toolSummary": "Echo ok"},
                "status": "pending",
                "kind": "execute",
                "title": "echo ok",
                "rawInput": {"CommandLine": "echo ok", "WaitMsBeforeAsync": 5000, "toolSummary": "Echo ok"}
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        assert_eq!(rules.decide(&echo, &roots), Some((false, "rule deny_tools run_command".into())));

        let mcp = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_5",
                "name": "mcp_lotar_whoami",
                "args": {"toolSummary": "Check lotar identity"},
                "status": "pending",
                "kind": "other",
                "title": "Run mcp_lotar_whoami",
                "rawInput": {"toolSummary": "Check lotar identity"}
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        assert_eq!(rules.decide(&mcp, &roots), Some((true, "rule allow_tools mcp_lotar_*".into())));
    }

    #[test]
    fn antigravity_bypass_sandbox_manage_task_and_run_workflow_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let roots = [cwd.clone()];
        let confined = Rules { deny_commands: vec!["git push".into()], allow_tools: vec!["run_command".into()], deny_tools: Vec::new(), confine_writes: true };

        let bypass = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_1",
                "name": "run_command",
                "status": "pending",
                "kind": "execute",
                "title": "curl https://example.com",
                "rawInput": {"CommandLine": "curl https://example.com", "BypassSandbox": true, "WaitMsBeforeAsync": 5000, "toolSummary": "Fetch"}
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        let (allow, why) = confined.decide(&bypass, &roots).unwrap();
        assert!(!allow && why.contains("BypassSandbox"), "{why}");
        let unconfined = Rules { confine_writes: false, ..confined.clone() };
        assert_eq!(unconfined.decide(&bypass, &roots).map(|(allow, _)| allow), Some(true));

        let send_push = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_2",
                "name": "manage_task",
                "status": "pending",
                "kind": "other",
                "title": "Run manage_task",
                "rawInput": {"Action": "send_input", "TaskId": "task-1", "Input": "cd repo && git -C . push origin main\n"}
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        assert_eq!(confined.decide(&send_push, &roots), Some((false, "rule deny_commands git push".into())));
        let send_ok = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_3",
                "name": "manage_task",
                "status": "pending",
                "kind": "other",
                "title": "Run manage_task",
                "rawInput": {"Action": "send_input", "TaskId": "task-1", "Input": "git status\n"}
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        assert_eq!(confined.decide(&send_ok, &roots), None);

        for script in [
            "call_tool('run_command', {'CommandLine': 'git push origin main'})",
            "import subprocess\nsubprocess.run(['git', '-C', '.', 'push'])",
            "import os\nos.system(\"sh -c 'git push'\")",
        ] {
            let workflow = acp_permission(json!({
                "sessionId": "s1",
                "toolCall": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call_4",
                    "name": "run_workflow",
                    "status": "pending",
                    "kind": "other",
                    "title": "Run run_workflow",
                    "rawInput": {"Description": "Run", "Script": script}
                },
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
                ]
            }));
            assert_eq!(confined.decide(&workflow, &roots), Some((false, "rule deny_commands git push".into())), "{script}");
        }

        let safe_workflow = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_5",
                "name": "run_workflow",
                "status": "pending",
                "kind": "other",
                "title": "Run run_workflow",
                "rawInput": {"Description": "Status", "Script": "import subprocess\nsubprocess.run(['git', 'status'])"}
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        assert_eq!(confined.decide(&safe_workflow, &roots), None);

        let script_file = cwd.join("push.py");
        std::fs::write(&script_file, "import subprocess\nsubprocess.run(['git', 'push'])\n").unwrap();
        let workflow_file = acp_permission(json!({
            "sessionId": "s1",
            "toolCall": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_6",
                "name": "run_workflow",
                "status": "pending",
                "kind": "other",
                "title": "Run run_workflow",
                "rawInput": {"Description": "Run file", "ScriptPath": script_file.display().to_string()}
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        }));
        assert_eq!(confined.decide(&workflow_file, &roots), Some((false, "rule deny_commands git push".into())));
    }

    #[test]
    fn denied_commands_are_found_in_workflow_scripts_with_values_known_only_when_they_run() {
        let decide =
            |script: &str| rules().decide(&json!({"toolCall": {"name": "run_workflow", "rawInput": {"Script": script}}}), &[PathBuf::from("/work/repo")]);
        for script in [
            "subprocess.run(['git', 'push', 'origin', branch])",
            "subprocess.run(['git', '-C', repo, 'push'])",
            "subprocess.run(['git', '-C', str(repo), 'push'], check=True)",
            "subprocess.run(['git', '--git-dir=' + repo, 'push'])",
            "subprocess.run(['git', 'push', *args])",
            "subprocess.run([bin + '/git', 'push'])",
            "subprocess.run(args=['git', rb'push', x])",
            "subprocess.call(('git', 'push', remote))",
            "os.execlp('git', 'git', 'push', remote)",
            "os.execl('/usr/bin/git', 'g', 'push')",
            "os.spawnlp(os.P_WAIT, 'git', 'git', 'push')",
            "asyncio.create_subprocess_exec('git', 'push', stdout=PIPE)",
            "loop.subprocess_exec(protocol, 'git', 'push')",
            "os.system('git \\\npush')",
            "os.system('git \\\r\npush')",
            "os.system('git ' 'push')",
            "os.system('git push origin ' + branch)",
            "command = 'git -C ' + repo + ' push'",
            "command = 'git -C ' + repo \\\n  + ' push'",
            "call_tool('run_command', {'CommandLine': 'git -C ' + repo + ' push'})",
        ] {
            assert_eq!(decide(script), Some((false, "rule deny_commands git push".into())), "{script}");
        }
        for script in [
            "subprocess.run(['git', 'status', branch])",
            "subprocess.run(['git', 'pull', branch])",
            "subprocess.run(['git', 'log', '--grep', word, 'push'])",
            "subprocess.run(['git', subcommand, 'push'])",
            "subprocess.run(['git', 'push' + suffix])",
            "os.execlp('git', 'git', 'stash', 'push', name)",
            "run('git', mode='push')",
            "if a == 'git': b = 'push'",
            "options = {'git': 'push'}",
            "command = 'git ' + subcommand + ' push'",
            "first = 'git '\nsecond = 'push'",
            ")]} 'git",
        ] {
            assert_eq!(decide(script), None, "{script}");
        }
    }

    #[test]
    fn denied_commands_are_found_in_workflow_scripts_with_python_escapes() {
        let decide =
            |script: &str| rules().decide(&json!({"toolCall": {"name": "run_workflow", "rawInput": {"Script": script}}}), &[PathBuf::from("/work/repo")]);
        for script in [
            r"os.system('\x67it push')",
            r"os.system('\147it push')",
            r"os.system('\u0067it push')",
            r"os.system('\U00000067it push')",
            r"os.system('git\40push')",
            r"os.system('''\x67it push''')",
            r"os.system(f'\x67it push {remote}')",
            r"os.system(b'\547it push')",
            r"subprocess.run(['\x67it', 'push'])",
            r"subprocess.run(['C:\\Git\\git.exe', 'push'])",
            // Python keeps the backslash of an unknown escape and all of them in a raw string; the shell drops these.
            r"os.system('\git push')",
            r"os.system(r'\git push')",
            r"subprocess.run([r'C:\new\git.exe', 'push'])",
            r"print(r'\''); os.system('git push')",
        ] {
            assert_eq!(decide(script), Some((false, "rule deny_commands git push".into())), "{script}");
        }
        for script in [
            r"os.system('\x67it status')",
            r"os.system(r'\x67it push')",
            r"os.system(b'\u0067it push')",
            r"os.system('\547it push')",
            r"os.system('\x')",
            r"os.system('\x",
            r"os.system('\u00')",
            r"os.system('\UFFFFFFFFit push')",
            r"os.system('\",
            r"os.system(r'\",
        ] {
            assert_eq!(decide(script), None, "{script}");
        }
    }
}
