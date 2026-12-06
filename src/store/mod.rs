//! SQLite storage: the schema, the one connection behind a mutex, and the
//! `Event` type published after each write. The queries live in the
//! submodules `channels`, `agents` and `messages` as methods on `Store`, and
//! `types` holds the plain data they return. Nothing outside this module
//! touches SQL. The MCP handlers, the events route and the TUI call the
//! `Store` methods and subscribe to its events, so they react to a change
//! without polling. This module calls only `rusqlite`, `tokio` and `chrono`.

mod agents;
mod channels;
mod messages;
pub mod types;

use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, Transaction, TransactionBehavior};
use tokio::sync::broadcast;

use crate::error::{Error, Result};
pub use messages::{reply_recipient_names, reply_subject};
pub use types::*;

/// Something that changed in the store. Events are published after the write
/// commits and the lock is released. One call can publish more than one:
/// `register_agent` and `send_message` publish `ChannelCreated` first when they
/// create the channel, then `AgentRegistered` or `MessageSent`. A read or mark
/// that changes no row publishes none.
#[derive(Debug, Clone)]
pub enum Event {
    /// A channel row was inserted.
    ChannelCreated {
        /// The new channel's name.
        channel: String,
    },
    /// A new agent was registered.
    AgentRegistered {
        /// The channel the agent registered in.
        channel: String,
        /// The agent's full name, `<prefix>--<role>`.
        agent: String,
    },
    /// At least one recipient row in the channel went from unread to read.
    MessagesRead {
        /// The channel the messages belong to.
        channel: String,
    },
    /// An agent's `last_seen_at` moved: it called a tool or opened its events
    /// stream.
    AgentSeen {
        /// The channel the agent belongs to.
        channel: String,
        /// The agent's full name.
        agent: String,
    },
    /// An agent's first open events stream in the channel opened: its
    /// `watch` is running. Published by `Store::watch_opened`.
    WatchOpened {
        /// The channel the agent belongs to.
        channel: String,
        /// The agent's full name.
        agent: String,
    },
    /// An agent's last open events stream in the channel closed. Published
    /// by `Store::watch_closed`.
    WatchClosed {
        /// The channel the agent belongs to.
        channel: String,
        /// The agent's full name.
        agent: String,
    },
    /// A message was stored and delivered.
    MessageSent {
        /// The channel the message was sent in.
        channel: String,
        /// The stored message, built with the sender as the viewing agent. Its
        /// `read` is always false: nobody has read it at send time.
        message: MessageSummary,
        /// Names of the agents that received it. The events route filters on
        /// this to send a message only to its recipients. The human is never
        /// listed, so it is empty for a message only to the human and for a
        /// broadcast with no other agents.
        recipients: Vec<String>,
    },
}

/// The database and its event stream. The HTTP server and the TUI share one
/// instance as an `Arc<Store>`.
///
/// There is one connection behind a mutex. The queries are short, so a pool
/// would add nothing. Each method takes the lock for its own queries and
/// publishes its event only after the lock is released, so a subscriber that
/// reacts by querying the store never waits on the write that woke it.
pub struct Store {
    /// The single SQLite connection. Take it through `Store::conn`.
    conn: Mutex<Connection>,
    /// Sender side of the event stream. Holds 256 events; a receiver that falls
    /// further behind gets a `Lagged` error on its next receive.
    events: broadcast::Sender<Event>,
    /// The database file, `None` for an in-memory store.
    path: Option<PathBuf>,
    /// The open lock file next to the database (see `lock_database`). It is
    /// never read; holding it keeps the exclusive lock until the store is
    /// dropped. `None` for an in-memory store.
    _lock: Option<File>,
    /// Open events streams per channel and agent. It lives in memory only:
    /// streams end with the process, and `watch` opens a new one when the
    /// server comes back. Take it through `Store::watches`.
    watches: Mutex<HashMap<(String, String), u32>>,
}

/// The tables and indexes as of schema version 1, applied on every open
/// before the migrations. Every statement is `IF NOT EXISTS`, so it creates a
/// new database and leaves an existing one unchanged. The text stays exactly as
/// version 1 shipped it: later columns come from `MIGRATIONS`, so a new
/// database and an upgraded one end with the same schema. The columns and
/// constraints follow the Storage section of the design spec.
/// `messages.sender_id` is NULL for a message sent by the human from the TUI.
const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS channels (
  id         INTEGER PRIMARY KEY,
  name       TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS agents (
  id            INTEGER PRIMARY KEY,
  channel_id    INTEGER NOT NULL REFERENCES channels(id),
  name          TEXT NOT NULL,
  role          TEXT NOT NULL,
  program       TEXT,
  model         TEXT,
  registered_at TEXT NOT NULL,
  last_seen_at  TEXT NOT NULL,
  UNIQUE (channel_id, name)
);
CREATE TABLE IF NOT EXISTS messages (
  id          INTEGER PRIMARY KEY,
  channel_id  INTEGER NOT NULL REFERENCES channels(id),
  sender_id   INTEGER REFERENCES agents(id),
  subject     TEXT NOT NULL,
  body        TEXT NOT NULL,
  importance  TEXT NOT NULL CHECK (importance IN ('normal', 'urgent')),
  broadcast   INTEGER NOT NULL DEFAULT 0,
  in_reply_to INTEGER REFERENCES messages(id),
  created_at  TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS recipients (
  message_id INTEGER NOT NULL REFERENCES messages(id),
  agent_id   INTEGER NOT NULL REFERENCES agents(id),
  read_at    TEXT,
  PRIMARY KEY (message_id, agent_id)
);
CREATE INDEX IF NOT EXISTS messages_channel_created ON messages(channel_id, created_at);
CREATE INDEX IF NOT EXISTS recipients_agent_read ON recipients(agent_id, read_at);
";

/// The steps from one schema version to the next, in order: entry `i` takes
/// a database from version `i + 1` to `i + 2`. A step only adds; it never drops
/// or rewrites rows, so mail stored before the upgrade survives it.
///
/// Version 2 adds `messages.reply_expected` (1 unless the sender said no reply
/// is expected) and `messages.to_human` (1 when the human is a recipient; the
/// human has no recipient row). Existing messages take the defaults.
///
/// Version 3 adds `agents.task`, the agent's free-text description of its
/// current work. Existing agents have none.
///
/// Version 4 adds `messages.human_read_at`, set when the human opens a message
/// to `human` in the TUI. Existing messages read as unopened.
const MIGRATIONS: &[&str] = &[
    "
ALTER TABLE messages ADD COLUMN reply_expected INTEGER NOT NULL DEFAULT 1;
ALTER TABLE messages ADD COLUMN to_human INTEGER NOT NULL DEFAULT 0;
",
    "
ALTER TABLE agents ADD COLUMN task TEXT;
",
    "
ALTER TABLE messages ADD COLUMN human_read_at TEXT;
",
];

/// The schema version this build writes to `PRAGMA user_version`: version 1
/// plus one per entry in `MIGRATIONS`.
const SCHEMA_VERSION: i64 = 1 + MIGRATIONS.len() as i64;

impl Store {
    /// Opens or creates the database at `path` and brings its schema up to
    /// `SCHEMA_VERSION` with `migrate`, keeping the mail already stored.
    /// Creates the parent directory if it is missing.
    ///
    /// The store holds an exclusive lock on `<path>.lock` (`mailroom.db.lock`
    /// for the server) for as long as it lives, taken before SQLite opens the
    /// file. A second open of the same database, in this process or another
    /// one, fails instead of running a second server on the same mail. The
    /// lock goes when the store is dropped or the process exits, so a crashed
    /// server leaves nothing to clean up. The file is then checked with
    /// `PRAGMA quick_check` before the schema step.
    ///
    /// # Errors
    ///
    /// Returns `Error::Io` when the directory or lock file cannot be created,
    /// when another store holds the lock (the message names the data
    /// directory), when `PRAGMA quick_check` reports damage, or when the
    /// database is at a newer schema version than this build knows (the
    /// message names both versions). Returns
    /// `Error::Db` when SQLite cannot open the file, run the check or apply
    /// the schema.
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lock = lock_database(path)?;
        let mut store = Store::from_connection(Connection::open(path)?)?;
        store.path = Some(path.to_path_buf());
        store._lock = Some(lock);
        Ok(store)
    }

    /// An empty database that lives only in this process. Used by tests.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when SQLite cannot apply the schema.
    pub fn open_in_memory() -> Result<Store> {
        Store::from_connection(Connection::open_in_memory()?)
    }

    /// Configures a fresh connection, checks it, brings the schema up to date
    /// and creates the event channel. Shared by `open` and `open_in_memory`.
    fn from_connection(mut conn: Connection) -> Result<Store> {
        // Foreign keys are off by default in SQLite and set per connection.
        // The busy timeout makes a call wait up to 5 s for another process
        // holding the write lock instead of failing at once with "database is
        // locked".
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 5000;",
        )?;
        // Before the schema step, which reads only the schema pages and so
        // would let a damaged file through to fail later, mid-request.
        quick_check(&conn)?;
        migrate(&mut conn)?;
        let (events, _) = broadcast::channel(256);
        Ok(Store {
            conn: Mutex::new(conn),
            events,
            path: None,
            _lock: None,
            watches: Mutex::new(HashMap::new()),
        })
    }

    /// A receiver for every event published after this call. A receiver that
    /// falls more than the channel capacity behind loses events; the events
    /// route ends its stream in that case so no event is skipped silently.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Sends `event` to every subscriber. Callers invoke it after releasing the
    /// connection lock.
    fn publish(&self, event: Event) {
        // A send only fails when nobody is listening, which is fine.
        let _ = self.events.send(event);
    }

    /// The database file this store opened, or `None` for an in-memory
    /// store. `/healthz` reports it, so a probe can tell which data directory
    /// a running server uses.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Copies the write-ahead log into the database file and truncates the
    /// log to zero bytes (`PRAGMA wal_checkpoint(TRUNCATE)`). `serve` calls it
    /// once at shutdown, after the HTTP server has stopped, so the database
    /// file on its own holds every write.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when the checkpoint fails, and `Error::Io` when
    /// SQLite reports it could not finish because a reader or writer was
    /// still active.
    pub fn checkpoint(&self) -> Result<()> {
        // The row is (busy, log frames, checkpointed frames); busy is 1 when
        // another connection kept the checkpoint from completing.
        let busy: i64 = self
            .conn()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        if busy != 0 {
            return Err(Error::Io(std::io::Error::other(
                "the write-ahead log checkpoint could not finish: the database is busy",
            )));
        }
        Ok(())
    }

    /// Locks the open-stream counts. Like `conn`, it recovers from a poisoned
    /// mutex: the map holds plain counts that a panic cannot leave half
    /// written.
    fn watches(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), u32>> {
        self.watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Locks the connection. Hold the guard only while querying, and drop it
    /// before calling `publish`.
    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        // A poisoned mutex means an earlier call panicked mid-query. Each SQL
        // statement is atomic and an unfinished transaction rolls back when it
        // is dropped, so the connection is still usable.
        self.conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Takes the exclusive lock that keeps one server per database: creates or
/// opens `<path>.lock` and locks it with `File::try_lock`, without waiting.
/// The returned file holds the lock until it is dropped; the operating system
/// releases it when the process ends, however it ends.
///
/// # Errors
///
/// Returns `Error::Io` naming the data directory when another open file
/// already holds the lock, and the I/O error when the lock file cannot be
/// created or locked.
fn lock_database(path: &Path) -> Result<File> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            let dir = path.parent().unwrap_or(path);
            Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::ResourceBusy,
                format!(
                    "another agent-mailroom server is using the data directory {}; stop it, or pass a different --data-dir",
                    dir.display()
                ),
            )))
        }
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Runs `PRAGMA quick_check`, which reads every page and checks the b-tree
/// structure (without the slower index-content checks of `integrity_check`).
/// It returns the single row `ok` for a sound file.
///
/// # Errors
///
/// Returns `Error::Io` with SQLite's first finding when the check reports
/// damage, and `Error::Db` when SQLite fails while reading the file, which a
/// damaged file can also cause.
fn quick_check(conn: &Connection) -> Result<()> {
    let first: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if first == "ok" {
        Ok(())
    } else {
        Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "PRAGMA quick_check found damage: {first}; restore the file from a backup or move it aside to start empty"
            ),
        )))
    }
}

/// Starts a write transaction with `BEGIN IMMEDIATE`, which takes SQLite's
/// write lock at the start instead of at the first write. Every store method
/// that runs more than one statement to make a change uses it, so the change
/// is all or nothing and a read inside it cannot go stale before the write.
pub(crate) fn write_tx(conn: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
}

/// Brings the database to `SCHEMA_VERSION` in one transaction: applies
/// `SCHEMA_V1`, then each step of `MIGRATIONS` the database has not had, then
/// records the new version in `PRAGMA user_version`. A failure rolls the whole
/// upgrade back, so the database is left at its old version.
///
/// A database written before versioning has `user_version` 0 and the
/// version 1 tables, and a new file has 0 and no tables. Both count as
/// version 1 once `SCHEMA_V1` has run. A database at a later version than this
/// build knows is refused before anything is written: its tables may differ
/// in ways this build cannot read or would damage.
///
/// # Errors
///
/// Returns `Error::Io` naming both versions when the database is newer than
/// `SCHEMA_VERSION`, and `Error::Db` when a statement fails.
fn migrate(conn: &mut Connection) -> Result<()> {
    // IMMEDIATE takes the write lock before reading the version. With a
    // deferred transaction, two processes opening an old file at once would
    // both read the old version and one would fail upgrading its read lock;
    // here the second waits on the busy timeout and then finds nothing to do.
    let tx = write_tx(conn)?;
    let current: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if current > SCHEMA_VERSION {
        return Err(Error::Io(std::io::Error::other(format!(
            "the database is at schema version {current}, but this agent-mailroom build \
             knows only up to version {SCHEMA_VERSION}; install a newer agent-mailroom \
             to open it"
        ))));
    }
    tx.execute_batch(SCHEMA_V1)?;
    let current = current.max(1);
    for (version, step) in (2..).zip(MIGRATIONS) {
        if version > current {
            tx.execute_batch(step)?;
        }
    }
    if current < SCHEMA_VERSION {
        // PRAGMA takes no bound parameters; the value is a constant.
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    }
    tx.commit()?;
    Ok(())
}

/// The current time as ISO 8601 UTC with millisecond precision, for example
/// `2026-01-02T03:04:05.678Z`. Every timestamp column uses this format, so
/// string comparison orders them by time.
pub(crate) fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Tests for opening the store.
#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::{NewMessage, Recipients, SCHEMA_V1, SCHEMA_VERSION, Sender, Store};
    use crate::error::Error;

    /// Case: the connection has a 5 second busy timeout. Fixture: an in-memory
    /// store queried for `PRAGMA busy_timeout`.
    #[test]
    fn open_should_wait_up_to_five_seconds_for_a_locked_database() {
        let store = Store::open_in_memory().unwrap();
        let timeout_ms: i64 = store
            .conn()
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(timeout_ms, 5000);
    }

    /// Case: a new database ends at the latest schema version. Fixture: an
    /// in-memory store queried for `PRAGMA user_version`.
    #[test]
    fn open_should_set_the_latest_schema_version_on_a_new_database() {
        let store = Store::open_in_memory().unwrap();
        let version: i64 = store
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    /// Case: a database at schema version 1 with one message opens, moves to
    /// the latest version and keeps the message, which reads with the new
    /// columns' defaults; opening it again changes nothing. Fixture: a
    /// temporary file built with `SCHEMA_V1` holding one channel, two agents
    /// and one message from the first to the second, opened twice through
    /// `Store::open`.
    #[test]
    fn open_should_migrate_a_version_1_database_and_keep_its_mail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailroom.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute_batch(
                "INSERT INTO channels (id, name, created_at) VALUES (1, 'repo', '2026-01-01T00:00:00.000Z');
                 INSERT INTO agents (id, channel_id, name, role, registered_at, last_seen_at)
                   VALUES (1, 1, 'a--x', 'x', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z'),
                          (2, 1, 'b--y', 'y', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
                 INSERT INTO messages (id, channel_id, sender_id, subject, body, importance, created_at)
                   VALUES (1, 1, 1, 'old', 'kept', 'normal', '2026-01-01T00:00:00.000Z');
                 INSERT INTO recipients (message_id, agent_id) VALUES (1, 2);",
            )
            .unwrap();
        }
        for _ in 0..2 {
            let store = Store::open(&path).unwrap();
            let version: i64 = store
                .conn()
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, SCHEMA_VERSION);
            let unread = store.inbox("repo", "b--y", true, 50).unwrap();
            assert_eq!(unread.len(), 1);
            assert_eq!(unread[0].to, vec!["b--y".to_string()]);
            assert!(unread[0].reply_expected);
            assert_eq!(store.list_agents("repo").unwrap()[0].task, None);
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.read_message("repo", "b--y", 1).unwrap().body, "kept");
    }

    /// Case: a database at a newer schema version than this build knows is
    /// refused with a message naming both versions, and the file is left at
    /// its version. Fixture: a temporary file with the current schema and
    /// `user_version` set one past `SCHEMA_VERSION`.
    #[test]
    fn open_should_refuse_a_database_from_a_newer_build() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailroom.db");
        drop(Store::open(&path).unwrap());
        let newer = SCHEMA_VERSION + 1;
        Connection::open(&path)
            .unwrap()
            .execute_batch(&format!("PRAGMA user_version = {newer}"))
            .unwrap();

        let Err(err) = Store::open(&path) else {
            panic!("a database from a newer build opened");
        };

        let text = crate::error::display_chain(&err);
        assert!(text.contains(&format!("version {newer}")), "{text}");
        assert!(
            text.contains(&format!("version {SCHEMA_VERSION}")),
            "{text}"
        );
        let version: i64 = Connection::open(&path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, newer);
    }

    /// Case: while one store has the database open, a second open of the same
    /// file fails with a message naming the data directory, and once the
    /// first is dropped the file opens again. Fixture: `mailroom.db` in a
    /// temporary directory, opened three times through `Store::open`.
    #[test]
    fn open_should_refuse_a_database_another_store_holds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailroom.db");
        let first = Store::open(&path).unwrap();

        let Err(err) = Store::open(&path) else {
            panic!("a second open of a held database succeeded");
        };
        let text = crate::error::display_chain(&err);
        assert!(
            text.contains("another agent-mailroom server is using the data directory"),
            "{text}"
        );
        assert!(text.contains(&dir.path().display().to_string()), "{text}");

        drop(first);
        Store::open(&path).unwrap();
    }

    /// Case: a file whose header is intact but whose data pages are garbage
    /// fails to open with an error from `PRAGMA quick_check`, although the
    /// schema step alone would succeed. Fixture: a database holding 300
    /// messages of 2 KB, closed, with 8 KB in the middle of the file
    /// overwritten.
    #[test]
    fn open_should_fail_the_quick_check_on_a_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailroom.db");
        {
            let store = Store::open(&path).unwrap();
            let a = store.register_agent("repo", "a", None, None).unwrap().name;
            let b = store.register_agent("repo", "b", None, None).unwrap().name;
            for _ in 0..300 {
                store
                    .send_message(
                        "repo",
                        &NewMessage::new(
                            Sender::Agent(a.clone()),
                            Recipients::named(vec![b.clone()]),
                            "s",
                            "x".repeat(2048),
                        ),
                    )
                    .unwrap();
            }
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle..middle + 8192].fill(0xAB);
        std::fs::write(&path, bytes).unwrap();

        let Err(err) = Store::open(&path) else {
            panic!("a corrupt database opened");
        };
        let text = crate::error::display_chain(&err);
        assert!(text.contains("PRAGMA quick_check found damage"), "{text}");
    }

    /// Case: `checkpoint` moves the write-ahead log into the database and
    /// truncates the `-wal` file to zero bytes. Fixture: a file database with
    /// one registered agent, so the log holds a write.
    #[test]
    fn checkpoint_should_truncate_the_write_ahead_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailroom.db");
        let store = Store::open(&path).unwrap();
        store.register_agent("repo", "a", None, None).unwrap();
        let wal = dir.path().join("mailroom.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);

        store.checkpoint().unwrap();

        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    }

    /// A second connection to the database at `path` holding SQLite's write
    /// lock (an open `BEGIN IMMEDIATE`) until it is dropped.
    fn hold_write_lock(path: &std::path::Path) -> Connection {
        let holder = Connection::open(path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        holder
    }

    /// Case: calls that only look something up answer at once while another
    /// connection holds the write lock, instead of waiting out the 5 s busy
    /// timeout: `ensure_channel` for an existing channel, and `touch_agent`
    /// for an unknown agent and an unknown channel. Fixture: a file store
    /// with channel `repo`, and a second connection holding the write lock.
    #[test]
    fn lookups_should_not_wait_for_the_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailroom.db");
        let store = Store::open(&path).unwrap();
        store.ensure_channel("repo").unwrap();
        let _holder = hold_write_lock(&path);
        let started = std::time::Instant::now();

        assert_eq!(store.ensure_channel("repo").unwrap().name, "repo");
        assert!(matches!(
            store.touch_agent("repo", "nobody"),
            Err(Error::UnknownAgent(_))
        ));
        assert!(matches!(
            store.touch_agent("nowhere", "nobody"),
            Err(Error::UnknownAgent(_))
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    /// Case: a file store reports its path and an in-memory one reports none.
    /// Fixture: `mailroom.db` in a temporary directory and an in-memory store.
    #[test]
    fn path_should_name_the_database_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailroom.db");
        assert_eq!(Store::open(&path).unwrap().path(), Some(path.as_path()));
        assert_eq!(Store::open_in_memory().unwrap().path(), None);
    }
}
