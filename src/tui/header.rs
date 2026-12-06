//! The header row above the panes: the app name in bold and the selected
//! channel on the left, live counts on the right. `line` builds the row for
//! a given width and reports where the inbox count sits, so `layout` can turn
//! it into a click target and `view` can draw the same line.
//!
//! The right side lists, in order: urgent mail waiting for the human (only
//! while there is some), agents online, the human's inbox count, unread
//! recipient rows, and the server address. When the row is too narrow, items
//! drop from the end of that list (the address, then `unread`), then the
//! rest shorten to their counts, then more drop from the end. The channel
//! goes next, and the name always stays. Counts come from `App`: the selected
//! channel's `ChannelSummary` and `App::online`.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::app::App;
use super::text;
use super::theme::{Glyph, Theme};

/// The app name.
const NAME: &str = "Agent Mailroom";

/// Separates the channel from the name and the items on the right.
const SEPARATOR: &str = "  ·  ";

/// The header for `app`, `width` columns wide, and the columns of its inbox
/// count.
#[derive(Debug, Clone, PartialEq)]
pub struct HeaderLine {
    /// The whole row, padded to the width.
    pub line: Line<'static>,
    /// The first column and width of the inbox count, when it is shown.
    pub inbox: Option<(u16, u16)>,
}

/// One item on the right of the header.
#[derive(Debug, Clone)]
struct Item {
    /// The text when there is room.
    full: String,
    /// The text when room is short.
    short: String,
    /// How it is drawn.
    style: Style,
    /// Whether this is the inbox count.
    inbox: bool,
}

/// Builds the header row for `app` at `width` columns.
pub fn line(app: &App, width: u16) -> HeaderLine {
    let width = usize::from(width);
    let theme = &app.theme;
    let mut left = vec![Span::raw(" ")];
    let mark = theme.glyph(Glyph::Mailroom);
    if !mark.is_empty() {
        left.push(Span::raw(format!("{mark} ")));
    }
    left.push(Span::styled(NAME, theme.title()));
    let channel = app.current_channel().map(|c| {
        vec![
            Span::styled(SEPARATOR, theme.muted()),
            Span::styled(format!("# {c}"), theme.muted()),
        ]
    });
    let items = items(app, theme);

    // Room: the left side, at least two spaces, the right side, one space
    // of margin.
    let fits = |left: &[Span<'_>], right: usize| spans_width(left) + 2 + right < width;
    let mut with_channel = left.clone();
    with_channel.extend(channel.clone().unwrap_or_default());
    // Full items, dropping the address and then `unread` (the last two).
    let keep_full = (items.len().saturating_sub(2)..=items.len()).rev();
    for keep in keep_full {
        if fits(&with_channel, right_width(&items[..keep], false)) {
            return assemble(with_channel, &items[..keep], false, width);
        }
    }
    // Short items, dropping more from the end.
    let base = items.len().saturating_sub(2);
    for keep in (0..=base).rev() {
        if fits(&with_channel, right_width(&items[..keep], true)) {
            return assemble(with_channel, &items[..keep], true, width);
        }
    }
    assemble(left, &[], true, width)
}

/// The right-hand items for `app`, in drop order (the last drops first).
fn items(app: &App, theme: &Theme) -> Vec<Item> {
    let summary = app.current_summary();
    let human_unread = summary.map_or(0, |c| c.human_unread);
    let human_urgent = summary.map_or(0, |c| c.human_urgent);
    let unread = summary.map_or(0, |c| c.unread);
    let mut items = Vec::new();
    if human_urgent > 0 {
        let g = theme.glyph(Glyph::Urgent);
        items.push(Item {
            full: format!("{g} {human_urgent} urgent"),
            short: format!("{g} {human_urgent}"),
            style: theme.urgent(),
            inbox: false,
        });
    }
    let online = app.online();
    let g = theme.glyph(Glyph::Active);
    items.push(Item {
        full: format!("{g} {online} online"),
        short: format!("{g} {online}"),
        style: theme.muted(),
        inbox: false,
    });
    let (full, short) = match (theme.plain, human_unread) {
        (true, n) => (format!("{n} for you"), format!("{n} for you")),
        (false, 0) => {
            let g = theme.glyph(Glyph::InboxEmpty);
            (g.to_string(), g.to_string())
        }
        (false, n) => {
            let g = theme.glyph(Glyph::Inbox);
            (format!("{g} {n} for you"), format!("{g} {n}"))
        }
    };
    items.push(Item {
        full,
        short,
        style: theme.muted(),
        inbox: true,
    });
    items.push(Item {
        full: format!("{unread} unread"),
        short: format!("{unread} unread"),
        style: theme.muted(),
        inbox: false,
    });
    if let Some(addr) = app.addr {
        items.push(Item {
            full: addr.to_string(),
            short: addr.to_string(),
            style: theme.muted(),
            inbox: false,
        });
    }
    items
}

/// The text of `item` in the chosen form.
fn item_text(item: &Item, short: bool) -> &str {
    if short { &item.short } else { &item.full }
}

/// The width of `items` joined by `SEPARATOR`.
fn right_width(items: &[Item], short: bool) -> usize {
    let texts: usize = items.iter().map(|i| text::width(item_text(i, short))).sum();
    texts + text::width(SEPARATOR) * items.len().saturating_sub(1)
}

/// The width of a list of spans.
fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// The row: `left`, padding, `items` right-aligned with one column of
/// margin, and the inbox count's columns. Spans past `width` are left for
/// the terminal to clip.
fn assemble(left: Vec<Span<'static>>, items: &[Item], short: bool, width: usize) -> HeaderLine {
    let right = right_width(items, short);
    let pad = width.saturating_sub(spans_width(&left) + right + 1);
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(pad)));
    let mut inbox = None;
    for (n, item) in items.iter().enumerate() {
        if n > 0 {
            spans.push(Span::styled(SEPARATOR, Style::new()));
        }
        let content = item_text(item, short).to_string();
        if item.inbox {
            let start = u16::try_from(spans_width(&spans)).unwrap_or(u16::MAX);
            let w = u16::try_from(text::width(&content)).unwrap_or(u16::MAX);
            inbox = Some((start, w));
        }
        spans.push(Span::styled(content, item.style));
    }
    HeaderLine {
        line: Line::from(spans),
        inbox,
    }
}

/// Render tests on a test terminal with the plain theme, at the widths the
/// spec names.
#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    use ratatui::widgets::Paragraph;

    use super::line;
    use crate::store::{Importance, NewMessage, Recipients, Sender, Store};
    use crate::tui::app::App;

    /// A channel `agent-mailroom` with two agents, a message to the human
    /// and one to the second agent, and the server address set.
    fn app(urgent: bool) -> (Store, App) {
        let store = Store::open_in_memory().unwrap();
        let a = store
            .register_agent("agent-mailroom", "coordinator", None, None)
            .unwrap()
            .name;
        let b = store
            .register_agent("agent-mailroom", "general", None, None)
            .unwrap()
            .name;
        store
            .send_message(
                "agent-mailroom",
                &NewMessage {
                    importance: if urgent {
                        Importance::Urgent
                    } else {
                        Importance::Normal
                    },
                    ..NewMessage::new(Sender::Agent(a.clone()), Recipients::human(), "hi", "")
                },
            )
            .unwrap();
        store
            .send_message(
                "agent-mailroom",
                &NewMessage::new(Sender::Agent(a), Recipients::named(vec![b]), "x", ""),
            )
            .unwrap();
        let mut app = App::load(&store).unwrap();
        app.addr = Some("127.0.0.1:7777".parse().unwrap());
        (store, app)
    }

    /// Draws the header of `app` `width` columns wide and returns its text
    /// and whether the name cells are bold.
    fn draw(app: &App, width: u16) -> (String, bool) {
        let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(line(app, width).line), f.area()))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text: String = (0..width).map(|x| buffer[(x, 0)].symbol()).collect();
        let at = text.find("Agent").unwrap();
        let bold = buffer[(u16::try_from(at).unwrap(), 0)]
            .modifier
            .contains(Modifier::BOLD);
        (text, bold)
    }

    /// Case: at 120 columns the header has the bold name, the channel and
    /// every count with the address. Fixture: `app` without urgent mail.
    #[test]
    fn wide_header_should_show_everything() {
        let (_store, app) = app(false);
        let (text, bold) = draw(&app, 120);
        assert!(bold, "{text}");
        for part in [
            "Agent Mailroom",
            "# agent-mailroom",
            "● 2 online",
            "1 for you",
            "1 unread",
            "127.0.0.1:7777",
        ] {
            assert!(text.contains(part), "{part}\n{text}");
        }
        assert!(!text.contains("urgent"), "{text}");
    }

    /// Case: at 90 columns the address goes first, then at 64 `unread` goes
    /// too, and the rest stay in full. Fixture: `app` without urgent mail.
    #[test]
    fn header_should_drop_the_address_then_unread() {
        let (_store, app) = app(false);
        let (text, _) = draw(&app, 90);
        assert!(!text.contains("127.0.0.1"), "{text}");
        assert!(text.contains("1 unread"), "{text}");
        let (text, _) = draw(&app, 64);
        assert!(!text.contains("unread"), "{text}");
        assert!(text.contains("● 2 online"), "{text}");
    }

    /// Case: at 60 columns the counts shorten and the name stays. Fixture:
    /// `app` without urgent mail.
    #[test]
    fn narrow_header_should_shorten_the_counts() {
        let (_store, app) = app(false);
        let (text, _) = draw(&app, 50);
        assert!(text.contains("Agent Mailroom"), "{text}");
        assert!(text.contains("● 2 ") && !text.contains("online"), "{text}");
    }

    /// Case: urgent mail for the human leads the right side in full at 120
    /// columns. Fixture: `app` with the message to the human urgent.
    #[test]
    fn urgent_mail_should_lead_the_right_side() {
        let (_store, app) = app(true);
        let (text, _) = draw(&app, 120);
        let urgent = text.find("! 1 urgent").unwrap_or_else(|| panic!("{text}"));
        assert!(urgent < text.find("online").unwrap(), "{text}");
    }

    /// Case: the inbox columns cover the drawn inbox count. Fixture: `app`
    /// at 120 columns.
    #[test]
    fn inbox_columns_should_cover_the_count() {
        let (_store, app) = app(false);
        let (start, width) = line(&app, 120).inbox.unwrap();
        let (text, _) = draw(&app, 120);
        let cells: String = text
            .chars()
            .skip(usize::from(start))
            .take(usize::from(width))
            .collect();
        assert_eq!(cells, "1 for you");
    }
}
