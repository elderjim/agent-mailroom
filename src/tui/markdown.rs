//! The Markdown subset the reader renders in message bodies. Agents write
//! Markdown, and raw `**bold**`, backticks and bullets are hard to read in a
//! terminal. `render` turns a body into lines already wrapped to the reader's
//! width, so the number of lines is exactly the number of rows the body takes;
//! `App::sync_offsets` clamps the body scroll with it and `view` draws the
//! same lines.
//!
//! Supported: `**bold**`, `*italic*`, inline code, fenced and indented code
//! blocks, `-` and `*` bullets, numbered lists, `#` headings and `>` quotes.
//! Anything else (links, images, HTML, tables, rules) shows as written. A
//! single line break starts a new line, as agents and chat clients expect,
//! instead of joining the lines as CommonMark does. Styles come from `Theme`.

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::text;
use super::theme::Theme;

/// The marker of a bullet item.
const BULLET: &str = "• ";

/// The bar in front of each quoted line.
const QUOTE_BAR: &str = "│ ";

/// The lines `body` takes in a reader `width` columns wide. Each line is at
/// most `width` columns. An empty body gives no lines.
pub fn render(body: &str, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let mut renderer = Renderer::new(body, usize::from(width.max(1)), theme);
    renderer.run();
    renderer.out
}

/// A block container that adds a prefix to each line inside it.
#[derive(Debug, Clone)]
enum Container {
    /// A `>` quote: every line starts with `QUOTE_BAR`.
    Quote,
    /// A list item: its first line starts with `marker`, later lines with as
    /// many spaces. `used` is set once the first line is out.
    Item {
        /// `• ` or the item number and `. `.
        marker: String,
        /// Whether the line with the marker has been emitted.
        used: bool,
    },
}

/// The state of one `render` call: the lines so far, the spans of the line
/// being built and the open containers and inline styles.
struct Renderer<'a> {
    /// The Markdown source, for parts shown as written.
    source: &'a str,
    /// The reader width in columns.
    width: usize,
    /// The styles to draw with.
    theme: &'a Theme,
    /// The finished lines.
    out: Vec<Line<'static>>,
    /// The spans of the logical line being built, not yet wrapped.
    current: Vec<Span<'static>>,
    /// Open quotes and list items, outermost first.
    containers: Vec<Container>,
    /// For each open list, the next item number, or `None` for bullets.
    lists: Vec<Option<u64>>,
    /// Open `**` spans.
    strong: usize,
    /// Open `*` spans.
    emphasis: usize,
    /// Inside a heading.
    heading: bool,
    /// Inside a code block.
    code_block: bool,
    /// How many events to skip: inside a link or image shown as written.
    skip: usize,
}

impl<'a> Renderer<'a> {
    /// A renderer for `source` at `width` columns.
    fn new(source: &'a str, width: usize, theme: &'a Theme) -> Renderer<'a> {
        Renderer {
            source,
            width,
            theme,
            out: Vec::new(),
            current: Vec::new(),
            containers: Vec::new(),
            lists: Vec::new(),
            strong: 0,
            emphasis: 0,
            heading: false,
            code_block: false,
            skip: 0,
        }
    }

    /// Feeds every parser event through `event`, then flushes the last line.
    fn run(&mut self) {
        let parser = Parser::new_ext(self.source, Options::empty()).into_offset_iter();
        for (event, range) in parser {
            self.event(event, &self.source[range]);
        }
        self.flush();
    }

    /// Applies one event. `raw` is the source text the event covers.
    fn event(&mut self, event: Event<'_>, raw: &str) {
        if self.skip > 0 {
            match event {
                Event::Start(Tag::Link { .. } | Tag::Image { .. }) => self.skip += 1,
                Event::End(TagEnd::Link | TagEnd::Image) => self.skip -= 1,
                _ => {}
            }
            return;
        }
        match event {
            Event::Start(tag) => self.start(tag, raw),
            Event::End(tag) => self.end(tag),
            Event::Text(text) if self.code_block => self.code_text(&text),
            Event::Text(text) => self.push(&text, self.inline_style()),
            Event::Code(text) => self.push(&text, self.theme.code()),
            Event::Html(text) | Event::InlineHtml(text) => self.text_lines(&text),
            Event::SoftBreak | Event::HardBreak => self.flush(),
            Event::Rule => {
                self.block_gap();
                self.push(raw.trim(), Style::new());
                self.flush();
            }
            _ => self.push(raw, Style::new()),
        }
    }

    /// Opens a block or inline tag.
    fn start(&mut self, tag: Tag<'_>, raw: &str) {
        match tag {
            Tag::Paragraph | Tag::HtmlBlock => self.block_gap(),
            Tag::Heading { .. } => {
                self.block_gap();
                self.heading = true;
            }
            Tag::BlockQuote(_) => {
                self.block_gap();
                self.containers.push(Container::Quote);
            }
            Tag::CodeBlock(_) => {
                self.block_gap();
                self.code_block = true;
            }
            Tag::List(start) => {
                self.block_gap();
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let marker = format!("{n}. ");
                        *n += 1;
                        marker
                    }
                    _ => BULLET.to_string(),
                };
                self.containers.push(Container::Item {
                    marker,
                    used: false,
                });
            }
            Tag::Strong => self.strong += 1,
            Tag::Emphasis => self.emphasis += 1,
            Tag::Link { .. } | Tag::Image { .. } => {
                self.push(raw, self.inline_style());
                self.skip = 1;
            }
            _ => {}
        }
    }

    /// Closes a block or inline tag.
    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => self.flush(),
            TagEnd::Heading(_) => {
                self.flush();
                self.heading = false;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.containers.pop();
            }
            TagEnd::CodeBlock => {
                self.flush();
                self.code_block = false;
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
            }
            TagEnd::Item => {
                self.flush();
                self.containers.pop();
            }
            TagEnd::Strong => self.strong = self.strong.saturating_sub(1),
            TagEnd::Emphasis => self.emphasis = self.emphasis.saturating_sub(1),
            _ => {}
        }
    }

    /// The style for body text at this point: bold inside `**` or a heading,
    /// italic inside `*`.
    fn inline_style(&self) -> Style {
        let mut style = Style::new();
        if self.strong > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.emphasis > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.heading {
            style = style.patch(self.theme.title());
        }
        style
    }

    /// Adds `text` in `style` to the current line.
    fn push(&mut self, text: &str, style: Style) {
        if !text.is_empty() {
            self.current.push(Span::styled(text.to_string(), style));
        }
    }

    /// Adds `text` as written, starting a new line at each line break.
    fn text_lines(&mut self, text: &str) {
        let mut lines = text.split('\n').peekable();
        while let Some(line) = lines.next() {
            self.push(line, Style::new());
            if lines.peek().is_some() {
                self.flush();
            }
        }
    }

    /// Adds the text of a code block: one line per source line, each cut
    /// into rows of the full width and padded so the background makes a box.
    fn code_text(&mut self, text: &str) {
        let style = self.theme.code_block();
        for line in text.strip_suffix('\n').unwrap_or(text).split('\n') {
            let (first, rest) = self.prefixes();
            let avail = self.width.saturating_sub(width_of(&first)).max(1);
            let mut prefix = first;
            let mut row = String::new();
            let mut used = 0;
            let mut emit = |row: &mut String, used: &mut usize, prefix: &mut Vec<Span<'static>>| {
                let mut spans = std::mem::replace(prefix, rest.clone());
                let pad = " ".repeat(avail.saturating_sub(*used));
                spans.push(Span::styled(format!("{row}{pad}"), style));
                self.out.push(Line::from(spans));
                row.clear();
                *used = 0;
            };
            for c in line.chars() {
                let w = text::width(c.encode_utf8(&mut [0; 4]));
                if used + w > avail && used > 0 {
                    emit(&mut row, &mut used, &mut prefix);
                }
                row.push(c);
                used += w;
            }
            emit(&mut row, &mut used, &mut prefix);
            self.mark_used();
        }
    }

    /// Starts a block: a blank line before it when something precedes it,
    /// except inside a list item, where blocks follow each other directly.
    fn block_gap(&mut self) {
        self.flush();
        let in_item = self
            .containers
            .iter()
            .any(|c| matches!(c, Container::Item { .. }));
        let last_blank = self.out.last().is_none_or(|l| l.width() == 0 || is_bars(l));
        if !in_item && !last_blank {
            let (first, _) = self.prefixes();
            self.out.push(Line::from(first));
        }
    }

    /// The prefixes for the next line and for the lines it wraps onto, from
    /// the open containers.
    fn prefixes(&self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let mut first = Vec::new();
        let mut rest = Vec::new();
        let innermost_item = self
            .containers
            .iter()
            .rposition(|c| matches!(c, Container::Item { .. }));
        for (i, container) in self.containers.iter().enumerate() {
            match container {
                Container::Quote => {
                    first.push(Span::styled(QUOTE_BAR, self.theme.quote()));
                    rest.push(Span::styled(QUOTE_BAR, self.theme.quote()));
                }
                Container::Item { marker, used } => {
                    let blank = " ".repeat(text::width(marker));
                    if Some(i) == innermost_item && !used {
                        first.push(Span::raw(marker.clone()));
                    } else {
                        first.push(Span::raw(blank.clone()));
                    }
                    rest.push(Span::raw(blank));
                }
            }
        }
        (first, rest)
    }

    /// Marks the innermost list item's marker as drawn.
    fn mark_used(&mut self) {
        if let Some(Container::Item { used, .. }) = self
            .containers
            .iter_mut()
            .rev()
            .find(|c| matches!(c, Container::Item { .. }))
        {
            *used = true;
        }
    }

    /// Wraps the current line to the width and moves it to `out`. Does
    /// nothing when the line is empty.
    fn flush(&mut self) {
        if self.current.is_empty() {
            return;
        }
        let spans = std::mem::take(&mut self.current);
        let (first, rest) = self.prefixes();
        self.out.extend(wrap(spans, self.width, first, rest));
        self.mark_used();
    }
}

/// Whether `line` holds only quote bars, which count as a blank line.
fn is_bars(line: &Line<'_>) -> bool {
    line.spans
        .iter()
        .all(|s| s.content.trim().is_empty() || s.content == QUOTE_BAR)
}

/// The width of a list of spans.
fn width_of(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// Word-wraps `spans` to `width` columns. The first row starts with `first`
/// and later rows with `rest`. Words move whole to the next row; a word wider
/// than a row is cut across rows. Spaces at a row break are dropped.
fn wrap(
    spans: Vec<Span<'static>>,
    width: usize,
    first: Vec<Span<'static>>,
    rest: Vec<Span<'static>>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut row = first;
    let mut avail = width.saturating_sub(width_of(&row)).max(1);
    let mut used = 0;
    let mut space: Vec<Span<'static>> = Vec::new();
    for span in spans {
        for (piece, is_space) in pieces(&span.content) {
            if is_space {
                if used > 0 {
                    space.push(Span::styled(piece.to_string(), span.style));
                }
                continue;
            }
            let w = text::width(piece);
            let gap = width_of(&space);
            if used > 0 && used + gap + w > avail {
                lines.push(Line::from(std::mem::replace(&mut row, rest.clone())));
                avail = width.saturating_sub(width_of(&row)).max(1);
                used = 0;
                space.clear();
            }
            row.append(&mut space);
            used += gap;
            if w <= avail - used.min(avail) {
                row.push(Span::styled(piece.to_string(), span.style));
                used += w;
                continue;
            }
            // A word wider than the row is cut across rows.
            let mut chunk = String::new();
            for c in piece.chars() {
                let cw = text::width(c.encode_utf8(&mut [0; 4]));
                if used + cw > avail && used > 0 {
                    row.push(Span::styled(std::mem::take(&mut chunk), span.style));
                    lines.push(Line::from(std::mem::replace(&mut row, rest.clone())));
                    avail = width.saturating_sub(width_of(&row)).max(1);
                    used = 0;
                }
                chunk.push(c);
                used += cw;
            }
            row.push(Span::styled(chunk, span.style));
        }
    }
    lines.push(Line::from(row));
    lines
}

/// `text` split into runs of whitespace and runs of other characters, each
/// with whether it is whitespace.
fn pieces(text: &str) -> Vec<(&str, bool)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut kind = None;
    for (i, c) in text.char_indices() {
        let space = c.is_whitespace();
        if kind.is_some_and(|k| k != space) {
            out.push((&text[start..i], !space));
            start = i;
        }
        kind = Some(space);
    }
    if let Some(space) = kind {
        out.push((&text[start..], space));
    }
    out
}

/// Tests for the Markdown subset, comparing the text and styles of rendered
/// lines.
#[cfg(test)]
mod tests {
    use ratatui::style::Modifier;
    use ratatui::text::Line;

    use super::render;
    use crate::tui::theme::Theme;

    /// `body` rendered 40 columns wide with the plain theme.
    fn lines(body: &str) -> Vec<Line<'static>> {
        render(body, 40, &Theme::plain())
    }

    /// The text of each line, trailing spaces removed.
    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.to_string().trim_end().to_string())
            .collect()
    }

    /// The span of `lines` whose text is `content`.
    fn span<'a>(lines: &'a [Line<'static>], content: &str) -> &'a ratatui::text::Span<'static> {
        lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content == content)
            .unwrap_or_else(|| panic!("no span {content:?} in {:?}", text(lines)))
    }

    /// Case: `**bold**` and `*italic*` lose their markers and gain bold and
    /// italic. Fixture: one sentence with both.
    #[test]
    fn bold_and_italic_should_drop_markers_and_style_the_text() {
        let out = lines("a **strong** and *soft* word");
        assert_eq!(text(&out), ["a strong and soft word"]);
        assert!(
            span(&out, "strong")
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            span(&out, "soft")
                .style
                .add_modifier
                .contains(Modifier::ITALIC)
        );
    }

    /// Case: inline code drops its backticks and takes the code style.
    /// Fixture: a sentence with `src/tui/`.
    #[test]
    fn inline_code_should_use_the_code_style() {
        let out = lines("edit `src/tui/` now");
        assert_eq!(text(&out), ["edit src/tui/ now"]);
        assert_eq!(span(&out, "src/tui/").style, Theme::plain().code());
    }

    /// Case: a fenced block keeps its lines and indentation, drops the
    /// fences, and stands apart from the paragraph before it. Fixture: a
    /// paragraph and a two-line block.
    #[test]
    fn fenced_code_should_keep_its_lines() {
        let out = lines("run this:\n\n```\nfn main() {\n    go();\n```");
        assert_eq!(text(&out), ["run this:", "", "fn main() {", "    go();"]);
    }

    /// Case: `-` and `*` bullets become `•`, and a wrapped item continues
    /// under its text. Fixture: a `-` list of two items, one longer than 40
    /// columns, and a one-item `*` list.
    #[test]
    fn bullets_should_become_dots_with_a_hanging_indent() {
        let out = lines("- short\n- a much longer item that has to wrap onto a second row");
        assert_eq!(
            text(&out),
            [
                "• short",
                "• a much longer item that has to wrap",
                "  onto a second row",
            ]
        );
        assert_eq!(text(&lines("* star")), ["• star"]);
    }

    /// Case: numbered items keep their numbers from the list's start.
    /// Fixture: a list starting at 3.
    #[test]
    fn numbered_lists_should_keep_their_numbers() {
        assert_eq!(text(&lines("3. three\n4. four")), ["3. three", "4. four"]);
    }

    /// Case: a heading drops its `#` and is bold. Fixture: `## Plan`.
    #[test]
    fn headings_should_be_bold_without_hashes() {
        let out = lines("## Plan\n\nbody");
        assert_eq!(text(&out), ["Plan", "", "body"]);
        assert!(
            span(&out, "Plan")
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    /// Case: a quote line starts with the bar. Fixture: `> quoted`.
    #[test]
    fn quotes_should_start_with_a_bar() {
        assert_eq!(text(&lines("> quoted")), ["│ quoted"]);
    }

    /// Case: a single line break starts a new line instead of joining the
    /// lines. Fixture: three lines with single breaks.
    #[test]
    fn single_line_breaks_should_be_kept() {
        assert_eq!(text(&lines("one\ntwo\nthree")), ["one", "two", "three"]);
    }

    /// Case: a long paragraph wraps at word boundaries and no line is wider
    /// than the reader, including a word longer than a row. Fixture: words
    /// and a 50-character word at 40 columns.
    #[test]
    fn long_text_should_wrap_within_the_width() {
        let long = "x".repeat(50);
        let out = lines(&format!(
            "some words that go past the edge of the reader {long}"
        ));
        assert!(out.len() >= 3, "{:?}", text(&out));
        assert!(out.iter().all(|l| l.width() <= 40), "{:?}", text(&out));
    }

    /// Case: links, HTML and tables show as written. Fixture: a link, an
    /// inline tag and a two-row table.
    #[test]
    fn unsupported_syntax_should_pass_through() {
        assert_eq!(
            text(&lines("see [docs](https://x.y) and <b>this</b>")),
            ["see [docs](https://x.y) and <b>this</b>"]
        );
        assert_eq!(
            text(&lines("| a | b |\n|---|---|")),
            ["| a | b |", "|---|---|"]
        );
    }

    /// Case: an empty body has no lines. Fixture: an empty string.
    #[test]
    fn empty_body_should_have_no_lines() {
        assert!(lines("").is_empty());
    }
}
