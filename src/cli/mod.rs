//! Command-line definitions for the `agent-mailroom` binary: the clap types
//! that describe the subcommands and their flags, the default port and the
//! default data directory. `main` parses `Cli` and dispatches to the `serve`,
//! `setup` and `watch` submodules, one per subcommand. `serve` is the default
//! command when none is given. The submodules call `DEFAULT_PORT` and
//! `default_data_dir` from here.
//!
//! On the clap types, a doc comment is the text `--help` prints, so those stay
//! short and written for the person running the command. Notes for developers
//! are `//` comments.

pub mod serve;
pub mod setup;
pub mod watch;

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

/// The port the server listens on and that `setup` and `watch` connect to when
/// `--port` is not given. All three commands must agree for `watch` to find the
/// server that `setup` configured.
pub const DEFAULT_PORT: u16 = 7777;

/// The parsed command line. The `about` text is set on the attribute below so
/// that this comment can describe the type for developers.
#[derive(Debug, Parser)]
#[command(
    name = "agent-mailroom",
    version,
    about = "Mail for the AI coding agents working in one project"
)]
pub struct Cli {
    /// The chosen subcommand, or `None` when the binary is run bare, which
    /// `main` treats as `serve` with default arguments.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// The subcommands. The variant doc comments are the text in the command list
/// of `--help`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the server and the TUI (the default).
    Serve(ServeArgs),
    /// Write .mcp.json and the agent-mailroom skill into the current project.
    Setup(SetupArgs),
    /// Print one JSON line per new message for an agent, until killed.
    Watch(WatchArgs),
}

/// Flags of `serve`.
#[derive(Debug, Args)]
pub struct ServeArgs {
    // Only the port is configurable: the server always binds 127.0.0.1, so
    // there is no flag for the address.
    /// Port to listen on, loopback only.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub port: u16,
    // `None` is resolved by `serve::run` with `default_data_dir`.
    /// Directory holding mailroom.db. Defaults to the platform data directory.
    #[arg(long)]
    pub data_dir: Option<PathBuf>,
    // Both modes log. With the TUI, logs go to agent-mailroom.log in the data
    // directory, because the TUI owns the terminal.
    /// Run without the TUI and log to stderr.
    #[arg(long)]
    pub headless: bool,

    /// Ring the terminal bell when urgent mail arrives in the TUI.
    #[arg(long)]
    pub bell: bool,
}

/// Flags of `setup`.
#[derive(Debug, Args)]
pub struct SetupArgs {
    // `setup::run` checks the name against the channel name pattern, whether
    // given here or taken from the directory name.
    /// Channel name. Defaults to the current directory's name.
    #[arg(long)]
    pub channel: Option<String>,
    // Written into the `.mcp.json` URL and the skill's `watch` command.
    /// Port the server listens on.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub port: u16,
}

/// Flags of `watch`.
#[derive(Debug, Args)]
pub struct WatchArgs {
    // `None` is resolved by `watch::resolve_target` from the nearest
    // `.mcp.json`. The names go into the events URL as given; the server
    // answers 400 for a channel name outside the pattern and 404 for an
    // unregistered agent.
    /// Channel name. Defaults to the one in the nearest .mcp.json.
    #[arg(long)]
    pub channel: Option<String>,
    /// Your registered agent name.
    #[arg(long)]
    pub agent: String,
    // `None` is resolved like `channel`, then falls back to `DEFAULT_PORT`.
    /// Port the server listens on. Defaults to the one in the nearest
    /// .mcp.json, then 7777.
    #[arg(long)]
    pub port: Option<u16>,
    // The skill passes 29m, a minute under the Monitor tool's 30-minute
    // limit, so the restart line arrives before the Monitor kills the
    // command.
    /// Exit after this long, such as 29m, with a last line holding the
    /// command that starts the watch again.
    #[arg(long, value_parser = watch::parse_duration)]
    pub exit_after: Option<std::time::Duration>,
}

/// What `main` runs when no subcommand is given: `serve` with every flag at its
/// default.
impl Default for ServeArgs {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            data_dir: None,
            headless: false,
            bell: false,
        }
    }
}

/// The name of the app's directory inside the platform data directory.
const DATA_DIR_NAME: &str = "agent-mailroom";

/// The platform data directory for this app: `~/Library/Application
/// Support/agent-mailroom` on macOS, and `$XDG_DATA_HOME/agent-mailroom` or
/// `~/.local/share/agent-mailroom` on Linux. `serve` stores `mailroom.db` there
/// unless `--data-dir` is given. It reads `HOME` (through
/// `std::env::home_dir`) and `XDG_DATA_HOME`, and passes them to
/// `data_dir_from`.
///
/// # Errors
///
/// Returns an error when there is no home directory to base it on; the message
/// tells the user to pass `--data-dir`.
pub fn default_data_dir() -> std::io::Result<PathBuf> {
    data_dir_from(
        std::env::home_dir(),
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
    )
    .ok_or_else(|| std::io::Error::other("no home directory; pass --data-dir"))
}

/// The data directory on macOS, given the home directory. `xdg_data_home` is
/// ignored: macOS apps keep their data under `Library/Application Support`.
#[cfg(target_os = "macos")]
fn data_dir_from(home: Option<PathBuf>, _xdg_data_home: Option<PathBuf>) -> Option<PathBuf> {
    Some(
        home?
            .join("Library/Application Support")
            .join(DATA_DIR_NAME),
    )
}

/// The data directory on Linux and other non-macOS Unix systems, following
/// the XDG base directory spec: `XDG_DATA_HOME` when it holds an absolute path,
/// otherwise `.local/share` under the home directory. The spec says to ignore
/// a relative `XDG_DATA_HOME`, so an empty or relative value falls back too.
#[cfg(not(target_os = "macos"))]
fn data_dir_from(home: Option<PathBuf>, xdg_data_home: Option<PathBuf>) -> Option<PathBuf> {
    let base = match xdg_data_home {
        Some(dir) if dir.is_absolute() => dir,
        _ => home?.join(".local/share"),
    };
    Some(base.join(DATA_DIR_NAME))
}

/// Tests for argument parsing and the default data directory. They parse
/// literal argument lists with `try_parse_from` and pass literal paths to
/// `data_dir_from`; none runs a command or reads the environment.
#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::*;

    /// Case: clap accepts the definition (no duplicate flags or names).
    /// Fixture: the `Cli` command built by `CommandFactory`.
    #[test]
    fn definition_should_pass_clap_debug_assert() {
        Cli::command().debug_assert();
    }

    /// Case: a bare invocation leaves `command` empty, which `main` runs as
    /// `serve`. Fixture: the program name only.
    #[test]
    fn parse_should_yield_no_command_when_no_arguments_given() {
        let cli = Cli::try_parse_from(["agent-mailroom"]).unwrap();
        assert!(cli.command.is_none());
    }

    /// Case: `serve` takes `--headless` and `--port`. Fixture: `serve
    /// --headless --port 9000`.
    #[test]
    fn parse_should_read_serve_flags() {
        let cli = Cli::try_parse_from(["agent-mailroom", "serve", "--headless", "--port", "9000"])
            .unwrap();
        let Some(Command::Serve(args)) = cli.command else {
            panic!("expected the serve command");
        };
        assert!(args.headless);
        assert_eq!(args.port, 9000);
    }

    /// Case: `watch --exit-after 29m` reads 29 minutes, and a value without a
    /// unit is refused. Fixture: `watch --agent a --exit-after 29m`, then
    /// `--exit-after 29`.
    #[test]
    fn parse_should_read_watch_exit_after() {
        let cli = Cli::try_parse_from([
            "agent-mailroom",
            "watch",
            "--agent",
            "a",
            "--exit-after",
            "29m",
        ])
        .unwrap();
        let Some(Command::Watch(args)) = cli.command else {
            panic!("expected the watch command");
        };
        assert_eq!(
            args.exit_after,
            Some(std::time::Duration::from_secs(29 * 60))
        );
        assert!(
            Cli::try_parse_from([
                "agent-mailroom",
                "watch",
                "--agent",
                "a",
                "--exit-after",
                "29"
            ])
            .is_err()
        );
    }

    /// Case: `watch` without `--channel` and `--port` leaves both unset, for
    /// `watch::resolve_target` to fill from `.mcp.json`. Fixture: `watch
    /// --agent a`.
    #[test]
    fn parse_should_leave_watch_channel_and_port_unset() {
        let cli = Cli::try_parse_from(["agent-mailroom", "watch", "--agent", "a"]).unwrap();
        let Some(Command::Watch(args)) = cli.command else {
            panic!("expected the watch command");
        };
        assert_eq!(args.channel, None);
        assert_eq!(args.port, None);
    }

    /// Case: on macOS the data directory is under `Library/Application
    /// Support` in the home directory, whatever `XDG_DATA_HOME` says.
    /// Fixture: home `/Users/a` and an absolute `XDG_DATA_HOME`.
    #[cfg(target_os = "macos")]
    #[test]
    fn data_dir_should_be_under_application_support_on_macos() {
        let dir = data_dir_from(Some("/Users/a".into()), Some("/xdg".into()));
        assert_eq!(
            dir,
            Some(PathBuf::from(
                "/Users/a/Library/Application Support/agent-mailroom"
            ))
        );
    }

    /// Case: off macOS an absolute `XDG_DATA_HOME` wins over the home
    /// directory. Fixture: home `/home/a` and `XDG_DATA_HOME` `/xdg`.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn data_dir_should_use_an_absolute_xdg_data_home() {
        let dir = data_dir_from(Some("/home/a".into()), Some("/xdg".into()));
        assert_eq!(dir, Some(PathBuf::from("/xdg/agent-mailroom")));
    }

    /// Case: off macOS a missing, empty or relative `XDG_DATA_HOME` falls
    /// back to `.local/share` in the home directory. Fixture: home `/home/a`
    /// with each of those three values.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn data_dir_should_fall_back_to_local_share() {
        let expected = Some(PathBuf::from("/home/a/.local/share/agent-mailroom"));
        for xdg in [None, Some(PathBuf::new()), Some("rel/dir".into())] {
            assert_eq!(data_dir_from(Some("/home/a".into()), xdg), expected);
        }
    }

    /// Case: with no home directory there is no default, unless off macOS an
    /// absolute `XDG_DATA_HOME` gives one. Fixture: no home, with and without
    /// `XDG_DATA_HOME`.
    #[test]
    fn data_dir_should_need_a_home_directory() {
        assert_eq!(data_dir_from(None, None), None);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            data_dir_from(None, Some("/xdg".into())),
            Some(PathBuf::from("/xdg/agent-mailroom"))
        );
    }
}
