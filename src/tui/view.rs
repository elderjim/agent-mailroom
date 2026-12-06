//! Draws the `App`: the header, the sidebar with channels and agents, the
//! message list, the reader, a status row and the keymap bar, then toasts and
//! the overlays for help, the filter prompt and the compose form. Every
//! rectangle comes from `layout::Areas`, never from a calculation here,
//! because mouse hit-testing reads the same rectangles. A pane the layout
//! hides has an empty rectangle and draws nothing. Styles and glyphs come
//! from `App::theme`.
//!
//! This module only reads the `App`; `tui::run` calls `draw` once per frame
//! with the `Areas` it computed for that frame. `header` builds the header
//! row and `markdown` the reader's body lines.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};

use super::app::{App, Compose, ComposeField, ListRow, Pane};
use super::header;
use super::keymap::{self, Entry};
use super::layout::{Areas, ComposeAreas, Framed, HelpAreas, SEPARATOR};
use super::markdown;
use super::text::{self, Presence, ago, day_label, fit, local_time, prefix, sent_time, strip_re};
use super::theme::{Glyph, Theme};
use crate::store::{ALL, ChannelMessage, HUMAN, Importance, MessageDetail};

/// The columns before the subject on a message's second row.
const SUBJECT_INDENT: usize = 8;

/// The columns kept free at the right of a message's first row for its
/// marker and a column of margin on each side.
const MARKER_COLUMNS: usize = 3;

/// The width of the labels in the reader's header card.
const CARD_LABEL: usize = 6;

/// Draws one frame of `app` into the rectangles in `areas`.
///
/// The panes come first. The sidebar is drawn after the list so that, shown
/// over it in the compact and narrow layouts, it covers the list. Toasts and
/// the overlays come last, in the order filter prompt, compose form, help.
/// `Areas` has a rectangle for an overlay only while it is open, so that is
/// what decides whether it is drawn.
pub fn draw(frame: &mut Frame, app: &App, areas: &Areas) {
    if let Some(row) = areas.header {
        frame.render_widget(Paragraph::new(header::line(app, row.width).line), row);
    }
    draw_messages(frame, app, areas.messages);
    draw_reader(frame, app, areas);
    if areas.sidebar_overlay {
        frame.render_widget(Clear, areas.channels.outer.union(areas.agents.outer));
    }
    draw_channels(frame, app, areas.channels);
    draw_agents(frame, app, areas.agents);
    if let (Some(status), Some(area)) = (&app.status, areas.status) {
        frame.render_widget(Paragraph::new(status.as_str()), area);
    }
    draw_keymap(frame, areas);
    draw_toasts(frame, app, &areas.toasts);

    if let (Some(input), Some(area)) = (&app.filter_input, areas.filter) {
        frame.render_widget(Clear, area.outer);
        frame.render_widget(
            Paragraph::new(input.as_str()).block(Block::bordered().title("Filter")),
            area.outer,
        );
    }
    if let (Some(compose), Some(area)) = (&app.compose, areas.compose) {
        draw_compose(frame, &app.theme, compose, area);
    }
    if let Some(area) = areas.help {
        draw_help(frame, area);
    }
}

/// A pane's block: rounded border, `title`, and the focus colour when
/// `active`.
fn pane_block(theme: &Theme, title: String, active: bool) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .title(title)
        .border_style(if active {
            theme.border_focus()
        } else {
            theme.border()
        })
}

/// `line` with `style` laid over every span, keeping their own styles where
/// `style` sets nothing.
fn patch(line: Line<'static>, style: Style) -> Line<'static> {
    Line::from(
        line.spans
            .into_iter()
            .map(|s| {
                let patched = s.style.patch(style);
                s.style(patched)
            })
            .collect::<Vec<_>>(),
    )
}

/// `left` padded with spaces to `width` columns, then `right`.
fn spread(mut left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let used: usize = left.iter().chain(&right).map(Span::width).sum();
    left.push(Span::raw(" ".repeat(width.saturating_sub(used))));
    left.extend(right);
    Line::from(left)
}

/// A list offset as the `u16` `Paragraph::scroll` takes.
fn offset(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

/// The channels box: `# name` and the unread count right-aligned, the
/// selected channel highlighted.
fn draw_channels(frame: &mut Frame, app: &App, area: Framed) {
    if area.outer.is_empty() {
        return;
    }
    let theme = &app.theme;
    let width = usize::from(area.inner.width);
    let lines: Vec<Line> = app
        .channels
        .iter()
        .enumerate()
        .map(|(n, c)| {
            let count = if c.unread > 0 {
                c.unread.to_string()
            } else {
                String::new()
            };
            let name = fit(
                &format!("# {}", c.name),
                width.saturating_sub(count.len() + 1),
            );
            let line = spread(
                vec![Span::raw(name)],
                vec![Span::styled(count, theme.muted())],
                width,
            );
            if n == app.channel_idx {
                patch(line, theme.selected())
            } else {
                line
            }
        })
        .collect();
    let block = pane_block(theme, " Channels ".into(), app.pane == Pane::Channels);
    frame.render_widget(block, area.outer);
    frame.render_widget(
        Paragraph::new(lines).scroll((offset(app.channel_offset), 0)),
        area.inner,
    );
}

/// The agents box: for each agent, its presence mark (a coloured dot) and
/// role in its colour, then its prefix and `watching` while it has an events
/// stream open or else how long ago it was seen, then its task when
/// it has one, with a blank line between agents. `App::agent_lines` counts
/// the same lines. The selected agent is highlighted while the box has focus.
fn draw_agents(frame: &mut Frame, app: &App, area: Framed) {
    if area.outer.is_empty() {
        return;
    }
    let theme = &app.theme;
    let width = usize::from(area.inner.width);
    let mut lines: Vec<Line> = Vec::new();
    for (n, agent) in app.agents.iter().enumerate() {
        let glyph = match app.presence(agent) {
            Presence::Active => Glyph::Active,
            Presence::Idle => Glyph::Idle,
            Presence::Away => Glyph::Away,
        };
        let mut rows = vec![Line::from(vec![
            Span::styled(theme.mark(glyph), theme.presence(glyph)),
            Span::raw(" "),
            Span::styled(
                fit(&agent.role, width.saturating_sub(3)),
                theme.agent(&agent.name).add_modifier(Modifier::BOLD),
            ),
        ])];
        let seen = if app.is_watching(agent) {
            "watching".to_string()
        } else {
            ago(&agent.last_seen_at, app.now.wall, false)
        };
        // The status (`watching` or the time) stays whole; a long prefix is
        // cut to make room for it.
        let room = width.saturating_sub(3 + 3 + text::width(&seen));
        rows.push(Line::styled(
            fit(
                &format!("   {} · {seen}", fit(prefix(&agent.name), room)),
                width,
            ),
            theme.muted(),
        ));
        if let Some(task) = &agent.task {
            rows.push(Line::styled(
                fit(&format!("   task: {task}"), width),
                theme.muted(),
            ));
        }
        if app.pane == Pane::Agents && n == app.agent_idx {
            rows = rows
                .into_iter()
                .map(|l| patch(spread(l.spans, Vec::new(), width), theme.selected()))
                .collect();
        }
        lines.extend(rows);
        if n + 1 < app.agents.len() {
            lines.push(Line::default());
        }
    }
    if app.agents.is_empty() {
        lines.push(Line::styled("no agents yet", theme.muted()));
    }
    let title = format!(" Agents · {} ", app.agents.len());
    frame.render_widget(
        pane_block(theme, title, app.pane == Pane::Agents),
        area.outer,
    );
    frame.render_widget(
        Paragraph::new(lines).scroll((offset(app.agent_offset), 0)),
        area.inner,
    );
}

/// The message list: `App::rows` in order, a dim rule for each day and two
/// rows for each message (see `message_lines`), scrolled by
/// `App::message_offset`. The title has the count and the filters applied.
fn draw_messages(frame: &mut Frame, app: &App, area: Framed) {
    if area.outer.is_empty() {
        return;
    }
    let theme = &app.theme;
    let width = usize::from(area.inner.width);
    let today = text::today(app.now.wall);
    let mut lines: Vec<Line> = Vec::new();
    for row in &app.rows {
        match *row {
            ListRow::Day(date) => {
                let label = format!("── {} ", day_label(date, today));
                let rule = "─".repeat(width.saturating_sub(text::width(&label)));
                lines.push(Line::styled(
                    fit(&format!("{label}{rule}"), width),
                    theme.muted(),
                ));
            }
            ListRow::Message(i) => {
                let [one, two] = message_lines(app, &app.messages[i], width);
                let style = if i == app.message_idx {
                    theme.selected()
                } else if app.messages[i].unread > 0 {
                    theme.unread()
                } else {
                    Style::new()
                };
                lines.push(patch(one, style));
                lines.push(patch(two, style));
            }
        }
    }
    let mut title = format!(" Messages · {}", app.messages.len());
    if let Some(agent) = &app.agent_filter {
        title.push_str(&format!(" · agent: {}", app.names.get(agent)));
    }
    if let Some(f) = &app.filter {
        title.push_str(&format!(" · filter: {f}"));
    }
    title.push(' ');
    frame.render_widget(
        pane_block(theme, title, app.pane == Pane::Messages),
        area.outer,
    );
    frame.render_widget(
        Paragraph::new(lines).scroll((offset(app.message_offset), 0)),
        area.inner,
    );
}

/// The two rows of message `m` in a list `width` columns wide. The first has
/// `●` when a recipient has not read it, a red `!` when it is urgent, the
/// local time, the sender in its colour and the recipients, with the inbox
/// mark at the right while the human has not opened it, or else the
/// no-reply mark when the sender expects none. The marks are one column
/// wide in either theme (`Theme::mark`). The second has `↳` for a
/// reply and the subject without `Re:` prefixes.
fn message_lines(app: &App, m: &ChannelMessage, width: usize) -> [Line<'static>; 2] {
    let theme = &app.theme;
    let s = &m.summary;
    let dot = if m.unread > 0 { "●" } else { " " };
    let urgent = if s.importance == Importance::Urgent {
        "!"
    } else {
        " "
    };
    let time = format!(" {}  ", local_time(&s.created_at, "%H:%M"));
    let from = app.names.get(&s.from);
    let to = text::recipients(s, &app.names);
    let room = width.saturating_sub(MARKER_COLUMNS);
    let head_w = 2 + text::width(&time);
    let from_fit = fit(&from, room.saturating_sub(head_w));
    let rest = fit(
        &format!(" → {to}"),
        room.saturating_sub(head_w + text::width(&from_fit)),
    );
    let marker = if m.human_unopened {
        theme.mark(Glyph::Inbox)
    } else if !s.reply_expected {
        theme.mark(Glyph::NoReply)
    } else {
        ""
    };
    let one = spread(
        vec![
            Span::raw(dot),
            Span::styled(urgent, theme.urgent()),
            Span::raw(time),
            Span::styled(from_fit, theme.agent(&s.from)),
            Span::raw(rest),
        ],
        vec![Span::raw(marker), Span::raw(" ")],
        width,
    );
    let lead = if s.in_reply_to.is_some() {
        "      ↳ "
    } else {
        "        "
    };
    let subject = fit(strip_re(&s.subject), width.saturating_sub(SUBJECT_INDENT));
    let two = spread(vec![Span::raw(lead), Span::raw(subject)], Vec::new(), width);
    [one, two]
}

/// The reader: the title `#id · subject`, the header card, a dotted rule,
/// the nearest ancestors as `↳` lines, and the body rendered from Markdown
/// and scrolled by `App::body_scroll`. The run loop has called
/// `App::sync_offsets` first, which clamps the scroll to the body's last
/// line.
fn draw_reader(frame: &mut Frame, app: &App, areas: &Areas) {
    let area = areas.reader;
    if area.outer.is_empty() {
        return;
    }
    let theme = &app.theme;
    let active = app.pane == Pane::Body;
    let Some((selected, ancestors)) = app.chain.split_last() else {
        frame.render_widget(pane_block(theme, " Message ".into(), active), area.outer);
        return;
    };
    let s = &selected.summary;
    let title_room = usize::from(area.outer.width).saturating_sub(4);
    let title = fit(&format!("#{} · {}", s.id, s.subject), title_room);
    frame.render_widget(pane_block(theme, format!(" {title} "), active), area.outer);

    let width = usize::from(area.inner.width);
    let mut head = card(app, selected, width);
    head.push(Line::styled("┄".repeat(width), theme.muted()));
    frame.render_widget(Paragraph::new(head), areas.reader_head);
    for (rect, id) in &areas.ancestors {
        let Some(m) = ancestors.iter().find(|m| m.summary.id == *id) else {
            continue;
        };
        let line = format!(
            "↳ #{} {} · {}",
            m.summary.id,
            app.names.get(&m.summary.from),
            m.summary.subject
        );
        frame.render_widget(
            Paragraph::new(Line::styled(fit(&line, width), theme.muted())),
            *rect,
        );
    }
    let body = markdown::render(&selected.body, areas.reader_body.width, theme);
    frame.render_widget(
        Paragraph::new(body).scroll((app.body_scroll, 0)),
        areas.reader_body,
    );
}

/// The reader's header card for `selected`: `from`, `to`, `sent` with the
/// read state, and `flags` when the message is urgent or expects no reply.
/// `text::card_rows` gives the same count for the layout.
fn card(app: &App, selected: &MessageDetail, width: usize) -> Vec<Line<'static>> {
    let theme = &app.theme;
    let s = &selected.summary;
    let row = |label: &str, value: Vec<Span<'static>>| {
        let mut spans = vec![Span::styled(format!("{label:<CARD_LABEL$}"), theme.muted())];
        spans.extend(value);
        Line::from(spans)
    };
    let room = width.saturating_sub(CARD_LABEL);
    let person = |name: &str| -> Vec<Span<'static>> {
        if name == HUMAN || name == ALL {
            return vec![Span::styled(name.to_string(), theme.agent(name))];
        }
        let short = fit(&app.names.get(name), room);
        let rest = room.saturating_sub(text::width(&short));
        vec![
            Span::styled(short, theme.agent(name)),
            Span::styled(fit(&format!(" · {}", prefix(name)), rest), theme.muted()),
        ]
    };

    let mut lines = vec![row("from", person(&s.from))];
    let to = if s.to.first().map(String::as_str) == Some(ALL) {
        let mut all = format!("all · {} agents", app.receipts.len());
        if s.to.iter().any(|t| t == HUMAN) {
            all.push_str(", human");
        }
        vec![Span::raw(fit(&all, room))]
    } else if let [only] = s.to.as_slice() {
        person(only)
    } else {
        vec![Span::raw(fit(&text::recipients(s, &app.names), room))]
    };
    lines.push(row("to", to));

    let today = text::today(app.now.wall);
    let mut sent = format!(
        "{} · {}",
        sent_time(&s.created_at, today),
        ago(&s.created_at, app.now.wall, true)
    );
    match app.receipts.as_slice() {
        [] => {}
        [one] => match &one.read_at {
            Some(at) => sent.push_str(&format!(" · read ✓ {}", local_time(at, "%H:%M"))),
            None => sent.push_str(" · unread"),
        },
        all => {
            let read = all.iter().filter(|r| r.read_at.is_some()).count();
            sent.push_str(&format!(" · read {read}/{}", all.len()));
        }
    }
    lines.push(row("sent", vec![Span::raw(fit(&sent, room))]));

    if text::has_flags(s) {
        let mut flags = Vec::new();
        if s.importance == Importance::Urgent {
            flags.push(Span::styled(
                format!("{} urgent", theme.mark(Glyph::Urgent)),
                theme.urgent(),
            ));
        }
        if !s.reply_expected {
            if !flags.is_empty() {
                flags.push(Span::styled(" · ", theme.muted()));
            }
            flags.push(Span::raw(format!(
                "{} no reply needed",
                theme.mark(Glyph::NoReply)
            )));
        }
        lines.push(row("flags", flags));
    }
    lines
}

/// The spans for one bar entry: the keys in bold, a space and the action
/// dimmed. `layout::label_width` measures the same text, so a placed entry's
/// area covers exactly what this draws.
fn label(entry: &Entry) -> [Span<'static>; 3] {
    [
        Span::styled(entry.keys, Style::new().bold()),
        Span::raw(" "),
        Span::styled(entry.action, Style::new().dim()),
    ]
}

/// The keymap bar: the entries `layout` placed, separated by dots.
fn draw_keymap(frame: &mut Frame, areas: &Areas) {
    let mut spans = Vec::new();
    for (n, placed) in areas.keymap_entries.iter().enumerate() {
        if n > 0 {
            spans.push(Span::styled(SEPARATOR, Style::new().dim()));
        }
        spans.extend(label(&placed.entry));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), areas.keymap);
}

/// The toasts in `rects`, newest first: a plain border, red for urgent mail,
/// and the glyph, sender and subject cut to fit.
fn draw_toasts(frame: &mut Frame, app: &App, rects: &[Rect]) {
    let theme = &app.theme;
    for (toast, rect) in app.toasts.iter().zip(rects) {
        let (glyph, border) = if toast.urgent {
            (Glyph::Urgent, theme.urgent())
        } else {
            (Glyph::NewMail, theme.border_focus())
        };
        let block = Block::bordered().border_style(border);
        let inner = block.inner(*rect);
        let text = fit(
            &format!(" {} {}", theme.glyph(glyph), toast.text),
            usize::from(inner.width),
        );
        frame.render_widget(Clear, *rect);
        frame.render_widget(Paragraph::new(text).block(block), *rect);
    }
}

/// The compose form. The title shows the reply target and whether the message
/// is urgent; the focused field has the focus border.
fn draw_compose(frame: &mut Frame, theme: &Theme, compose: &Compose, area: ComposeAreas) {
    frame.render_widget(Clear, area.form.outer);
    let title = format!(
        "Compose as human{} · urgent: {}",
        compose
            .in_reply_to
            .map(|id| format!(" · reply to #{id}"))
            .unwrap_or_default(),
        if compose.urgent { "on" } else { "off" }
    );
    frame.render_widget(Block::bordered().title(title), area.form.outer);
    let field = |frame: &mut Frame, label: &str, value: &str, which: ComposeField, at: Framed| {
        let block = Block::bordered().title(label.to_string());
        let block = if compose.field == which {
            block.border_style(theme.border_focus())
        } else {
            block
        };
        frame.render_widget(block, at.outer);
        frame.render_widget(
            Paragraph::new(value.to_string()).wrap(Wrap { trim: false }),
            at.inner,
        );
    };
    field(
        frame,
        "To (names, comma separated, or all)",
        &compose.to,
        ComposeField::To,
        area.to,
    );
    field(
        frame,
        "Subject",
        &compose.subject,
        ComposeField::Subject,
        area.subject,
    );
    field(frame, "Body", &compose.body, ComposeField::Body, area.body);
}

/// The help overlay: the key groups in the left column and the rest with the
/// mouse actions in the right, each row a key label padded to one width.
fn draw_help(frame: &mut Frame, area: HelpAreas) {
    frame.render_widget(Clear, area.frame.outer);
    frame.render_widget(Block::bordered().title("Help"), area.frame.outer);
    let row = |keys: &str, action: &str| {
        Line::from(vec![
            Span::styled(format!("{keys:<14}"), Style::new().bold()),
            Span::raw(action.to_string()),
        ])
    };
    let heading = |name: &str| Line::styled(name.to_string(), Style::new().cyan().bold());
    let mut columns: [Vec<Line>; 2] = [Vec::new(), Vec::new()];
    for (n, group) in keymap::GROUPS.iter().enumerate() {
        let column = &mut columns[usize::from(n >= keymap::HELP_LEFT_GROUPS)];
        if !column.is_empty() {
            column.push(Line::default());
        }
        column.push(heading(group.name));
        column.extend(group.entries.iter().map(|e| row(e.keys, e.action)));
    }
    columns[1].push(Line::default());
    columns[1].push(heading("mouse"));
    columns[1].extend(keymap::MOUSE.iter().map(|(at, action)| row(at, action)));
    for (lines, rect) in columns.into_iter().zip(area.columns) {
        frame.render_widget(Paragraph::new(lines), rect);
    }
}

/// Tests that draw the `App` on a test terminal with the plain theme and look
/// at the text on screen. Pane columns come from `layout::areas`, as the
/// run loop computes them.
#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    use super::draw;
    use crate::store::{AgentProfile, Importance, NewMessage, Recipients, Sender, Store};
    use crate::tui::app::{App, Pane};
    use crate::tui::layout::{self, Areas};

    /// Width of the test terminal.
    const WIDTH: u16 = 120;
    /// Height of the test terminal.
    const HEIGHT: u16 = 30;
    /// Subject of the first message in `seeded`.
    const PLAN_SUBJECT: &str = "Plan Friday ship";
    /// Subject of the reply in `seeded`.
    const REPLY_SUBJECT: &str = "Re: Friday works for me";
    /// Subject of the urgent message in `seeded`.
    const URGENT_SUBJECT: &str = "Database is down now";

    /// A key press of `c` with no modifiers.
    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    /// Two agents, `planner` with a task and `builder`, a message, a reply
    /// to it, and one urgent message to `planner`. Returns the store, the
    /// loaded app and the two names.
    fn seeded() -> (Store, App, String, String) {
        let store = Store::open_in_memory().unwrap();
        let first = store
            .register_agent_profile(
                "repo",
                &AgentProfile {
                    task: Some("ship the parser"),
                    ..AgentProfile::new("planner")
                },
            )
            .unwrap()
            .name;
        let second = store
            .register_agent("repo", "builder", None, None)
            .unwrap()
            .name;
        let plan = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(first.clone()),
                    Recipients::named(vec![second.clone()]),
                    PLAN_SUBJECT,
                    "ship it friday",
                ),
            )
            .unwrap();
        store
            .send_message(
                "repo",
                &NewMessage {
                    in_reply_to: Some(plan.id),
                    ..NewMessage::new(
                        Sender::Agent(second.clone()),
                        Recipients::named(vec![first.clone()]),
                        REPLY_SUBJECT,
                        "confirmed, see you then",
                    )
                },
            )
            .unwrap();
        store
            .send_message(
                "repo",
                &NewMessage {
                    importance: Importance::Urgent,
                    ..NewMessage::new(
                        Sender::Agent(second.clone()),
                        Recipients::named(vec![first.clone()]),
                        URGENT_SUBJECT,
                        "- db is down\n- **all** writes fail",
                    )
                },
            )
            .unwrap();
        let app = App::load(&store).unwrap();
        (store, app, first, second)
    }

    /// Lays out and draws `app` on a `width` by `height` test terminal, as
    /// the run loop does, and returns the areas and the screen.
    fn render(app: &mut App, width: u16, height: u16) -> (Areas, Buffer) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut areas = Areas::default();
        terminal
            .draw(|frame| {
                areas = layout::areas(frame.area(), app);
                app.sync_offsets(&areas);
                draw(frame, app, &areas);
            })
            .unwrap();
        (areas, terminal.backend().buffer().clone())
    }

    /// The text inside `rect`, one line per row.
    fn text_in(buffer: &Buffer, rect: Rect) -> String {
        let mut text = String::new();
        for y in rect.y..rect.bottom().min(buffer.area.height) {
            for x in rect.x..rect.right().min(buffer.area.width) {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    /// The text of the whole screen, one line per row.
    fn whole(buffer: &Buffer) -> String {
        text_in(buffer, buffer.area)
    }

    /// The default screen for `app` and the text of the area `pick` chooses.
    fn pane(app: &mut App, pick: fn(&Areas) -> Rect) -> String {
        let (areas, buffer) = render(app, WIDTH, HEIGHT);
        text_in(&buffer, pick(&areas))
    }

    /// Case: the channels box shows `# repo` and its unread count. Fixture:
    /// `seeded`, three messages with one unread recipient each.
    #[test]
    fn channels_box_shows_the_channel_and_its_unread_count() {
        let (_store, mut app, _, _) = seeded();
        let text = pane(&mut app, |a| a.channels.inner);
        let row = text.lines().next().unwrap();
        assert!(row.starts_with("# repo"), "{text}");
        assert!(row.trim_end().ends_with('3'), "{text}");
    }

    /// Case: the agents box shows each agent's presence, role, prefix and
    /// last seen, and the task when there is one. Fixture: `seeded`.
    #[test]
    fn agents_box_shows_presence_role_and_task() {
        let (_store, mut app, first, _) = seeded();
        let text = pane(&mut app, |a| a.agents.inner);
        assert!(text.contains("● planner"), "{text}");
        assert!(text.contains("● builder"), "{text}");
        let prefix = first.split_once("--").unwrap().0;
        assert!(text.contains(&format!("{prefix} · now")), "{text}");
        assert!(text.contains("task: ship the parser"), "{text}");
    }

    /// Case: an agent with an events stream open shows `watching` in place
    /// of its last-seen time, whole, after its prefix or the part of it that
    /// fits. Fixture: `seeded` with a stream opened for the first agent.
    #[test]
    fn agents_box_shows_a_watching_agent() {
        let (store, _, first, _) = seeded();
        store.watch_opened("repo", &first);
        let mut app = App::load(&store).unwrap();
        let text = pane(&mut app, |a| a.agents.inner);
        let row = text
            .lines()
            .find(|l| l.contains("watching"))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(row.trim_end().ends_with(" · watching"), "{row}");
        let prefix = first.split_once("--").unwrap().0;
        let shown = row
            .trim()
            .trim_end_matches(" · watching")
            .trim_end_matches('…');
        assert!(prefix.starts_with(shown), "{row}");
    }

    /// Case: each message takes two rows: the dot, urgent mark, time, sender
    /// and recipient on the first, the subject on the second with `↳` for a
    /// reply and `Re:` removed. A day rule heads the list. Fixture: `seeded`.
    #[test]
    fn message_rows_show_marks_names_and_the_subject_below() {
        let (_store, mut app, _, _) = seeded();
        let text = pane(&mut app, |a| a.messages.inner);
        let rows: Vec<&str> = text.lines().collect();
        assert!(rows[0].starts_with("── Today ─"), "{text}");
        assert!(rows[1].starts_with("●! "), "{text}");
        assert!(rows[1].contains("builder → planner"), "{text}");
        assert!(rows[2].trim_start().starts_with(URGENT_SUBJECT), "{text}");
        let reply = rows
            .iter()
            .position(|r| r.contains("Friday works"))
            .unwrap();
        assert!(rows[reply].contains("↳ Friday works for me"), "{text}");
        assert!(!text.contains("Re:"), "{text}");
        assert!(text.contains(PLAN_SUBJECT), "{text}");
    }

    /// Case: a message the sender expects no reply to has the no-reply mark,
    /// and one to the human that is unopened has the inbox mark instead.
    /// Fixture: a notice from `a` to `b` and a message from `a` to the human.
    #[test]
    fn message_rows_show_the_right_marker() {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        let b = store.register_agent("repo", "b", None, None).unwrap().name;
        store
            .send_message(
                "repo",
                &NewMessage {
                    reply_expected: false,
                    ..NewMessage::new(
                        Sender::Agent(a.clone()),
                        Recipients::named(vec![b]),
                        "n",
                        "",
                    )
                },
            )
            .unwrap();
        store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::human(), "h", ""),
            )
            .unwrap();
        let mut app = App::load(&store).unwrap();
        let text = pane(&mut app, |a| a.messages.inner);
        let rows: Vec<&str> = text.lines().collect();
        assert!(rows[1].trim_end().ends_with('@'), "{text}");
        assert!(rows[3].trim_end().ends_with('∅'), "{text}");
    }

    /// Case: the reader shows the title, the card with sender, recipient,
    /// time and read state and the urgent flag, and the Markdown body with
    /// bullets. Fixture: `seeded`, whose newest message is urgent.
    #[test]
    fn reader_shows_the_card_and_the_markdown_body() {
        let (_store, mut app, _, _) = seeded();
        let text = pane(&mut app, |a| a.reader.outer);
        let id = app.chain.last().unwrap().summary.id;
        assert!(
            text.contains(&format!("#{id} · {URGENT_SUBJECT}")),
            "{text}"
        );
        assert!(text.contains("from  builder · "), "{text}");
        assert!(text.contains("to    planner · "), "{text}");
        assert!(text.contains("just now · unread"), "{text}");
        assert!(text.contains("flags ! urgent"), "{text}");
        assert!(text.contains("• db is down"), "{text}");
        assert!(text.contains("• all writes fail"), "{text}");
        assert!(!text.contains("**"), "{text}");
    }

    /// Case: a reply lists its parent under the card with `↳` and the
    /// parent's id, and not the parent's body. Fixture: `seeded` with the
    /// reply selected.
    #[test]
    fn reader_lists_the_parent_of_a_reply() {
        let (store, mut app, _, _) = seeded();
        app.pane = Pane::Messages;
        app.handle_key(&store, key('j')).unwrap();
        let parent = app.chain[0].summary.id;
        let text = pane(&mut app, |a| a.reader.inner);
        assert!(
            text.contains(&format!("↳ #{parent} planner · {PLAN_SUBJECT}")),
            "{text}"
        );
        assert!(text.contains("confirmed, see you then"), "{text}");
        assert!(!text.contains("ship it friday"), "{text}");
    }

    /// Case: the header names the app and the channel and ends with the
    /// server address. Fixture: `seeded` with an address set.
    #[test]
    fn header_shows_the_name_channel_and_address() {
        let (_store, mut app, _, _) = seeded();
        app.addr = Some("127.0.0.1:7799".parse().unwrap());
        let (_, buffer) = render(&mut app, WIDTH, HEIGHT);
        let header = whole(&buffer).lines().next().unwrap().to_string();
        assert!(header.contains("Agent Mailroom  ·  # repo"), "{header}");
        assert!(header.trim_end().ends_with("127.0.0.1:7799"), "{header}");
    }

    /// Case: a toast shows its glyph, sender and subject at the top right.
    /// Fixture: `seeded` with one urgent toast.
    #[test]
    fn toast_shows_its_text() {
        let (_store, mut app, _, _) = seeded();
        app.toasts.push(
            "repo",
            1,
            "builder: Database is down".into(),
            true,
            std::time::Instant::now(),
        );
        let text = pane(&mut app, |a| a.toasts[0]);
        assert!(text.contains("! builder: Database is down"), "{text}");
    }

    /// Case: the compose form shows its title and the text typed so far. Fixture:
    /// `seeded` with the form opened by `c` and `bob` typed.
    #[test]
    fn compose_overlay_shows_the_title_and_typed_text() {
        let (store, mut app, _, _) = seeded();
        app.handle_key(&store, key('c')).unwrap();
        for c in "bob".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        let (_, buffer) = render(&mut app, WIDTH, HEIGHT);
        let text = whole(&buffer);
        assert!(text.contains("Compose as human"), "{text}");
        assert!(text.contains("bob"), "{text}");
    }

    /// Case: the pane titles are drawn when there are no channels. Fixture:
    /// an empty store.
    #[test]
    fn empty_store_renders_the_panes() {
        let store = Store::open_in_memory().unwrap();
        let mut app = App::load(&store).unwrap();
        let (_, buffer) = render(&mut app, WIDTH, HEIGHT);
        let text = whole(&buffer);
        for title in ["Channels", "Agents", "Messages", "Message"] {
            assert!(text.contains(title), "{title}\n{text}");
        }
    }

    /// Case: drawing with the compose form, the sidebar, the filter prompt
    /// and a toast open succeeds on very small terminals, in every layout.
    /// Fixture: `seeded` and sizes down to 0 by 0.
    #[test]
    fn tiny_terminal_with_every_overlay_open_does_not_panic() {
        let (store, mut app, _, _) = seeded();
        app.handle_key(&store, key('c')).unwrap();
        app.sidebar_open = true;
        app.filter_input = Some("x".into());
        app.toasts
            .push("repo", 1, "x".into(), true, std::time::Instant::now());
        for (width, height) in [
            (20, 5),
            (1, 1),
            (0, 0),
            (5, 2),
            (120, 3),
            (85, 20),
            (60, 12),
        ] {
            render(&mut app, width, height);
        }
    }

    /// The bottom row of the screen, which is the keymap bar.
    fn last_row(buffer: &Buffer) -> String {
        whole(buffer).lines().last().unwrap().to_string()
    }

    /// Case: in normal mode the bar lists the keys in order and ends with
    /// `q quit · ? help`. Fixture: `seeded`, message list focused.
    #[test]
    fn keymap_bar_lists_the_normal_mode_keys() {
        let (_store, mut app, _, _) = seeded();
        let (_, buffer) = render(&mut app, WIDTH, HEIGHT);
        let bar = last_row(&buffer);
        assert!(
            bar.starts_with("j/k move · tab pane · enter open · c compose · r reply · / filter"),
            "{bar}"
        );
        assert!(bar.contains("q quit · ? help"), "{bar}");
    }

    /// Case: while composing the bar lists the compose keys and not `quit`.
    /// Fixture: `seeded` with the form opened by `c`.
    #[test]
    fn keymap_bar_lists_the_compose_keys() {
        let (store, mut app, _, _) = seeded();
        app.handle_key(&store, key('c')).unwrap();
        let (_, buffer) = render(&mut app, WIDTH, HEIGHT);
        let bar = last_row(&buffer);
        assert!(
            bar.starts_with(
                "tab next field · enter next field · ctrl-u urgent · ctrl-s send · esc cancel"
            ),
            "{bar}"
        );
        assert!(!bar.contains("q quit"), "{bar}");
    }

    /// Case: on a 40-column screen the bar keeps the first entries and `help`
    /// and drops the rest. Fixture: `seeded`, normal mode.
    #[test]
    fn narrow_keymap_bar_drops_entries_from_the_end_but_keeps_help() {
        let (_store, mut app, _, _) = seeded();
        let (_, buffer) = render(&mut app, 40, HEIGHT);
        let bar = last_row(&buffer);
        assert!(bar.starts_with("j/k move · tab pane"), "{bar}");
        assert!(bar.contains("? help"), "{bar}");
        assert!(!bar.contains("q quit"), "{bar}");
    }

    /// Case: on a 60 by 20 screen, where the sidebar is hidden, the bar
    /// drops entries from the end but keeps `s sidebar` and `? help`.
    /// Fixture: `seeded`, normal mode.
    #[test]
    fn narrow_keymap_bar_keeps_the_sidebar_key() {
        let (_store, mut app, _, _) = seeded();
        let (_, buffer) = render(&mut app, 60, 20);
        let bar = last_row(&buffer);
        assert!(bar.contains("s sidebar · ? help"), "{bar}");
        assert!(!bar.contains("q quit"), "{bar}");
    }

    /// Case: the status text is drawn on the row above the bar. Fixture: `seeded`
    /// with a status set.
    #[test]
    fn status_line_appears_above_the_keymap_bar() {
        let (_store, mut app, _, _) = seeded();
        app.status = Some("sent #9".into());
        let (_, buffer) = render(&mut app, WIDTH, HEIGHT);
        let text = whole(&buffer);
        let rows: Vec<&str> = text.lines().collect();
        assert!(rows[rows.len() - 2].starts_with("sent #9"), "{text}");
        assert!(rows[rows.len() - 1].contains("c compose"), "{text}");
    }

    /// Case: the help overlay shows each key group and the mouse group, and the
    /// bar switches to the help bar. Fixture: `seeded` with help opened by `?`.
    #[test]
    fn help_overlay_lists_the_key_groups_and_the_mouse_group() {
        let (store, mut app, _, _) = seeded();
        app.handle_key(&store, key('?')).unwrap();
        let (_, buffer) = render(&mut app, WIDTH, HEIGHT);
        let text = whole(&buffer);
        for heading in ["navigation", "message list", "compose", "filter", "mouse"] {
            assert!(text.contains(heading), "{heading}\n{text}");
        }
        assert!(text.contains("wheel"), "{text}");
        assert!(text.contains("ctrl-s"), "{text}");
        assert!(text.contains("their mail"), "{text}");
        assert!(text.contains("unread"), "{text}");
        let bar = text.lines().last().unwrap();
        assert!(bar.starts_with("esc close · ? close"), "{bar}");
    }

    /// Case: after the list has scrolled, each line shows the message that
    /// `message_offset` and the line select, so a click lands on what is
    /// drawn. Fixture: 40 messages in one channel with the 36th selected.
    #[test]
    fn scrolled_message_list_draws_the_row_a_click_selects() {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        for n in 1..=40 {
            store
                .send_message(
                    "repo",
                    &NewMessage::new(
                        Sender::Agent(a.clone()),
                        Recipients::all(),
                        format!("subject {n:02}"),
                        "",
                    ),
                )
                .unwrap();
        }
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Messages;
        for _ in 0..35 {
            app.handle_key(&store, key('j')).unwrap();
        }
        let (areas, buffer) = render(&mut app, WIDTH, HEIGHT);
        assert!(app.message_offset > 0);
        let list = areas.messages.inner;
        let text = text_in(&buffer, list);
        let rows: Vec<&str> = text.lines().collect();
        for row in 0..list.height {
            let line = app.message_offset + usize::from(row);
            let Some(idx) = app.message_at_line(line) else {
                continue;
            };
            let subject = &app.messages[idx].summary.subject;
            let drawn = format!(
                "{}{}",
                rows[usize::from(row)],
                rows.get(usize::from(row) + 1).unwrap_or(&"")
            );
            let above = if row > 0 {
                rows[usize::from(row) - 1]
            } else {
                ""
            };
            assert!(
                drawn.contains(subject.as_str()) || above.contains(subject.as_str()),
                "{subject}\n{text}"
            );
        }
    }

    /// Case: each placed bar entry's area covers its `keys action` label exactly,
    /// in normal and compose mode. Fixture: `seeded`, then the compose form open.
    #[test]
    fn bar_entry_rectangles_cover_their_drawn_labels() {
        let (store, mut app, _, _) = seeded();
        for _ in 0..2 {
            let (areas, buffer) = render(&mut app, WIDTH, HEIGHT);
            assert!(areas.keymap_entries.len() >= 5);
            for placed in &areas.keymap_entries {
                let drawn = text_in(&buffer, placed.area);
                let label = format!("{} {}", placed.entry.keys, placed.entry.action);
                assert_eq!(drawn.trim_end_matches('\n'), label);
            }
            app.handle_key(&store, key('c')).unwrap();
        }
    }

    /// Case: the compact layout has no sidebar and the narrow layout one
    /// pane, so the channel list is not drawn in either. Fixture: `seeded`
    /// at 90 by 24 and 60 by 20.
    #[test]
    fn smaller_layouts_hide_the_sidebar() {
        let (_store, mut app, _, _) = seeded();
        for (w, h) in [(90, 24), (60, 20)] {
            let (_, buffer) = render(&mut app, w, h);
            let text = whole(&buffer);
            assert!(!text.contains("Channels"), "{text}");
            assert!(text.contains("Messages"), "{text}");
        }
    }

    /// Case: with the emoji theme, no cell inside the sidebar, the list or
    /// the reader holds a two-column character, so a terminal that draws
    /// emoji off the grid cannot shift the panes. Fixture: `seeded` plus mail
    /// to the human and a notice, so every mark is on screen.
    #[test]
    fn panes_should_hold_no_wide_characters_with_the_emoji_theme() {
        let (store, _, _, second) = seeded();
        store
            .send_message(
                "repo",
                &NewMessage {
                    reply_expected: false,
                    importance: Importance::Urgent,
                    ..NewMessage::new(Sender::Agent(second), Recipients::human(), "n", "")
                },
            )
            .unwrap();
        let mut app = App::load(&store).unwrap();
        app.theme = crate::tui::theme::Theme::emoji();
        let (areas, buffer) = render(&mut app, WIDTH, HEIGHT);
        for rect in [
            areas.channels.outer,
            areas.agents.outer,
            areas.messages.outer,
            areas.reader.outer,
        ] {
            for y in rect.top()..rect.bottom() {
                for x in rect.left()..rect.right() {
                    let symbol = buffer[(x, y)].symbol();
                    assert!(
                        ratatui::text::Span::raw(symbol).width() <= 1,
                        "{symbol:?} at {x},{y}\n{}",
                        whole(&buffer)
                    );
                }
            }
        }
    }
}
