# harnessmux: agent instructions

A Rust crate and CLI that run coding-agent CLI sessions over ACP (README.md). lotar links the crate (lotar DEV-503);
its design: lotar `docs/developers/harness-tool-design.md`.

## Commands
- Setup: Rust from `rust-toolchain.toml` (rustup picks it), `cargo install cargo-nextest cargo-deny cargo-machete`,
  `brew install jscpd`. Public repo: the owner's commit and push gate runs from untracked hooks in .git/hooks (secret
  scan, AGENTS.md and Markdown checks, and gate.json's `cargo machete` and `jscpd`, no builds); CI is the full check.
- Code gates (standards configs/rust/README.md): `cargo machete` (unused dependencies; none today) and `jscpd`
  (duplication, .jscpd.json `threshold` 0.9, today's 0.69%). The baseline only shrinks: lower it, never raise it.
- Check: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`,
  `cargo nextest run --workspace`, `cargo test --doc` (documentation examples; nextest skips them), `cargo deny check`,
  `cargo xtask changelog` (no entry under a version whose tag lacks it: a branch from before a release merges its entry
  there, HARN-229). One test: `cargo nextest run --workspace <name>`. Without `--workspace` cargo skips `xtask`.
- Builds: tests and clippy build into `target/debug` without debug info (`[profile.dev]` in Cargo.toml, DEV-636);
  `CARGO_PROFILE_DEV_DEBUG=true` for a debugger. Don't add other local profiles: each is a full build per worktree.
- Install from this checkout: `cargo xtask install` (xtask/, README "Install"; signs on macOS).
- Live check of an agent (spends its quota): `HARNESSMUX_HOME=$(mktemp -d) harnessmux run <agent> --record
  /tmp/x.jsonl "Reply with exactly the word: pong"`.
- Adapter pins, weekly (owner 2026-12-21: "Yes, weekly update after a live run"; standards' security pass runs it):
  `cargo xtask adapters [agent…]` moves each npm pin in agents.toml to its newest stable release at least 3 days old,
  only after a live run on it passes (spends Claude and Codex quota). It commits nothing. A moved pin: read the
  adapter's release notes for changed errors or option ids, add a CHANGELOG line, run the checks, commit. "live run
  failed": run it once more, then `lotar add … --finding adapter-pin:<agent> --tag health` with the error. "not
  checked" (usage limit, sign-in, lost network, registry): no ticket, the next run tries again.
- Release: read CHANGELOG.md's Unreleased section for doubled entries (.gitattributes merges it with `union`: two edits
  of one entry leave both versions, without a conflict) and remove them. Then bump `version` in Cargo.toml and
  CHANGELOG.md, commit, tag `vX.Y.Z` (signed), push the tag. release.yml
  runs CI (macOS tests on arm64), builds the binaries (both macOS ones on free Intel Macs, `macos-15-intel`), makes the
  GitHub release and publishes the crate through crates.io trusted publishing (environment `release`, v* tags only);
  no token is stored. localtaskrepo/homebrew-lotar and scoop-lotar pick a
  stable release up within 6 hours themselves (their harnessmux.yml; archive names and SHA256SUMS are its input).
  When: not per change, but when a lotar stable release needs a change from main (owner 2026-12-15, "Rule +
  harnessmux ticket"; standards docs/decisions/2026-12-15-release-channels.md, HARN-98). Between releases lotar's main
  and its `-next.N` builds use harnessmux from git (`[patch.crates-io]` in lotar's Cargo.toml); before its stable
  release, harnessmux is released (patch or minor) and lotar goes back to the crates.io version.
  Agents release then without asking the owner (owner 2026-11-22: "Releases of harnessmux can from now on be done by
  agents when needed. No need to wait for my green light. Lotar releases should still ask me."; STD-311, standards
  docs/decisions/2026-11-22-releases.md).

## Differences from the global standards
- Hooks: none tracked (public, self-contained); the gate's pre-commit and pre-push sit untracked in .git/hooks. CI
  is the full check: fmt, clippy, nextest on Linux, macOS and Windows, doc tests, deny, changelog. A macOS job
  cancelled with no steps got no GitHub runner: ci-rerun.yml reruns it, also in a Release run, up to 5 attempts
  (HARN-219, HARN-386).

## Rules
- Tests never start a real agent: an agent's `command` points at `harnessmux replay <recording>`. A user `command`
  replaces the built-in pinned `adapter`; without that, a test named `claude` installed the real adapter (2026-11-13).
- Recordings committed under tests/recordings are scrubbed: no `_meta` but `_claude/rateLimit` and codex-acp's `terminal_output_delta`, no `auth/*` or `_*` notifications, no
  `available_commands_update` (they hold the account's email and plan, and the owner's skills), paths as /work/repo.
- Adapter versions and option ids live in agents.toml, not in code. Agents not run live stay `live = false` and say
  so in the README table.
- Amp: change it only for a problem a user reports (owner 2026-12-30: "leave (Keep it, but only fix what a user
  reports)", HARN-362). No Amp turn has run here, so file no ticket for an Amp bug found only by reading docs or code.
- An adapter error sent as an ordinary reply must end as `turn.failed` (acp_map::failure_in_reply); add the text
  when a new adapter does this, and its kind to failure::TEXTS.
- Event format: add types and fields freely; removing or changing one raises `EVENT_VERSION`.
