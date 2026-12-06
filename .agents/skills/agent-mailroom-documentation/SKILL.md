---
name: agent-mailroom-documentation
description: Use when writing or editing any human-readable text in the Agent Mailroom repo: code comments and doc blocks, Dockerfile comments, READMEs, CLAUDE.md, AGENTS.md, skill files, specs, or CLI help and error messages.
---

# Agent Mailroom documentation

**REQUIRED SUB-SKILL:** Use humanizer:humanizer on every piece of documentation before you finish it.

## What counts as documentation

Any text a person reads:

- code comments, doc blocks and file headers (Rust, shell, Dockerfiles, JSON and TOML config);
- every `README.md`, `CLAUDE.md`, `AGENTS.md` and skill files;
- CLI help text, TUI and web UI copy, MCP tool descriptions, and error messages.

## Evergreen

Documentation describes the current state of the thing it documents, not how it got there. Do not mention dates, plan names or task ids unless the reader needs them to act. "The server indexes every message on receipt" is right; "Since 2026-10-20 the server indexes every message on receipt" is not. A reader who wants the history has git.

The exception is record keeping, where the date or the name is the content: a changelog, a plan's Decisions and Progress sections, and citations of a dated source. Everything else, including specs once their findings are settled, is written as if it had always been true.

## How to apply humanizer here

1. Write the text with the facts you have.
2. Run humanizer over it: file mode for a whole doc file, embedded mode for comments, help strings and error messages (embedded mode returns only the final text).
3. Keep everything humanizer is told to keep. Code, inline code, commands, paths, flags, env var names, YAML, JSON or TOML, and link targets stay byte-for-byte the same.
4. Use a reference, technical voice: neutral and plain, with no opinions or asides in comments or docs.
5. Re-read the result against the code. The rewrite must not add a claim the code does not support, or drop one it does.

This skill covers how the prose reads; it does not check coverage or layout.

Humanizer changes wording only; it does not check coverage. Run it after the content rules are met, never in place of them.
