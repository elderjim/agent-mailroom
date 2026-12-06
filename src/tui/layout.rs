//! Screen geometry. `areas` is the only place that decides where anything
//! goes: it computes every rectangle that `view` draws into and that
//! `App::handle_mouse` and `BarClickGuard` hit-test against. Because both
//! sides read the same `Areas`, what is drawn and what a click hits cannot
//! disagree, and a layout change cannot break one without the other.
//!
//! The terminal size picks one of three layouts (`Mode`). Wide shows the
//! sidebar, the message list and the reader side by side. Compact hides the
//! sidebar until `s` shows it over the list. Narrow shows one pane at a
//! time: the list, the reader once `enter` opens it, or the sidebar full
//! screen. A one-row header sits above the panes when the main area keeps at
//! least `MIN_MAIN_ROWS` with it.
//!
//! `tui::run` calls `areas` for each frame, inside the draw call, and keeps
//! the result for the mouse events that follow. `areas` reads `App` for what
//! is open, `keymap::entries_for` for the bar, `header::line` for where the
//! inbox count sits in the header, and `text::card_rows` for the height of
//! the reader's header card.

use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::text::Line;
use ratatui::widgets::Block;

use super::app::{App, ComposeField, Pane};
use super::header;
use super::keymap::{self, Entry};
use super::text::{self, card_rows};
use super::theme::Glyph;

/// Separates entries in the keymap bar.
pub const SEPARATOR: &str = " · ";

/// The narrowest terminal that gets the wide layout.
pub const WIDE_WIDTH: u16 = 110;

/// The shortest terminal that gets the wide layout.
pub const WIDE_HEIGHT: u16 = 20;

/// The narrowest terminal that gets the compact layout; narrower ones get
/// the narrow layout.
pub const COMPACT_WIDTH: u16 = 80;

/// The shortest terminal that gets the compact layout; shorter ones get the
/// narrow layout.
pub const COMPACT_HEIGHT: u16 = 16;

/// The width of the sidebar beside the list or over it.
pub const SIDEBAR_WIDTH: u16 = 26;

/// The fewest rows the main area keeps; the header is left out rather than
/// take one of them.
pub const MIN_MAIN_ROWS: u16 = 8;

/// The widest a toast gets.
const TOAST_WIDTH: u16 = 60;

/// The most ancestors listed under the reader's card. The nearest are kept.
const MAX_ANCESTORS: usize = 3;

/// Which arrangement of panes the terminal size allows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// Sidebar, list and reader side by side.
    #[default]
    Wide,
    /// List and reader side by side; the sidebar on demand over the list.
    Compact,
    /// One pane at a time.
    Narrow,
}

/// The layout for a terminal of `area`'s size, from the breakpoints above.
pub fn mode_for(area: Rect) -> Mode {
    if area.width >= WIDE_WIDTH && area.height >= WIDE_HEIGHT {
        Mode::Wide
    } else if area.width >= COMPACT_WIDTH && area.height >= COMPACT_HEIGHT {
        Mode::Compact
    } else {
        Mode::Narrow
    }
}

/// A bordered box: the whole rectangle and the part inside the border.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Framed {
    /// The box including its border. Clicks are tested against this.
    pub outer: Rect,
    /// The area inside the border, where content is drawn.
    pub inner: Rect,
}

impl Framed {
    /// A box over `outer` with a one-cell border, as `Block::bordered` draws.
    fn new(outer: Rect) -> Framed {
        Framed {
            outer,
            inner: Block::bordered().inner(outer),
        }
    }
}

/// One entry in the keymap bar and the cells its `keys action` label covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarEntry {
    /// The bar cells the label covers; a click inside them runs the entry.
    pub area: Rect,
    /// The key and labels, as listed by `keymap::entries`.
    pub entry: Entry,
}

/// The compose form and its three fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ComposeAreas {
    /// The whole overlay.
    pub form: Framed,
    /// The recipients field.
    pub to: Framed,
    /// The subject field.
    pub subject: Framed,
    /// The body field, which takes the rest of the height.
    pub body: Framed,
}

impl ComposeAreas {
    /// The field whose box contains `position`, if any.
    pub fn field_at(&self, position: Position) -> Option<ComposeField> {
        [
            (self.to, ComposeField::To),
            (self.subject, ComposeField::Subject),
            (self.body, ComposeField::Body),
        ]
        .into_iter()
        .find(|(framed, _)| framed.outer.contains(position))
        .map(|(_, field)| field)
    }
}

/// The help overlay and the two columns its groups are drawn in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HelpAreas {
    /// The whole overlay. A click outside `frame.outer` closes it.
    pub frame: Framed,
    /// The left and right columns inside the frame.
    pub columns: [Rect; 2],
}

/// Every rectangle on screen. A pane the layout hides has empty rectangles,
/// so nothing is drawn there and no click hits it. Overlay fields are `None`
/// while the overlay is closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Areas {
    /// The layout these rectangles follow.
    pub mode: Mode,
    /// The header row, or `None` when the terminal is too short for it.
    pub header: Option<Rect>,
    /// The header cells of the inbox count; a click there opens the oldest
    /// mail for the human.
    pub header_inbox: Option<Rect>,
    /// Everything between the header and the status row.
    pub main: Rect,
    /// The channel list box at the top of the sidebar.
    pub channels: Framed,
    /// The agent list box below it.
    pub agents: Framed,
    /// Whether the sidebar is drawn over the other panes (compact and
    /// narrow layouts) instead of beside them.
    pub sidebar_overlay: bool,
    /// The message list pane.
    pub messages: Framed,
    /// The reader pane.
    pub reader: Framed,
    /// The reader's header card, rule and ancestor lines, which do not
    /// scroll.
    pub reader_head: Rect,
    /// One row per ancestor line in the reader head, with the id a click on
    /// it selects. Oldest first.
    pub ancestors: Vec<(Rect, i64)>,
    /// The selected message's body, scrolled by `App::body_scroll`.
    pub reader_body: Rect,
    /// One rectangle per toast, newest at the top, in the order of
    /// `App::toasts`.
    pub toasts: Vec<Rect>,
    /// The row above the keymap bar for the status line; `None` while there
    /// is no status, so the panes use the row.
    pub status: Option<Rect>,
    /// The bottom row.
    pub keymap: Rect,
    /// The bar entries that fit in `keymap`, left to right.
    pub keymap_entries: Vec<BarEntry>,
    /// The part of the keymap bar right of the last entry.
    pub keymap_rest: Rect,
    /// The filter prompt.
    pub filter: Option<Framed>,
    /// The compose form and its fields.
    pub compose: Option<ComposeAreas>,
    /// The help overlay.
    pub help: Option<HelpAreas>,
}

impl Areas {
    /// The keymap bar entry whose label covers `position`, if any.
    pub fn bar_entry_at(&self, position: Position) -> Option<&BarEntry> {
        self.keymap_entries
            .iter()
            .find(|e| e.area.contains(position))
    }
}

/// Lays out `area` for `app`. Pure: the same inputs give the same rectangles.
///
/// From the top: the header when it fits, the main area, the status row when
/// `app.status` is set, then the keymap bar. The main area holds the panes
/// for the layout `mode_for` picks. In the wide layout the sidebar is
/// `SIDEBAR_WIDTH` columns and the list and reader split the rest evenly; in
/// the compact layout the list and reader split the whole width and an open
/// sidebar covers the left of the list. Toasts sit at the top right of the
/// main area. Overlays are centred in `main`: the filter prompt at 60% by 3
/// rows, the compose form at 80% by 70% and the help at 80% by 80%.
pub fn areas(area: Rect, app: &App) -> Areas {
    let mode = mode_for(area);
    let status_height = u16::from(app.status.is_some());
    let header_height = u16::from(area.height >= 1 + status_height + 1 + MIN_MAIN_ROWS);
    let [header_row, main, status, keymap] = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(0),
        Constraint::Length(status_height),
        Constraint::Length(1),
    ])
    .areas(area);

    let (sidebar, list, reader, sidebar_overlay) = panes(main, mode, app);
    let (channels, agents) = sidebar.map_or((Framed::default(), Framed::default()), |s| {
        sidebar_boxes(s, app.channels.len())
    });
    let reader = Framed::new(reader);
    let (reader_head, ancestors, reader_body) = reader_parts(reader.inner, app);

    let header = (header_height > 0).then_some(header_row);
    let header_inbox = header.and_then(|row| {
        let (start, width) = header::line(app, row.width).inbox?;
        Some(Rect::new(row.x + start, row.y, width, 1).intersection(row))
    });

    let (keymap_entries, keymap_rest) = bar(keymap, keymap::entries_for(app, mode));
    Areas {
        mode,
        header,
        header_inbox,
        main,
        channels,
        agents,
        sidebar_overlay,
        messages: Framed::new(list),
        reader,
        reader_head,
        ancestors,
        reader_body,
        toasts: toasts(main, app),
        status: app.status.is_some().then_some(status),
        keymap,
        keymap_entries,
        keymap_rest,
        filter: app
            .filter_input
            .is_some()
            .then(|| Framed::new(centered(main, 60, 3))),
        compose: app
            .compose
            .is_some()
            .then(|| compose(centered(main, 80, 70))),
        help: app.show_help.then(|| help(centered(main, 80, 80))),
    }
}

/// The sidebar, list and reader rectangles in `main` for `mode`, and whether
/// the sidebar covers the others. A hidden pane gets an empty rectangle.
fn panes(main: Rect, mode: Mode, app: &App) -> (Option<Rect>, Rect, Rect, bool) {
    let halves = |area: Rect| -> [Rect; 2] {
        Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(area)
    };
    match mode {
        Mode::Wide => {
            let [side, rest] =
                Layout::horizontal([Constraint::Length(SIDEBAR_WIDTH), Constraint::Min(0)])
                    .areas(main);
            let [list, reader] = halves(rest);
            (Some(side), list, reader, false)
        }
        Mode::Compact => {
            let [list, reader] = halves(main);
            let side = Rect {
                width: SIDEBAR_WIDTH.min(main.width),
                ..main
            };
            (
                app.sidebar_open.then_some(side),
                list,
                reader,
                app.sidebar_open,
            )
        }
        Mode::Narrow => {
            if app.sidebar_open {
                (Some(main), Rect::default(), Rect::default(), true)
            } else if app.pane == Pane::Body {
                (None, Rect::default(), main, false)
            } else {
                (None, main, Rect::default(), false)
            }
        }
    }
}

/// Splits the sidebar into the channels box, sized to its `channels` rows
/// (at least one) up to half the sidebar, and the agents box below it.
fn sidebar_boxes(side: Rect, channels: usize) -> (Framed, Framed) {
    let wanted = u16::try_from(channels.max(1))
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let height = wanted.min((side.height / 2).max(3)).min(side.height);
    let [top, bottom] =
        Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(side);
    (Framed::new(top), Framed::new(bottom))
}

/// Splits the reader's inside into the head and the body. The head is the
/// header card (`text::card_rows`), a rule, one row per ancestor shown (the
/// nearest `MAX_ANCESTORS`, and no more than a third of the reader) and a
/// blank row, capped at the reader's height. Returns the head, the ancestor
/// rows with their ids, and the body.
fn reader_parts(inner: Rect, app: &App) -> (Rect, Vec<(Rect, i64)>, Rect) {
    let Some((selected, ancestors)) = app.chain.split_last() else {
        return (Rect::default(), Vec::new(), inner);
    };
    let card = card_rows(&selected.summary);
    let room = usize::from(inner.height / 3).max(1);
    let shown = ancestors.len().min(MAX_ANCESTORS).min(room);
    let shown_rows = u16::try_from(shown).unwrap_or(0);
    let head_height = (card + 1 + shown_rows + 1).min(inner.height);
    let [head, body] =
        Layout::vertical([Constraint::Length(head_height), Constraint::Min(0)]).areas(inner);
    let first = inner.y + card + 1;
    let rows = ancestors[ancestors.len() - shown..]
        .iter()
        .enumerate()
        .map(|(n, m)| {
            let y = first + u16::try_from(n).unwrap_or(0);
            (
                Rect::new(inner.x, y, inner.width, 1).intersection(head),
                m.summary.id,
            )
        })
        .filter(|(r, _)| !r.is_empty())
        .collect();
    (head, rows, body)
}

/// The toast rectangles, newest at the top right of `main`, three rows each
/// and as wide as the text needs up to `TOAST_WIDTH`. A toast that would
/// pass the bottom of `main` is left out.
fn toasts(main: Rect, app: &App) -> Vec<Rect> {
    let glyph = text::width(app.theme.glyph(Glyph::NewMail));
    let mut out = Vec::new();
    for (n, toast) in app.toasts.iter().enumerate() {
        let wanted = text::width(&toast.text) + glyph + 5;
        let width = u16::try_from(wanted)
            .unwrap_or(u16::MAX)
            .min(TOAST_WIDTH)
            .min(main.width);
        let y = main.y + u16::try_from(n).unwrap_or(0) * 3;
        if y + 3 > main.bottom() || width == 0 {
            break;
        }
        out.push(Rect::new(main.right() - width, y, width, 3));
    }
    out
}

/// The width of an entry's `keys action` label: the keys, a space and the
/// action, measured in display columns as `view::label` draws them.
fn label_width(entry: &Entry) -> u16 {
    let width = Line::raw(entry.keys).width() + 1 + Line::raw(entry.action).width();
    u16::try_from(width).unwrap_or(u16::MAX)
}

/// Places the entries that fit in the bar, in order, and returns them with
/// the rest of the bar. Pinned entries are always kept; the others are kept
/// from the start until the next one does not fit, and the rest are dropped
/// even if a later one is narrow enough. Room for the pinned entries is
/// counted first, so a narrow terminal drops the entries at the end of the
/// list and keeps `? help`.
fn bar(area: Rect, entries: Vec<Entry>) -> (Vec<BarEntry>, Rect) {
    let separator = u16::try_from(Line::raw(SEPARATOR).width()).unwrap_or(u16::MAX);
    let widths: Vec<u16> = entries.iter().map(label_width).collect();
    // The columns the kept entries take, separators included.
    let needed = |kept: &[bool]| {
        let labels: u32 = widths
            .iter()
            .zip(kept)
            .filter(|(_, keep)| **keep)
            .map(|(w, _)| u32::from(*w))
            .sum();
        let count = kept.iter().filter(|keep| **keep).count();
        labels + u32::try_from(count.saturating_sub(1)).unwrap_or(u32::MAX) * u32::from(separator)
    };
    let mut kept: Vec<bool> = entries.iter().map(keymap::is_pinned).collect();
    for n in 0..kept.len() {
        if kept[n] {
            continue;
        }
        kept[n] = true;
        if needed(&kept) > u32::from(area.width) {
            kept[n] = false;
            break;
        }
    }

    let mut placed = Vec::new();
    let mut x = area.x;
    let shown = entries.into_iter().zip(widths).zip(kept);
    for ((entry, width), _) in shown.filter(|(_, keep)| *keep) {
        if !placed.is_empty() {
            x = x.saturating_add(separator);
        }
        let cells = Rect::new(x, area.y, width, area.height.min(1)).intersection(area);
        placed.push(BarEntry { area: cells, entry });
        x = x.saturating_add(width);
    }
    let start = x.clamp(area.x, area.right());
    let rest = Rect::new(start, area.y, area.right() - start, area.height);
    (placed, rest)
}

/// The compose form over `area`: a 3-row recipients field, a 3-row subject
/// field and a body field taking the remaining height.
fn compose(area: Rect) -> ComposeAreas {
    let form = Framed::new(area);
    let [to, subject, body] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Min(3),
    ])
    .areas(form.inner);
    ComposeAreas {
        form,
        to: Framed::new(to),
        subject: Framed::new(subject),
        body: Framed::new(body),
    }
}

/// The help overlay over `area`, with two equal columns inside the border and
/// a one-column margin.
fn help(area: Rect) -> HelpAreas {
    let frame = Framed::new(area);
    let columns = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
        .spacing(2)
        .areas(frame.inner.inner(Margin::new(1, 0)));
    HelpAreas { frame, columns }
}

/// A rectangle centred in `area`. The width is `percent_x` of the area; the
/// height is `percent_y_or_rows` percent of it, or exactly that many rows when
/// the value is 10 or less. The result never extends outside `area`.
fn centered(area: Rect, percent_x: u16, percent_y_or_rows: u16) -> Rect {
    let scale = |len: u16, percent: u16| {
        u16::try_from(u32::from(len) * u32::from(percent) / 100).unwrap_or(len)
    };
    let height = if percent_y_or_rows <= 10 {
        percent_y_or_rows
    } else {
        scale(area.height, percent_y_or_rows)
    }
    .min(area.height);
    let width = scale(area.width, percent_x).min(area.width);
    let x = area.x + (area.width - width) / 2;
    let y = area.y + (area.height - height) / 2;
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// Tests for the geometry `areas` returns, per breakpoint and at sizes too
/// small to hold it.
#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::{Position, Rect};

    use super::{Areas, MIN_MAIN_ROWS, Mode, areas, mode_for};
    use crate::store::{NewMessage, Recipients, Sender, Store};
    use crate::tui::app::{App, ComposeField, Pane};

    /// A wide screen.
    const WIDE: Rect = Rect::new(0, 0, 120, 30);
    /// A compact screen.
    const COMPACT: Rect = Rect::new(0, 0, 90, 24);
    /// A narrow screen.
    const NARROW: Rect = Rect::new(0, 0, 60, 20);

    /// Channel `repo` with one agent and two messages: `first`, and `second` replying
    /// to it. Selected is `second`, so its chain has one ancestor.
    fn seeded() -> (Store, App) {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        let first = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a.clone()), Recipients::all(), "first", "text"),
            )
            .unwrap();
        store
            .send_message(
                "repo",
                &NewMessage {
                    in_reply_to: Some(first.id),
                    ..NewMessage::new(Sender::Agent(a), Recipients::all(), "second", "text")
                },
            )
            .unwrap();
        let app = App::load(&store).unwrap();
        (store, app)
    }

    /// `areas` for `screen`, with `app.mode` synced the way the run loop
    /// syncs it before the next key.
    fn laid_out(app: &mut App, screen: Rect) -> Areas {
        let a = areas(screen, app);
        app.sync_offsets(&a);
        a
    }

    /// Whether `inner` is non-empty and lies wholly within `outer`.
    fn inside(inner: Rect, outer: Rect) -> bool {
        inner.intersection(outer) == inner && !inner.is_empty()
    }

    /// Case: each breakpoint picks its layout, including the edges. Fixture:
    /// sizes on both sides of 110 by 20 and 80 by 16.
    #[test]
    fn breakpoints_should_pick_the_layout() {
        let at = |w, h| mode_for(Rect::new(0, 0, w, h));
        assert_eq!(at(110, 20), Mode::Wide);
        assert_eq!(at(109, 40), Mode::Compact);
        assert_eq!(at(120, 19), Mode::Compact);
        assert_eq!(at(80, 16), Mode::Compact);
        assert_eq!(at(79, 40), Mode::Narrow);
        assert_eq!(at(120, 15), Mode::Narrow);
    }

    /// Case: in the wide layout the sidebar, list and reader fill the main
    /// area side by side, the sidebar 26 wide with channels over agents, and
    /// the header is the top row. Fixture: `seeded` at 120 by 30.
    #[test]
    fn wide_panes_should_tile_the_main_area() {
        let (_store, mut app) = seeded();
        let a = laid_out(&mut app, WIDE);
        assert_eq!(a.header, Some(Rect::new(0, 0, 120, 1)));
        assert_eq!(a.main, Rect::new(0, 1, 120, 28));
        assert_eq!(a.channels.outer.width, 26);
        assert_eq!(a.agents.outer.y, a.channels.outer.bottom());
        assert_eq!(a.agents.outer.bottom(), a.main.bottom());
        let panes = [a.channels.outer, a.messages.outer, a.reader.outer];
        assert_eq!(panes.iter().map(|r| r.width).sum::<u16>(), a.main.width);
        let mut x = a.main.x;
        for pane in panes {
            assert_eq!(pane.x, x);
            x += pane.width;
        }
        assert!(!a.sidebar_overlay);
    }

    /// Case: the compact layout has no sidebar until `s`, which shows it over
    /// the left of the list. Fixture: `seeded` at 90 by 24.
    #[test]
    fn compact_layout_should_show_the_sidebar_only_on_demand() {
        let (store, mut app) = seeded();
        let a = laid_out(&mut app, COMPACT);
        assert_eq!(a.mode, Mode::Compact);
        assert!(a.channels.outer.is_empty());
        assert_eq!(a.messages.outer.width + a.reader.outer.width, 90);

        app.handle_key(
            &store,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        )
        .unwrap();
        let a = laid_out(&mut app, COMPACT);
        assert!(a.sidebar_overlay);
        assert!(inside(a.channels.outer, a.messages.outer));
    }

    /// Case: the narrow layout shows the list alone, the reader alone after
    /// `enter`, and the list again after `esc`. Fixture: `seeded` at 60 by 20.
    #[test]
    fn narrow_layout_should_show_one_pane_and_swap_on_enter_and_esc() {
        let (store, mut app) = seeded();
        let a = laid_out(&mut app, NARROW);
        assert_eq!(a.messages.outer, a.main);
        assert!(a.reader.outer.is_empty());

        app.handle_key(&store, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        let a = laid_out(&mut app, NARROW);
        assert_eq!(a.reader.outer, a.main);
        assert!(a.messages.outer.is_empty());

        app.handle_key(&store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        let a = laid_out(&mut app, NARROW);
        assert_eq!(a.messages.outer, a.main);
    }

    /// Case: the header is left out when it would leave the main area under
    /// `MIN_MAIN_ROWS`, with and without a status row. Fixture: `seeded` at
    /// heights 9, 10 and 11.
    #[test]
    fn header_should_never_leave_the_main_area_under_eight_rows() {
        let (_store, mut app) = seeded();
        for height in 6..14 {
            for status in [false, true] {
                app.status = status.then(|| "x".to_string());
                let a = areas(Rect::new(0, 0, 60, height), &app);
                if a.header.is_some() {
                    assert!(a.main.height >= MIN_MAIN_ROWS, "{height} {status}");
                }
            }
        }
        app.status = None;
        assert!(areas(Rect::new(0, 0, 60, 9), &app).header.is_none());
        assert!(areas(Rect::new(0, 0, 60, 10), &app).header.is_some());
    }

    /// Case: the reader head has the card, the rule, the ancestor line and a
    /// blank row, the ancestor row maps to the parent's id, and the body
    /// fills the rest. Fixture: `seeded`, whose selected message is a reply.
    #[test]
    fn reader_should_split_into_head_ancestors_and_body() {
        let (_store, mut app) = seeded();
        let a = laid_out(&mut app, WIDE);
        let inner = a.reader.inner;
        assert_eq!(a.reader_head.y, inner.y);
        assert_eq!(a.reader_head.height, 3 + 1 + 1 + 1);
        assert_eq!(a.reader_body.y, a.reader_head.bottom());
        assert_eq!(a.reader_body.bottom(), inner.bottom());
        let parent = app.chain[0].summary.id;
        assert_eq!(a.ancestors.len(), 1);
        assert_eq!(a.ancestors[0].1, parent);
        assert_eq!(a.ancestors[0].0.y, inner.y + 4);
    }

    /// Case: a toast sits at the top right of the main area. Fixture: `seeded`
    /// with one toast.
    #[test]
    fn toasts_should_sit_at_the_top_right() {
        let (_store, mut app) = seeded();
        app.toasts.push(
            "repo",
            1,
            "a: hello".into(),
            false,
            std::time::Instant::now(),
        );
        let a = laid_out(&mut app, WIDE);
        let toast = a.toasts[0];
        assert_eq!(
            (toast.right(), toast.y, toast.height),
            (a.main.right(), a.main.y, 3)
        );
    }

    /// Case: the keymap bar is the bottom row and every entry lies inside it.
    /// Fixture: `seeded` on the wide screen.
    #[test]
    fn keymap_bar_is_the_last_row() {
        let (_store, mut app) = seeded();
        let a = laid_out(&mut app, WIDE);
        assert_eq!(a.keymap, Rect::new(0, 29, 120, 1));
        assert!(!a.keymap_entries.is_empty());
        assert!(a.keymap_entries.iter().all(|e| inside(e.area, a.keymap)));
    }

    /// Case: the status row appears above the bar when there is a status and
    /// takes one row from the main area. Fixture: `seeded`, with and without a
    /// status.
    #[test]
    fn status_row_exists_only_when_status_is_set() {
        let (_store, mut app) = seeded();
        assert_eq!(areas(WIDE, &app).status, None);
        app.status = Some("sent #3".into());
        let a = areas(WIDE, &app);
        assert_eq!(a.status, Some(Rect::new(0, 28, 120, 1)));
        assert_eq!(a.main.height, 27);
    }

    /// Case: each compose field lies inside the form, and a point in the subject
    /// field maps to `ComposeField::Subject`. Fixture: `seeded` with the compose
    /// form opened by `c`.
    #[test]
    fn compose_fields_are_inside_the_compose_overlay() {
        let (store, mut app) = seeded();
        app.handle_key(
            &store,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
        )
        .unwrap();
        let a = areas(WIDE, &app);
        let compose = a.compose.unwrap();
        for field in [compose.to, compose.subject, compose.body] {
            assert!(inside(field.outer, compose.form.inner), "{field:?}");
        }
        let centre = |r: Rect| Position::new(r.x + r.width / 2, r.y + r.height / 2);
        assert_eq!(
            compose.field_at(centre(compose.subject.outer)),
            Some(ComposeField::Subject)
        );
    }

    /// Case: on a 30-column screen the bar drops entries from the end and keeps
    /// `help`. Fixture: `seeded` on a 30 by 10 screen.
    #[test]
    fn bar_keeps_help_when_entries_do_not_fit() {
        let (_store, app) = seeded();
        let a = areas(Rect::new(0, 0, 30, 10), &app);
        let kept: Vec<&str> = a.keymap_entries.iter().map(|e| e.entry.action).collect();
        assert_eq!(kept.first(), Some(&"move"), "{kept:?}");
        assert_eq!(kept.last(), Some(&"help"), "{kept:?}");
        assert!(!kept.contains(&"quit"), "{kept:?}");
    }

    /// Case: `areas` copes with zero-sized and very small screens in every
    /// layout with the help overlay, the sidebar, the status row and a toast
    /// on. Fixture: `seeded` and five screen sizes down to 0 by 0.
    #[test]
    fn tiny_screens_do_not_panic() {
        let (_store, mut app) = seeded();
        app.show_help = true;
        app.sidebar_open = true;
        app.status = Some("x".into());
        app.toasts.push(
            "repo",
            1,
            "a: hello".into(),
            true,
            std::time::Instant::now(),
        );
        for pane in [Pane::Messages, Pane::Body] {
            app.pane = pane;
            for (w, h) in [(0, 0), (1, 1), (5, 2), (20, 5), (120, 3)] {
                areas(Rect::new(0, 0, w, h), &app);
            }
        }
    }
}
