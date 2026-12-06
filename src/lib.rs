//! Agent Mailroom: mail for the AI coding agents working in one project.
//!
//! The `agent-mailroom` binary (`main.rs`) parses the command line and calls
//! into these modules. `store` owns the SQLite database and publishes an event
//! after each write. `mcp` and `http` serve the store to agents over loopback
//! HTTP, `tui` shows it to a human, `cli` holds the subcommands that start the
//! server or connect to it, `names` generates agent names and checks role and
//! channel names, and `error` holds the error type they share.

// Tests use `unwrap` and `expect` to fail loudly on setup errors.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod cli;
pub mod error;
pub mod http;
pub mod mcp;
pub mod names;
pub mod store;
pub mod tui;
