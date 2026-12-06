//! Entry point of the `agent-mailroom` binary. It parses the command line with
//! `Cli` from the library crate, runs the chosen subcommand (`serve` when none
//! is given) and reports a failure as one `agent-mailroom: <message>` line on
//! stderr with a non-zero exit code. The subcommands live in
//! `agent_mailroom::cli`.

use std::process::ExitCode;

use agent_mailroom::cli::{Cli, Command};
use agent_mailroom::error::display_chain;
use clap::Parser;

/// Runs the subcommand and maps its result to the process exit code. The error
/// is printed with its full cause chain, since this is the only place a CLI
/// user sees it.
#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli
        .command
        .unwrap_or_else(|| Command::Serve(Default::default()))
    {
        Command::Serve(args) => agent_mailroom::cli::serve::run(args).await,
        Command::Setup(args) => agent_mailroom::cli::setup::run(args),
        Command::Watch(args) => agent_mailroom::cli::watch::run(args).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("agent-mailroom: {}", display_chain(&*e));
            ExitCode::FAILURE
        }
    }
}
