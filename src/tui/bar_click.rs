//! The guard for clicks on the keymap bar. A click on a bar entry runs that
//! entry's key, and some entries replace the bar (`? help` swaps in the help
//! bar, `c compose` the compose bar). The second press of a double-click then
//! lands on the redrawn bar, where the same column holds a different entry,
//! such as `ctrl-s send` where `r reply` was. `BarClickGuard` drops bar clicks
//! for a short window after a click that changed the bar.
//!
//! `tui::run` calls `BarClickGuard::handle_mouse` for every mouse event in
//! place of `App::handle_mouse`; the guard forwards to it. It reads
//! `keymap::entries` to see whether a click changed the bar and `Areas` to
//! see where the click landed. The caller passes the time, so `App` and the
//! guard stay free of a clock and tests supply their own instants.

use std::time::{Duration, Instant};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;

use super::app::App;
use super::keymap::{self, Entry};
use super::layout::Areas;
use crate::error::Result;
use crate::store::Store;

/// How long after a bar click that changed the bar other bar clicks are
/// dropped. It is long enough to cover the second press of a double-click.
pub const WINDOW: Duration = Duration::from_millis(400);

/// Remembers when a bar click last changed the bar's entries. The caller
/// passes the time, so tests drive it with made-up instants.
#[derive(Debug, Default)]
pub struct BarClickGuard {
    /// When the last bar click that changed the entries ran, or `None` if
    /// none has.
    changed_at: Option<Instant>,
}

impl BarClickGuard {
    /// Whether a bar click at `now` may run: no bar click changed the bar in
    /// the `WINDOW` before it.
    pub fn allow(&self, now: Instant) -> bool {
        self.changed_at
            .is_none_or(|at| now.saturating_duration_since(at) >= WINDOW)
    }

    /// Records a bar click at `now` that ran, with the bar's entries before
    /// and after it. Only a click that changed them starts a new window.
    pub fn record(&mut self, now: Instant, before: &[Entry], after: &[Entry]) {
        if before != after {
            self.changed_at = Some(now);
        }
    }

    /// Passes `event` to `App::handle_mouse`, dropping a left click anywhere
    /// on the bar row while the guard does not allow one: the redrawn bar
    /// can be shorter, so the second click may miss every entry and would
    /// otherwise count as a click outside an overlay. Clicks elsewhere and
    /// wheel events always pass.
    ///
    /// A click on a bar entry is also compared before and after: the bar's
    /// entries are read from `keymap::entries` on both sides of the click and
    /// `record` starts a window when they differ.
    ///
    /// # Errors
    ///
    /// Returns what `App::handle_mouse` returns, a store error from the
    /// action the click ran. A dropped click returns `Ok`.
    pub fn handle_mouse(
        &mut self,
        app: &mut App,
        store: &Store,
        event: MouseEvent,
        areas: &Areas,
        now: Instant,
    ) -> Result<()> {
        let at = Position::new(event.column, event.row);
        let left_click = event.kind == MouseEventKind::Down(MouseButton::Left);
        if left_click && areas.keymap.contains(at) && !self.allow(now) {
            return Ok(());
        }
        if !left_click || areas.bar_entry_at(at).is_none() {
            return app.handle_mouse(store, event, areas);
        }
        let before = keymap::entries(app);
        app.handle_mouse(store, event, areas)?;
        self.record(now, &before, &keymap::entries(app));
        Ok(())
    }
}

/// Tests for the guard's timing and for the bar change it reacts to.
#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{BarClickGuard, Entry, WINDOW};
    use crate::store::Store;
    use crate::tui::app::App;
    use crate::tui::keymap::entries;

    /// The normal-mode bar and the help bar for a channel with one agent and
    /// no messages. The pair is a bar change: the entries before and after
    /// opening help.
    fn bars() -> (Vec<Entry>, Vec<Entry>) {
        let store = Store::open_in_memory().unwrap();
        store.register_agent("repo", "a", None, None).unwrap();
        let mut app = App::load(&store).unwrap();
        let normal = entries(&app);
        app.show_help = true;
        (normal, entries(&app))
    }

    /// Case: after a click that changed the bar, bar clicks are refused until just
    /// before `WINDOW` has passed. Fixture: `bars` entries, with the change recorded
    /// at one instant and `allow` asked at 150 ms and at `WINDOW` minus 1 ms.
    #[test]
    fn drops_a_bar_click_soon_after_one_that_changed_the_bar() {
        let (normal, help) = bars();
        let mut guard = BarClickGuard::default();
        let start = Instant::now();
        assert!(guard.allow(start));
        guard.record(start, &normal, &help);
        assert!(!guard.allow(start + Duration::from_millis(150)));
        assert!(!guard.allow(start + WINDOW - Duration::from_millis(1)));
    }

    /// Case: a bar click exactly `WINDOW` after the change is allowed. Fixture:
    /// `bars` entries with the change recorded at one instant.
    #[test]
    fn allows_a_bar_click_after_the_window() {
        let (normal, help) = bars();
        let mut guard = BarClickGuard::default();
        let start = Instant::now();
        guard.record(start, &normal, &help);
        assert!(guard.allow(start + WINDOW));
    }

    /// Case: clicks that leave the bar as it was never start a window. Fixture:
    /// two `record` calls 50 ms apart with identical entries before and after.
    #[test]
    fn allows_rapid_bar_clicks_that_leave_the_bar_unchanged() {
        let (normal, _) = bars();
        let mut guard = BarClickGuard::default();
        let start = Instant::now();
        guard.record(start, &normal, &normal);
        assert!(guard.allow(start + Duration::from_millis(50)));
        guard.record(start + Duration::from_millis(50), &normal, &normal);
        assert!(guard.allow(start + Duration::from_millis(100)));
    }
}
