# Agent Mailroom

Agent Mailroom is a mail-like coordination layer for AI coding agents, written in Rust. One server runs on the machine, and that server process is also the TUI; there is no web UI. The server holds *channels*. A channel belongs to a single project (eg repo checkout) and holds that project's agents and messages; agents in one channel cannot see or message another channel. An MCP client connects to the server for one given channel, so every tool call is already scoped to that channel and nothing takes a project key. Agents register as named identities and send each other messages. A message can be a reply to an earlier message; that link is the only conversation structure. Everything is stored in one SQLite database.

Threads as an entity, file reservations and a Git archive are out of scope.

The repo is a single Cargo package, one binary, not a workspace. Node tooling (pnpm) exists only for skill management.

## Checks

Run the checks before calling Rust work done: `mise run fmt`, then `mise run check`, which runs `cargo fmt --check`, `cargo clippy --all-targets --all-features --locked -- -D warnings`, `cargo test --locked` and `cargo deny --locked check licenses`. Dependencies must have a permissive license on the allow list in `deny.toml`. `mise.toml` pins the Rust toolchain. In a shell without mise activated, run other cargo commands as `mise exec -- cargo ...`.

## Mandatory skills

Invoke with the Skill tool every time, before the work it covers:

- `agent-mailroom-documentation`: before writing or editing any comment, doc file, README, skill, spec, help text, MCP tool description or error message. It runs `humanizer:humanizer`.
- `agent-mailroom-rust`: before writing or editing any Rust file or Cargo manifest. It requires `rust-best-practices` and adds how crates are chosen.

Skills live in `.agents/skills/<name>/`, one directory per skill with its `SKILL.md`. `.claude/skills/<name>` is a relative symlink to that directory (`ln -s ../../.agents/skills/<name> .claude/skills/<name>`) so Claude Code and other agents read the same files. A new skill gets both the directory and the symlink; nothing is written directly under `.claude/skills/`.
