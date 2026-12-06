//! Every style and symbol the TUI draws with, named by purpose. `view`,
//! `header` and `markdown` take their styles from a `Theme` instead of
//! building colours inline, and `layout` measures the glyphs it returns, so
//! the plain fallback changes widths in one place. `App` holds the theme:
//! `tui::run` builds it from the environment with `Theme::from_env`, and
//! tests use `Theme::plain` so their expected text has no emoji.
//!
//! Emoji (`Theme::glyph`) appear only where nothing follows them on the
//! screen row: the header, toasts, the status row and the terminal title.
//! Some terminals, VS Code's among them, draw an emoji wider or narrower
//! than its two cells and draw the rest of the row from there, off the grid,
//! so an emoji inside a pane would shift every pane to its right. Inside the
//! panes the TUI draws `Theme::mark`, the one-column stand-in, and uses
//! colour where the emoji carried meaning (`Theme::presence`).
//!
//! The emoji in `Glyph` all have default emoji presentation, so none needs a
//! variation selector and each is two columns wide. They all sit at U+1F000
//! or above: older symbols such as ⚪ (U+26AA) are wide in Unicode's tables
//! but many terminals draw them one column wide. Terminals and fonts that
//! still draw emoji at the wrong width can set `AGENT_MAILROOM_PLAIN=1` for
//! text stand-ins everywhere. `NO_COLOR` turns off colour and keeps bold,
//! dim and reverse.

use ratatui::style::{Color, Modifier, Style};

use crate::store::HUMAN;

/// A symbol the TUI draws, which `Theme::glyph` turns into an emoji or its
/// plain stand-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    /// The app mark at the start of the header.
    Mailroom,
    /// Mail to the human that the human has not opened.
    Inbox,
    /// No mail waiting for the human.
    InboxEmpty,
    /// A toast for new mail to the human.
    NewMail,
    /// Urgent mail.
    Urgent,
    /// A message whose sender expects no reply.
    NoReply,
    /// An agent joined the channel.
    Joined,
    /// An agent seen within the last 2 minutes.
    Active,
    /// An agent seen within the last 30 minutes.
    Idle,
    /// An agent seen longer ago.
    Away,
}

impl Glyph {
    /// Every glyph, for tests that check each one.
    #[cfg(test)]
    pub const ALL: [Glyph; 10] = [
        Glyph::Mailroom,
        Glyph::Inbox,
        Glyph::InboxEmpty,
        Glyph::NewMail,
        Glyph::Urgent,
        Glyph::NoReply,
        Glyph::Joined,
        Glyph::Active,
        Glyph::Idle,
        Glyph::Away,
    ];

    /// The emoji, two columns wide.
    fn emoji(self) -> &'static str {
        match self {
            Glyph::Mailroom => "📮",
            Glyph::Inbox => "📬",
            Glyph::InboxEmpty => "📭",
            Glyph::NewMail => "📨",
            Glyph::Urgent => "🚨",
            Glyph::NoReply => "🔕",
            Glyph::Joined => "👋",
            Glyph::Active => "🟢",
            Glyph::Idle => "🟡",
            Glyph::Away => "💤",
        }
    }

    /// The plain stand-in, one column wide. The app mark has none: the
    /// header then starts with the name. The presence stand-ins differ in
    /// shape as well as colour, so they still read without colour.
    fn plain(self) -> &'static str {
        match self {
            Glyph::Mailroom => "",
            Glyph::Inbox => "@",
            Glyph::InboxEmpty => "-",
            Glyph::NewMail => ">",
            Glyph::Urgent => "!",
            Glyph::NoReply => "∅",
            Glyph::Joined => "+",
            Glyph::Active => "●",
            Glyph::Idle => "◐",
            Glyph::Away => "○",
        }
    }
}

/// The colours an agent name can take. Red is left out because it means
/// urgent.
const AGENT_COLOURS: [Color; 6] = [
    Color::Green,
    Color::Yellow,
    Color::Blue,
    Color::Magenta,
    Color::Cyan,
    Color::White,
];

/// The look of the TUI: whether glyphs are emoji or text, and whether styles
/// carry colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// Draw text stand-ins instead of emoji.
    pub plain: bool,
    /// Draw colours. Without them, styles keep only bold, dim, italic and
    /// reverse.
    pub color: bool,
}

impl Default for Theme {
    /// The plain theme, as `Theme::plain` gives it.
    fn default() -> Theme {
        Theme::plain()
    }
}

impl Theme {
    /// The theme the environment asks for: plain when `AGENT_MAILROOM_PLAIN`
    /// is set to anything but empty or `0`, and without colour when
    /// `NO_COLOR` is set to anything but empty, as no-color.org defines it.
    pub fn from_env() -> Theme {
        Theme::from_vars(
            std::env::var("AGENT_MAILROOM_PLAIN").ok().as_deref(),
            std::env::var("NO_COLOR").ok().as_deref(),
        )
    }

    /// `from_env` on given values of `AGENT_MAILROOM_PLAIN` and `NO_COLOR`.
    fn from_vars(plain: Option<&str>, no_color: Option<&str>) -> Theme {
        Theme {
            plain: plain.is_some_and(|v| !v.is_empty() && v != "0"),
            color: no_color.is_none_or(str::is_empty),
        }
    }

    /// Text stand-ins with colour on. The default for `App::load`, so tests
    /// compare text without depending on emoji widths.
    pub fn plain() -> Theme {
        Theme {
            plain: true,
            color: true,
        }
    }

    /// Emoji with colour on.
    #[cfg(test)]
    pub fn emoji() -> Theme {
        Theme {
            plain: false,
            color: true,
        }
    }

    /// `glyph` as this theme draws it.
    pub fn glyph(&self, glyph: Glyph) -> &'static str {
        if self.plain {
            glyph.plain()
        } else {
            glyph.emoji()
        }
    }

    /// The one-column form of `glyph` in either theme, for marks inside the
    /// panes, where a two-column emoji could shift the rest of the row.
    pub fn mark(&self, glyph: Glyph) -> &'static str {
        glyph.plain()
    }

    /// The colour of a presence mark: green for `Active`, yellow for `Idle`
    /// and dim for anything else.
    pub fn presence(&self, glyph: Glyph) -> Style {
        match glyph {
            Glyph::Active => self.paint(Style::new().fg(Color::Green)),
            Glyph::Idle => self.paint(Style::new().fg(Color::Yellow)),
            _ => self.muted(),
        }
    }

    /// `style` with its colours removed when colour is off.
    fn paint(&self, style: Style) -> Style {
        if self.color {
            style
        } else {
            Style {
                fg: None,
                bg: None,
                underline_color: None,
                ..style
            }
        }
    }

    /// The app name in the header and headings in Markdown.
    pub fn title(&self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    /// Secondary text: separators, times, counts, day rules.
    pub fn muted(&self) -> Style {
        Style::new().add_modifier(Modifier::DIM)
    }

    /// Urgent marks, the urgent header item and urgent toast borders.
    pub fn urgent(&self) -> Style {
        self.paint(Style::new().fg(Color::Red))
    }

    /// A message row with unread recipients.
    pub fn unread(&self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    /// The border of a pane without focus.
    pub fn border(&self) -> Style {
        Style::new()
    }

    /// The border of the focused pane and the focused compose field.
    pub fn border_focus(&self) -> Style {
        self.paint(Style::new().fg(Color::Cyan))
    }

    /// The selected row of a list.
    pub fn selected(&self) -> Style {
        Style::new().add_modifier(Modifier::REVERSED)
    }

    /// Inline code in a message body.
    pub fn code(&self) -> Style {
        self.paint(Style::new().fg(Color::Cyan))
    }

    /// The lines of a fenced code block.
    pub fn code_block(&self) -> Style {
        self.paint(Style::new().bg(Color::Indexed(236)))
    }

    /// The bar before a quoted line and its text.
    pub fn quote(&self) -> Style {
        Style::new().add_modifier(Modifier::DIM)
    }

    /// The style for agent `name`: one of `AGENT_COLOURS`, picked by an
    /// FNV-1a hash of the full name so it stays the same across restarts and
    /// builds. `human` is bold in the default colour.
    pub fn agent(&self, name: &str) -> Style {
        if name == HUMAN {
            return Style::new().add_modifier(Modifier::BOLD);
        }
        let hash = name.bytes().fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
        let idx = usize::try_from(hash).unwrap_or(0) % AGENT_COLOURS.len();
        self.paint(Style::new().fg(AGENT_COLOURS[idx]))
    }
}

/// Tests for glyph choice, agent colours and the colour switch.
#[cfg(test)]
mod tests {
    use ratatui::style::{Color, Modifier};
    use ratatui::text::Span;

    use super::{Glyph, Theme};

    /// Case: the same name gets the same colour every time, no name gets red,
    /// and `human` gets no colour. Fixture: a set of generated-looking names.
    #[test]
    fn agent_colour_should_be_stable_and_never_red() {
        let theme = Theme::emoji();
        let names = ["deft-jasper--coordinator", "calm-otter--backend", "a--b"];
        for name in names {
            assert_eq!(theme.agent(name), theme.agent(name));
            assert_ne!(theme.agent(name).fg, Some(Color::Red), "{name}");
            assert!(theme.agent(name).fg.is_some(), "{name}");
        }
        assert_eq!(theme.agent("human").fg, None);
    }

    /// Case: the plain theme draws every glyph as at most one column of
    /// non-emoji text, and the emoji theme as two columns. Fixture: every
    /// glyph.
    #[test]
    fn plain_theme_should_replace_every_emoji() {
        for glyph in Glyph::ALL {
            let plain = Theme::plain().glyph(glyph);
            let emoji = Theme::emoji().glyph(glyph);
            assert!(Span::raw(plain).width() <= 1, "{glyph:?}");
            assert_eq!(Span::raw(emoji).width(), 2, "{glyph:?}");
            assert_ne!(plain, emoji, "{glyph:?}");
        }
    }

    /// Case: every emoji is at U+1F000 or above, where terminals agree it is
    /// two columns wide. Fixture: every glyph in the emoji theme.
    #[test]
    fn emoji_should_all_be_outside_the_older_symbol_blocks() {
        for glyph in Glyph::ALL {
            let emoji = Theme::emoji().glyph(glyph);
            let first = emoji.chars().next().unwrap();
            assert!(u32::from(first) >= 0x1F000, "{glyph:?} {emoji}");
            assert_eq!(emoji.chars().count(), 1, "{glyph:?} {emoji}");
        }
    }

    /// Case: with colour off, a coloured style loses its colour and keeps its
    /// modifiers. Fixture: `NO_COLOR=1` read by `from_vars`.
    #[test]
    fn no_color_should_drop_foreground_and_background() {
        let theme = Theme::from_vars(None, Some("1"));
        assert!(!theme.color);
        assert_eq!(theme.urgent().fg, None);
        assert_eq!(theme.code_block().bg, None);
        assert_eq!(theme.agent("a--b").fg, None);
        assert!(theme.title().add_modifier.contains(Modifier::BOLD));
    }

    /// Case: `AGENT_MAILROOM_PLAIN` turns plain on for `1` and off for empty,
    /// `0` or unset, and an empty `NO_COLOR` keeps colour. Fixture:
    /// `from_vars` on those values.
    #[test]
    fn from_vars_should_read_the_switches() {
        assert!(Theme::from_vars(Some("1"), None).plain);
        assert!(!Theme::from_vars(Some("0"), None).plain);
        assert!(!Theme::from_vars(Some(""), None).plain);
        assert!(!Theme::from_vars(None, None).plain);
        assert!(Theme::from_vars(None, Some("")).color);
    }
}
