---
name: agent-mailroom-rust
description: Use when writing or editing any Rust file or Cargo manifest in the Agent Mailroom repo (src/, Cargo.toml, build scripts, tests), including choosing or adding a crate.
---

# Agent Mailroom Rust conventions

Applies to every `.rs` file under `src/` and `tests/`, to `Cargo.toml` at the repo root, and to build scripts.

**REQUIRED SUB-SKILL:** `rust-best-practices` is the base: idioms, ownership, error handling, clippy, testing style, comments and documentation. Read it first and follow it. This file holds only what Agent Mailroom adds on top.

## Choosing crates

Before adding a dependency, look it up on [blessed.rs/crates](https://blessed.rs/crates). It is a curated directory of the crates.io ecosystem, grouped by need (error handling, serialisation, async, HTTP, databases, CLI, terminals, and so on). Take the crate it recommends for the need. Where it lists several without recommending one, compare their crates.io pages and take the one with the most recent downloads and a release in the last year. Where it splits a need into a library choice and an application choice, library crates take the first and binary crates take the second. The aim is the crate most of the ecosystem already uses, so that documentation and fixes are easy to find.

If blessed.rs has nothing for the need, search [lib.rs](https://lib.rs/) and crates.io for candidates and compare them the same way. Do not add a crate for something the standard library or an existing dependency already does. A companion the chosen crate needs to work (a subscriber for a tracing crate, a runtime feature on a database crate) comes with the choice and is not a separate decision.

Every crate in the build, including the ones a new dependency pulls in, must have a permissive license on the allow list in `deny.toml`. A crate whose only license is not allowed is out; pick another or write the code. After adding or upgrading a dependency, run `mise run licenses`.

## Dependency comments

Entries under `[dependencies]`, `[dev-dependencies]` and `[build-dependencies]` in `Cargo.toml` are grouped by the part of the program they serve. Each group starts with a comment naming its area, and groups are separated by a blank line.

Each dependency has a comment directly above it that starts with `- `. It says what the crate does in this project, plus anything a reader would otherwise have to work out: why a feature is enabled, why default features are off, or which other crate's version it has to match. Continuation lines indent two spaces after the `#`.

A dependency that is added, moved or repurposed gets its comment updated in the same change.

```toml
# Network
# - HTTP server and routing for the MCP and events endpoints
axum = "0.8"
# - HTTP client for the watch command. Default features are off because it
#   only connects to 127.0.0.1, so no TLS stack is needed
reqwest = { version = "0.13", default-features = false, features = ["stream"] }
```

## Code comments

Comments are written for a reader new to the code. They say what each piece is for in Agent Mailroom and the rules it carries, not only what the next line does. The comment chapters of `rust-best-practices` still apply (why over what, no commented-out code, a `TODO` names its issue); this section sets how much is covered. All of it goes through `agent-mailroom-documentation`.

- Every `.rs` file opens with a `//!` comment saying what the file holds, which part of Agent Mailroom it belongs to, and how it fits with its neighbours: what calls it and what it calls. In `lib.rs` and `main.rs` this is the crate's documentation. A module is documented by that header alone, not also by a `///` on its `mod` line: rustdoc joins the two and resolves the header's links from the parent module, where they break.
- Every item has a `///` doc comment, private ones included: structs, enums and each variant, fields, traits, type aliases, constants, functions and methods, test modules, test helpers and tests. A test's comment names the case and the fixture it uses.
- A doc comment says what the item is or does, then the rules behind it: the behaviour from the spec it carries out, what it rejects and why, ordering that matters, where defaults come from, and anything a caller has to know. Public fallible functions have an `# Errors` section, and anything that can panic has `# Panics`.
- Inside a function, a `//` comment explains a step whose reason the code does not show: a rule, an ordering constraint, a workaround. It does not restate the line below it.
- On clap types, a doc comment on a subcommand or argument is its `--help` text, so it stays short and written for the person running the command. Developer notes for those items go in `//` comments, and the top-level `about` is set with `#[command(about = ...)]` so the struct's doc comment can be written for developers.

The lints `missing_docs` and `clippy::missing_docs_in_private_items` in `Cargo.toml` make `cargo clippy --all-targets --all-features --locked -- -D warnings` fail on a missing doc comment or file header. They check that a comment exists, not what it says; the rules above cover that.

```rust
//! Generated agent name prefixes and the rules for roles and channel names.
//! The store calls it when registering an agent; `setup` and the HTTP router
//! call it to check a channel name before using it.

/// Whether `name` can be a channel: one or more ASCII letters, digits, `.`,
/// `_` or `-`. The name becomes a URL path segment and a CLI argument, so
/// anything that would need escaping in either is rejected.
pub fn is_valid_channel_name(name: &str) -> bool {
    /* ... */
}
```
