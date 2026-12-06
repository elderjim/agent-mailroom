//! The `serve` command, the default one: it opens the SQLite store, starts the
//! HTTP server for MCP and events, then either runs the TUI on a blocking
//! thread or, with `--headless`, waits for Ctrl-C or SIGTERM. `main` calls
//! `run` with the parsed `ServeArgs`. It calls `Store::open`,
//! `http::serve_until` and `tui::run`, and takes the default data directory
//! from the parent module.
//!
//! Both modes log through `tracing`: headless to stderr, and under the TUI to
//! `agent-mailroom.log` in the data directory, since the TUI owns the
//! terminal. One `CancellationToken` stops everything. Cancelling it ends the
//! events streams and MCP sessions, stops the HTTP server and the TUI; then
//! the write-ahead log is checkpointed into the database file. A second
//! Ctrl-C or SIGTERM during that shutdown stops waiting for open requests.

use std::any::Any;
use std::fs::File;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::signal::unix::SignalKind;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use super::{ServeArgs, default_data_dir};
use crate::error::display_chain;
use crate::http;
use crate::store::Store;

/// The boxed error `run` and its steps return. `main` prints it as one line.
type BoxError = Box<dyn std::error::Error>;

/// The log file in the data directory that the server writes to while the
/// TUI runs. It is appended to and never rotated.
const LOG_FILE: &str = "agent-mailroom.log";

/// How long the port-in-use probe waits for `/healthz` to answer before it
/// decides another program holds the port.
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long shutdown waits for the HTTP server to finish the requests in
/// flight before it aborts the server task.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Runs the server until the user quits the TUI, or until Ctrl-C or SIGTERM.
/// The database is `mailroom.db` inside `--data-dir`, or inside the platform
/// data directory when the flag is absent. The server listens on
/// `127.0.0.1:<port>`.
///
/// A panic in the TUI does not stop the server: the TUI's panic hook restores
/// the terminal, the panic is logged, one line on stderr says the server is
/// still running, and it serves agents until Ctrl-C or SIGTERM. However it
/// stops, the shutdown is the same: see `stop`. A second Ctrl-C or SIGTERM
/// while `stop` waits aborts the server, checkpoints the database and prints
/// one line; if the TUI thread has not finished by then, the process
/// restores the terminal and exits with status 1 at once, since returning
/// would wait for that thread.
///
/// # Errors
///
/// Returns an error if the data directory cannot be determined or created,
/// the log file cannot be opened, the database cannot be opened (the message
/// names the path, and says so when another server holds it or it fails its
/// integrity check), the port cannot be bound (the message says whether
/// agent-mailroom or another program holds it), the TUI fails, or the HTTP
/// server stops on its own.
pub async fn run(args: ServeArgs) -> Result<(), BoxError> {
    let data_dir = match args.data_dir {
        Some(d) => d,
        None => default_data_dir()?,
    };
    std::fs::create_dir_all(&data_dir).map_err(|e| {
        format!(
            "cannot create the data directory {}: {e}",
            data_dir.display()
        )
    })?;
    let log_path = init_logging(&data_dir, args.headless)?;
    let db_path = data_dir.join("mailroom.db");
    let store = Arc::new(open_store(&db_path)?);
    let shutdown = CancellationToken::new();
    let (addr, mut server) = start_http(store.clone(), args.port, shutdown.clone()).await?;
    tracing::info!(%addr, db = %db_path.display(), "serving");

    let (outcome, tui) = match log_path {
        None => (wait_for_stop(&mut server).await, None),
        Some(log_path) => {
            let options = crate::tui::RunOptions { bell: args.bell };
            run_tui(
                store.clone(),
                addr,
                options,
                &shutdown,
                &mut server,
                &log_path,
            )
            .await
        }
    };
    let second_signal = async {
        // A handler that cannot be installed must not count as a signal.
        if shutdown_signal().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    if let Stopped::Forced { tui_running } =
        stop(&shutdown, server, tui, &store, second_signal).await
    {
        eprintln!("agent-mailroom: stopped on a second signal without waiting for open requests");
        if tui_running {
            // The runtime waits for blocking threads when it is dropped, so
            // returning would wait on the TUI thread after all. Leave now,
            // with the terminal put back as far as possible.
            crate::tui::restore_terminal();
            std::process::exit(1);
        }
    }
    outcome
}

/// Installs the global `tracing` subscriber. `info` is the level unless a
/// valid `RUST_LOG` replaces it. Headless, it writes to stderr. Otherwise it
/// appends to `LOG_FILE` in `data_dir`, without colour codes, and returns
/// that path; a subscriber writing to stderr would draw over the TUI.
///
/// # Errors
///
/// Returns an error when the log file cannot be opened or a subscriber is
/// already installed.
fn init_logging(data_dir: &Path, headless: bool) -> Result<Option<PathBuf>, BoxError> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    if headless {
        builder
            .with_writer(std::io::stderr)
            .try_init()
            .map_err(|e| format!("cannot set up logging: {e}"))?;
        return Ok(None);
    }
    let path = data_dir.join(LOG_FILE);
    let file = File::options()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("cannot open the log file {}: {e}", path.display()))?;
    builder
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .try_init()
        .map_err(|e| format!("cannot set up logging: {e}"))?;
    Ok(Some(path))
}

/// Opens the store at `db_path`, with an error that names the path. The
/// store's own message says why: another server holds the data directory, the
/// file failed `PRAGMA quick_check`, or SQLite could not open it.
///
/// # Errors
///
/// Returns `cannot open database at <path>: <cause>` when `Store::open` fails.
fn open_store(db_path: &Path) -> Result<Store, BoxError> {
    Store::open(db_path).map_err(|e| {
        format!(
            "cannot open database at {}: {}",
            db_path.display(),
            display_chain(&e)
        )
        .into()
    })
}

/// Starts the HTTP server on `port` with `shutdown` as its stop signal. When
/// the port is taken, the error comes from `port_in_use_message`, so the user
/// learns whether agent-mailroom already runs there.
///
/// # Errors
///
/// Returns the port-in-use message, or `cannot listen on 127.0.0.1:<port>`
/// with the I/O error for any other bind failure.
async fn start_http(
    store: Arc<Store>,
    port: u16,
    shutdown: CancellationToken,
) -> Result<(SocketAddr, JoinHandle<()>), BoxError> {
    match http::serve_until(store, port, shutdown).await {
        Ok(bound) => Ok(bound),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            Err(port_in_use_message(port).await.into())
        }
        Err(e) => Err(format!("cannot listen on 127.0.0.1:{port}: {e}").into()),
    }
}

/// The error for a port that is already taken. It probes `GET /healthz` on
/// the port: when the answer is JSON naming `http::HEALTHZ_NAME`, another
/// agent-mailroom server is running there; anything else (no answer within
/// `PROBE_TIMEOUT`, another status, other JSON) means another program.
async fn port_in_use_message(port: u16) -> String {
    if answers_as_agent_mailroom(port).await {
        format!(
            "agent-mailroom is already running on port {port}; use that server, or pass --port to run another"
        )
    } else {
        format!("port {port} is in use by another program; pass --port to use another")
    }
}

/// Whether `http://127.0.0.1:<port>/healthz` answers with JSON whose `name` is
/// `http::HEALTHZ_NAME`. The client skips proxies, since the address is
/// loopback, and gives up after `PROBE_TIMEOUT`.
async fn answers_as_agent_mailroom(port: u16) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(PROBE_TIMEOUT)
        .build()
    else {
        return false;
    };
    let Ok(response) = client
        .get(format!("http://127.0.0.1:{port}/healthz"))
        .send()
        .await
    else {
        return false;
    };
    let Ok(text) = response.text().await else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .is_ok_and(|health| health["name"] == http::HEALTHZ_NAME)
}

/// Waits for Ctrl-C or SIGTERM.
///
/// # Errors
///
/// Returns the I/O error when a signal handler cannot be installed.
async fn shutdown_signal() -> std::io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

/// Serves until Ctrl-C or SIGTERM: headless mode, and the TUI mode after a
/// TUI panic.
///
/// # Errors
///
/// Returns an error when the HTTP server task ends first, which only happens
/// when the server fails, or when a signal handler cannot be installed.
async fn wait_for_stop(server: &mut JoinHandle<()>) -> Result<(), BoxError> {
    tokio::select! {
        _ = server => Err("the HTTP server stopped".into()),
        signal = shutdown_signal() => signal.map_err(Into::into),
    }
}

/// The join handle of the TUI thread.
type TuiHandle = JoinHandle<std::io::Result<()>>;

/// What ended the wait in `run_tui`.
enum TuiWait {
    /// The TUI thread ended; holds its join result.
    Joined(Result<std::io::Result<()>, JoinError>),
    /// Ctrl-C or SIGTERM arrived, or installing the handler failed.
    Signal(std::io::Result<()>),
    /// The HTTP server task ended on its own.
    ServerEnded,
}

/// Runs the TUI on a blocking thread, since it blocks on terminal input, and
/// leaves the runtime free to serve HTTP. Returns when the user quits, when
/// Ctrl-C or SIGTERM arrives, or when the HTTP server task ends. In the last
/// two cases it cancels `shutdown`, which the TUI sees between frames, and
/// hands back the still-running TUI thread for `stop` to wait on, so that a
/// second signal can cut that wait short.
///
/// After a TUI panic it logs the panic, prints one line pointing at
/// `log_path`, and serves on through `wait_for_stop`. The TUI's panic hook
/// has already turned mouse capture off and restored the terminal by then.
///
/// The result is the TUI's error, the error from `wait_for_stop` after a
/// panic, an error when the HTTP server task ends on its own, or the signal
/// handler's error.
async fn run_tui(
    store: Arc<Store>,
    addr: SocketAddr,
    options: crate::tui::RunOptions,
    shutdown: &CancellationToken,
    server: &mut JoinHandle<()>,
    log_path: &Path,
) -> (Result<(), BoxError>, Option<TuiHandle>) {
    let stop_tui = shutdown.clone();
    let mut tui =
        tokio::task::spawn_blocking(move || crate::tui::run(store, addr, options, &stop_tui));
    let ended = tokio::select! {
        joined = &mut tui => TuiWait::Joined(joined),
        signal = shutdown_signal() => TuiWait::Signal(signal),
        _ = &mut *server => TuiWait::ServerEnded,
    };
    let joined = match ended {
        TuiWait::Joined(joined) => joined,
        TuiWait::Signal(signal) => {
            shutdown.cancel();
            return (signal.map_err(Into::into), Some(tui));
        }
        TuiWait::ServerEnded => {
            shutdown.cancel();
            return (Err("the HTTP server stopped".into()), Some(tui));
        }
    };
    let outcome = match tui_exit(joined) {
        TuiExit::Quit => Ok(()),
        TuiExit::Failed(e) => Err(e.into()),
        TuiExit::Panicked(message) => {
            tracing::error!(panic = %message, "the TUI panicked; still serving agents");
            eprintln!(
                "agent-mailroom: the TUI stopped after a panic (see {}); still serving agents until Ctrl-C",
                log_path.display()
            );
            wait_for_stop(server).await
        }
    };
    (outcome, None)
}

/// How the TUI thread ended.
#[derive(Debug)]
enum TuiExit {
    /// The user quit, or the TUI saw the shutdown token.
    Quit,
    /// `tui::run` returned an error, or the thread could not be joined.
    Failed(std::io::Error),
    /// The thread panicked; holds the panic message.
    Panicked(String),
}

/// Sorts the join result of the TUI thread into a `TuiExit`.
fn tui_exit(joined: Result<std::io::Result<()>, JoinError>) -> TuiExit {
    match joined {
        Ok(Ok(())) => TuiExit::Quit,
        Ok(Err(e)) => TuiExit::Failed(e),
        Err(e) if e.is_panic() => TuiExit::Panicked(panic_message(e.into_panic())),
        Err(e) => TuiExit::Failed(std::io::Error::other(e)),
    }
}

/// Logs how the TUI ended when it was stopped by a signal or by the HTTP
/// server ending, where only a failure is worth a line.
fn log_tui_exit(joined: Result<std::io::Result<()>, JoinError>) {
    match tui_exit(joined) {
        TuiExit::Quit => {}
        TuiExit::Failed(e) => tracing::error!(error = %e, "the TUI failed while stopping"),
        TuiExit::Panicked(message) => {
            tracing::error!(panic = %message, "the TUI panicked while stopping");
        }
    }
}

/// The text of a panic payload: the `&str` or `String` that `panic!` was
/// given, or a fixed text for any other payload.
fn panic_message(payload: Box<dyn Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(text) => *text,
        Err(payload) => payload
            .downcast_ref::<&str>()
            .map_or_else(|| "a panic with no message".to_string(), |s| s.to_string()),
    }
}

/// How `stop` ended.
#[derive(Debug, PartialEq, Eq)]
enum Stopped {
    /// The TUI thread (if any) and the HTTP server finished, or the server
    /// was aborted after `SHUTDOWN_GRACE`.
    Clean,
    /// A second signal cut the wait short and the server was aborted.
    Forced {
        /// The TUI thread had not ended yet, so it may still hold the
        /// terminal.
        tui_running: bool,
    },
}

/// Shuts the server down in order: cancels `shutdown`, which ends every
/// events stream (so `watch` sees a closed stream and reconnects) and MCP
/// session and stops the TUI; waits for the TUI thread, if `tui` holds one,
/// and up to `SHUTDOWN_GRACE` for the HTTP server to finish the requests in
/// flight, then aborts it; and checkpoints the write-ahead log with `PRAGMA
/// wal_checkpoint(TRUNCATE)`, so the database file holds every write.
///
/// `second_signal` resolving during either wait (`run` passes the next
/// Ctrl-C or SIGTERM) aborts the server at once and goes straight to the
/// checkpoint; the result is then `Stopped::Forced`. A failed checkpoint is
/// logged; the WAL stays and SQLite applies it on the next open.
async fn stop(
    shutdown: &CancellationToken,
    mut server: JoinHandle<()>,
    mut tui: Option<TuiHandle>,
    store: &Store,
    second_signal: impl Future<Output = ()>,
) -> Stopped {
    shutdown.cancel();
    let orderly = async {
        if let Some(handle) = tui.as_mut() {
            log_tui_exit(handle.await);
        }
        // A task that has already finished was awaited by `wait_for_stop` or
        // `run_tui`, and a finished handle must not be polled again.
        if !server.is_finished()
            && tokio::time::timeout(SHUTDOWN_GRACE, &mut server)
                .await
                .is_err()
        {
            tracing::warn!(
                "the HTTP server did not stop within {}s; aborting it",
                SHUTDOWN_GRACE.as_secs()
            );
            server.abort();
        }
    };
    let forced = tokio::select! {
        () = orderly => false,
        () = second_signal => true,
    };
    let stopped = if forced {
        tracing::warn!("second signal; stopping without waiting for open requests");
        server.abort();
        Stopped::Forced {
            tui_running: tui.as_ref().is_some_and(|h| !h.is_finished()),
        }
    } else {
        Stopped::Clean
    };
    match store.checkpoint() {
        Ok(()) => tracing::info!("stopped"),
        Err(e) => tracing::warn!(error = %display_chain(&e), "could not checkpoint the database"),
    }
    stopped
}

/// Tests for the steps of `serve` that need no terminal: the port-in-use
/// messages, sorting the TUI thread's end, and the shutdown sequence.
#[cfg(test)]
mod tests {
    use super::*;

    /// An in-memory store for a server that is only bound, not used.
    fn store() -> Arc<Store> {
        Arc::new(Store::open_in_memory().unwrap())
    }

    /// Case: binding a port another agent-mailroom serves fails with a message
    /// saying so. Fixture: `http::serve` on a free port, then `start_http` on
    /// the same port.
    #[tokio::test]
    async fn start_http_should_name_agent_mailroom_on_a_port_it_holds() {
        let (addr, _server) = http::serve(store(), 0).await.unwrap();

        let err = start_http(store(), addr.port(), CancellationToken::new())
            .await
            .unwrap_err();

        let expected = format!("agent-mailroom is already running on port {}", addr.port());
        assert!(err.to_string().starts_with(&expected), "{err}");
    }

    /// Case: binding a port that another program holds fails with a message
    /// saying so. Fixture: a TCP listener that answers every request with an
    /// empty 404, then `start_http` on its port.
    #[tokio::test]
    async fn start_http_should_name_another_program_on_a_port_it_holds() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0; 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        });

        let err = start_http(store(), port, CancellationToken::new())
            .await
            .unwrap_err();

        let expected = format!("port {port} is in use by another program");
        assert!(err.to_string().starts_with(&expected), "{err}");
    }

    /// Case: a TUI thread that panicked is reported as a panic with its
    /// message, so `run_tui` keeps serving. Fixture: a blocking task that
    /// panics with `boom`.
    #[tokio::test]
    async fn tui_exit_should_report_a_panic_with_its_message() {
        let joined =
            tokio::task::spawn_blocking(|| -> std::io::Result<()> { panic!("boom") }).await;

        let exit = tui_exit(joined);

        assert!(
            matches!(&exit, TuiExit::Panicked(m) if m == "boom"),
            "{exit:?}"
        );
    }

    /// Case: a TUI thread that returned `Ok` is a quit. Fixture: a blocking
    /// task that returns `Ok(())`.
    #[tokio::test]
    async fn tui_exit_should_report_a_quit() {
        let joined = tokio::task::spawn_blocking(|| -> std::io::Result<()> { Ok(()) }).await;

        assert!(matches!(tui_exit(joined), TuiExit::Quit));
    }

    /// Case: `stop` ends the server task and leaves the write-ahead log empty.
    /// Fixture: a file store with one registered agent, served by
    /// `http::serve_until` on a free port.
    #[tokio::test]
    async fn stop_should_end_the_server_and_checkpoint_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("mailroom.db")).unwrap());
        store.register_agent("repo", "a", None, None).unwrap();
        let shutdown = CancellationToken::new();
        let (_, server) = http::serve_until(store.clone(), 0, shutdown.clone())
            .await
            .unwrap();
        let wal = dir.path().join("mailroom.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);

        let stopped = stop(&shutdown, server, None, &store, std::future::pending()).await;

        assert_eq!(stopped, Stopped::Clean);
        assert!(shutdown.is_cancelled());
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    }

    /// A file store in `dir` with one registered agent, so its write-ahead
    /// log is not empty, and the path of that log.
    fn store_with_wal(dir: &Path) -> (Arc<Store>, PathBuf) {
        let store = Arc::new(Store::open(&dir.join("mailroom.db")).unwrap());
        store.register_agent("repo", "a", None, None).unwrap();
        let wal = dir.join("mailroom.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        (store, wal)
    }

    /// Case: a second signal while the HTTP server is still finishing aborts
    /// it at once instead of waiting out `SHUTDOWN_GRACE`, and the database is
    /// still checkpointed. Fixture: a server task that never ends and a
    /// second signal that has already arrived.
    #[tokio::test]
    async fn stop_should_abort_the_server_at_once_on_a_second_signal() {
        let dir = tempfile::tempdir().unwrap();
        let (store, wal) = store_with_wal(dir.path());
        let server = tokio::spawn(std::future::pending::<()>());
        let started = std::time::Instant::now();

        let stopped = tokio::time::timeout(
            Duration::from_secs(2),
            stop(&CancellationToken::new(), server, None, &store, async {}),
        )
        .await
        .expect("stop returns before the grace period");

        assert_eq!(stopped, Stopped::Forced { tui_running: false });
        assert!(started.elapsed() < SHUTDOWN_GRACE);
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    }

    /// Case: a second signal while the TUI thread has not ended yet stops the
    /// wait for it and reports it as still running, so `run` can restore the
    /// terminal and exit. Fixture: a TUI thread blocked on a channel until the
    /// test releases it, a server that has already ended, and a second
    /// signal 100 ms in.
    #[tokio::test]
    async fn stop_should_stop_waiting_for_the_tui_on_a_second_signal() {
        let dir = tempfile::tempdir().unwrap();
        let (store, wal) = store_with_wal(dir.path());
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let tui = tokio::task::spawn_blocking(move || {
            let _ = blocked.recv();
            Ok(())
        });
        let server = tokio::spawn(async {});
        let second = tokio::time::sleep(Duration::from_millis(100));

        let stopped = tokio::time::timeout(
            Duration::from_secs(2),
            stop(&CancellationToken::new(), server, Some(tui), &store, second),
        )
        .await
        .expect("stop returns while the TUI is still running");

        assert_eq!(stopped, Stopped::Forced { tui_running: true });
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        release.send(()).unwrap();
    }

    /// Case: without a second signal `stop` waits for a TUI thread that ends
    /// by itself and reports a clean stop. Fixture: a TUI thread that returns
    /// after 100 ms and a server that has already ended.
    #[tokio::test]
    async fn stop_should_wait_for_the_tui_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = store_with_wal(dir.path());
        let tui = tokio::task::spawn_blocking(|| {
            std::thread::sleep(Duration::from_millis(100));
            Ok(())
        });
        let server = tokio::spawn(async {});

        let stopped = stop(
            &CancellationToken::new(),
            server,
            Some(tui),
            &store,
            std::future::pending(),
        )
        .await;

        assert_eq!(stopped, Stopped::Clean);
    }
}
