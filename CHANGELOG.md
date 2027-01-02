# Changelog

## Unreleased

- `--deny-command` refuses a Python tool run as a module (`python -m twine upload`, `python3 -u -m twine upload`,
  `py -m twine upload`, `python3 -m pip install`) or through `pipx run` (`pipx run twine upload`,
  `pipx run --spec twine==6 twine upload`, `pipx run twine==6 upload`); they were allowed (HARN-430).
- `--deny-command` refuses a denied Python script run as a module: with `./deploy.py` denied, `python3 -m deploy` was
  allowed, as was `python3 -m scripts.deploy` with `scripts/deploy.py` denied (HARN-442).
- `--deny-command` refuses a denied Python script that `uv run -m`, `coverage run` or `pdb` runs: with `./deploy.py`
  denied, `uv run -m deploy`, `coverage run -m deploy`, `python3 -m pdb -m deploy` and `python3 -m pdb deploy.py` were
  allowed. `uv run -m py_compile deploy.py`, which only names the script as an argument, is no longer refused
  (HARN-443).
- `--deny-command` refuses a program that `pipx run` or `uvx` gets with a space before its version, such as
  `pipx run 'twine >= 6' upload` or `uvx 'twine @ git+https://…' upload`; it was allowed (HARN-432).
- `--deny-command` refuses a program that a package runner gets with a version, such as `npx wrangler@4 deploy`,
  `npm exec wrangler@4 -- deploy`, `npx @scope/cli@2 deploy` or `uvx ruff@latest check`; it was allowed (HARN-425).
- `--deny-command` refuses a denied target of `make`, `mvn`, `gradle` or `just` at any place on the line: with
  `make deploy` denied, `make build deploy` and `make ENV=prod deploy` were allowed (HARN-427).
- `--deny-command` refuses a denied target of `rake`, `ant`, `turbo`, `task` (go-task) or `ninja` at any place on the
  line: with `rake deploy` denied, `rake build deploy` was allowed (HARN-436). Words after `--` are no targets for
  `turbo` and `task`.
- `--deny-command` refuses a program that pnpm, yarn or bun runs without `exec` (`pnpm git push`,
  `pnpm -C app wrangler deploy`, `yarn run wrangler deploy`, `bun wrangler deploy`), also when it is a `package.json`
  script of that name; they were allowed (HARN-426).
- `--deny-command` refuses a denied script started through a shell, `source` or `.` (`bash ./deploy.sh prod`,
  `sh scripts/deploy.sh`, `bash -eo pipefail ./deploy.sh`, `source ./deploy.sh`, `. ./deploy.sh`), while still allowing
  syntax checks (`bash -n deploy.sh`) and scripts named as arguments (`bash test.sh deploy.sh`); it was allowed
  (HARN-429).
- `--deny-command` refuses a denied script started through `python`, `node`, `ruby` or `perl` (`python3 -u ./deploy.py`,
  `node --env-file=.env deploy.js`, `node deploy`, `ruby deploy.rb`, `perl deploy.pl`) or loaded before another one
  (`node --require ./deploy.js test.js`, `ruby -r ./deploy.rb test.rb`), while still allowing syntax checks
  (`node --check deploy.js`) and scripts named as arguments (`python3 test.py deploy.py`); it was allowed (HARN-434).
- `--deny-command` refuses a denied yarn command that runs in a workspace: with `yarn npm publish` denied,
  `yarn workspace a npm publish` and `yarn workspaces foreach -A npm publish` were allowed. So was
  `yarn workspaces foreach -A git push` with `git push` denied (HARN-431).
- t3: a shell command's `tool.started` is sent once T3 Code has the command, at the latest with its `tool.finished`; it
  often came before, with only `$` as its title (HARN-447).
- t3: a tool call that is still open when T3 Code removes an earlier item of the thread gets its `tool.finished`; it
  stayed open, because its position in the thread's activity had changed. An item that lands on a position read before
  such a change is sent too (HARN-446).
- t3: a prompt that was never sent because T3 Code doesn't run (no `server-runtime.json`, or a refused connection) fails
  as `transport`, so retryable; it was `other` (HARN-441).
- t3: a turn that follows its thread, or waits for the thread's earlier run, waits up to 60 minutes for a stopped T3
  Code ("No running T3 Code server uses …"), as for one that doesn't answer; it failed after 10 minutes (HARN-439).
- A T3 Code turn that fails because Claude's API doesn't answer (`Claude sent nothing for 10 minutes. The API or a
  gateway in front of it is not responding.`) ends as `transport`, retryable; it ended as `other` (HARN-440).
- `--deny-command` refuses a denied Gradle or Maven command started through the project's wrapper, and the other way
  around: with `gradle publish` denied, `./gradlew publish` was allowed, as was `./mvnw deploy` with `mvn deploy` denied.
  So was a denied Gradle task in a subproject, such as `gradle :lib:publish` (HARN-435).
- t3: a tool result over about 400,000 characters, such as a screenshot, no longer hides the turn's later tool calls
  ("could not read the T3 Code thread's activity …"). A tool's text is read only until its input and 16 KB of output
  are there; an output not read to its end ends `… [at least N more bytes]` (HARN-445).

## 0.8.0 (2027-01-02)

- `cargo xtask install` installs the binary cargo just built, also when the environment or a cargo config moves cargo's
  target directory; it failed or installed an older build from `target/release` (HARN-363).
- `--deny-command` refuses a command spelled with Python escapes in an Antigravity workflow script
  (`os.system('\x67it push')`, also `\147`, `\u0067` and `\U00000067`); it was allowed. Raw strings and unknown escapes
  keep their backslashes, so `r'C:\new\git.exe'` is read as `git` (HARN-369).
- `--deny-command` refuses a command whose arguments PowerShell gets in parentheses
  (`Start-Process git -ArgumentList @('push','origin')`, `git ('push')`) and one after `return`, `throw` or `exit`; they
  were allowed (HARN-368). An array that a PowerShell condition only tests (`if (@('git'; 'push')) { … }`) is no command
  (HARN-373), nor is one with commas that no command takes (`$words = @('git', 'push')`, HARN-374), also without
  parentheses (`$words = 'git', 'push'`, HARN-375) or before `-contains` and `-in` (`'git', 'push' -contains $word`,
  HARN-382). A command run with `.` in parentheses (`echo (. 'git' 'push')`) is refused (HARN-374). An array that
  `-join` makes one text of is refused also with a comment or a line continuation before `-join` (HARN-380), or in
  parentheses a line break (HARN-383).
- The `message` event and the reply of `harnessmux mcp`'s `wait` have a blank line between an agent's separate messages,
  such as before and after a tool call; they ran together (`…is correct.Now I…`). `message.delta` stays as the agent
  sends it (HARN-371).
- `--deny-command` refuses a program PowerShell starts with `[Diagnostics.Process]::Start('git', 'push origin')`; it was
  allowed (HARN-376).
- `--deny-command` refuses a PowerShell command after `param(…)` on the same line, such as `& { param($x) git push }`; it
  was allowed (HARN-378).
- `--deny-command` refuses PowerShell arguments behind a type cast, such as `git ([string[]]@('push'))`; they were allowed
  (HARN-377). Also with a comment after the cast, `git ([string] <# x #> 'push')`, and after a comment that starts with
  `<#>` (HARN-379), or with a line continuation after or before the cast (HARN-381).
- t3: a turn whose run a T3 Code restart cancelled follows the run T3 Code starts to continue it, for up to 30 seconds
  after T3 Code was last gone; it failed when the thread was read before that run started (HARN-384).
- t3: a turn whose T3 Code sign-in can't start `t3 auth pairing create` because the user's process limit is reached
  (`EAGAIN`) tries again for up to 10 minutes and says so in a notice; it failed at once. A cancel or a close ends the
  wait (HARN-389). The notice comes once for each wait, also for a sign-in while the turn follows its run or waits for
  an earlier one (HARN-390).
- Library: `Error::NoFreeProcess` is a start the system refused at the process limit, such as an ACP agent's, which was
  an `Error::Agent` only its text told apart (HARN-389).
- `--deny-command` allows a here-string that only passes text (`cat <<< "git push"`,
  `git commit -F - <<< "git push fix"`), as it does a here-document; it was refused. When a command on the line may run
  the text (`bash <<< …`, `xargs`, `read c <<< …; $c`), it is still refused (HARN-395).
- `--deny-command` allows a Bash or zsh array that only holds the words of a denied command (`args=(git push)`,
  `local a=(…)`); it was refused. When the line may run the array (`"${args[@]}"`, `eval`), it is still refused
  (HARN-393).
- `--deny-command` refuses a here-document whose text `parallel`, `at`, `batch`, `xargs` (`xargs env <<EOF`) or a
  variable (`while read l; do $l; done <<EOF`) runs; it was allowed (HARN-396).
- `--deny-command` refuses a here-document or here-string given to a program that starts a shell by itself
  (`nix-shell <<EOF`, `chroot /mnt`, `nix develop`, `wsl`) or in a script it runs (`script -c "cat | sh" <<EOF`), and a
  command given to `vagrant ssh -c`, `adb shell`, `mosh host` or `newgrp -c`; they were allowed (HARN-397).
- `--deny-command` judges a here-document better beside options of `parallel`, `xargs` and programs such as `timeout`. It
  allows one next to `parallel -j4 gzip {}`, `timeout "$T" cargo test`, `flock "$lock" make` or `npx -p "$pkg" tool`, and
  refuses one that `xargs -I % env %`, `xargs --delimiter '\n' env`, `xargs flock file` or `parallel :::: -` runs
  (HARN-398).
  So it does for `newgrp - wheel`, `sg - wheel`, `env -S "nix-shell"` and a command in `vagrant ssh -- …`, and allows
  the text beside `vagrant ssh -- cat`, `wsl --list`, `wsl --shutdown` and ast-grep's `sg scan` (HARN-399).
  It allows one next to `script -c make "$log"`, whose variable is only the log file, and
  refuses one that `parallel {1}`, `env -S "$c"`, `stdbuf -o L $c`, `xargs --delim '\n' env` or `parallel` with more
  spellings of its options (`--blocksize 1M $c`) may run (HARN-400).
  It refuses one whose text lands inside a script, as in `xargs -I % script -c "make %"` or
  `while read l; do ssh host "make $l"; done`, also with `npx -c` and `flock f -c` (HARN-401).
  So it does where the text gets there through a word that `xargs` or `parallel` adds (`xargs ssh host make`), a
  substitution (`ssh host "make $(cat)"`) or a variable set from it (`read l; x=$l; ssh host "make $x"`) (HARN-404).
  In other spellings too: `xargs -i` and `--replace` without a placeholder, `builtin read l`, `read -ral` and
  `${x:-$l}` (HARN-407).
  And with `$(command cat)`, `$(cat <&0)`, `$(paste -sd,)`, `$(perl -pe …)`, `$(xargs)` and `printf -v x %s "$l"`, while
  `$(sed -e 1p VERSION)`, `$(grep --regexp=v VERSION)` and `$(git tag | (head -1))`, which read something else, don't
  count (HARN-409).
  And with a backslash or quotes, as in `\read l`, `read \l`, `${x/"a"/$l}` and `${x/\//$l}`, while the placeholder of
  `xargs -0i`, `-ri%` and `--repl` is no added word (HARN-408).
  Nor do `$(perl script.pl -p)`, whose `-p` is the script's, `$( (cat) < VERSION)` and
  `$(git tag | (read l; echo "$l"))` count, while `$(cat 3< VERSION)`, which still reads the text, does (HARN-410).
  And with `xargs -i -n2`, `-i -L1` and `-i -l`, where GNU `xargs` drops the placeholder and adds the words, and with
  zsh's `${'':-$l}`, `${(U)x:-$l}` and `${=x:-$l}` (HARN-411).
- `--deny-command` refuses a command in a `case` inside `$(…)` (`echo "$(case $x in a) git push;; esac)"`); it took the
  `)` after the pattern for the end of the `$(…)` and allowed it (HARN-413).
  And with zsh's `$=l`, `${=l}`, `${(U)l}`, `${${l}}`, `${x::=$l}`, `${x:/v/$l}` and flags with an argument
  (`${(j:):)x:-$l}`), but not with `${(q)l}`, which quotes the text (HARN-412).
  And with `$(perl -F: -e …)` and `$(perl -lae …)`, whose `-F` and `-a` read the text as `-n` does (HARN-414).
  And with zsh's `${x:^l}` and `${x:^^l}`, which add the value of `l`, also after `+` or a nested index (`${+x:^l}`,
  `${x[$i[1]]:-$l}`) (HARN-416).
  And after several indexes (`${x[1][1]:-$l}`, `${x[1][1]:^l}`) (HARN-418).
- `--deny-command` refuses a command after a keyword that needs no `;` before it: `for i do git push; done`,
  `if [[ a ]] then git push; fi`, `while [[ a ]] do git push; done`, and a `then` or `do` right after `fi`, `done` or
  `esac`; they were allowed (HARN-415). Also one after zsh's `}` without a `;` (`{ ls } always { git push }`,
  `if { ls } then git push; fi`), and after a `[[ … ]]` with a bare `for`, `select`, `repeat` or `case` in it
  (`if [[ a && for == for ]] then git push; fi`) (HARN-417).
- `--deny-command` refuses a command where a brace touches a word in zsh (`{ git push}`, `time {git push}`,
  `{ ls } always {ls; git push}`, `case $x {a) git push}`), one after a block that follows a redirection
  (`>f { ls } always { git push }`) and one after `{a,b} always {`; they were allowed (HARN-419).
- `--deny-command` refuses a command in zsh's `case` after a redirection inside `$(…)`
  (`echo $(>f case x in x) git push;; esac)`), and in one with braces (`>f case x { x) git push}`); they were allowed
  (HARN-420).
- `--deny-command` refuses a command after a zsh block whose `}` touches a redirection or `]]`
  (`{ ls >f} always { git push }`, `{ [[ a ]]} always { git push }`), and in any shell one right after `2>&-`, `>-` or
  `<-` (`2>&- git push`); they were allowed (HARN-421). Also one after a `|` or `&` that touches `&-`
  (`ls 2>&-|git push`, `exec 3>&-&& git push`) (HARN-422).
- t3: a turn with `--output-schema` reports a result that the agent submitted after its thread went on by itself, which
  T3 Code accepts for the run before; the turn said "submitted no result" (HARN-423).

## 0.7.0 (2026-12-30)

- `run --record` no longer passes `HARNESSMUX_RECORD` to the agent process: an ACP session the agent starts itself
  used to truncate and overwrite the outer session's recording, breaking `harnessmux replay`. An explicit
  `--env HARNESSMUX_RECORD=…` still reaches the agent (HARN-328).
- Homebrew (`localtaskrepo/lotar` tap) and Scoop (`scoop-lotar` bucket) install the CLI (HARN-114).
- `attach <name>` on a closed session exits 64 and names `--from-start`, which prints its log; it hung without output.
  It also exits when the session closes while it follows and stdin stays open. `attach --project` prints a session
  that starts later from its first event (HARN-110).
- `attach --project` prints a new session that reuses a closed one's name from its first event, after the closed one's
  last events; it showed nothing of it. Library: `Follower::open` and `Follower::read_from` (HARN-130).
- codex: the adapter pin moves from codex-acp 2.6.0 to 2.15.0, which offers gpt-6.3-astra (2.6.0 refused it as a
  model value). 2.15.0 sends a usage or spend limit as error code -32003: a usage limit is `rate_limited` with
  `resets_at` from `data.resetsAt`, a spend limit `quota` (HARN-96).
- codex: the adapter pin moves on to codex-acp 2.16.1, which runs Codex 0.178.0 and keeps a session's model, effort
  and permissions when it is resumed (HARN-107).
- claude: the adapter pin moves from claude-agent-acp 0.107.0 to 0.118.1. Its errors map to the right kind: a usage
  limit sent as code -32003 is `rate_limited` also without a reset time, `resets_at` is that of the full window that
  resets last, and a 403 that isn't a revoked token is `other`, not `auth_required`. An invalid Claude settings file
  now fails the session start (HARN-111).
- `turn.finished` takes its token counts from the prompt result as the agent sent it, not from agent-client-protocol's
  typed response, which has no `usage` from 5.10 on. Builds with 5.10 and later keep the counts (HARN-180).
- Sealed sessions refuse `--env` and `--option` (they could undo the agent table's `sealed` mapping), and `set` refuses
  their mode option. Claude keeps no transcript of them (`persistSession = false`), so a sealed session can't be
  resumed once its owner process ends: `send` and `resume` then fail with exit 64 (HARN-75).
- After an idle stop: `harnessmux mcp`'s `wait` returns the reply of a turn sent later; it answered with the earlier
  stop and an empty reply. Its `close` ends a session no process owns, and its `cancel` says that none does, as the
  CLI's do. `send`, `set` and `resume` start the owner with the `--idle-ttl` the session was started with (saved in its
  record, 0 = never) instead of 30 minutes. A `close` after the owner was killed no longer repeats an event's `seq`.
  Library: `client::close` and `client::request_running` (HARN-116).
- `harnessmux mcp`: `list` returns an object, `{"sessions": [...]}`, instead of an array, which MCP clients refused.
  A running `wait` no longer holds up other calls, so `cancel` can end the turn it waits for. A `start` without `agent`
  or `prompt`, or whose agent doesn't start, leaves no session behind. `list` and `status` mark a session whose owner
  died mid-turn with `"owner_alive": false`, as the CLI's `--json` does. `send` answers once the turn is saved, so a
  wait for the latest turn right after it no longer gets the turn before. Owners that end no longer stay as zombie
  processes while the program that started them runs (HARN-109).
- amp and t3: a session with `--on-permission` (other than `deny`), `--allow-tool`, `--mcp` or `--add-dir` says in one
  `notice` at its start which of them aren't applied; they were ignored without a word. The turn runs as before
  (HARN-117).
- amp and t3 refuse to start (exit 64) with `--deny-command`, `--deny-tool`, `--confine-writes` or `--on-permission
  deny`, which they can't enforce; the flags were ignored. A session saved with one fails its next `send` or `resume`
  the same way: start a new one without the flag. Library: `Error::Invalid` from `Session::prepare`, `start`, `resume`
  and `open`; `AgentSpec::check_bans` (HARN-124).
- `--confine-writes` refuses Codex's requests to make a folder outside the session's directories writable
  (`request_permissions`, or a command's `additionalPermissions`), also for a glob pattern or a special scope, and an
  edit, delete or move that names no path; they were allowed. It also sees a path given only in the diff, and Claude's
  `NotebookEdit` (HARN-152).
- `run` and `send --wait` print the session's notices since the command started (`note: …` on stderr), such as a flag, an
  effort or a mode that isn't applied; they reached only the log. With `--json` they print `session.started` and these
  notices too. Library: `client::wait_turn` passes both to `each` (HARN-125).
- A closed stdout (`| head -1`) no longer panics: `prune` deletes everything it would have, where it stopped partway, and
  the commands that print stop quietly with exit 141. A turn that `run` or `send --wait` started runs on (HARN-118).
- A status request (`status`, `list`, MCP, `ipc::owner_running`) no longer restarts the idle TTL: a session polled more
  often than its `--idle-ttl` never stopped (HARN-120).
- `harnessmux serve <name>` run by hand without `--idle-ttl` uses the idle time saved in the session's record, 0 = never;
  it always took 30 minutes (HARN-121).
- `set` lasts across resumes: after an idle stop or a killed owner the next `send`, `set` or `resume` put the profile's
  model, effort, mode and `--option` values back without a word, so a session switched to `plan` could edit files again.
  The session record keeps the values; one the agent no longer takes is a `notice` that names it (HARN-126).
- A session log cut off mid-line (full disk, power loss) no longer breaks `attach --from-start` with exit 74: the cut
  line is skipped, and the next event starts on a line of its own instead of being lost on the cut one (HARN-131).
- Starts at the same time no longer share a session: each `run`, MCP `start` and `Session::start` without a name gets
  its own, named `<agent>-<date>-<time>` with `-2`, `-3`, … when that is taken (a second run within the second exited
  64). Of starts with the same name one wins; the others exit 64 with "session … exists" and send nothing. A start
  that fails removes only its own session. Library: `client::spawn_prepared` (HARN-129).
- `--option` on amp, `--provider`, `--worktree`, `--branch` and `--environment` on every agent but t3, and `--branch`
  without `--worktree` on t3 are named in the session's `runs without …; not applied` notice; they were ignored without
  a word. The turn runs as before (HARN-127).
- `deny_commands` also matches behind an option whose value is a separate word, of any program (`gh pr -R o/r merge`,
  `kubectl -n prod delete`), behind `cargo +stable`, after more options of `bash -c` (`bash -c -e "…"`), in
  `find -exec` and in `function f { …; }`. When an option harnessmux doesn't know may or may not take the next word, the
  line is refused (HARN-135).
- A turn that ran or waited in the queue when its session's owner was killed ends as `turn.failed` on the next resume or
  `close`; a `wait` for it hung until its timeout. A queued one's error says that its prompt never ran. t3 resumed with
  `--follow`: the turn that follows the thread's run keeps the interrupted turn's number (HARN-133).
- `deny_commands` with an option in it (`git push --force`, `rm -rf`) refuses the lines that have the option, at any
  place and with short options in any order; it refused nothing. A denied program that runs other commands (`sudo`,
  `bash -c`) is refused itself too (HARN-137).
- `list --project` and `attach --project` show the sessions started in a directory outside git, also earlier ones; they
  found none. `GIT_DIR`, `GIT_WORK_TREE` and `GIT_COMMON_DIR` in the environment, as in a git hook, no longer file a
  session under their repository, and a submodule's sessions get its checkout as project, not `.git/modules/<name>`; t3
  finds the T3 Code project there. Library: `SessionRecord::in_project` (HARN-134).
- An agent started from a git hook no longer inherits the variables that name the hook's repository (`GIT_DIR`,
  `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE` and the like), so its git commands work on its own directory's
  repository; `--env` keeps one. On Windows a program that links the library and has them still passes them to ACP
  agents (HARN-144).
- An agent that doesn't answer a `set` no longer blocks its session: `send`, `cancel`, `answer` and `close` work
  meanwhile, and the `set` fails after 25 s or when the session stops (HARN-140).
- `harnessmux mcp`: a `wait` with a very large `timeout_seconds` no longer ends the server; it waits without a limit. A
  `turn` or `timeout_seconds` that isn't a whole number of 0 or more is refused (it was ignored), and so is a turn the
  session hasn't had, at once and with its last turn named. Library: `client::wait_turn` takes any timeout (HARN-141).
- Sessions started at the same time install a missing Claude or Codex adapter once: the others wait for that install and
  use it. Each ran its own `npm install` in the same directory, and most of Codex's failed with `EEXIST`. An adapter's
  directory appears only when its install has finished, so the next start installs again after a failed or killed one
  (HARN-147).
- `prune` also deletes installed Claude and Codex adapter versions (about 400 MB each) that the agent table doesn't pin
  and no session used within `--older-than`, and what an unfinished install left. One a running session uses stays, also
  when another harnessmux version started it. Library: `prune_adapters` and `Pruned::Adapter` (HARN-148).
- While an agent starts, which can take minutes, its session's owner answers. `close` stops the agent within seconds,
  and the waiting `run`, `send` or `resume` fails with exit 64; it said it had closed the session while the start went
  on, and the log repeated `seq`. `send` waits for the start, and its prompt runs after `run`'s own; it started a
  second owner. `status` answers at once, with `starting`. Library: `client::spawn_prepared_with_prompt`,
  `ipc::Request::First`, `Status::starting` (HARN-146).
- `capabilities <agent>` stops an agent that doesn't answer within 60 s (`--timeout <seconds>`) and exits 69 with an
  error that names it; it hung without a message. Installing the adapter doesn't count towards the limit. Library:
  `capabilities::probe` takes the limit, by default `capabilities::PROBE_TIMEOUT` (HARN-151).
- `capabilities <agent>` shows `fork` as true for an agent that offers it; it was false for every agent (HARN-151).
- `cancel` while an agent starts also drops the prompts other processes sent with `client::request` during the start:
  each sender gets an error that says it was cancelled before it ran. They ran once the agent was ready (HARN-155).
- t3: `cancel` and `close` end a turn within seconds also while it waits for its `--output-schema` result or for a `t3`
  command that hangs; the turn went on and ended as completed, or never. A `t3` command that doesn't end within 30
  seconds is stopped and counts as failed (HARN-156).
- A short answer that only mentions an error text ("… answers 401 Unauthorized …", "… a usage limit of 100 …") or starts
  with `Error:` ends as `turn.finished`; it failed the turn. The reply has to start with an error text harnessmux knows.
  A turn that handed in its `--output-schema` result isn't failed for its reply's text either (HARN-160).
- Agents with the older ACP `modes` list: `status` shows the mode after the agent changes it itself; it kept the old one.
  When such an agent sends its options anew, `mode` stays listed and `set <name> mode` works; both were lost, also after
  a resume with `session/load` (HARN-142).
- t3: a turn reports every tool call, thought and reply while an earlier tool call stays open; at most the first 1000
  items from that call on were reported. Long items no longer cut the first read of a run short, a run that ends with
  many items unread is read to its end, and a notice says when items are left out (HARN-157).
- amp: a turn no longer runs on until every process amp started has exited. `cancel` and `close` kill amp and, on Linux
  and macOS, the processes it started, except those in a process group of their own. When amp exits by itself, what it
  started keeps running. If such a process holds amp's output open, the turn ends 2 seconds after amp's exit (HARN-150).
- `--confine-writes` refuses an edit that leaves the session's directories through a symlink whose target doesn't exist
  yet or through `link/..`, and one through a symlink loop; they were allowed (HARN-165).
- A start that takes longer than 5 minutes stops the agent and its owner, and its prompt never runs. `run` failed and
  deleted the session, but the prompt ran once the agent was ready, so a retry did the work twice. The error says why
  instead of naming a deleted log. A `send` or `resume` that takes that long stops its owner too and keeps the session.
  `serve` run by hand has the same limit; `Session::start`, `open` and `resume` have none. Library: `Session::serve`
  (HARN-164).
- On Linux and macOS, an owner that hangs during its start and is killed for it takes its agent with it; the agent could
  run on (HARN-170), also when `ps` takes more than 5 s to list it (HARN-203); macOS needs no `ps` for it (HARN-231).
- A `send`, `set`, `resume` or MCP `send` that arrives while the session's owner stops after its idle time waits for
  it and resumes the session; it failed, and the prompt was lost. `status --json` has `"stopping": true` meanwhile.
  Library: `client::set`; `Status::stopping` and `Reply::stopping` (HARN-163).
- copilot: a turn that ends with `Error: Failed to get response from the AI model; retried …` is `turn.failed`, also after
  retry notices or tools; it was `turn.finished`. Its `kind` comes from the `Last error` (HARN-167).
- t3: an open session goes on after T3 Code restarts on another port. Every `send` failed with "Could not reach the T3
  Code server" until the session's owner stopped, and a turn running on a linked environment waited 60 minutes for the
  old address, then failed (HARN-168).
- t3: when T3 Code resumes a turn's run as a new one, a tool call of the first run that is still open gets its
  `tool.finished` when it ends, and the first run's last items are reported before the new run's; both were lost
  (HARN-159).
- Windows: `run --name X` right after `close X` waits for the closed session's owner to go and starts; it could fail with
  "the session is stopping" or "already has an owner", without running its prompt (HARN-172).
- copilot: a turn whose request the provider refused (`Error: 400 …`, `Error: Authentication failed with provider at …`,
  `Error: Model '…' not found on provider at …`) is `turn.failed`; it was `turn.finished`. A 401 is `auth_required`
  (HARN-171).
- t3: when `cancel` or `close` ends a turn before harnessmux has read all its run did, a notice says that items are
  missing; they were left out without a word (HARN-162).
- t3: a turn that waits for its `--output-schema` result asks again after T3 Code restarts, for up to 10 minutes; it
  ended without its `turn.output` (HARN-174).
- `--deny-command` reads a here-document up to its delimiter: a quote in the text (`Don't` in a commit message) hid every
  command after it. The text itself counts as commands only when a shell, `eval` or `source` is on the line. Also seen
  now is a command after a `$` that ends a quoted word (`grep "foo$" x && git push`) (HARN-175).
- t3: a turn whose activity can't be read reports every reply. It reported none after the 20th, so the CLI's text output
  ended without the final reply (HARN-179).
- A tool call an ACP agent sends already `completed` or `failed` (codex's "View Image", antigravity's file reads) gets
  its `tool.finished` with status and output right after `tool.started`; it stayed open and its output was lost. Later
  updates of that call add no events (HARN-178).
- `--deny-command` also reads a here-document as a script when `su`, `sudo -s`, `sudo -i` or `doas -s` starts the shell,
  and sees the command in `su -c "…"` (HARN-177).
- `run --name foo.json` is refused with exit 64 and the reason, also for `.events.jsonl`, `.owner.log` and `.lock`: the
  name could be another session's file. While a session `foo` existed it failed with "Not a directory" and left a lock
  file. Sessions saved under such a name still list, resume and close. Library: `Error::Invalid` from
  `SessionRecord::new` (HARN-187).
- `harnessmux mcp`: an argument the tool doesn't have, or a `start` argument that isn't a string, is refused with its name
  and value. It was ignored, so a `start` with `permission: "read-only"` ran with `workspace`. `null` for an optional
  argument counts as left out, also in `wait`, which refused it (HARN-191).
- `--mcp`: a server with `"type": "sse"` reaches the agent as `sse`; it was passed on as `http`. An agent that doesn't
  support SSE servers (codex) refuses to start (exit 69) and names the server. A `type` other than `stdio`, `http` and
  `sse` is an error, and the error for a wrong entry names its server. Library: `McpServer::Sse`, a new variant that an
  exhaustive `match` has to handle (HARN-184).
- A session's owner that fails to accept a connection, for example because it is out of file descriptors, accepts again
  20 ms later. After one such error `send`, `cancel` and `close` failed until the idle time stopped it (HARN-182).
- Installing the Claude or Codex adapter no longer runs its packages' install scripts, which npm 10 and 11 did, and
  takes no release younger than 3 days (npm 11.10 or later). A `min-release-age` or `before` in your npm configuration
  wins; an adapter pinned to a younger release needs `npm_config_min_release_age=0` (HARN-194).
- `capabilities <agent>` reports the agent's answers also when the agent crashes as harnessmux hangs up; claude's adapter
  sometimes does (`write EPIPE`), and the command failed with exit 69. A session that stops after its idle time ends
  with the reason `idle` then, not with that crash (HARN-198).
- `attach --project` reads another project's session record again only when it changed. It read every saved session five
  times a second: half a CPU core with 6000 of them. Library: `watch::ProjectWatch` (HARN-186).
- `capabilities <agent>` starts the agent in a new folder with a random name that only the user can open; in a shared
  temp directory another user could prepare the folder and so give the agent instructions. Two probes at once in one
  process no longer share it. Ctrl-C stops the agent, deletes the folder and exits 130 (HARN-195).
- `deny_commands` refuses a command run through ssh (`ssh host "git push"`) and a here-document that a shell on the other
  machine gets (`ssh host <<EOF`, `ssh host "bash -s" <<EOF`); they were allowed (HARN-197).
- `--deny-command` refuses a command given as one word to `sudo -s`, `sudo -i` or `doas -s` (`sudo -s "git push"`), and
  one in `su --command="…"`, `su --session-command="…"` or `su -c"…"` without a space; they were allowed (HARN-190).
- `attach <name>` prints the last events of its session and exits 0 also when a new session takes the name right after
  the close. It could go on without output and send typed lines to the new session. Library: `client::send_to`,
  `SessionRecord::same_session` (HARN-201).
- `attach --project` no longer reads a closed session of the project again once it printed its last event. With 6000 of
  them it kept most of a CPU core busy (HARN-192).
- A failure known only by its text (T3 Code runs, errors an adapter sends as a reply) gets its kind where it was `other`:
  `You've hit your session limit` and any other named limit `rate_limited` (a spend limit `quota`), `API Error:` with
  a 401, 429 or 5xx status by that status, Copilot's `Authorization error` `auth_required`, and Claude Code's refused
  connection, missing internet route and unreachable server `transport`, so retryable (HARN-204).
- A permission request that arrives after a `cancel` is answered as cancelled until the turn ends, whatever the policy and
  the rules. `--on-permission allow` approved it, and `ask` kept the turn open for an answer (HARN-205).
- `run --name X` is refused with exit 64 when session X's record can't be read, for example one a newer harnessmux saved;
  the error names the file and the reason. It deleted X's log and record, and an X that still ran got the prompt.
  `close X` reaches the owner of such a session, and `close X --forget` deletes it. Library: `client::forget` (HARN-199).
- `--deny-command` refuses a command given to `env -S "…"`, `trap "…" EXIT` or `coproc`, and one run through `gtimeout`,
  `xcrun`, `arch`, `flock`, `script` or `watch` (also `flock … -c "…"`, `script -c "…"`, `watch "…"`); they were allowed
  (HARN-208). A line with many of these programs in a row (`env env …`, `watch watch …`, `sudo -s sudo -s …`) no longer
  hangs the request (HARN-217), nor does one with many `find . -exec` or `env -S` (HARN-224).
- Control characters in an agent's text are printed in a visible form (`\r`, `\x1b`): in titles, permission requests,
  notices and errors on stderr, and in text on stdout when that is a terminal. A title could erase its line and show
  another command than the one `answer` allows. A reply to a pipe or file and `--json` are unchanged (HARN-207).
- A line break sent as `\r\n` and split across two chunks of a reply is a line break on a terminal; it showed `\r`
  (HARN-214).
- `run`, `send` and `resume` show what the agent wrote to stderr whenever it exits before its session is open (not signed
  in, a missing runtime); often the error was only `Incoming transport closed`. Library: such an exit is `Error::Agent`,
  also during a resume (HARN-210).
- Windows: a program is found as `<name>.exe`, `.cmd` or `.bat`, no longer as the shell script `<name>` that npm puts
  beside `<name>.cmd` and Windows can't start. It was picked for `npm` itself, which installs the Claude and Codex
  adapters, and for agents installed with npm. Library: `paths::find_program` (HARN-221).
- An unknown key in the user's `agents.toml` is refused with exit 64, also a key of `modes` or `meta` that is no
  permission and one of `effort` that is no effort; the error names the file, the agent, the key and the known keys. It
  was ignored, so a session with a misspelled `meta` ran without its sandbox settings. Library: `AgentTable::load` and
  `parse` fail with `Error::Invalid`; deserializing an `AgentSpec` refuses unknown fields, `name` too (HARN-215).
- A session's record has its new state before the log has the event that changed it (a turn's end, a permission request
  or its answer): `list` right after a `wait` could still show `running` (HARN-230).
- A `send`, `set` or `resume` whose session's owner can't start prints the error of that start only. It repeated those of
  all the session's earlier failed starts, the oldest first (HARN-211).
- An agent that exits with a non-zero status before its session is open has its stderr once in the error of `run`,
  `send`, `resume` and `capabilities`; it was there twice (HARN-218).
- `run`, `send` and the MCP tools `start` and `send` refuse a prompt that is empty or only whitespace (exit 64), before a
  session or turn starts. When `cmd` failed, `cmd | harnessmux run claude -` spent a turn on nothing (HARN-222).
- A failed tool is named on the terminal by the title shown before when the agent sends none with its end
  (`✗ cargo test`); it was only `✗ tool failed` (HARN-232).
- `harnessmux mcp` skips a line on stdin that isn't valid UTF-8, as it does one that isn't JSON. It ended with exit 74,
  so later requests and running `wait` calls got no answer (HARN-233).
- `--deny-command` refuses a command after `NAME+=value`, `a[1]=value` or `{fd}>file`, and one spelled with escapes
  (`$'\x67it' push`, also `\NNN`, `\uHHHH` and `\cX`); they were allowed. A quoted number before `>` is a word, not a
  descriptor (`git -C "2">log push`), and a here-document's delimiter in `$'…'` is decoded (HARN-235).
- `status` (CLI and MCP) of a session whose owner runs but doesn't answer within 30 s, or is stopping, shows the recorded
  state, as `list` does; it said `interrupted` and `"owner_alive": false`, as for a killed owner (HARN-236).
- amp: a prompt that starts with `-` (a Markdown list, `---` front matter) reaches amp, on the first turn and on later
  ones. It failed the turn with `unknown option` (HARN-242).
- `run` kills an owner that hangs as it is handed the first prompt, with its agent, as it does one that hangs earlier in
  the start. It gave up after 60 s and left both running (HARN-238).
- `run` refuses `--env =x` and `--option =x`, which have no name (exit 64), before a session starts. The agent got a
  variable with an empty name, or failed on the option once it had started (HARN-243).
- An empty chunk of a reply after a finished line no longer prints a blank line before the next tool line or at the end
  (HARN-244).
- `list` and `attach --project` skip a session record they can't read also when nobody reads stderr; they crashed with
  exit 101. The warning names the file once. Library: `error::note_err` prints a line to stderr without the panic of
  `eprintln!` (HARN-247).
- `attach <name>`: a typed line that isn't valid UTF-8 is named on stderr and not sent, and the lines after it are
  sent. It and every later line were dropped without a message (HARN-246).
- The `/tmp/harnessmux-<hash>/` that a deep state directory's sockets are in is removed with its last socket: when the
  owner ends, and by `close --forget` and `prune`. It stayed for good (HARN-239).
- `--deny-command` also checks a command with `{fd}>file` as bash 3.2 (macOS `/bin/bash`) reads it, with `{fd}` as a
  word: `git -C {fd}>log push` is refused (HARN-241).
- amp and t3: `run --record` says that it isn't applied, in the session's `runs without …; not applied` notice; it wrote
  no file without a word. Only ACP agents are recorded, as `--help` and the README now say (HARN-249).
- `attach --project` ends the line a session's reply left open before it prints another session's reply. The two ran
  together on one line (HARN-250).
- `attach --project` names a session log it can't read on stderr once, tries it again on each look and goes on with the
  project's other sessions. It ended with exit 74 and followed none of them. Library: after an error
  `Follower::read_from` starts at the same event again (HARN-252).
- `capabilities`: Amp's `offers.resume` is true, as harnessmux continues its thread; it was false. A prompt sent during a
  turn is `"messages_while_running": "queued by harnessmux"` for Amp (it was false) and T3 Code (it was "queued by T3")
  (HARN-258).
- Unix: `close --forget` of a running session also deletes its lock file, `sessions/<name>.lock`; it stayed for good.
  `prune` deletes old lock files without a session and, on every system, old `.<name>.<pid>.tmp` files that an
  unfinished save of a session record left (HARN-257).
- `run --output-schema` refuses a file that holds no JSON object, such as `5`, `[]` or `null` (exit 64), before a session
  starts; the turn ran. Library: so does `Session::prepare`, with `Error::Invalid` (HARN-253).
- An agent that exits with status 0 before its session is open always has its stderr in the error of `run`, `send`,
  `resume` and `capabilities`; when it was gone before the first write, the error could be only `Broken pipe`. harnessmux
  now starts ACP agents itself instead of through agent-client-protocol, and reads their stderr to its end (HARN-260).
- `status` prints `stopping` while a session's agent stops after its idle time; it printed `idle`, and only `--json` had
  `"stopping": true` (HARN-262).
- `--on-permission ask`: a permission request the agent sent between two turns keeps the session `waiting`, and its idle
  time from running out, until it is answered; the end of the next turn made it `idle`. `cancel` without a running turn
  answers it as cancelled; it did nothing. A turn that ends with its own request open, and `close`, answer it as
  cancelled with a `permission.answered`; the agent got an internal error at a turn's end, and the log had no answer
  (HARN-264).
- `harnessmux mcp`: `initialize` confirms only the MCP versions the server supports (2024-11-05, 2025-06-18 and
  2025-11-25) and answers any other, or none, with the newest of them; it confirmed whatever version the client sent. A
  call of an unknown tool is the JSON-RPC error -32602, as MCP describes, instead of a tool result (HARN-266).
- t3: when T3 Code's answer to a session's first prompt is lost, the next prompt looks for the thread T3 Code may have
  made, waits for its run and is sent to it; it was dropped, and its turn ended with the first prompt's answer. The
  lookup, also after a restart, finds the thread of a session without `--title` too. A prompt sent after a `resume
  --follow` that couldn't look up its thread is sent; it only followed the thread's earlier run (HARN-268).
- t3: when T3 Code's thread list doesn't show the thread of such a lost launch (not listed yet, renamed, or made by a
  clock that is behind), also after a restart, harnessmux repeats the launch under its request id without a prompt, which
  returns that thread or makes an empty one, and sends the prompt to it; the prompt was dropped (HARN-271).
- t3: after a launch that T3 Code refused, a resume whose lookup finds no thread clears the record's
  `agent_session_asked` again, and the next prompt launches the thread itself instead of an empty one first. Library:
  `SessionRecord::agent_session_refused` (HARN-288).
- `close` of a session whose owner was killed also removes the dead process's `owner_pid` from the record. Windows:
  `prune` deletes an old session whose owner was killed, and an adapter version only such sessions used; it took the
  `owner_pid` left in the record for a running owner (HARN-273).
- An ACP agent that doesn't report support for extra directories (Copilot) is no longer sent those of `--add-dir`, and
  a `notice` at the session's start and at each resume says the flag isn't applied; nothing said so (HARN-276).
- `run --add-dir` with a directory that doesn't exist, or with a file, exits 64 and names it; the session started and
  nothing said so. `--cwd` with a file says that it is not a directory, not that it doesn't exist. Library:
  `Session::prepare` and `Session::start` check `Profile::add_dirs` (HARN-278).
- `run` refuses an empty or blank `--deny-command`, `--deny-tool` or `--allow-tool` (exit 64), before a session starts;
  such a rule was accepted and matched nothing. Library: `Session::prepare` and `Session::start` check `Profile::rules`
  (HARN-282).
- `run --mcp` with a file it can't use (broken JSON, no map of servers, a wrong entry) names the file in its error, as
  `--output-schema` does. Library: `parse_mcp_file`'s errors no longer start with "MCP server file: " (HARN-280).
- `run --record` with a file that can't be created or written exits 74 and names it, before the agent starts; it exited
  69, as if the agent couldn't be started (HARN-283).
- Claude Code's lost connection or sleeping computer (`Connection lost mid-response`, `Your computer went to sleep
  mid-response`) and T3 Code's `The provider event stream closed unexpectedly.` are `transport`, so retryable; they were
  `other` (HARN-285).
- More errors from Claude Code's docs get their kind; they were `other`. Timeouts and stalled or dropped responses
  (`Request timed out`, `No response from API`) are `transport`; `experiencing high load` and `Server error
  mid-response` are `overloaded`; `Request rejected (429)` is `rate_limited`; a team's shared budget is `quota`. A
  gateway's spend cap is `rate_limited` when the text names its reset, else `quota`. A limit named with a model version
  (`Opus 5.5 limit`) is `rate_limited` (HARN-340).
- Claude Code's `You've hit your individual usage limit` (usage-based billing's spend limit) is `quota`; it was
  `rate_limited`. A spend limit or shared budget whose text names a reset (`· your session limit resets 3:45pm`) is
  `rate_limited`; it was `quota`. A gateway's `spend limit unavailable` is `overloaded`, so retryable; it was `other`
  (HARN-344).
- claude: a spend limit that the adapter sends with `errorKind: "rate_limit"` is `quota`, not retryable and without
  `resets_at`; it was `rate_limited`. It stays `rate_limited` when a window of the plan resets (HARN-349).
- claude: usage that an admin disabled is `quota`, not retryable and without `resets_at`: `Your usage allocation has been
  disabled by your admin`, `Your group's usage limit is set to $0`, `Your seat type doesn't include usage credits` and
  `This service is disabled for your org`. It was `rate_limited`, or `other` or `rate_limited` as text only. It stays
  `rate_limited` when a window of the plan resets (HARN-350).
- `send`, `resume` and `set` on a stopped session whose working directory is gone, or is now a file, exit 64 and name it;
  the agent was started there and nothing said so. The session stays resumable for when the directory is back. A t3
  session with a thread goes on without its directory, also when it needs the `t3` CLI, which failed to start there.
  Library: `Session::resume`, `Session::resume_following`, `Session::open` with `resume` and `client::ensure_owner`
  check it (HARN-289).
- amp: a failed run's `turn.failed` has Amp's own message, from the `error` of its result line, or of its system error
  line when no result line follows. It said only `amp reported an error` or `amp exited with …`, always as `other`; a
  usage limit is now `rate_limited` (HARN-292).
- `replay` with a broken recording names the broken line's number in the file; blank lines before it weren't counted
  (HARN-294).
- t3: an open session goes on after T3 Code restarts on the same port. T3 Code no longer knew its MCP session, so until
  the session's owner stopped every `send` failed with a 404, a running turn lost its tool calls and thoughts, an output
  schema's result was lost, and a turn on a linked environment failed after 60 minutes (HARN-291).
- `--deny-command` refuses a command run through more programs: `nocorrect`, `repeat`, `ssh-agent`, `sandbox-exec`,
  `fd -x`, `parallel`, `taskset`, `chrt`, `strace`, `unshare`, `systemd-run`, `pkexec`, `runuser`, `chroot`, `unbuffer`,
  `dbus-run-session`, `busybox`, `uv run`, `uvx`, `npx`, `npm exec`, `pnpm exec`, `mise exec`, `direnv exec` and
  `launchctl asuser`, and in the text given to `npx -c`, `tmux`, `hyperfine` and `sg`; they were allowed (HARN-296).
- `run --mcp` fills in `${VAR}` and `${VAR:-default}` in a server's `command`, `args`, `env`, `url` and `headers`, as
  Claude does; the agent got them as text. A variable that isn't set and has no default exits 64 and names the server and
  the variable. The session's record holds the values. Keys harnessmux doesn't use, such as `cwd` or a misspelled `envv`,
  are named on stderr; they were dropped without a word. Library: `parse_mcp_file` takes a lookup for the variables
  and returns an `McpFile`, the servers and the ignored keys (HARN-298).
- `run --record` creates its file readable by the user only (0600 on Unix), as it can hold those tokens (HARN-298).
- `--deny-command` refuses a command in an Antigravity workflow script that also holds values known only when it runs:
  `subprocess.run(['git', '-C', repo, 'push', *args])`, a tuple or separate arguments (`os.execlp`,
  `create_subprocess_exec`), text joined with `+`, and a string continued on the next line; they were allowed (HARN-300).
- `--deny-command` refuses a command that git runs itself: `git submodule foreach`, `git bisect run`,
  `git for-each-repo`, `git rebase -x`, the filters of `git filter-branch`, `git difftool -x`, `git grep -O`,
  `--upload-pack`, `--receive-pack` and `--exec`, the `--…-cmd` options of `git send-email`, and an alias set on the line
  (`git -c alias.p=push p`); they were allowed (HARN-304).
- `--deny-command` refuses a command run through `bundle exec`, `poetry run`, `pipenv run`, `yarn exec`, `yarn dlx`,
  `bunx`, `bun x`, `bun run`, `bun exec`, `pnpx`, `op run`, `nix develop -c`, `nix shell -c`, `nix-shell --run`,
  `screen` (also text typed with `-X stuff`), `watchexec` and `entr`; they were allowed (HARN-305).
- `--deny-command` refuses the text given to `bundle exec`, `bun exec` and the like after an option with a separate
  value (`bundle exec --gemfile x "…"`), and a command run through `bundle e`, `ex` and `exe`, Bundler's short names for
  `exec`; they were allowed (HARN-308).
- `--deny-command` refuses a command given to PowerShell or `cmd` (`pwsh -Command "…"`, `powershell "…"`, `cmd /c "…"`,
  `-EncodedCommand`, `iex "…"`), as Codex starts every command on Windows; they were allowed. Program names now match in
  upper and lower case, on every system, and with `.cmd` or `.bat` as with `.exe` (HARN-315).
- `--deny-command` refuses a command run through `csh -c`, `tcsh -c`, `conda run`, `mamba run`, `micromamba run`,
  `pdm run`, `rbenv exec`, `nodenv exec`, `goenv exec`, `pyenv exec`, `pyenv do`, `asdf exec`, `asdf env`, `dotenvx run`,
  `dotenv` and `aws-vault exec`; they were allowed (HARN-316).
- `attach --project` skips what a session logged before the attach also when its first look couldn't read the session's
  record; it printed the whole old log as new (HARN-314).
- `--deny-command` reads Gemini CLI's command from the request's title, the only place it sends it (`title_is_command` in
  `agents.toml`), and refuses any other request to run a command that names none it can read, such as Codex's for network
  access; the policy decided them, and allowed them by default (HARN-322).
- `--deny-command` refuses a command run through `rustup run`, `fnm exec`, `volta run`, `pixi run`, `pixi exec`,
  `hatch run`, `rye run`, `cargo watch` (also its `-s "…"` and `-x "…"`), `doppler run` and `infisical run` (also their
  `--command "…"`), `chamber exec`, `sops exec-env` and `sops exec-file`; they were allowed (HARN-319).
- `--deny-command` refuses a command run through the GNU tools that Homebrew installs with a `g` in front: `genv` (also
  `genv -S "…"`), `gnice`, `gnohup`, `gstdbuf`, `gchroot`, `gsetsid`, `gtime`, `gxargs` and `gfind -exec`, as `gtimeout`
  was already; they were allowed. A ban on one of these programs (`find`) also covers its `g` name (HARN-318).
- `--deny-command` with a path or a Windows extension in its program (`./deploy.sh`, `/usr/bin/git push`,
  `git.exe push`) refuses the command, by file name and so in any folder; such a rule refused nothing (HARN-335).
- `--deny-command` refuses a command run through `yarn workspace <name> exec` and `yarn workspace <name> dlx`; they were
  allowed (HARN-310).
- agent-client-protocol moves from 5.9 to 5.10, now the oldest version the crate builds with (HARN-188).
- t3: a turn whose thread couldn't be read as its run settled goes on when T3 Code resumes that run, e.g. after a
  background task; it ended with the interim reply. A turn also ends when the thread first shows its run after T3 Code
  resumed it as another; it never did (HARN-307).
- amp: a long prompt, such as one with a pasted diff, reaches amp, on the first turn and on later ones. It failed the
  turn with `Argument list too long`: harnessmux now gives amp the prompt on stdin, not as an argument (HARN-325).
- An agent that ends while the session's effort, mode or a value from `set` is applied fails `run`, `resume` or `send`
  with exit 69, its exit status and its stderr, and a new session leaves nothing behind. The session counted as started,
  with a notice that the option was not applied (HARN-333).
- t3: a prompt whose `t3_thread_send` answer was lost is sent once more under the same `clientRequestId`, so T3 Code
  returns the run it already started and the turn ends with that run's reply. The turn failed though the prompt ran, and
  a retry ran it twice. When the second answer is lost too, the error says the prompt may be running and links the
  thread, and the next prompt waits for that run. A resumed session that can't read its thread takes the thread's link
  from its event log (HARN-330).
- t3: a prompt waits for an earlier turn's run that may still go on also after the session's owner restarted or an
  earlier wait was cancelled; it reached the thread while that run went on. The record keeps this as `agent_run_open`.
  `resume --follow` no longer answers a turn that was cut off during that wait with the earlier run's reply (HARN-338).
- `--deny-command` with a GNU tool also refuses the name Homebrew installs it under, with a `g` in front: `rm` covers
  `grm`, and `mv`, `cp`, `dd`, `chmod`, `sed`, `tar`, `make` and the others likewise; they were allowed. `grm` denied leaves
  `rm` allowed, and `gzip` and `gunzip` are not `zip` and `unzip` (HARN-321).
- `--deny-command` refuses a command run through more programs; they were allowed (HARN-326):
  - `nvm exec`, `rvm … do`, `rvm-exec`, `chruby-exec`, `jenv exec`, `opam exec`, `stack exec`, `cabal exec`, `dune exec`,
    `composer exec`, `tox exec`, `devbox run`, `devenv shell`, `flox activate` (also its `-c "…"`), `guix shell … --`,
    `brew bundle exec`, `foreman run`, `honcho run`, `corepack`, `cross-env`, `env-cmd`, `envdir`, `envchain`;
  - `lerna exec`, `nx exec`, `nodemon --exec "…"`, `concurrently "…"`, `just --command`, `gum spin`, `pueue add`, `tsp`;
  - `fakeroot`, `xvfb-run`, `rlwrap`, `reattach-to-user-namespace`, `proxychains4`, `torsocks`, `gosu`, `setpriv`,
    `firejail`, `bwrap`, `valgrind`, `ltrace`, `perf stat`, `record` and `trace`, `chronic`, `faketime`, `dbus-launch`, `wsl`.
- `--deny-command` refuses a command after `fish`'s `and`, `or`, `not` and `begin`, one given to `fish -C "…"`
  (`--init-command`) or to a second `-c`, one run by the shells `ash`, `rbash`, `yash` (also `--cmdline "…"`), `mksh`
  and `oksh`, also through a here-document, and one after `eval --` (HARN-336).
- Library: `Session::prepare` and `Session::start` save a relative `Profile::add_dirs` path as an absolute one, resolved
  against the calling process's directory, as for `cwd`. With `confine_writes`, edits there were refused, and edits in a
  folder of that name under the session's working directory were allowed (HARN-342).
- `--deny-command` refuses a command run through more programs; they were allowed (HARN-345):
  - `taskpolicy`, `dtruss`, `wait-for-it`, `tini`, `dumb-init`, `su-exec`, `numactl`, `cpulimit`, `prlimit`, `nsenter`,
    `ip netns exec`, `ip vrf exec`, `eatmydata`, `gdb --args`, `lldb`, `rr`, `heaptrack`, `bear`, `scan-build`;
  - `zellij run`, `attach` and `action new-pane` or `new-tab`, `wezterm start`, `record`, `cli spawn` and `cli split-pane`,
    `kitty`, `alacritty -e`, `xterm -e`, `gnome-terminal`, `dtach`, `abduco`;
  - `pkgx` (also `git@2 push`), `nix run nixpkgs#git -- push`, `proto exec`, `vfox exec`, `railway run`, `sshpass`,
    `onchange`, `chokidar -c "…"`, `reflex`.
- `--deny-command` refuses a command written with brace expansion (`{git,push}`, `git {push,}`, `git pus{h..h}`), with
  zsh's `=` before the program (`=git push`) or in zsh's braces without spaces (`{git push}`); they were allowed
  (HARN-346).
- t3: a completed turn's `turn.finished` has `usage`: input, cached, cache-write and output tokens, read from T3 Code's
  database, opened read-only, and summed over the runs the turn followed. When they can't be read, `usage` stays empty
  and a notice says why, once per session. Subagents' tokens are left out (HARN-352).
- `usage` has `cache_write_tokens`, also for ACP agents that report it (HARN-352).
- amp: `usage` has `cache_write_tokens` when Amp reports `cache_creation_input_tokens` (HARN-356).
- Building from source needs a C compiler: SQLite is compiled in (HARN-352).
- The adapter pins move on after a live run: claude-agent-acp 0.118.1 to 0.119.2 (a loaded or resumed session keeps its
  model, a reply that Claude Code rewrites arrives once) and codex-acp 2.16.1 to 2.18.0 (runs Codex 0.180.0; a
  cancelled prompt also stops its subagents).
- amp: the docs link in `harnessmux capabilities --json` and in the error for a missing `amp` opens the page on
  `--execute`; the old page no longer describes it (HARN-357).
- macOS: a process harnessmux starts no longer inherits a pipe another thread is just making, whose reader then waited
  until that process ended. Processes start one at a time there. Library: a program that links the crate holds
  `spawn::turn()` while it starts its own (HARN-359).

## 0.6.3 (2026-12-10)

- t3: an opt-in follow-only resume: `Session::resume_following` (CLI `resume <name> --follow`) makes the first turn
  after resuming a session whose owner died mid-turn follow the thread's run to its end and answer with that run's
  reply, without sending its prompt, as 0.6.1 did. `Session::resume` and `send` keep sending the prompt once the run
  ended (HARN-70); `client::ensure_owner_following` starts such an owner for a session another process may own
  (HARN-93). `backend::Start` gains `follow_interrupted` for it.
- A turn still running when the session stops gets `turn.failed` before `session.ended`: on `close` ("the session was
  closed before the turn ended", also when the agent errors as it is cut off), on a driver error, and when the agent
  stops otherwise; turns still queued then fail the same way. A `send` after the idle TTL fired is refused instead of
  being accepted and lost (HARN-68).
- Unix: `prune` deletes an ended or idle session only while holding its lock, so it keeps the record of an owner
  starting a `resume` that hasn't bound its socket yet. An owner that locked a lock file another process unlinked
  meanwhile opens the path again, so two owners can no longer both pass the lock (HARN-85).

## 0.6.2 (2026-12-08)

- t3: the first prompt after resuming a session whose owner died mid-turn is sent once the thread's run ends; that
  run's reply ended the new turn as its answer, and the prompt was lost. A run that waits for an answer, or a thread
  that can't be read, fails the turn saying the prompt wasn't sent (HARN-70).
- t3: a session in a git repository starts its thread in the T3 Code project rooted at one of the repository's
  checkouts, not the deepest project folder holding it, so a worktree outside its repository's folder no longer lands
  on a parent folder's project that T3 Code refuses it in; with no such project the session fails naming the folder
  to add (HARN-86).
- t3: a session whose thread id wasn't saved looks the thread up with `t3_thread_list` in the project it was launched
  in, not with `t3 thread list --project`, which picks the deepest project folder holding the path and could search
  another project and launch the thread again (HARN-87).
- t3: a reply too long to read over MCP (more than 20 reads of 20,000 characters) is read part by part once per
  session, not again by the activity and each later thread read; those go straight to `t3 thread show` (60 reads
  of it in a turn became 20) (HARN-84).
- t3: a turn whose thread can't be read (`t3 thread show` or `t3_thread_read` failing for another reason than a server
  that doesn't answer) goes on reading it for up to 10 minutes instead of failing after three reads, with a notice
  naming the cause; `turn.failed` and `settle` now say why the read failed (HARN-83).
- t3: a session resumed after its owner died before saving its thread id no longer takes a same-title thread that
  another session in the harnessmux home saved. With other same-title sessions still waiting for theirs, sessions and
  threads are paired in time order; when their counts differ, or a session record can't be read, the turn fails
  naming the threads and the next prompt looks again. `Registry::list_strict` reads every record or fails (HARN-77).
- `harnessmux prune` (and `Registry::prune`) deletes ended and idle sessions not used for 30 days (`--older-than`),
  logs without a session and socket files no owner answers on; `--dry-run` only lists them. `close --forget`
  (`Registry::remove`) also deletes the owner log and a dead socket (HARN-73). `prune` prints each item as it goes,
  so a delete error (exit 74) still lists what it removed before; `Registry::prune` passes each `Pruned` item to a
  callback (HARN-81).
- Unix: `prune` and `close --forget` delete a socket (and a lock file without a session) only while holding the
  session's lock, so they no longer delete the socket of an owner that started between their check and the delete;
  an owner's held lock now also keeps its lock file (HARN-80).
- Unix: the state directory, `sessions/` and `sockets/` are 0700 (tightened if older versions left them open) and
  session files (record, event log, owner log) 0600, so other users can't read prompts, replies or a session's
  environment. A `/tmp/harnessmux-<hash>/` socket directory (a state directory too deep for a socket path) that isn't
  the user's own with mode 0700 is now an error naming it, instead of being used. One user's sessions are still not
  isolated from each other (README) (HARN-74).
- `close` falls back to ending the session in the registry only when no owner answers; a Close that failed while the
  owner still runs (the 30 s answer timeout) now returns the error instead of marking it Ended behind a live owner.
  `list` skips a session record it can't read, with a warning, instead of failing. A new owner appends to
  `<name>.owner.log` instead of truncating it. After `session/load`, the history the agent replays is no longer
  written to the event log again (HARN-76).
- Two owners starting at once on a session with a leftover socket could both bind it, the second deleting the
  first's socket: two agents then wrote one event log. On Unix an owner now holds `sessions/<name>.lock` while it runs
  (HARN-71).
- amp: a prompt sent after amp's result line but before amp exits runs once amp exits; it was dropped, and the session
  stayed running forever (`send --wait` hung). A Cancel then goes to that prompt; a turn ends once (HARN-69).
- Queued turns that `cancel` or `close` drop end as `turn.finished` with `stop_reason` cancelled, after a notice that
  says why; when the agent stops with an error, they fail with it as the running turn does. A `send --wait` on such a
  turn no longer waits for the session to end, which with `--idle-ttl 0` never came (HARN-67).
- A turn whose ACP agent dies mid-reply fails as `transport` (retryable) when the SDK reports "Incoming transport
  closed" before harnessmux sees the agent exit; it was `other` (HARN-67).
- Antigravity at `full` gets the per-session sandbox grants too, plus read access to the home directory: its mode
  `auto` always runs commands in agy's terminal sandbox, which denied home dotfiles, so `git` failed on
  `~/.gitconfig.local` and lotar ran without its home config (HARN-64).

## 0.6.1 (2026-12-06)

- A t3 turn no longer fails when `t3 thread show` exits with ServerOwnsDatabaseError (a T3 Code server from before
  an app update still runs): the turn waits for it as for a server that doesn't answer, with a notice that T3 Code
  needs a restart (HARN-59).
- Claude's rate limit window gets its `utilization` from `unifiedWindows[<window>]` when the event has none at the
  top level, as Claude Code sends it unless it warns; the top-level value still wins (HARN-55).
- `--output-schema` works for claude: harnessmux passes the schema as `_meta.claudeCode.options.outputFormat`, and
  the input of the turn's last completed `StructuredOutput` tool call (the Agent SDK checked it against the schema)
  comes as `turn.output`; a turn without one gets a notice. Sealed sessions too. Agents that can't return a result
  (all but t3 and claude: no `output` in the agent table) refuse `--output-schema` at start instead of ignoring it
  (HARN-50).
- `--permissions sealed` (profile `permissions: "sealed"`): a session with no tools, no MCP servers, no settings,
  CLAUDE.md or memory, in an empty folder under the session's state directory, on the agent's own login. Claude maps
  it (agents.toml `meta.sealed`); every other agent refuses it, as does a sealed session with MCP servers, extra
  directories, allowed tools or a policy other than deny (HARN-49).
- A t3 session no longer runs every thread with full access: each thread starts through `t3_thread_launch` in the T3
  runtime mode of the session's permissions (read-only `approval-required`, workspace `auto-accept-edits`, full
  `full-access`), never in the project's default, and `t3 thread start` is no longer used. A t3 agent whose `modes`
  name no mode within the permissions starts no thread. When the thread's provider doesn't offer the mode (Muse Code
  lacks `auto-accept-edits`), harnessmux launches again in the broadest mode it lists that the permissions allow, with
  a notice, or fails the turn when there is none (HARN-40).
- A t3 turn reads its thread with `t3_thread_read` over the session's MCP sign-in instead of starting
  `t3 thread show` every 2 seconds, which started T3 Code's Electron binary and made a T3 auth session each time
  (about 1,800 an hour per running turn). The read pages back to the newest 20 messages and reads each reply whole,
  as `t3 thread show` does. A read that fails or can't get them all falls back to `t3 thread show`, and a notice says
  so once per session (on a linked environment a read past those caps, or whose older pages or reply continuations fail, is taken as far as it got); after a failed sign-in, also one after T3 Code refused the session's token, reads skip MCP for
  5 minutes (HARN-39).
- Antigravity below `full`: cargo reaches crates.io through `agy`'s sandbox proxy without the agent setting anything.
  `agy` exports its temporary proxy CA as `SSL_CERT_FILE` but not `CARGO_HTTP_CAINFO`, so cargo on macOS failed with
  TLS error 60 (HARN-45). harnessmux now puts `<state>/sessions/<name>/bin` first on `agy`'s PATH with a `cargo` that
  sets `CARGO_HTTP_CAINFO="$SSL_CERT_FILE"` (unless already set) and runs the next `cargo` on PATH. Unix only. It
  skips its own directory however PATH spells it (`dir/`, `dir//`, a symlinked parent, a relative entry with `CDPATH`
  set), so it can't run itself again and spin forever (HARN-47, HARN-53).

## 0.6.0 (2026-12-03)

- Antigravity starts as `agy acp --sandbox`. Below `full`, harnessmux passes a per-session `--gemini-dir` under the
  session's state directory (`--app-data-dir antigravity-cli`, so resume/load find the same conversation) with
  `config/projects/default-cli-project.json` grants: at `workspace`, `write_file` for `cwd`, `--add-dir` and the git
  common directory; at both `read-only` and `workspace`, `read_file` for `~/.gitconfig.local` when present, `write_file`
  for `~/.cargo/registry`, `~/.cargo/git` and `~/.npm/_cacache` when present, and `read_url` for `agents.toml`'s
  `sandbox_hosts` (`index.crates.io`, `static.crates.io`, `crates.io`, `registry.npmjs.org` — stricter than Claude's
  sandbox: only those package registries are reachable, git hosts and SSH are blocked, and signing-agent sockets stay
  blocked so callers such as lotar commit on the host). Every `run_command` still prompts harnessmux.
- Antigravity (`agy acp`) is marked live (`agents.toml`, `live = true`, `agy` 1.5.23): effort maps to
  `thought_level` (`low` … `xhigh`, `max` → `xhigh`), permissions map to `plan` / `default` / `auto`, and
  effort-suffixed model slugs (`gemini-4-neon-high`, as `agy models` lists) split into `model` and `thought_level`
  when `--effort` is unset (emitting a notice if `--effort` overrides the slug's suffix).
- Permission rules cover Antigravity's tool names (top-level `name`), `run_command` (`CommandLine`), `manage_task`
  `send_input` (`Input`), `run_workflow` scripts (`Script` / `ScriptPath`), `Path` / `TargetFile` write paths, and
  refuse `run_command` `BypassSandbox: true` requests outside `full` permissions (and when `confine_writes` is set).
- `acp_map::failure_in_reply` and `failure::TEXTS` classify Antigravity's quota-reached replies (`Third-party quota
  reached`, `Individual quota reached`, `You have exhausted your quota on this model`, sent as ordinary replies with
  `stopReason: end_turn`) as `turn.failed` with `kind: rate_limited`, and parse relative `"Resets in <duration>"`
  durations (such as `Resets in 3h51m10s.`) into `resets_at`; `failure::TEXTS` also classifies `RESOURCE_EXHAUSTED` /
  quota-exhausted error texts as `rate_limited`.

## 0.5.0 (2026-11-26)

- A t3 session can run its thread on a linked T3 Code environment: `run --environment <id|label>` (profile
  `environment`). Every MCP call names it; its first turn is `t3_thread_launch`, reads are `t3_thread_read` and turns
  follow the run by polling, as T3's CLI and events reach only the local server. An unknown or unreachable
  environment, or one without the session's project, fails the start. A `Profile` built without
  `..Default::default()` needs the new field (HARN-33).
- A remote thread read is judged by T3 Code's failure code, not its message: `thread_not_found` is a gone thread,
  `orchestration_error` and a read that doesn't get through wait for the environment, and any other refusal
  (`capability_denied`, `invalid_request`, …) fails the turn right away with T3's message instead of waiting an hour.
  Every refused MCP call now names T3's message, not its JSON (HARN-34).

## 0.4.0 (2026-11-26)

- A t3 turn ends on T3 Code's MCP events (`events/stream`): `thread.run_settled` and `thread.needs_input` of its
  thread, subscribed before the send (for the project before a launch), each sent as the new `milestone` event. A
  milestone wins over a `t3 thread show` still behind it; `thread show` still feeds the replies and tool calls. When
  the events can't be read, the turn polls `t3 thread show` as before and a notice says so once per session (lotar
  DEV-877).
- A profile's `output_schema` (`run --output-schema <file>`, t3 only) asks T3 Code for a typed result
  (`t3_submit_output`); a completed turn sends it as the new `turn.output` event before `turn.finished`, or a notice
  when the run submitted none. A library match on `EventBody` without `_` needs the two new variants, and a `Profile`
  built without `..Default::default()` the new field (lotar DEV-877).

## 0.3.1 (2026-11-25)

- A t3 turn that fails on a usage limit reports `resets_at` from T3 Code's own usage-limit notice: the Unix time its
  item id ends in, else its "resets in 31h 5m" counted from the notice. Before, it had none, so a caller retried
  instead of waiting for the reset (lotar DEV-855, HARN-31).
- A t3 turn no longer reports T3 Code's own notes (`system_notice`, `run_interrupt_*`, `compaction`, `handoff`,
  `fork`, `thread_created`) or its requests to the user (approvals, questions, secrets, links) as tool calls titled
  with their type: they send nothing. A to-do list (`todo_list`) is a `plan` event each time it changes, and a
  proposed plan a `message.delta` with its markdown (HARN-19).

## 0.3.0 (2026-11-22)

- An agent that refuses to resume or load the session (`session/resume`, `session/load`) makes `Session::resume` fail
  with the new `Error::NotResumable` and the agent's message, so a caller can start a new session instead. Before, it
  was `Error::Protocol`, like a refused `initialize` or `authenticate`, which still are. A library match on `Error`
  without `_` needs the new variant (lotar DEV-777, HARN-25).
- A t3 turn whose activity read fails mid-turn still sends the replies the activity saw running as `message.delta`
  from `t3 thread show`. Before, those were counted as sent and only came in the turn's final `message` (HARN-23).

- An owner that takes over a session numbers its events after the log's last `seq`. Before, it counted on from the
  record's saved count, so after an owner was killed mid-turn the next owner's first events repeated seqs already in
  the log (lotar DEV-590).
- Tool calls say what they did: `tool.started` gains `input` (the tool's arguments, ACP `rawInput`) and `locations`
  (paths); the new `tool.updated` carries the title, kind, input or paths an adapter sends while the tool runs
  (claude-agent-acp sends a Bash command or Read path only there, so before, Claude tool calls were just "Terminal");
  `tool.finished` gains `output`, the tool's text output cut at 16 KB (`OUTPUT_LIMIT`), for Codex joined from
  codex-acp's terminal output chunks, for Amp from its `tool_result`. A `plan` update is a `plan` event with
  `entries` (`content`, `status`, `priority`). The event format stays version 1. A library match on
  `EventBody::ToolStarted` or `EventBody::ToolFinished` without `..` needs it now, hence the minor version (HARN-14).
- `harnessmux run` and `attach` without `--json` print a running tool's new title from `tool.updated` as another
  `· <title>` line, so a Claude Bash call shows its command, not only "Terminal" (HARN-18).
- `harnessmux list` and `status` show a running or waiting session whose owner process is gone (killed before it
  saved its state) as `interrupted`; `--json` keeps the recorded `state` and adds `"owner_alive": false`. Before,
  such a session kept showing `running` (HARN-20).
- A t3 turn reports what the T3 Code thread does, live: its commands, file changes and other tools as `tool.started`
  and `tool.finished` (with a file change's path, a tool's input and a command's or tool's output), its thoughts as
  `thought.delta` and its replies as `message.delta`, in T3's order and with T3's item as `raw`, from the thread's
  activity (`t3_thread_read`, view `activity`). Before, it sent only the replies. When the activity can't be read, a
  notice says so and the turn streams the replies from `t3 thread show` as before (HARN-15).

## 0.2.1 (2026-11-21)

- A t3 session with a provider and model starts its thread at the profile's effort and `options`, as T3 Code's model
  options (`t3 thread start --option effort=high`, `modelSelection.options` for a thread in a worktree); an `effort`
  in `options` gives way to the profile's effort. Without a provider and model a notice says they are not applied;
  before, effort was always dropped. `capabilities t3` says `"effort": "with --provider and --model"` (HARN-8).

## 0.2.0 (2026-11-20)

- `turn.failed` says what the failure means: `kind` (rate_limited, quota, auth_required, overloaded,
  context_exhausted, transport, other), `resets_at` (when a usage limit resets) and `retryable`, and `raw` holds the
  agent's JSON-RPC error. They come from claude-agent-acp's error data (`errorKind`, `rateLimit`), codex-acp's
  (`codexErrorInfo`, whose `data.message` is now the error text, not "Internal error: {…}") and ACP's `authRequired`
  code first, else from the error text. A library match on `EventBody::TurnFailed { error }` needs `..`
  now, hence the minor version (lotar DEV-683).
- A t3 run that fails ends `turn.failed` with T3 Code's error for it (the provider's rate or usage limit, a worktree
  T3 couldn't recreate), read from the thread's activity with `t3_thread_read`, so its `kind` is typed too; before, it
  said only that the run ended with status 'failed' (HARN-2).
- `usage` carries Claude's usage-limit window as `rate_limit` (`status`, `window`, `resets_at`, `utilization`).
- The replies "You've hit your limit · resets …" and "… 5-hour limit" or "… weekly limit" fail the turn like the other
  limit texts.
- A Codex turn that ends on Codex's own error text (model at capacity, high demand, policy-restricted or flex
  capacity unavailable, retry limit, stream cut off) is `turn.failed`, also after tools ran: codex-acp sends these as
  the turn's last message and `end_turn` (acpx #850). The turn's last chunk is checked too, so an error glued onto an
  earlier message without a blank line also fails it (lotar DEV-691). Its `kind` is `overloaded`, `rate_limited` for
  a 429 retry limit and `transport` for a cut-off stream (lotar DEV-683).
- A denied permission request picks the option the agent table's new `reject` key names first. Codex gets `decline`
  ("continue without running it"), not `cancel`, which codex-acp also lists as `reject_once` and which can end the
  turn (lotar DEV-684).
- `cargo xtask install` builds and installs `harnessmux` from a clone; on macOS it signs it first (identifier
  `net.pyxzl.harnessmux`, hardened runtime) with `HARNESSMUX_SIGNING_IDENTITY` or the maintainer's Developer ID, so
  keychain and firewall grants survive a new build (lotar DEV-564). `cargo install --git` now needs the package name
  (`... harnessmux`): the repository is a workspace with the unpublished `xtask`.
- A t3 turn whose thread waits on its own background task or another thread (status `waiting`, a non-empty
  `pendingBackgroundTasks` or `blockedOnThreadWait`, no question pending) keeps running until T3 Code resumes and ends
  the run, also as a new run, instead of failing with "ended with status 'waiting'" (HARN-3).

## 0.1.10 (2026-11-17)

- A t3 session whose directory is a git worktree of its project starts its thread there, with full access, through
  T3 Code's MCP tool `t3_thread_launch` (`existing_worktree`); before, T3 made the thread in the main checkout or a new
  worktree. `--worktree` is refused in such a directory (lotar DEV-657).
- Later turns of every t3 session go through the MCP tool `t3_thread_send`. The launch and each send carry a
  `clientRequestId` made from the session and the turn, so a retry starts no second thread or run.
- harnessmux signs in to T3 Code's MCP server with a pairing code from `t3 auth pairing create` and keeps the OAuth
  token for 30 days in `<state>/t3-credential.json` (mode 0600); T3 Code lists the sign-in as session `harnessmux`.
  A revoked or expired token signs in again.
- `harnessmux settle <name>` (and `backend::t3::settle` in the library) moves a t3 session's thread to T3 Code's
  Settled group when its last run finished and it doesn't wait for an answer.
- Tested with T3 Code 0.1.10.

## 0.1.9 (2026-11-15)

- The session record notes when a t3 session asked T3 Code for its thread (`agent_session_asked`, saved before
  `t3 thread start` runs) until the thread's id is saved. Every resume without the id looks the thread up from that
  time, also after the turns that failed on a lookup left the session idle; before, only a resume of a session left
  running did, so a later one could start a second thread. A session whose lookup failed looks again at each prompt
  instead of failing every turn until another owner takes it over; a thread it finds is followed first (lotar
  DEV-510).
- A wait for a turn (`send --wait`, `run`, the MCP `wait` tool) whose owner stops without ending the turn (killed)
  fails within a few seconds, saying `harnessmux send <name>` resumes the session; before, it waited forever
  (lotar DEV-578).

## 0.1.8 (2026-11-15)

- Claude's workspace sandbox refuses network access to github.com, gitlab.com and bitbucket.org, so a workspace
  session can't push however the command is written; it can't fetch from those hosts either (lotar DEV-509).
- `deny_commands` also reads the commands in a parameter expansion (`${x:-$(git push)}`).

## 0.1.7 (2026-11-15)

- A t3 session resumed after its owner died before it saved the thread's id no longer starts a thread when
  `t3 thread list` can't be read (an error, a non-zero exit, output that isn't a list; three tries): it fails its turns
  with the reason until it is resumed again, as a new thread could be a second one (lotar DEV-510).

## 0.1.6 (2026-11-15)

- `deny_commands` reads the command line as a shell does instead of splitting it at spaces, so a quoted or escaped
  word stays one word: `git -C "/tmp/my repo" push` is refused, `git commit -m "then git push"` is not. Redirections,
  comments, subshells, `eval`, here-strings and more wrappers (`timeout`, `nice -n 10`) are read too; an argument-list
  command keeps its arguments (lotar DEV-509).

## 0.1.5 (2026-11-15)

- A t3 session whose owner died after `t3 thread start` made the thread and before the session saved its id resumes
  with that thread (the newest with the session's title made since the turn began) and follows its run, instead of
  starting a second thread (lotar DEV-510).

## 0.1.4 (2026-11-14)

- `deny_commands` also matches a command with the program's options before the subcommand (`git -C dir push`,
  `git -c a=b push`), a program path, `env`/`sudo` wrappers and `sh -c "…"`.
- Claude's workspace sandbox no longer runs shell commands without asking and no longer allows unsandboxed retries,
  so the rules see every command.

## 0.1.3 (2026-11-14)

- A t3 turn whose `t3` exits with an error while the thread still runs, or because the T3 Code server doesn't answer,
  follows the thread's run instead of failing; reads that find the server down wait up to 60 minutes for it (lotar
  DEV-467).

## 0.1.2 (2026-11-14)

- `session.started` has the agent session's `link` (a T3 Code thread's).
- A turn that waits for an answer in the agent's own app ends with stop reason `waiting_for_answer` (CLI exit code 3);
  a t3 thread waiting for an answer does this instead of failing the turn.
- A t3 session resumed after its owner died during a turn follows the thread's run to its end in its first turn
  instead of sending another prompt.
- A t3 turn reports the replies of a finished run (the thread's `activeRunId` is null then).
- Claude's workspace sessions run in its OS sandbox again (`meta` in agents.toml, sent as the session's `_meta`).
- Permission rules (`Profile::rules`, `--deny-command`, `--allow-tool`, `--deny-tool`, `--confine-writes`) decide
  requests before the policy; Claude also gets them as its own tool lists (`rules_meta`).
- `AgentTable::insert` adds an agent or replaces one, such as a built-in agent with another command (lotar DEV-512).

## 0.1.1 (2026-11-13)

- A session whose agent fails to start no longer leaves its socket file behind.

## 0.1.0 (2026-11-13)

First release.

- Sessions with names, a registry and an event log per session; the owner process serves a Unix socket (a named
  pipe on Windows) for send, cancel, answer, set, status and close.
- ACP client on agent-client-protocol 5.2: new sessions, resume (`session/resume`, else `session/load`), cancel,
  permission requests with a policy or answered by the caller, config options, MCP servers per session, extra
  directories.
- One mapping for model, effort (low … max) and permissions (read-only, workspace, full), from the agent table.
- Agents: claude (claude-agent-acp 0.107.0), codex (codex-acp 2.6.0), copilot, gemini, cursor, droid, opencode, kilo,
  antigravity over ACP; amp (stream-json) and t3 (T3 Code's thread CLI) as legacy adapters.
- Adapter errors sent as replies end as `turn.failed`.
- CLI: run, send, attach, resume, cancel, answer, set, list, status, close, capabilities, mcp, serve, replay.
- `run --record` and `replay` for recorded sessions; the tests run on them.
