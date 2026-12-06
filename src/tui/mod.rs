//! The terminal UI of Agent Mailroom: the screen where a human watches mail
//! and sends as `human`, running in the same process as the HTTP server and
//! reading the same `Store`. `run` owns the terminal and the event loop. It
//! is synchronous, and `cli::serve` calls it on a blocking thread so the
//! runtime stays free to serve HTTP. A panic here ends only that thread:
//! the panic hook restores the terminal and `cli::serve` keeps the server
//! running. A panic on any other thread leaves the terminal to the TUI.
//!
//! The loop calls `app` (state and the reducer that applies keys, mouse
//! events and store events), `layout` (screen geometry), `bar_click` (the
//! guard for double-clicks on the keymap bar) and `view` (drawing). `keymap`
//! holds the keys per context, `text` the formatting that `layout` measures
//! and `view` draws, `theme` the styles and glyphs, `header` the header row,
//! `markdown` the reader's body and `toast` the toast queue.
//!
//! The loop is the only place that reads the clock. It reads it once per
//! iteration into a `Now` and hands it to `App::tick`, so toast expiry,
//! presence and relative times all see the same moment, and tests pass
//! their own.

pub mod app;
mod bar_click;
mod header;
pub mod keymap;
pub mod layout;
mod markdown;
mod text;
pub mod theme;
mod toast;
mod view;

use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::panic::PanicHookInfo;
use std::sync::Arc;
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event as TermEvent, KeyEventKind,
};
use crossterm::terminal::SetTitle;
use tokio::sync::broadcast::error::TryRecvError;
use tokio_util::sync::CancellationToken;

use crate::store::Store;
use app::App;
use bar_click::BarClickGuard;
use layout::Areas;
use theme::{Glyph, Theme};

/// The time at one iteration of the loop: a monotonic instant for toast
/// expiry and the wall clock for presence, relative times and day rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    /// For durations measured inside the TUI.
    pub instant: Instant,
    /// For comparing with the timestamps the store holds.
    pub wall: chrono::DateTime<chrono::Utc>,
}

impl Now {
    /// Reads both clocks.
    pub fn read() -> Now {
        Now {
            instant: Instant::now(),
            wall: chrono::Utc::now(),
        }
    }
}

/// Choices from the command line that change how the TUI behaves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunOptions {
    /// Ring the terminal bell once for each urgent toast.
    pub bell: bool,
}

/// A panic hook as `std::panic::set_hook` takes it.
type PanicHook = dyn Fn(&PanicHookInfo<'_>) + Sync + Send + 'static;

/// How long the loop waits for a terminal event before it checks the store's
/// event stream. It bounds how long new mail waits to appear while the user is
/// idle.
const POLL: Duration = Duration::from_millis(100);

/// Runs the TUI until the user quits or `stop` is cancelled. `addr` is shown
/// in the header, and `options` holds the command-line choices. `stop` is the server's shutdown token: `cli::serve`
/// cancels it on SIGTERM or when the HTTP server stops, and the loop checks
/// it once per `POLL`, so the TUI restores the terminal on its way out like
/// a normal quit.
///
/// Mouse capture is on while it runs. It is turned off, and the terminal
/// restored, on every exit path and in a panic hook: a terminal left with
/// mouse reporting on prints escape sequences for every pointer movement in
/// the user's shell. The hook is chained ahead of the one `ratatui::try_init`
/// installs, so capture is off before ratatui restores the screen and the
/// panic message prints. The hooks run on the TUI thread before it unwinds,
/// so the terminal is usable again by the time `cli::serve` sees the panic
/// and prints its own line. Only a panic on the TUI thread restores the
/// terminal; see `restore_terminal_on_tui_panic`.
///
/// Each store event goes to `App::on_event`, which queues toasts, before the
/// burst is covered by one refresh. A lagged receiver has lost events, so
/// their toasts are skipped and the refresh still runs. The terminal title
/// shows the human's unopened mail count across channels, so a background
/// tab shows it too.
///
/// A store error after startup goes to the status line (`App::report`). Only
/// the initial load stops the TUI, because ending it ends `serve` and with it
/// the server every agent is connected to.
///
/// # Errors
///
/// Returns an error without touching the terminal when stdout is not one.
/// Otherwise it returns the initial load's error, a failure to set up or
/// draw to the terminal, or a failure to read terminal events. A failure to
/// restore the terminal is returned only when the loop itself succeeded;
/// otherwise it is logged.
pub fn run(
    store: Arc<Store>,
    addr: SocketAddr,
    options: RunOptions,
    stop: &CancellationToken,
) -> std::io::Result<()> {
    if !std::io::stdout().is_terminal() {
        return Err(std::io::Error::other(
            "the TUI needs a terminal; run \"agent-mailroom serve --headless\" to serve without one",
        ));
    }
    let mut events = store.subscribe();
    let mut app = App::load(&store).map_err(std::io::Error::other)?;
    app.theme = Theme::from_env();
    app.addr = Some(addr);
    // Keep the hook that was in place before ratatui's, so a panic on another
    // thread can skip ratatui's terminal restore. It is put back at once so
    // that ratatui chains to it as before.
    let earlier: Arc<PanicHook> = Arc::from(std::panic::take_hook());
    let passthrough = earlier.clone();
    std::panic::set_hook(Box::new(move |info| passthrough(info)));
    let mut terminal = ratatui::try_init()?;
    restore_terminal_on_tui_panic(earlier);
    let result = (|| -> std::io::Result<()> {
        crossterm::execute!(std::io::stdout(), EnableMouseCapture)?;
        // The rectangles of the frame last drawn. Mouse events are tested
        // against these, so a click lands on what the user saw.
        let mut areas = Areas::default();
        let mut bar_clicks = BarClickGuard::default();
        // The title last set, so it is written only when it changes.
        let mut title = String::new();
        loop {
            app.tick(Now::read());
            terminal.draw(|frame| {
                // The one place geometry is computed per frame: drawing and
                // hit-testing both use this `areas`.
                areas = layout::areas(frame.area(), &app);
                app.sync_offsets(&areas);
                view::draw(frame, &app, &areas);
            })?;
            let wanted = window_title(&app);
            if wanted != title {
                crossterm::execute!(std::io::stdout(), SetTitle(&wanted))?;
                title = wanted;
            }
            if event::poll(POLL)? {
                match event::read()? {
                    // Terminals that report key releases would otherwise run
                    // each key twice.
                    TermEvent::Key(key) if key.kind == KeyEventKind::Press => {
                        let handled = app.handle_key(&store, key);
                        app.report(handled);
                    }
                    TermEvent::Mouse(mouse) => {
                        let handled = bar_clicks.handle_mouse(
                            &mut app,
                            &store,
                            mouse,
                            &areas,
                            Instant::now(),
                        );
                        app.report(handled);
                    }
                    _ => {}
                }
            }
            // A refresh reloads everything, so one covers every event in a
            // burst. A lagged receiver has missed events, which a full
            // reload also covers; only their toasts are lost.
            let mut changed = false;
            let instant = Instant::now();
            loop {
                match events.try_recv() {
                    Ok(event) => app.on_event(&event, instant),
                    Err(TryRecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
                changed = true;
            }
            if changed {
                let refreshed = app.refresh(&store);
                app.report(refreshed);
            }
            if app.take_bell() && options.bell {
                let mut out = std::io::stdout();
                out.write_all(b"\x07")?;
                out.flush()?;
            }
            if app.quit || stop.is_cancelled() {
                return Ok(());
            }
        }
    })();
    // Both steps run whatever the loop returned. The first failure is kept.
    let mouse_off = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    let restored = ratatui::try_restore();
    // Report the loop's error over a cleanup failure: it is the cause.
    match (result, mouse_off.and(restored)) {
        (Err(e), Err(cleanup)) => {
            tracing::warn!(error = %cleanup, "could not restore the terminal");
            Err(e)
        }
        (Err(e), Ok(())) => Err(e),
        (Ok(()), cleanup) => cleanup,
    }
}

/// The terminal title: the app name, and the human's unopened mail count
/// across channels while there is any.
fn window_title(app: &App) -> String {
    match app.human_unread_total() {
        0 => "Agent Mailroom".to_string(),
        n if app.theme.plain => format!("Agent Mailroom · {n} for you"),
        n => format!("Agent Mailroom · {} {n}", app.theme.glyph(Glyph::Inbox)),
    }
}

/// Turns mouse capture off and restores the terminal from outside the TUI
/// thread, ignoring failures. `cli::serve` calls it only when it exits the
/// process on a second signal while the TUI thread has not finished its own
/// cleanup.
pub fn restore_terminal() {
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    let _ = ratatui::try_restore();
}

/// Installs the panic hook for the TUI. Called on the TUI thread right after
/// `ratatui::try_init`, so the hook in place is ratatui's, which restores the
/// terminal and then runs `earlier`, the hook from before the TUI started.
///
/// A panic on the TUI thread turns mouse capture off and runs ratatui's hook,
/// so the terminal is usable again before the panic message prints. A panic
/// on any other thread, such as a request handler, runs `earlier` alone: the
/// TUI keeps running there, and restoring the terminal under it would leave
/// the screen broken while the TUI went on drawing.
fn restore_terminal_on_tui_panic(earlier: Arc<PanicHook>) {
    let tui = std::thread::current().id();
    let restoring = std::panic::take_hook();
    let on_tui: Box<PanicHook> = Box::new(move |info| {
        // Nothing to do if this fails: the panic is already being reported.
        let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
        restoring(info);
    });
    std::panic::set_hook(Box::new(move |info| {
        pick_hook(tui, &*on_tui, &*earlier)(info);
    }));
}

/// `on_tui` when the calling thread is `tui`, and `elsewhere` on any other
/// thread. A panic hook runs on the thread that panicked, so this picks the
/// hook by where the panic happened.
fn pick_hook<'h, H: ?Sized>(tui: ThreadId, on_tui: &'h H, elsewhere: &'h H) -> &'h H {
    if std::thread::current().id() == tui {
        on_tui
    } else {
        elsewhere
    }
}

/// Tests for the choice of panic hook by thread.
#[cfg(test)]
mod tests {
    use super::pick_hook;

    /// Case: the hook for the TUI thread is picked on that thread and the
    /// other hook on any other thread. Fixture: the test thread standing in
    /// for the TUI thread, string slices standing in for the two hooks, and
    /// one spawned thread.
    #[test]
    fn pick_hook_should_choose_by_the_panicking_thread() {
        let tui = std::thread::current().id();

        let here = pick_hook(tui, "tui", "other");
        let elsewhere = std::thread::spawn(move || pick_hook(tui, "tui", "other"))
            .join()
            .unwrap();

        assert_eq!(here, "tui");
        assert_eq!(elsewhere, "other");
    }
}
