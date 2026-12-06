//! The error type shared by every module. The store returns it, and the MCP
//! layer and the CLI commands map it to a short code and a message at their
//! boundaries. The variants and codes follow the error list in the design
//! spec. `display_chain` formats an error for CLI output and the TUI status
//! line, where the cause of a database failure is useful and SQL text is not a
//! concern.

/// Errors raised by the store and surfaced by the MCP and CLI layers. Each
/// variant maps to one code from [`Error::code`].
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The role fails the role pattern or is the reserved role `human`.
    #[error("invalid role {0:?}: must match ^[a-z0-9]+(-[a-z0-9]+)*$ and not be \"human\"")]
    InvalidRole(String),
    /// Every generated prefix collided with an existing agent of the same role.
    /// Holds the role and the number of attempts made.
    #[error("no free name for role {0:?} after {1} attempts")]
    NameExhausted(String, u32),
    /// The agent name is not registered in this channel. Calls made as an agent
    /// also return it when the channel does not exist.
    #[error("unknown agent {0:?} in this channel")]
    UnknownAgent(String),
    /// The message does not exist in this channel, or the agent neither sent
    /// nor received it. The two cases are reported the same way.
    #[error("message {0} is not visible to this agent")]
    NotVisible(i64),
    /// Any other bad input.
    #[error("invalid argument {field}: {reason}")]
    InvalidArgument {
        /// The name of the argument that was rejected.
        field: &'static str,
        /// Why it was rejected, written for the caller.
        reason: String,
    },
    /// A database failure. `Display` is a fixed string because a SQLite error
    /// message can include SQL text, which must not reach MCP clients. The
    /// underlying error stays available through `source()`.
    #[error("database error")]
    Db(#[from] rusqlite::Error),
    /// A filesystem or network failure, such as creating the data directory.
    /// It displays as the underlying error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    /// The short code reported to MCP clients. Database and I/O failures share
    /// `internal` so a client sees no detail about the server's storage.
    pub fn code(&self) -> &'static str {
        match self {
            Error::InvalidRole(_) => "invalid_role",
            Error::NameExhausted(..) => "name_exhausted",
            Error::UnknownAgent(_) => "unknown_agent",
            Error::NotVisible(_) => "not_visible",
            Error::InvalidArgument { .. } => "invalid_argument",
            Error::Db(_) | Error::Io(_) => "internal",
        }
    }
}

/// `Result` with [`Error`] as the error type.
pub type Result<T> = std::result::Result<T, Error>;

/// `error` followed by each error in its `source()` chain, joined with `: `.
/// A source whose text the message already contains is left out, so errors
/// that print their cause in `Display` do not repeat it. Meant for CLI output
/// and the TUI status line, where the SQLite cause of an [`Error::Db`] tells
/// the user what went wrong.
/// Tool responses and logs use the fixed `Display` messages instead.
pub fn display_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// Tests for `display_chain`.
#[cfg(test)]
mod tests {
    use super::*;

    /// Case: a database error appends its cause. Fixture: opening a directory
    /// as a database file, which SQLite refuses.
    #[test]
    fn display_chain_should_append_the_sqlite_cause_to_a_database_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = Error::from(rusqlite::Connection::open(dir.path()).unwrap_err());
        let text = display_chain(&error);
        assert!(text.starts_with("database error: "), "{text}");
        assert!(text.contains("unable to open database file"), "{text}");
    }

    /// Case: an error with no source prints its message only. Fixture:
    /// `Error::NotVisible(4)`.
    #[test]
    fn display_chain_should_return_the_message_alone_when_there_is_no_source() {
        let error = Error::NotVisible(4);
        assert_eq!(
            display_chain(&error),
            "message 4 is not visible to this agent"
        );
    }

    /// Case: a source already quoted in the message is not repeated. Fixture:
    /// a local error type whose `Display` ends with its source's text.
    #[test]
    fn display_chain_should_not_repeat_a_source_the_message_already_contains() {
        /// Error whose message already contains the text of its source.
        #[derive(Debug, thiserror::Error)]
        #[error("outer: inner detail")]
        struct Outer(#[source] std::io::Error);
        let error = Outer(std::io::Error::other("inner detail"));
        assert_eq!(display_chain(&error), "outer: inner detail");
    }
}
