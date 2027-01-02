# harnessmux

Run coding-agent CLI sessions (Claude Code, Codex, Copilot, Gemini, Cursor, Droid, OpenCode, Kilo, Antigravity, Amp
and T3 Code threads) through one interface: named sessions you can send to, follow, cancel and resume from any
process, one mapping for model, effort and permissions, and one JSONL event stream for every agent.

It speaks the [Agent Client Protocol](https://agentclientprotocol.com) (ACP) with the official Rust SDK
([`agent-client-protocol`](https://crates.io/crates/agent-client-protocol) 5.10). Amp has no ACP server and T3 Code is
driven through its own CLI and MCP server; both sit behind the same session interface.

It is a Rust library and a CLI. [lotar](https://github.com/localtaskrepo/lotar) links the library to run its agent
jobs; the CLI is for people, other agents and other apps.

## Install

With Homebrew (macOS and Linux; Homebrew before version 6 has no `brew trust`, skip that line):

```sh
brew tap localtaskrepo/lotar
brew trust localtaskrepo/lotar
brew install harnessmux
```

With Scoop (Windows):

```sh
scoop bucket add lotar https://github.com/localtaskrepo/scoop-lotar
scoop install harnessmux
```

From a release: download the archive for your platform from
[GitHub Releases](https://github.com/localtaskrepo/harnessmux/releases) and put `harnessmux` on your PATH.

From source (Rust 1.99 or newer and a C compiler, for SQLite):

```sh
git clone https://github.com/localtaskrepo/harnessmux && cd harnessmux
cargo xtask install
```

`cargo xtask install` builds `harnessmux` and installs it in the first of these whose variable is set and not empty:

1. `$HARNESSMUX_INSTALL_DIR`
2. `$CARGO_HOME/bin`
3. `$HOME/.cargo/bin`

With none of them set, the install stops: set `HARNESSMUX_INSTALL_DIR` to a directory on your PATH.

On macOS it signs the binary first, identifier `net.pyxzl.harnessmux` with the hardened runtime, so
keychain and firewall grants survive a new build: with `HARNESSMUX_SIGNING_IDENTITY` (a name or SHA-1 hash from
`security find-identity -v -p codesigning`) when set, else with the maintainer's Developer ID when the keychain has it,
else ad-hoc with a warning. A set identity the keychain lacks, a failed codesign or a binary that doesn't run stops the
install and leaves the installed `harnessmux` as it was. The first signing may ask at the Mac to use the key: choose
Always Allow. `cargo install --git https://github.com/localtaskrepo/harnessmux harnessmux` and `cargo install
harnessmux` work too, without the signing.

Each agent needs its own CLI, installed and signed in (`claude`, `codex`, `copilot`, …): harnessmux uses your
existing sign-ins. Claude and Codex also need Node.js: harnessmux installs their pinned ACP adapters with `npm` into
its data directory the first time you use them; sessions started meanwhile wait for that install. It runs no install
scripts and, with npm 11.10 or later, takes no release younger than 3 days, unless your npm configuration sets
`min-release-age` or `before` itself (`npm_config_min_release_age=0` lifts the limit).

## Use

```sh
harnessmux run claude --name fix-calc --effort high "Fix the failing test in calc.py"
harnessmux send fix-calc --wait "Now add a test for negative numbers"
harnessmux attach fix-calc            # follow it; type a line to send it
harnessmux cancel fix-calc
harnessmux list --project             # the sessions of this repository
harnessmux close fix-calc
```

| Command | What it does |
| --- | --- |
| `run <agent> [PROMPT]` | Start a session in the current directory (`--cwd`) and run the first turn. `--model`, `--effort low\|medium\|high\|xhigh\|max`, `--permissions sealed\|read-only\|workspace\|full`, `--on-permission`, `--deny-command`, `--allow-tool`, `--deny-tool`, `--confine-writes`, `--option id=value`, `--mcp FILE`, `--add-dir`, `--env`, `-f/--file`, `--provider`, `--worktree`, `--branch`, `--environment`, `--title`, `--output-schema`, `--idle-ttl`, `--json`, `--no-wait`, `--record FILE`. |
| `send <name> [PROMPT]` | Queue a prompt; it runs after the current turn. Starts an owner and resumes the session when none runs. `--wait` prints the turn. |
| `attach <name>` | Print new events (`--from-start`: the whole log) and send lines typed on stdin, until the session is closed. On a closed session it exits 64; `--from-start` prints its log and exits 0. `attach --project` follows every session of the project, also those started later. |
| `resume <name>` | Start an owner for a session nobody owns, after a crash or a reboot. t3, `--follow`: the next turn after a resume mid-turn follows the thread's run and doesn't send its prompt. |
| `cancel <name>` | Cancel the running turn and the queued ones (each ends as `turn.finished` cancelled), and every open permission request, also without a running turn. A prompt another program sent over the socket while the agent starts has no turn yet: its sender gets an error, and it never runs. |
| `answer <name> <request> <option>` | Answer a permission request (with `--on-permission ask`). |
| `set <name> <option> <value>` | Set one of the agent's config options; `status` lists them. Fails when the agent does not answer within 25 s. The value lasts across resumes and wins over `run`'s flags; one the agent no longer takes at a resume is a `notice`, and the flag's value applies. |
| `list`, `status <name>`, `close <name>` | Sessions; one session's state, agent session id and options; end a session (`close --forget` also deletes its record, logs, lock file and dead socket, also when the record can't be read). `list` and `status` take `--json`. A session whose agent isn't ready yet shows in `status` as `starting` (`--json`: `"starting": true`), one whose agent stops after its idle time as `stopping` (`--json`: `"stopping": true`); the next prompt resumes it. A running or waiting session whose owner process is gone shows as `interrupted` (`--json`: `state` as recorded, `"owner_alive": false`); `send` resumes it. |
| `prune [--older-than DAYS] [--dry-run]` | Delete ended and idle sessions last used more than 30 days (or DAYS) ago, logs and lock files without a session older than that, temporary files as old (at least a minute) that an unfinished save of a session record left, socket files no owner answers on, and installed adapter versions that the agent table doesn't pin and no session used in that time; prints each one. Running and waiting sessions stay, also when their owner is gone, and so does an adapter a running session uses, whichever harnessmux version started it. Nothing prunes on its own. |
| `settle <name>` | t3: move the session's thread to T3 Code's Settled group when its last run finished and it doesn't wait for an answer; prints the link. |
| `capabilities [agent]` | The agents, whether they are installed, their adapters; with an agent, start it and list what it offers. Fails when the agent doesn't answer within 60 s (`--timeout`); installing its adapter doesn't count. |
| `mcp` | An MCP server on stdio with tools to start, send to, wait for, cancel and close child sessions. |
| `replay FILE` | An ACP agent that plays back a recording made with `run --record`, for tests. |

`run` and `send --wait` print the reply on stdout and the rest on stderr, with the session's notices since the command
started (`note: …`, such as a flag the agent doesn't apply). `--json` prints the event stream, `session.started` and
these notices included. Control characters in an agent's text are shown as `\r` or `\x1b` on stderr, and on stdout when
that is a terminal; a pipe, a file and `--json` get the text unchanged. The exit code is 0 for a finished turn, 1 for a
failed one, 2 for a cancelled one, 3 for one that waits for an answer in the agent's own app;
64 for wrong input, 69 when the agent can't be started, 74 for file and socket errors, 141 when the reader of stdout goes
away before everything is printed (`harnessmux list | head -1`). The turn of a `run` or `send --wait` that stops so runs
on in its owner; `prune` still deletes everything and exits 0.

## Sessions

A session is a name, an agent, a working directory and the repository it belongs to (its project: the main
checkout, also when the directory is a git worktree; a submodule's own checkout). Outside git it has no repository, and
`--project` finds it by its working directory. The registry keeps one JSON file per session and its event log
under `~/.local/state/harnessmux/sessions` (`%LOCALAPPDATA%\harnessmux` on Windows; `HARNESSMUX_HOME` moves
everything into one directory). A session started without a name is called `<agent>-<date>-<time>`, with `-2`, `-3`, …
when that is taken. A closed session's name can be used again; that deletes its log.

The process that starts a session owns it: it holds the agent's ACP connection, queues prompts, writes the log and
serves a socket (a Unix socket, a named pipe on Windows). `run` and `send` start a background owner, `harnessmux serve
<name>`, which stops the agent after 30 minutes without a turn (`--idle-ttl`). The session stays: the next `send` starts
a new owner with the same idle time, which resumes the agent's session with `session/resume`, or `session/load` when the
agent only has that; a `send`, `set` or `resume` while the owner stops waits for that and does the same. While the agent starts, the owner already
answers: `status` says `starting`, `send` waits and its prompt runs after `run`'s own, and `close` stops the agent, so
the waiting `run` or `send` fails with exit 64. An agent that isn't ready after 5 minutes is stopped: `run`, `send` or
`resume` fails with exit 69 and the prompt never runs. `run` then leaves no session; a resumed one keeps its log. A
session whose working directory is gone isn't resumed (exit 64) until it is back, except a t3 one with a thread. A wait
for a turn whose owner was killed fails within seconds instead of waiting for the turn. A program that links the library
owns its sessions itself, and the CLI reaches them the same way.

Started from a git hook, harnessmux doesn't pass on the variables that name the hook's repository (`GIT_DIR`,
`GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE`, `GIT_PREFIX` and the object directories), so the agent's git
commands work on the repository of its own directory. `--env GIT_INDEX_FILE="$GIT_INDEX_FILE"` keeps one, for example
for an agent that reviews what `git commit -a` is about to commit.

On Unix the state directory, `sessions/` and `sockets/` are 0700 and session files 0600, so other users can't read
prompts, replies or a session's environment. A state directory too deep for a socket path puts sockets in
`/tmp/harnessmux-<hash>/`; harnessmux refuses that directory when it isn't the user's own with mode 0700, and
removes it with its last socket. One user's sessions are not isolated from each other: any process of that user,
including an agent with shell or file tools (`workspace`, `full`), can read every session's files and send to, cancel or
close any session through its socket.

## Profile mapping

| harnessmux | Claude (claude-agent-acp) | Codex (codex-acp) | Copilot | Antigravity (`agy acp --sandbox`) |
| --- | --- | --- | --- | --- |
| `--effort low … max` | `effort` low … max | `reasoning_effort` low … max | none (a notice) | `thought_level` low … xhigh (`max` → `xhigh`) |
| `--permissions sealed` | no tools, MCP servers, settings, CLAUDE.md or memory, in an empty folder (below) | refused | refused | refused |
| `--permissions read-only` | mode `plan` | mode `read-only` | mode `#plan` | mode `plan` and its terminal sandbox (read-only workspace, configured registries only) |
| `--permissions workspace` | mode `acceptEdits` and its OS sandbox | mode `workspace-write` | mode `#agent` | mode `default` and its terminal sandbox (workspace, caches and configured registries only) |
| `--permissions full` | mode `bypassPermissions` | mode `agent-full-access` | mode `#autopilot` | mode `auto` and its terminal sandbox (workspace, home directory readable, caches and configured registries); `BypassSandbox` retries allowed |

`--permissions sealed` is for a turn that reads untrusted text and only answers: the agent gets no tools, no MCP
servers and no instructions or memory, and works in an empty folder, `<state>/sessions/<name>/sealed`, made on the
first start (a folder that has files fails the start); `--cwd` still names the session's project. Only an ACP agent
whose `meta` in the agent table maps `sealed` runs it; every other agent refuses to start (exit 64), as does a sealed
session with `--mcp`, `--add-dir`, `--allow-tool`, an `--on-permission` other than `deny`, `--env` or `--option`
(either could undo the mapping), and `set` refuses its mode option. Its permission requests are denied. The agent
keeps no transcript, so a sealed session ends with its owner process: `send` or `resume` after that fails (exit 64);
start a new one. Claude maps it to `_meta.claudeCode.options` `tools: []` (no built-in tools),
`settingSources: []` (no user, project or local settings, so no hooks, plugins, skills or their MCP servers),
`strictMcpConfig: true`, `persistSession: false` (no transcript under `~/.claude/projects`) and env `CLAUDE_CODE_DISABLE_CLAUDE_MDS=1`, `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1` and
`ENABLE_CLAUDEAI_MCP_SERVERS=false` (no claude.ai connectors), mode `default`. It runs on the CLI's own login, without
`ANTHROPIC_API_KEY` (checked live on each new pin of its adapter). Claude Code still puts the account's email address
in the context (no setting turns that off), and a prompt that starts with `/` runs one of its built-in commands, so a
caller wraps untrusted text in its own prompt. A model without tools can still write a tool call as text; no tool
runs.

`--model` is passed as the agent lists it (or, for agents like Antigravity whose CLI lists effort-suffixed slugs such as `gemini-4-neon-high`, split into the base `model` and `thought_level` when `--effort` is not set); a model the agent doesn't list is refused with the valid ones. An effort
or mode the agent doesn't offer is a `notice` event, not an error. Permission requests the agent still sends follow
`--on-permission`: `deny`, `allow-reads`, `allow` or `ask` (wait for `answer`). The default is `allow-reads` for
read-only and `allow` otherwise, since the mode already limits what the agent asks for. A refusal picks the reject
option the agent table's `reject` names first (Codex: `decline`, not `cancel`, which can end the turn).
After `harnessmux cancel`, every request until the turn ends is answered as cancelled, whatever the policy and rules.
A request still open when its turn ends is answered as cancelled too; one the agent sent between two turns stays open,
and the session `waiting`, until `answer`, `cancel` or `close`.

Rules decide a request before the policy: `--deny-command "git push"` refuses a command line that runs it. The line is
read as a shell reads it, so quoted words stay whole. Seen are commands:
- after `&&`, `;` or `|`, in `sh -c "…"` (also `bash`, `zsh`, `dash`, `ksh`, `csh`, `tcsh`, `fish`, `ash`, `rbash`,
  `yash`, `mksh` and `oksh`), as a script file started by those shells, `source` or `.` (`bash ./deploy.sh prod`,
  `bash -eo pipefail ./deploy.sh`, `source ./deploy.sh`; not with `-n` or `-s`) or by `python`, `node`, `ruby` or
  `perl` (`python3 -u ./deploy.py prod`, also `node deploy` for `deploy.js`; not a syntax check such as `node --check`),
  also as a file `node` or `ruby` loads first (`node --require ./deploy.js`, `--import`, `ruby -r ./deploy.rb`),
  `fish -C "…"`, after `fish`'s `and`,
  `or`, `not` and `begin`, `su -c "…"`,
  `su --command="…"`, `sudo -s "…"`, `sudo -i "…"`, `doas -s "…"`, `ssh host "…"`, `mosh host`, `vagrant ssh -c "…"`,
  `adb shell "…"`, `newgrp group -c "…"`, `eval`, `trap "…" EXIT`, `$(…)`,
  `find -exec`, `fd -x` or a function's body;
- given to PowerShell or `cmd`, as Codex does with every command on Windows: `pwsh -Command "…"` (also shortened, `-c`),
  `-CommandWithArgs`, `-EncodedCommand`, `powershell "…"`, `cmd /c "…"`, `cmd /k` and `iex "…"` (`Invoke-Expression`).
  Such a text is read with that shell's own quotes and escapes (backtick, `^`), here-strings,
  `{…}` blocks (also after their `param(…)`) and
  `$x = …`, after `return`, `throw` and `exit`, and behind `start`, `Start-Process` and `call`. Strings, numbers and
  variables in PowerShell's parentheses count as words of the line (`Start-Process git -ArgumentList @('push', $x)`), also
  behind a type cast (`[string[]]@('push')`).
  `[Diagnostics.Process]::Start('git', 'push origin')` counts as the program with these arguments, not one given a
  `ProcessStartInfo`.
  Program names match in upper and lower case, and with `.exe`, `.cmd` or `.bat`;
- through a program or shell word that runs its arguments: `env` (also `env -S "…"`), `sudo`, `doas`, `xargs`, `timeout`,
  `nice`, `nohup`, `stdbuf`, `setsid`, `time`, `coproc`, `xcrun`, `arch`, `flock` and `script` (also their `-c "…"`),
  `watch`, `nocorrect`, `repeat`, `ssh-agent`, `sandbox-exec`, `parallel` (also its `"…"` and `::: "…"`), `taskset`,
  `chrt`, `strace`, `unshare`, `systemd-run`, `pkexec`, `runuser` (also its `-c "…"`), `chroot`, `unbuffer`,
  `dbus-run-session`, `busybox`, `screen` (also the text of its `-X stuff`), `watchexec` and `entr` (also their `"…"`),
  `fakeroot`, `xvfb-run`, `rlwrap`, `reattach-to-user-namespace`, `proxychains4`, `torsocks`, `gosu`, `setpriv`,
  `firejail`, `bwrap`, `valgrind`, `ltrace`, `chronic`, `faketime`, `dbus-launch`, `cross-env`, `env-cmd`, `envdir`,
  `envchain`, `rvm-exec`, `chruby-exec`, `wsl`, `tsp`, `taskpolicy`, `dtruss`, `wait-for-it`, `tini`, `dumb-init`,
  `su-exec`, `numactl`, `cpulimit`, `prlimit`, `nsenter`, `eatmydata`, `lldb`, `rr`, `heaptrack`, `bear`, `scan-build`,
  `kitty`, `alacritty`, `xterm` (also its `-e "…"`), `gnome-terminal` (also its `-e "…"`), `dtach`, `abduco`, `pkgx`,
  `sshpass`, `onchange`, `reflex` and the like;
- through one of the GNU tools that Homebrew installs with a `g` in front: `genv`, `gnice`, `gnohup`, `gstdbuf`,
  `gtimeout`, `gchroot`, `gsetsid`, `gtime`, `gxargs` and `gfind -exec`. They count as the program without the `g`, as do
  the other GNU tools installed so (`grm`, `gmv`, `gcp`, `gdd`, `gchmod`, `gsed`, `gtar`, `gmake` and the like): `rm`
  denied also refuses `grm`, but `grm` denied leaves `rm` allowed. `gzip` and `gunzip` are not `zip` and `unzip`;
- through a tool or package runner: `npx`, `npm exec`, `pnpm exec` and `mise exec` (also their `-c "…"`), `pnpm dlx`,
  `pnpx`, `uvx`, `uv run`, `uv tool run`, `pipx run`, `python -m` (`python3`, `python3.12`, `py` and the like;
  `python3 -m scripts.deploy` also counts as the script `scripts/deploy.py`),
  `direnv exec`, `launchctl asuser`, `bsexec` and `submit`, `bundle exec`,
  `yarn exec` and `bun exec` (also their `"…"`), `yarn dlx`, both also after `yarn workspace <name>`, `bunx`, `bun x`,
  `bun run`, `poetry run`, `pipenv run`, `op run`, `nix develop -c`, `nix shell -c` and `nix-shell --run "…"`,
  `conda run`, `mamba run`, `micromamba run`, `pdm run`, `rbenv exec`, `nodenv exec`, `goenv exec`, `pyenv exec` and
  `do`, `asdf exec` and `env`, `dotenvx run`, `dotenv`, `aws-vault exec`, `rustup run`, `fnm exec`, `volta run`,
  `pixi run` and `exec`, `hatch run`, `rye run`,
  `cargo watch` (also its `-s "…"` and `-x "…"`), `doppler run` and `infisical run` (also their `--command "…"`),
  `chamber exec`, `sops exec-env` and `exec-file`, `nvm exec`, `rvm … do`, `jenv exec`, `opam exec`, `stack exec`,
  `cabal exec`, `dune exec`, `tox exec`, `composer exec`, `lerna exec`, `nx exec`, `devbox run` and `pueue add` (also
  their `"…"`), `devenv shell`, `flox activate` (also its `-c "…"`), `guix shell … --`, `brew bundle exec`,
  `foreman run`, `honcho run`, `perf stat`, `record` and `trace`, `gum spin`, `just --command`, `gdb --args`,
  `ip netns exec` and `ip vrf exec`, `zellij run`, `attach` and `action new-pane` or `new-tab`, `wezterm start`,
  `record`, `cli spawn` and `cli split-pane`, `nix run nixpkgs#git -- …` (the program counts by the package's name),
  `proto exec`, `vfox exec`, `railway run`, and `corepack` before one of these. A version
  behind the program that `npx`, `npm exec`, `bunx`, `bun x`, `pnpm dlx`, `pnpx`, `yarn dlx`, `uvx`, `uv tool run`,
  `pipx run` or `corepack` fetches is ignored: `npx wrangler@4 deploy` runs `wrangler deploy`, `pipx run twine==6 upload`
  runs `twine upload`, `npx @scope/cli@2` runs `cli`. The other subcommands of these programs (`npm test`,
  `uv pip install`, `pipx install`, `bundle install`, `conda install`) aren't searched, and other spellings such as
  `pip3 install` or `uv pip install` need a rule of their own;
- through a package manager that runs a program of the project by its name: `pnpm wrangler deploy`,
  `bun wrangler deploy`, `yarn wrangler deploy` and `yarn run wrangler deploy` (yarn's also after `yarn workspace <name>`
  and `yarn workspaces foreach`).
  The manager's own subcommands win (`pnpm add wrangler deploy` is allowed). harnessmux can't tell a `package.json`
  script from a program, so a script with the program's name is refused too;
- as a yarn command in a workspace: with `yarn npm publish` denied, `yarn workspace a npm publish` and
  `yarn workspaces foreach -A npm publish` are refused, and with `yarn run deploy` denied, `yarn workspaces run deploy`;
- in the text given to `hyperfine "…"`, `concurrently "…"`, `nodemon --exec "…"`, `chokidar -c "…"`, `sg group "…"`,
  `tmux -c "…"` and the `tmux` commands that open a session, window, pane or popup, `run-shell`, `pipe-pane` and
  `send-keys`;
- that git runs itself: `git submodule foreach`, `git bisect run`, `git for-each-repo`, `git rebase -x "…"`,
  `git filter-branch --tree-filter "…"` and its other filters, `git difftool -x "…"`, `git grep -O"…"`, the
  `--upload-pack "…"`, `--receive-pack "…"` or `--exec "…"` of `clone`, `fetch`, `push` and the like, the `--…-cmd "…"`
  options of `git send-email`, and an alias set on the line (`git -c alias.p=push p`);
- with the program's options and their values in between: `git -C "/tmp/my repo" -c a=b push`, `gh pr -R o/r merge`,
  `cargo +stable publish`. harnessmux knows the options git, npm and cargo take before the subcommand. Any other option
  may or may not take the next word as its value, and the line is refused if either reading runs the command. So with
  `pnpm publish` denied, `pnpm --silent test publish` is refused too; `--option=value` is never in doubt;
- in words the shell makes of braces without quotes (`{git,push}`, `git pus{h,}`, `{1..9}`), after zsh's `=` (`=git push`)
  and in zsh's braces without spaces (`{git push}`, `{ git push}`). The line is also read with the braces as
  text, as `dash` does. Of braces that make very many words, only the first are read: at most 256 on a line, then 16 of
  each word.

The words of a Bash or zsh array (`args=(git push)`, `a+=(…)`, `local`, `declare`, `typeset` or `readonly a=(…)`) are
stored, not run, so they are allowed; a `$(…)` in them runs and is read. They count as a command when the line may run them:
- it has the array's name anywhere else (`"${args[@]}"`, also in a comment), or `${!…}`, zsh's `${(…)…}` or `declare -n`;
- it runs `eval`, `source`, `.`, `trap`, `fish`, PowerShell or `cmd`;
- another word follows the array in its command (`a=(git push) echo`), or the array is zsh's `argv`.

The text of a here-document (`<<EOF`) isn't read as commands, so a commit message or file may mention `git push`:
- When a command on the line names a shell (`bash <<EOF`, `cat <<EOF | sh`), starts one (`su - me <<EOF`,
  `sudo -s <<EOF`, `sudo -i`, `doas -s`, `ssh host <<EOF`, `ssh host "bash -s" <<EOF`) or is `eval` or
  `source`, all of the line's here-documents are read as scripts, also one that only goes to a file.
- So they are when a program on the line starts a shell because it gets no command (`nix-shell <<EOF`, `chroot /mnt`,
  `script /dev/null`, `unshare -r`, `fakeroot`, `nix develop`, `poetry shell`, `newgrp wheel`, `wsl`, `vagrant ssh`,
  `adb shell`, `mosh host` and the like, not `chroot /mnt cat`, `wsl --list` or ast-grep's `sg scan`), or a script it
  runs starts one (`script -c "cat | sh" <<EOF`, `watch`, `npx -c`).
- So they are when a command on the line may run what it reads: `at`, `batch`, `parallel` or `xargs` that gets its
  program from the text (`parallel <<EOF`, `xargs env <<EOF`, not `xargs rm`), or a program from a variable or `$(…)`
  (`while read l; do $l; done <<EOF`), also behind a program such as `sudo` and in a script (`ssh host "$l"`). A
  variable that is only an option's value, a duration or a file isn't the program (`timeout "$T" make`,
  `flock "$lock" make`, `script -c make "$log"`), and the placeholder of `xargs -I %` or `parallel {1}` is.
- So they are when the text lands inside a script for a shell: through a placeholder (`xargs -I % script -c "make %"`,
  `xargs -I % ssh host "make %"`, `xargs -i ssh host "make {}"`) or a variable that `read` or `mapfile` sets
  (`while read l; do ssh host "make $l"; done <<EOF`, also `${x:-$l}`), not one the inner shell expands itself (`script -c 'make "$l"'`).
  Also through a word that `xargs` or `parallel` adds (`xargs ssh host make`), a variable set from such a one (`x=$l`,
  `for x in $l`, `printf -v x %s "$l"`), or a `$(…)` that prints it: `echo "$l"`, or `cat`, `head`, `sed`, `tr`,
  `perl -pe`, `xargs` and the like without a file, also behind a program such as `sudo` (`ssh host "make $(cat)"`,
  not `$(cat VERSION)`, `$(sed -e 1p VERSION)` or `$(git tag | head -1)`).
- `$(…)` and backticks in the text run and are read, unless the delimiter is quoted (`<<'EOF'`).

Nor is the text of a here-string (`cat <<< "git push"`), with the same exceptions; in single quotes, `$(…)` is text.
Here-strings are also read as scripts in more cases:
- with any `xargs` or `parallel` on the line, also `xargs rm`;
- with a variable or `$(…)` anywhere a program may start (`sudo tee "$f"`) or in a script (`ssh host "cat > $f"`).

The program counts by its file name, in the rule too, without its folder and `.exe`, `.cmd` or `.bat`:
`--deny-command ./deploy.sh` refuses a `deploy.sh` in any folder, and `/usr/bin/git push` or `git.exe push` refuses every
`git push`. The other words of the rule count as written. Claude also gets the rule itself, with the text as given.

An option in the denied command has to be on the line too, at any place before a `--`: `--deny-command "git push --force"`
refuses `git push origin --force` and leaves `git push` allowed.
- Short options match in any order and grouping: `rm -rf` also refuses `rm -fr`, `rm -r -f` and `rm -rvf`.
- `--option=value` counts as the option. The word after a denied option may be its value: `npm publish --tag latest`
  also refuses `npm publish ./pkg --tag=latest`.
- Only the spelling you give is matched, so deny `git push -f` as well as `git push --force`. `--force-with-lease` is
  another option.

`make` (`gmake`), `mvn` (`mvnw`), `gradle` (`gradlew`), `just`, `rake`, `ant`, `turbo`, `task` (`go-task`) and `ninja`
take several targets, so the rule's words match at any place and in any order: `--deny-command "make deploy"` also
refuses `make build deploy` and `make ENV=prod deploy`, `turbo run deploy` in the rule also refuses
`turbo run build deploy`, and `make build deploy` in the rule needs both on the line. In doubt the line is refused:
`just build deploy` may only give `deploy` to `build` as an argument. For the others, a folder, build file, Maven profile
or project, Turborepo filter or excluded Gradle task given with its option (`make build -C deploy`,
`gradle build -x publish`) is no target, nor are the words after `--` for `turbo` and `task`
(`turbo run build -- deploy`).

A rule for `gradle` or `mvn` also counts for the project's wrapper script (`./gradlew`, `gradlew.bat`, `./mvnw`,
`mvnw.cmd`), and one for the wrapper also for `gradle` or `mvn`. `--deny-command "gradle publish"` refuses the task in a
subproject too (`./gradlew :lib:publish`). `gradle :lib:publish` in the rule leaves `gradle :app:publish` allowed and
refuses `gradle publish`, which runs the task in every project.

`--deny-command "rake deploy"` also refuses the task with arguments (`rake "deploy[prod]"`); `rake deploy[prod]` in the
rule refuses only those arguments. `turbo run deploy` in the rule also refuses `turbo deploy`, which is the same command,
`turbo watch deploy`, and the task in one package (`turbo run web#deploy`). `turbo run web#deploy` in the rule leaves
`turbo run docs#deploy` allowed and refuses `turbo run deploy`, which runs the task in every package.

Not seen is what the line only builds while it runs (a program or subcommand from a variable, an alias set elsewhere, a
script piped into `sh`), the contents of a script file it starts, code given to an interpreter (`python3 -c`,
`osascript -e`), a script file started by an interpreter not named above (`php deploy.php`, `deno run deploy.ts`), a
command in another git setting (`git -c core.pager="…"`, `core.sshCommand`: any of many settings can hold one), and a command
given to a program harnessmux doesn't know to run one (`docker exec box git push`). Of PowerShell and `cmd`, also not seen
are a script file (`powershell -File build.ps1`), a text piped or given as an expression to `iex` (`'git push' | iex`,
`iex ('git ' + 'push')`), arguments PowerShell computes (`git ('pu' + 'sh')`), arguments in one text
(`Start-Process git 'push origin'`), `--%`, curly quotes, and the command after a condition of `cmd`'s `if` or in its
`for /f`. A line that doesn't name PowerShell or `cmd` is read as a POSIX
shell reads it, also when the agent runs it in one of them. The rules are a best-effort layer, and only an agent's own
sandbox stops a command for sure.

With `--deny-command`, a request to run a command (kind `execute`) that names none harnessmux can read is refused, whatever
`--allow-tool` and `--on-permission` say; the answer's `by` gives the reason. That includes Codex asking for network access
for a command, since it doesn't say which one. The approval of an MCP tool isn't such a request. Gemini CLI sends its
command only as the request's title, so it is read there (`title_is_command` in `agents.toml`; another agent's title may be
a description).

`--deny-tool` and `--allow-tool` match the agent's tool name (`_meta.<agent>.toolName` on Claude, top-level `name` on
Antigravity, else the title; `mcp__lotar__*` matches a prefix).

`run` refuses an empty or blank `--deny-command`, `--deny-tool` or `--allow-tool` (exit 64).

`--confine-writes` refuses edits, deletes and moves outside the working directory and `--add-dir`, and those that name no
path. Symlinks are followed, also one whose target doesn't exist yet; a path with `link/..` has to stay inside both as
the system reads it and with the `..` dropped from the text, and a symlink loop is refused. It also refuses Codex's
requests to make a folder outside them writable in its sandbox, and write access to a glob pattern or a special scope,
which can't be checked. Like all rules it sees only what the agent asks for.

For Antigravity, `--deny-command` also reads `run_command`'s `CommandLine`, `manage_task`
`send_input` `Input`, and `run_workflow` scripts, and `BypassSandbox: true` shell retries are refused at `workspace` (and
`read-only`). In a workflow script it reads the Python strings, lists, tuples and call arguments, also with values known
only when the script runs: `['git', '-C', repo, 'push', *args]` counts as `git push`. Such a script can still hide a
command: a program or subcommand from a variable (`['git', action]`), words from several lists (`['git'] + ['push']`) or
added one by one (`append`), text changed by code (`'hsup'[::-1]`), and a character given by its name
(`'\N{LATIN SMALL LETTER G}it push'`); other string escapes (`'\x67it push'`) are read as Python does.
At workspace, Claude's shell commands run in its OS sandbox, which blocks writes outside the session's directories,
SSH, and the git hosts github.com, gitlab.com and bitbucket.org (so no push, and no fetch from them either). They still
ask, so the rules see each one; Claude also gets
the tool lists and denied commands as its own `allowedTools` and `disallowedTools` (`Bash(git push:*)`). In the library they are `Profile::rules`.

`--mcp FILE` reads `{"mcpServers": {"name": {…}}}`, the format Claude and Cursor use. A server's `type` is `stdio`, `http`
or `sse`; without one, a `command` means `stdio` and a `url` means `http`. An agent that doesn't support `sse` servers
(Codex) refuses to start with one (exit 69, naming it).

As in Claude's `.mcp.json`, `${VAR}` and `${VAR:-default}` are filled in from the environment in a server's `command`,
`args` and `url` and in the values of `env` and `headers`; a variable given with `--env` wins over the inherited one,
and one set to nothing counts as set. Nothing else is expanded: not `$VAR`, other fields, or a variable in a default
(an error). Two things differ from Claude: a variable that isn't set and has no default refuses the file (exit 64,
naming server and variable; so does Cursor's `${env:NAME}`), and credentials such as `ANTHROPIC_API_KEY` are filled in
for remote servers too, which Claude leaves empty, so read a file you didn't write before you pass it. `run` fills
them in once: the session's record holds the values, as it does those of `--env`, so a later `send` or `resume` from
any environment uses the same ones, and a changed token needs a new session. A `--record` file holds them too (a new
one is 0600 on Unix). Keys harnessmux doesn't use (`cwd`, `headersHelper`, `timeout`, a misspelled `envv`) don't stop
the session: `run` names them on stderr (`note: …`).

Only ACP agents take the rules (`--deny-command`, `--allow-tool`, `--deny-tool`, `--confine-writes`), `--on-permission`,
`--mcp` and `--add-dir`. harnessmux can't hold Amp or T3 Code to a ban, so with `--deny-command`, `--deny-tool`,
`--confine-writes` or `--on-permission deny` they refuse to start (exit 64, naming the flags); so does the next `send` or
`resume` of a session saved with one, which needs a new session. With the other flags the session runs without them, and
one `notice` at its start names each that isn't applied. The same notice names `--option` on Amp, `--provider`,
`--worktree`, `--branch` and `--environment` on every agent but T3 Code (the session works in its own directory, not in
a new worktree), and `--branch` without `--worktree` on T3 Code. An ACP agent that doesn't report support for extra
directories (Copilot; `harnessmux capabilities` shows `additional_directories`) isn't sent them, and a `notice` names
`--add-dir`; Claude, Codex and Antigravity take them.

Antigravity starts with `--sandbox` at every level (checked live with `agy` 1.5.23), and harnessmux starts it
with `--gemini-dir <state>/sessions/<name>/gemini --app-data-dir antigravity-cli` (so resume and load find the same
conversation) and writes per-session allow grants into `config/projects/default-cli-project.json`: at `workspace` and
`full`, `write_file` for the working directory, each `--add-dir` and the git common directory; `read_file` for
`~/.gitconfig.local` when present (at `full` for the whole home directory); at every level `write_file` for
`~/.cargo/registry`, `~/.cargo/git` and `~/.npm/_cacache` when present, and `read_url` for the hosts listed in `agents.toml`'s `sandbox_hosts`
(`index.crates.io`, `static.crates.io`, `crates.io`, `registry.npmjs.org`). That is stricter than Claude's sandbox:
Antigravity shell commands can reach only those package registries (through `agy`'s localhost proxy, which exports
`SSL_CERT_FILE`, `CURL_CA_BUNDLE` and `npm_config_cafile` for its temporary proxy CA but not cargo's
`CARGO_HTTP_CAINFO`; on Unix, harnessmux puts `<state>/sessions/<name>/bin` first on `agy`'s PATH with a `cargo` that
sets `CARGO_HTTP_CAINFO="$SSL_CERT_FILE"` when unset, so cargo fetches work, checked live with `agy` 1.5.24), while git
hosts, SSH, raw TCP and other hosts are blocked. The sandbox also blocks signing-agent sockets (such as `~/.ssh`), so signed
commits fail inside it; unsigned commits work, and callers such as lotar commit on the host. Every `run_command` still
prompts harnessmux so `--deny-command` and the `BypassSandbox` refusal keep working. At `full`, Antigravity runs in
`auto` mode, which always runs commands in that sandbox (with or without `--sandbox`, checked live with `agy` 1.5.25);
the home directory grant lets them read home dotfiles such as `~/.gitconfig.local` and lotar's home config, and
`BypassSandbox` retries are allowed.

## Agents

The agent table, [`agents.toml`](agents.toml), says how each agent starts, the pinned adapter version and the ids of
its options. It is read at run time; a file `~/.config/harnessmux/agents.toml` (`%APPDATA%\harnessmux` on Windows)
overrides single keys per agent or adds agents. A `command` of your own replaces the pinned adapter.
An unknown key in your file is refused (exit 64) with an error that names the file, the agent and the known keys; so is a
key of `modes` or `meta` that is no permission, or of `effort` that is no effort. A file with keys of a newer harnessmux
therefore stops an older one.
Agents marked `live = false` are set up from their docs; [docs/agent-cli-research.md](docs/agent-cli-research.md) collects
what those docs say about each CLI's headless mode.

This example sets one key of `codex` and adds an agent. `X.Y.Z` stands for the adapter release you want. A version set in
your file stays until you change it: harnessmux updates no longer move that adapter. Remove the key to go back to the
built-in pin.

```toml
[agents.codex]
adapter = { npm = "@agentclientprotocol/codex-acp", version = "X.Y.Z", bin = "codex-acp" }

[agents.mine]
kind = "acp"
command = ["my-agent", "--acp"]
```

| Agent | Started as | Status |
| --- | --- | --- |
| claude | `claude-agent-acp` | run live: new, send, resume after the owner was killed, cancel, a denied `git push`, `--output-schema`, sealed |
| codex | `codex-acp` | run live: new, send, effort |
| copilot | `copilot --acp --stdio` (1.0.111) | run live: one turn, a model error reported as `turn.failed` |
| t3 | `t3 thread show` and T3 Code's MCP server (T3 Code 0.1.10; the activity 0.1.11; events and results 0.1.12) | run live: a thread in an existing worktree, a later turn, a repeated launch and send, settle, tool calls from the activity, milestones and an output schema; a thread `t3_thread_launch` starts in the project's checkout or a new worktree, and a linked environment (`--environment`), not yet |
| gemini | `gemini --acp` | from its docs, not run live |
| cursor | `cursor-agent acp` | from its docs, not run live |
| droid | `droid exec --output-format acp` | from its docs, not run live |
| opencode | `opencode acp` | from its docs, not run live |
| kilo | `kilo acp` | from its docs, not run live |
| antigravity | `agy acp --sandbox` (1.5.23) | run live: new, send, resume after the owner was killed, cancel, tool calls, permissions, MCP |
| amp | `amp --execute --stream-json`, the prompt on stdin (no ACP server) | from its docs, not run live |

The adapters are young and change fast. harnessmux pins versions it was tested with (acpx's pinned codex-acp 1.x
failed with `model_not_found` for a ChatGPT account, and 2.6.0 refused gpt-6.3-astra, which 2.15.0 offers) and bumps
them in its own releases.

Some adapters send a failed model call as an ordinary reply that ends the turn. harnessmux ends such a turn as
`turn.failed` in two cases:
- No tool ran, and a reply of at most 1,500 bytes starts with an error text it knows, also after `Error:`: a name or
  phrase followed by punctuation or nothing (`model_not_found`, `Not logged in · …`, `Execution failed: …`), a limit
  (`You've hit your usage limit…`) or an HTTP error (`unexpected status 404 Not Found: …`); or it has Claude's
  `· Please run /login`.
- The last paragraph or last message chunk starts with one of Codex's, Antigravity's or Copilot's own errors (`Selected
  model is at capacity`, `⚠ Individual quota reached`, `Error: Authentication failed with provider at …`), or the last
  chunk is Copilot's error for a refused request (`Error: 400 …`), also after tools ran.

An answer that only mentions such a text ("The server answers 401 Unauthorized …"), or that starts with `Error:` and
goes on with a text harnessmux doesn't know, ends as `turn.finished`. So does a turn that handed in its
`--output-schema` result, whatever its reply says.

T3 Code takes the profile's effort and `options` as model options (`effort=high`) only with
`--provider` and `--model`; without them a notice says they are not applied. Its CLI has no child threads, no interrupt
and no permission answers: `capabilities t3` says so, and `cancel` stops waiting while the thread keeps running in T3 Code. A thread that waits for an answer ends
the turn with `waiting_for_answer` and a notice with the thread's link. When a session's owner died during a turn,
the first turn after the resume waits for the thread's run to end, without showing that run's replies, then sends its
prompt; the turn ends with the new run's reply. When that run waits for an answer, or the thread can't be read (10
minutes of failed reads), the turn fails saying the prompt wasn't sent; the next prompt is sent as usual. Resumed with
`resume --follow` (library: `Session::resume_following`), that first turn instead follows the thread's run to its end
and answers with that run's reply, without sending its prompt, as 0.6.1 did; for a caller whose resumed job ends with
the thread's run. That turn keeps the interrupted turn's number; when no thread is found to follow, the interrupted turn
fails and the next prompt is a turn of its own. A `resume --follow` that can't start (the environment doesn't answer)
leaves the interrupted turn open for the next resume. The session's record notes each `t3_thread_launch` (`agent_session_asked`) until the new thread's
id is saved. A session resumed with that note and no id, and the next prompt after a launch whose answer was lost, take
the newest thread with the session's title (`--title`, else its name) made since then, from `t3_thread_list` in the project the thread was launched in. When that list can't be read (three tries), the session starts no thread, as it could be a second
one, and fails the turn; the note stays, so each later prompt and resume looks again. When the list doesn't show the
thread (not listed yet, renamed, or made by a clock that is behind), the next prompt repeats the launch under its
`clientRequestId` without a prompt: T3 Code returns the thread it made, or makes an empty one, and the prompt is sent to
it once its run ends. After a launch that T3 Code refused (`agent_session_refused` in the record), a list without the
thread means there is none: the note is cleared and the next prompt launches the thread itself. A later prompt
(`t3_thread_send`) whose answer is lost is sent once more under its `clientRequestId`: T3 Code returns the run the first
send started, and the turn follows it. When that doesn't tell either, or would need a new sign-in (T3 Code would run the
prompt again), the turn fails, not retryable, with an error that the prompt may be running and the thread's link; the
next prompt first waits for that run to end. The session's record keeps that wait (`agent_run_open`), also the one after
an owner died during a turn: a restarted owner still waits, and `cancel` during the wait ends only that turn, so the
prompt after it waits again. No prompt whose turn ended is sent again on a resume. A turn cut off while it waited has no
run of its own, so `resume --follow` doesn't follow one for it: that turn fails, and the next prompt waits and is sent.
When the T3 Code server doesn't
answer ("Could not reach the T3 Code server") or is stopped ("No running T3 Code server uses …") while a turn follows its thread, the turn doesn't fail: it waits up to 60
minutes for the server and ends from the thread's state. It waits the same way when `t3 thread show` exits with
ServerOwnsDatabaseError (a server from before an app update still runs), with a notice that T3 Code needs a restart.
A t3 session's `--provider` goes with `--model` (`--provider claudeAgent --model claude-haiku-5-5`).

A t3 session starts its thread through T3 Code's MCP tool `t3_thread_launch`, in the T3 runtime mode of its
permissions (read-only `approval-required`, workspace `auto-accept-edits`, full `full-access`): `t3 thread start` takes
no mode, so its thread would run in the project's default, which can be full access. A t3 agent's `modes` in
agents.toml must name a mode for the session's permissions that allows no more than they do (read-only only
`approval-required`, workspace up to `auto-accept-edits`), else the session doesn't start: T3 Code gives a thread
launched without one full access. When the thread's provider (the session's, else the project's default) doesn't
offer that mode, as Muse Code lacks `auto-accept-edits`, T3 Code refuses the launch and harnessmux launches again in
the broadest mode the provider lists that the permissions allow (workspace on Muse Code: `approval-required`), with a
notice; with none, the turn fails. The thread starts in the T3 Code project of the session's directory: in a git
repository the project rooted at one of its checkouts (else the session doesn't start: T3 Code refuses the
repository's worktrees in a project above it), outside git the deepest project folder holding it, on a linked
environment the one at that path. It starts there: where the project's default puts it (T3 Code's
default worktree setting; on a linked environment its checkout, `root`), in a new worktree
(`--worktree main --branch agent/x`), or, when the session's directory is a git worktree of its project, in that
worktree (`existing_worktree`); `--worktree` is refused there. Every later turn of a t3 session goes through
`t3_thread_send`. Both carry a `clientRequestId` made from the session and the turn, so a retry after an error starts no second thread or run.
harnessmux signs in to T3 Code's MCP server once: it makes a pairing code with `t3 auth pairing create` (2 minutes,
never shown or logged) and trades it for an OAuth token, kept for 30 days in `<state>/t3-credential.json` (readable by
the user only). T3 Code lists it as session `harnessmux`; `t3 auth session revoke <id>` ends it, and the next turn
signs in again. The server's address comes from T3 Code's `userdata/server-runtime.json` (`T3CODE_HOME`, default
`~/.t3`), read before each call: after T3 Code restarts on another port, an open session and its running turn go on
there.

`--environment <id|label>` (profile `environment`) runs the session's thread on a linked T3 Code environment (`t3
environment list`; an id wins over a label), such as another machine. This machine's T3 Code server relays every MCP
call there (`environmentId`), and T3's CLI and MCP events reach only this machine, so such a session uses only MCP
tools: its first turn is `t3_thread_launch` (the session's worktree; else a new worktree from `--worktree`; else the
project's checkout), the thread is read with `t3_thread_read` (view `messages`) and a turn follows its run by reading it
every 2 seconds. A read that doesn't get through, or that T3 Code fails with `orchestration_error` (the relay or the
environment not answering), waits up to 60 minutes for the environment; a thread that is gone there
(`thread_not_found`) fails the turn, and any other refusal (`capability_denied`, `invalid_request`, …) fails it right
away with T3 Code's message.
An environment that isn't linked or reachable, or that has no project for the session's path (the same absolute path
there), fails the start with its label before any thread is made; the session never runs on this machine instead.

While a t3 turn runs, harnessmux reads the thread's activity (`t3_thread_read`, view `activity`) every 2 seconds and
sends the turn's run in T3's order: each command, file change and other tool as `tool.started` (id: T3's `itemId`;
title: the command, the file's path, else the tool's title or name; kind `execute` for a command, `edit` for a file
change; a file change's path in `locations`, another tool's `input`) and `tool.finished` once it ends (`completed`,
else `failed`; `output`: a command's output, another tool's), each thought as `thought.delta` and each reply and
proposed plan (its markdown) as `message.delta`, whole, once it has ended; a to-do list as `plan` each time it changes
(T3's step status `running` as `in_progress`); `raw` is T3's item. Searches (`file_search`, `web_search`) and subagents
are tools too. A command's `tool.started` is sent once T3 Code has the command, at the latest with its `tool.finished`
(title `command_execution` when there never was one); other items don't wait for it. A tool's text is read only until
its input and 16 KB of output are there, in at most 20 reads of 20,000 characters; an input or output not reached by
then (after a very long input) is left out, the events are still sent.
The prompt, T3's own notes (`notification`, `system_notice`, `run_interrupt_*`, `compaction`,
`handoff`, `fork`, `thread_created`), checkpoints, errors and its requests to the user (`approval_request`,
`user_input_request`, `secret_request`, `link_request`: a thread that waits on one ends the turn waiting, as above)
send nothing, nor do the items of other threads. A tool call that stays open is read again by itself until it ends,
also when T3 Code moves it to another position in the thread. The
first read of a run goes back at most 100 pages (up to 100 items each, fewer when they are long); a notice says when
items are left out, also when a `cancel` or `close` ends the turn before all were read. When the activity
can't be read, a notice says so and the rest of the turn streams the replies from `t3 thread show`.

A completed t3 turn's `usage` has `input_tokens` (the whole prompt, cached tokens included), `cached_input_tokens`,
`cache_write_tokens` and `output_tokens`. T3 Code's CLI and MCP tools don't give them, so harnessmux reads them from
T3 Code's database (`userdata/statev2.sqlite` in its home), opened read-only. They are the sum over the runs the turn
followed, with those T3 Code continued it with (after a background task, or to ask for the typed result; the turn waits
up to a minute for the run that submitted the result to end). Subagents' tokens are left out, as T3 Code doesn't split
them by cache use. The database is T3 Code's own and an update can change it: when the file, a table or a field is
missing, the database stays locked for 2 seconds, or T3 Code doesn't mark a run's counts complete, the turn ends as
usual without `usage`, and a notice says why, once per session. A turn that failed, was cancelled or waits for an answer
has no `usage`, nor has one on a linked environment, whose database is on that machine.

A t3 turn ends on the thread's milestones, T3 Code's MCP events (`events/stream`, MCP revision 2026-07-28):
`thread.run_settled` (`completed` ends it, `failed`, `interrupted` and `cancelled` fail it with the run's errors) and
`thread.needs_input` (it ends waiting for an answer). harnessmux subscribes before it sends, for the thread, or for
the project before `t3_thread_launch` makes the thread, so a run that ends at once is seen; each milestone of the
thread is a `milestone` event. `t3 thread show` still feeds the replies and tool calls but no longer ends the turn: a
milestone wins over a `thread show` that still shows the same run running, while a newer run or one T3 Code resumes on
its own (background tasks) keeps the turn following. A turn whose send or launch named no run (the
run may have ended before the events were open) ends on either: a milestone, or `t3 thread show` showing the run ended.
When the events can't be read (a T3 Code without them, a refused sign-in, a stream that fails or drops), the turn
follows the run by reading `t3 thread show` every 2 seconds as before, and a notice says so once per session; each
turn tries the events again. "`t3 thread show`" here
is what it shows, read with T3's MCP tool `t3_thread_read` over the session's one sign-in, so a poll starts no `t3`
and makes no T3 auth session (paged back to the newest 20 messages and each reply read whole, as `t3 thread show`
does); a read that fails, or can't get them in 20 pages or a reply in 20 reads, or whose older pages or reply continuations fail, is a `t3 thread show` instead, and a
notice says so once per session; on a linked environment, where there is no `t3 thread show`, such a read is taken
as far as it got. After a failed sign-in, also one after T3 Code refused the session's token, reads
use `t3 thread show` and the activity isn't read for 5 minutes before they try it again, as each sign-in starts `t3`.

`--output-schema <file>` (profile `output_schema`) asks for a turn result that matches a JSON Schema, sent as
`turn.output`. t3 and claude support it; the other agents refuse it at start (no `output` in the agent table), and no
session is made. Nor is one for a schema that isn't a JSON object.
t3 gives T3 Code the schema (`outputSchema`): T3 Code tells the agent to submit it with `t3_submit_output` and
asks again in a continuation run when a run completes without it. After a completed run harnessmux waits for the
result with `t3_thread_wait` (`untilOutput`, up to 10 minutes, but no longer once a wait times out with no run going)
and sends it as `turn.output` after the turn's `message`. When the thread went on by itself and its last run has no
result, one accepted for an earlier run of the turn is sent, the latest that has one. While T3 Code doesn't answer, as
during a restart, it asks again within those 10 minutes. No result, or one that T3 Code refuses or that can't be read in
time, is a notice and the turn ends as it would without a schema.
claude gets the schema as `_meta.claudeCode.options.outputFormat` (`{"type": "json_schema", "schema": …}`, at every
permissions level, `sealed` too): the Agent SDK has the model hand the result in with its `StructuredOutput` tool and
checks it against the schema, asking again when it doesn't match (too many tries end the turn as `turn.failed`).
harnessmux sends the input of the turn's last completed `StructuredOutput` call as `turn.output` after `message`; a
turn that ends without one gets a notice and ends as it would without a schema.

## Events

One JSON object per line. Every event has `v` (format version, 1), `ts`, `session`, `project`, `seq` and, inside a
turn, `turn`; `raw` keeps the agent's own message it came from.

| type | fields |
| --- | --- |
| `session.started` | `agent`, `cwd`, `agent_session`, `how` (new, resumed, loaded), `adapter`, `link` (a T3 Code thread's) |
| `turn.started` | `prompt` |
| `message.delta`, `thought.delta` | `text` |
| `message` | `text`: the whole reply of the turn, before it ends; a blank line splits its separate messages |
| `tool.started` | `id`, `title`, `kind`, `input` (the tool's arguments: `{"command": …}`, `{"file_path": …}`), `locations` (paths) |
| `tool.updated` | `id` and what the agent added while the tool runs: `title`, `kind`, `input`, `locations` |
| `tool.finished` | `id`, `status` (completed, failed), `title`, `output` (text, at most 16 KB, a longer one ends `… [N more bytes]`, or `… [at least N more bytes]` when t3 didn't read it to its end) |
| `plan` | `entries` (`content`, `status`: pending, in_progress, completed; `priority`): the whole plan each time, none when cleared |
| `permission.requested` | `request`, `title`, `options` (`id`, `name`, `kind`) |
| `permission.answered` | `request`, `option`, `by` |
| `usage` | `context_used`, `context_size`, `cost_usd`, `rate_limit` (`status`: allowed, allowed_warning, rejected; `window`, `resets_at`, `utilization`; claude only) |
| `config.changed` | `option`, `value` |
| `notice` | `text` |
| `milestone` | `name` and what the agent's own session says of it; t3: `thread.run_settled` with `run`, `outcome` (completed, failed, interrupted, cancelled), `thread.needs_input` with `request`, `kind` (user_input, approval); `raw` is T3 Code's event |
| `turn.output` | `output`: the result the profile's `output_schema` asked for (t3, claude), before `turn.finished` |
| `turn.finished` | `stop_reason` (end_turn, max_tokens, max_turn_requests, refusal, cancelled, waiting_for_answer), `usage` (`input_tokens`, `cached_input_tokens`, `cache_write_tokens`, `output_tokens`, `total_tokens`: those the agent reports) |
| `turn.failed` | `error`, `kind` (rate_limited, quota, auth_required, overloaded, context_exhausted, transport, other), `resets_at`, `retryable`; `raw` holds the agent's JSON-RPC error |
| `session.ended` | `reason` (closed, idle, or the error); a turn still running or queued without an end event gets `turn.failed` first |

New types and fields can appear within version 1; readers skip what they don't know.

A tool's fields come from what its adapter sends. Claude starts a call with no input and sends the command or path in
`tool.updated` (several, each with all input known so far); Codex sends it with `tool.started` and its title is the
command. `output` is the tool's text content, else its `rawOutput` (JSON other than a string as compact JSON), else
the command's output joined from codex-acp's terminal chunks; `raw` keeps the full output. Amp gives `input` and
`output`; the t3 backend's come from the T3 Code thread's activity, as described above.

A failed turn's `kind` comes from the adapter's error data where it sends some (claude-agent-acp: `data.errorKind`,
`data.resetsAt`, else `data.rateLimit.resetsAt`, ACP's `authRequired` code; a 403 that isn't a revoked token is `other`, and a `rate_limit` whose text names a spend limit or usage an admin disabled is `quota` unless a window of the plan resets; codex-acp 2.15.0: code -32003 for a usage limit, with `data.resetsAt`, or a spend limit; 2.6.0: `data.codexErrorInfo`, with the reason in `data.message`), else from the error text ("You've hit your usage limit",
"Not logged in", "Overloaded", "Third-party quota reached", …). The error data gives `resets_at`, an RFC 3339 UTC time;
for rate-limited errors without error data, a relative `"Resets in <duration>"` phrase in the error text (such as
Antigravity's `Resets in 3h51m10s.`) is counted from now, while clock times in error text are not read. The t3 backend takes it from T3 Code's usage-limit notice (`system_notice`) instead: the Unix seconds
its itemId ends in, else its "resets in 31h 5m" counted from the notice's `updatedAt`. `retryable` is true for rate_limited, overloaded and transport: the same prompt can succeed later (after
`resets_at`) without anyone changing anything. A t3 prompt that never reached T3 Code because it doesn't run (no
`server-runtime.json`, or its address refuses the connection) is `transport`; one that may be running is `other`.

## Library

```rust
use harnessmux::{AgentTable, Effort, Profile, Registry, Session, StartOptions};

let table = AgentTable::load()?;
let profile = Profile { effort: Some(Effort::High), ..Profile::default() };
let options = StartOptions { name: Some("DEV-1".into()), agent: "codex".into(), cwd: "/work/repo".into(), profile, idle_ttl: None };
let session = Session::start(Registry::default(), &table, options).await?;
let mut events = session.events();
let turn = session.send("Fix the failing test").await?;
// read events until event.turn == Some(turn) && event.body.ends_turn()
```

`Session::resume` takes over a session after a restart (`Session::resume_following`: a t3 turn the restart cut off is followed to its end by the next turn, which doesn't send its prompt); `cancel`, `answer`, `set`, `status` and `close` do what the
CLI commands do. `harnessmux::client` reaches sessions another process owns. `AgentTable::insert` adds an agent or
replaces one, for example a copy of `claude` with another `command` (clear its `adapter` so the command runs).

On macOS a process can inherit a pipe another thread is just making, and the pipe's reader then waits until that process
ends. harnessmux therefore starts one process at a time there. A program that starts its own processes from other
threads holds `let _turn = harnessmux::spawn::turn();` while it calls `Command::spawn`, so that they share the lock.

## Recordings and tests

`run --record FILE` writes every ACP message between harnessmux and the agent to a JSONL file, and `harnessmux replay
FILE` is an ACP agent that plays it back: point an agent's `command` at `["harnessmux", "replay", "FILE"]` to run a
session without a real agent. It records ACP agents only: `amp` and `t3` write no file, and a notice says so.
Recordings hold your account details (emails, plans, the agent's command list) and the tokens of `--mcp` servers: the
ones in [`tests/recordings`](tests/recordings) had those removed.

## Develop

```sh
cargo nextest run --workspace                        # tests (recorded sessions, no agents needed)
cargo test --doc                                     # the documentation examples, which nextest doesn't run
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
cargo deny check
cargo xtask changelog                                # no entry under a released version that lacks it
cargo xtask adapters                                 # newer adapter pins, each after a live run (uses the agents' quota)
```

CI runs the tests on Linux, macOS and Windows. A tag `v*` builds the release binaries and publishes the crate to
crates.io (trusted publishing, no stored token).

## License

MIT, see [LICENSE](LICENSE).
