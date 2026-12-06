//! TUI state and the reducer that applies key presses, mouse events and store
//! changes to it. `App` holds what the screen shows (channels, agents, the
//! message list with its day rules, the selection, toasts and open overlays)
//! and the methods here are what change it while the TUI runs. `view` and
//! `header` read it to draw; `layout` reads it to place panes and overlays;
//! `keymap` reads it to choose the key list.
//!
//! `App` reads no clock and does no terminal I/O. Its inputs are passed in: a
//! `&Store` for data, crossterm key and mouse events, store events, the
//! `Areas` for the frame on screen, and the time through `tick`, which
//! `tui::run` calls once per loop. That is what lets the tests below drive
//! the whole interface with an in-memory store and hand-built events, with
//! no terminal.
//!
//! Geometry is never computed here. Mouse hit-testing and the scroll limits
//! read rectangles from `layout::areas`, the same ones `view` drew, so a click
//! lands on what the user saw. The layout mode (wide, compact or narrow) is
//! copied from those rectangles by `sync_offsets`, because the keys that
//! apply depend on it.
//!
//! A failed store call does not end the TUI: each method returns a `Result`
//! and `tui::run` passes it to `App::report`, which shows it on the status
//! line. The TUI shares the process with the HTTP server, so ending it would
//! stop the server for every agent.

use std::net::SocketAddr;
use std::time::Instant;

use chrono::NaiveDate;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use super::Now;
use super::layout::{Areas, Mode};
use super::markdown;
use super::text::{self, DisplayNames, Presence};
use super::theme::{Glyph, Theme};
use super::toast::Toasts;
use crate::error::Result;
use crate::store::{
    ALL, Agent, ChannelMessage, ChannelSummary, Event, HUMAN, Importance, MessageDetail,
    MessageSummary, NewMessage, Receipt, Recipients, Sender, Store, reply_recipient_names,
    reply_subject,
};

/// The most messages loaded for the selected channel. `channel_messages`
/// returns the newest first, so older messages in a longer channel are not
/// listed.
const MESSAGE_LIMIT: u32 = 500;

/// A pane that can have keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// The channel list at the top of the sidebar.
    Channels,
    /// The agent list below the channels.
    Agents,
    /// The message list.
    Messages,
    /// The reader showing the selected message. `j` and `k` scroll it.
    Body,
}

/// A field of the compose form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeField {
    /// The recipients: `all` or comma-separated agent names.
    To,
    /// The subject line.
    Subject,
    /// The message body, which takes line breaks.
    Body,
}

impl ComposeField {
    /// The field after this one, wrapping from the body to the recipients.
    fn next(self) -> ComposeField {
        match self {
            ComposeField::To => ComposeField::Subject,
            ComposeField::Subject => ComposeField::Body,
            ComposeField::Body => ComposeField::To,
        }
    }
}

/// The compose form. `to` is `all` or comma-separated agent names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compose {
    /// The recipients as typed: `all`, or comma-separated agent names.
    pub to: String,
    /// The subject line as typed.
    pub subject: String,
    /// The body as typed.
    pub body: String,
    /// Whether the message is sent with `Importance::Urgent`.
    pub urgent: bool,
    /// The id of the message this one replies to, for a reply.
    pub in_reply_to: Option<i64>,
    /// The field that receives typed characters.
    pub field: ComposeField,
}

/// One entry of the message list. A day rule takes one line and a message
/// two, so positions in the list are counted in lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRow {
    /// The rule above the messages of a local date. It cannot be selected.
    Day(NaiveDate),
    /// The message at this index of `App::messages`.
    Message(usize),
}

impl ListRow {
    /// The lines this row takes in the message list.
    pub fn lines(self) -> usize {
        match self {
            ListRow::Day(_) => 1,
            ListRow::Message(_) => 2,
        }
    }
}

/// Everything the view needs. The reducer keeps it consistent with the store.
///
/// The selection is stored as indexes into `channels`, `agents` and
/// `messages`; `refresh` and `apply_filter` re-find the selected channel by
/// name, agent by name and message by id after each reload.
pub struct App {
    /// Every channel, sorted by name, with unread counts.
    pub channels: Vec<ChannelSummary>,
    /// Index into `channels` of the selected channel.
    pub channel_idx: usize,
    /// The first channel row drawn; `sync_offsets` keeps the selection in view.
    pub channel_offset: usize,
    /// The selected channel's agents, most recently seen first.
    pub agents: Vec<Agent>,
    /// Index into `agents` of the selected agent.
    pub agent_idx: usize,
    /// The first line of the agent list drawn.
    pub agent_offset: usize,
    /// The selected channel's agents with an events stream open, from
    /// `Store::watching`. They count as active whenever they were last seen.
    pub watching: Vec<String>,
    /// Short names for the selected channel's agents.
    pub names: DisplayNames,
    /// The selected channel's messages that pass the applied filters, newest
    /// first.
    pub messages: Vec<ChannelMessage>,
    /// `messages` with a day rule before each new local date: what the
    /// message list draws, in order.
    pub rows: Vec<ListRow>,
    /// Index into `messages` of the selected message.
    pub message_idx: usize,
    /// The first line of the message list drawn; `sync_offsets` keeps the
    /// selected message in view.
    pub message_offset: usize,
    /// The selected message and its ancestors, oldest first.
    pub chain: Vec<MessageDetail>,
    /// Each agent recipient of the selected message and when it read it.
    pub receipts: Vec<Receipt>,
    /// Rows the selected message's body is scrolled down. It returns to 0
    /// whenever the selected message changes, and when a filter is applied
    /// or cleared. `sync_offsets` clamps it before each draw so it cannot
    /// pass the end of the body.
    pub body_scroll: u16,
    /// The pane with keyboard focus.
    pub pane: Pane,
    /// The layout `layout::areas` chose for the last frame.
    pub mode: Mode,
    /// Whether the sidebar is shown over the list in the compact and narrow
    /// layouts. The wide layout always shows it.
    pub sidebar_open: bool,
    /// Whether the help overlay is open. While it is, only the keys that close
    /// it are handled.
    pub show_help: bool,
    /// The applied text filter, if any.
    pub filter: Option<String>,
    /// The filter being typed, if the `/` prompt is open.
    pub filter_input: Option<String>,
    /// The agent whose mail the list is limited to, chosen with `enter` in
    /// the agents box.
    pub agent_filter: Option<String>,
    /// The compose form, while it is open.
    pub compose: Option<Compose>,
    /// A one-line message for the status row, such as `sent #4`, a new agent
    /// or a store error. The next key press or click clears it.
    pub status: Option<String>,
    /// Notices for new mail to the human and urgent mail.
    pub toasts: Toasts,
    /// The time as of the last `tick`.
    pub now: Now,
    /// The styles and glyphs to draw with.
    pub theme: Theme,
    /// The server address the header shows, when known.
    pub addr: Option<SocketAddr>,
    /// Set when the user asks to quit; `tui::run` ends the loop.
    pub quit: bool,
    /// Set by an urgent toast; `tui::run` takes it with `take_bell`.
    bell: bool,
    /// The selected channel's messages before the filters are applied, so
    /// changing a filter does not re-query the message list.
    unfiltered: Vec<ChannelMessage>,
}

impl App {
    /// Builds the state for the stored channels and mail with one `refresh`.
    /// The first channel and its newest message are selected, the channel
    /// list has focus and no overlay is open. In the layouts that hide the
    /// sidebar, `sync_offsets` moves focus to the message list before the
    /// first frame. The theme is `Theme::plain`
    /// and the time is read once here; `tui::run` sets the theme it wants
    /// and moves the time on with `tick`.
    ///
    /// # Errors
    ///
    /// Returns the store's error when the first refresh fails. `tui::run` stops
    /// only for this error.
    pub fn load(store: &Store) -> Result<App> {
        let mut app = App {
            channels: Vec::new(),
            channel_idx: 0,
            channel_offset: 0,
            agents: Vec::new(),
            agent_idx: 0,
            agent_offset: 0,
            watching: Vec::new(),
            names: DisplayNames::default(),
            messages: Vec::new(),
            rows: Vec::new(),
            message_idx: 0,
            message_offset: 0,
            chain: Vec::new(),
            receipts: Vec::new(),
            body_scroll: 0,
            pane: Pane::Channels,
            mode: Mode::Wide,
            sidebar_open: false,
            show_help: false,
            filter: None,
            filter_input: None,
            agent_filter: None,
            compose: None,
            status: None,
            toasts: Toasts::default(),
            now: Now::read(),
            theme: Theme::plain(),
            addr: None,
            quit: false,
            bell: false,
            unfiltered: Vec::new(),
        };
        app.refresh(store)?;
        Ok(app)
    }

    /// The name of the selected channel, or `None` when there are no channels.
    pub fn current_channel(&self) -> Option<&str> {
        self.channels.get(self.channel_idx).map(|c| c.name.as_str())
    }

    /// The selected channel's summary, or `None` when there are no channels.
    pub fn current_summary(&self) -> Option<&ChannelSummary> {
        self.channels.get(self.channel_idx)
    }

    /// The selected message, or `None` when the list is empty.
    pub fn selected(&self) -> Option<&ChannelMessage> {
        self.messages.get(self.message_idx)
    }

    /// Messages to the human that the human has not opened, in every channel.
    /// The terminal title shows it.
    pub fn human_unread_total(&self) -> u32 {
        self.channels.iter().map(|c| c.human_unread).sum()
    }

    /// Whether `agent` has an events stream open, so its `watch` is waiting
    /// for mail.
    pub fn is_watching(&self, agent: &Agent) -> bool {
        self.watching.contains(&agent.name)
    }

    /// How present `agent` is: active while it is watching, otherwise by
    /// when it was last seen (`text::presence`). An agent waiting quietly on
    /// its watch makes no calls, so its last-seen time alone would show it
    /// idle.
    pub fn presence(&self, agent: &Agent) -> Presence {
        if self.is_watching(agent) {
            Presence::Active
        } else {
            text::presence(&agent.last_seen_at, self.now.wall)
        }
    }

    /// The selected channel's agents that are active: watching, or seen
    /// within the last 2 minutes.
    pub fn online(&self) -> usize {
        self.agents
            .iter()
            .filter(|a| self.presence(a) == Presence::Active)
            .count()
    }

    /// Moves the time on to `now` and removes the toasts whose time is up.
    pub fn tick(&mut self, now: Now) {
        self.now = now;
        self.toasts.expire(now.instant);
    }

    /// Whether an urgent toast asked for the bell since the last call. Clears
    /// the request.
    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.bell)
    }

    /// Shows a failed store call in the status line instead of ending the TUI,
    /// which would stop the server for every agent. A busy or briefly
    /// unreadable database then costs one refresh, not the session. The run
    /// loop passes every handler's result here. The text is the error and its
    /// causes (`display_chain`), so a SQLite failure names its reason.
    pub fn report(&mut self, result: Result<()>) {
        if let Err(e) = result {
            self.status = Some(crate::error::display_chain(&e));
        }
    }

    /// Reloads channels, agents, messages, the chain and the receipts,
    /// keeping selections where possible: the channel is kept by name, so a
    /// new channel sorting ahead of it does not move the selection, the agent
    /// by name and the message by id (see `apply_filter`). With no channels
    /// it empties the lists.
    ///
    /// # Errors
    ///
    /// Returns the store's error when a query fails.
    pub fn refresh(&mut self, store: &Store) -> Result<()> {
        let selected_channel = self.current_channel().map(str::to_string);
        self.channels = store.list_channels()?;
        self.channel_idx = selected_channel
            .and_then(|name| self.channels.iter().position(|c| c.name == name))
            .unwrap_or(0);
        let Some(channel) = self.current_channel().map(str::to_string) else {
            self.unfiltered.clear();
            self.messages.clear();
            self.rows.clear();
            self.chain.clear();
            self.receipts.clear();
            self.agents.clear();
            self.watching.clear();
            self.names = DisplayNames::default();
            return Ok(());
        };
        let selected_agent = self.agents.get(self.agent_idx).map(|a| a.name.clone());
        self.agents = store.recent_agents(&channel, None)?;
        self.agent_idx = selected_agent
            .and_then(|name| self.agents.iter().position(|a| a.name == name))
            .unwrap_or(0);
        self.watching = store.watching(&channel);
        self.names = DisplayNames::new(&self.agents);
        self.unfiltered = store.channel_messages(&channel, MESSAGE_LIMIT)?;
        self.apply_filter();
        self.reload_chain(store)
    }

    /// Reacts to a store event. Mail to the human from someone else gets a
    /// toast, and so does any urgent mail, which also asks for the bell. A
    /// new agent puts `👋 <name> joined` on the status line. The lists are
    /// not reloaded here: the run loop calls `refresh` once per burst of
    /// events.
    pub fn on_event(&mut self, event: &Event, now: Instant) {
        match event {
            Event::MessageSent {
                channel, message, ..
            } => {
                if message.from == HUMAN {
                    return;
                }
                let urgent = message.importance == Importance::Urgent;
                if !urgent && !message.to.iter().any(|t| t == HUMAN) {
                    return;
                }
                let names = if Some(channel.as_str()) == self.current_channel() {
                    self.names.clone()
                } else {
                    DisplayNames::default()
                };
                let text = format!("{}: {}", names.get(&message.from), message.subject);
                self.toasts.push(channel, message.id, text, urgent, now);
                self.bell |= urgent;
            }
            Event::AgentRegistered { agent, .. } => {
                let glyph = self.theme.glyph(Glyph::Joined);
                self.status = Some(format!("{glyph} {agent} joined"));
            }
            _ => {}
        }
    }

    /// Rebuilds `messages` from `unfiltered` with the agent filter and the
    /// text filter, then the list rows. The selected message is kept when it
    /// is still visible; otherwise the first one is selected. A message
    /// passes the text filter when its subject, sender or any recipient
    /// contains the text, ignoring case. It passes the agent filter when the
    /// agent sent it, is a named recipient, or the message is a broadcast
    /// from someone else.
    ///
    /// The body scroll is reset whenever the selected message changes, so a
    /// scroll position never carries over to a message it was not set on.
    fn apply_filter(&mut self) {
        let selected = self.selected().map(|m| m.summary.id);
        let needle = self.filter.as_ref().map(|f| f.to_lowercase());
        self.messages = self
            .unfiltered
            .iter()
            .filter(|m| {
                let s = &m.summary;
                let text = needle.as_ref().is_none_or(|n| {
                    s.subject.to_lowercase().contains(n)
                        || s.from.to_lowercase().contains(n)
                        || s.to.iter().any(|t| t.to_lowercase().contains(n))
                });
                let agent = self.agent_filter.as_ref().is_none_or(|a| {
                    s.from == *a || s.to.iter().any(|t| t == a || (t == ALL && s.from != *a))
                });
                text && agent
            })
            .cloned()
            .collect();
        self.rows = list_rows(&self.messages);
        self.message_idx = selected
            .and_then(|id| self.messages.iter().position(|m| m.summary.id == id))
            .unwrap_or(0);
        // Compared by id: a refresh that keeps the same message keeps its scroll.
        if self.selected().map(|m| m.summary.id) != selected {
            self.body_scroll = 0;
        }
    }

    /// Loads the selected message's chain and receipts, or empties them when
    /// no message is selected.
    ///
    /// # Errors
    ///
    /// Returns the store's error when a lookup fails.
    fn reload_chain(&mut self, store: &Store) -> Result<()> {
        let target = self
            .current_channel()
            .map(str::to_string)
            .zip(self.selected().map(|m| m.summary.id));
        match target {
            Some((channel, id)) => {
                self.chain = store.message_chain(&channel, id)?;
                self.receipts = store.receipts(&channel, id)?;
            }
            None => {
                self.chain.clear();
                self.receipts.clear();
            }
        }
        Ok(())
    }

    /// Whether the reader is on screen: always beside the list in the wide
    /// and compact layouts, and in the narrow layout only while it has focus.
    fn reader_visible(&self) -> bool {
        self.mode != Mode::Narrow || self.pane == Pane::Body
    }

    /// Whether the sidebar is on screen, beside the list or over it.
    pub fn sidebar_visible(&self) -> bool {
        self.mode == Mode::Wide || self.sidebar_open
    }

    /// The panes `tab` moves through, in order. The wide layout has all
    /// four. The others have the sidebar's two while it is open and the list
    /// and reader otherwise.
    fn panes(&self) -> &'static [Pane] {
        if self.mode == Mode::Wide {
            &[Pane::Channels, Pane::Agents, Pane::Messages, Pane::Body]
        } else if self.sidebar_open {
            &[Pane::Channels, Pane::Agents]
        } else {
            &[Pane::Messages, Pane::Body]
        }
    }

    /// Moves focus `delta` panes along `panes`, wrapping. Focus on a pane not
    /// in the list goes to its first pane.
    fn cycle_pane(&mut self, delta: isize) {
        let panes = self.panes();
        self.pane = match panes.iter().position(|p| *p == self.pane) {
            Some(i) => panes[(i as isize + delta).rem_euclid(panes.len() as isize) as usize],
            None => panes[0],
        };
    }

    /// Records that the human opened the selected message, when it is to the
    /// human, still unopened and the reader shows it. The callers are the
    /// user's own selections (keys, clicks, `u`, toasts); a selection the TUI
    /// makes itself does not open anything.
    ///
    /// # Errors
    ///
    /// Returns the store's error when the update or the reload fails.
    fn open_selected(&mut self, store: &Store) -> Result<()> {
        if !self.reader_visible() {
            return Ok(());
        }
        let Some(channel) = self.current_channel().map(str::to_string) else {
            return Ok(());
        };
        let Some(id) = self
            .selected()
            .filter(|m| m.human_unopened)
            .map(|m| m.summary.id)
        else {
            return Ok(());
        };
        if store.mark_human_read(&channel, id)? {
            self.refresh(store)?;
        }
        Ok(())
    }

    /// Applies one key press. The status line is cleared first, so a status shows
    /// until the next key. The help overlay takes the keyboard first, and only
    /// `?` and `esc` do anything while it is open. Next come the compose form,
    /// then the filter prompt, then normal mode.
    ///
    /// `keymap::entries` lists the keys per context; a click on a keymap bar entry
    /// sends the entry's key here, so a click and a key press take the same path.
    ///
    /// # Errors
    ///
    /// Returns the store's error when a selection change, a filter change or
    /// a send cannot reload from the store. The state is then as far along as
    /// it got, and `report` shows the error.
    pub fn handle_key(&mut self, store: &Store, key: KeyEvent) -> Result<()> {
        self.status = None;
        if self.show_help {
            // Only the keys that close help apply while it is open.
            if matches!(key.code, KeyCode::Char('?') | KeyCode::Esc) {
                self.show_help = false;
            }
            return Ok(());
        }
        if self.compose.is_some() {
            return self.handle_compose_key(store, key);
        }
        if self.filter_input.is_some() {
            return self.handle_filter_key(store, key);
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Tab => self.cycle_pane(1),
            KeyCode::BackTab => self.cycle_pane(-1),
            KeyCode::Char('j') | KeyCode::Down => self.move_in(store, self.pane, 1)?,
            KeyCode::Char('k') | KeyCode::Up => self.move_in(store, self.pane, -1)?,
            KeyCode::Enter => self.enter(store)?,
            KeyCode::Char('/') => self.filter_input = Some(self.filter.clone().unwrap_or_default()),
            KeyCode::Esc => self.escape(store)?,
            KeyCode::Char('s') if self.mode != Mode::Wide => self.toggle_sidebar(),
            KeyCode::Char('u') => self.next_unread(store)?,
            KeyCode::Char('c') => self.open_compose(None),
            KeyCode::Char('r') => {
                if let Some(m) = self.selected().map(|m| m.summary.clone()) {
                    self.open_compose(Some(&m));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// `enter` in normal mode. From the channels it moves to the message
    /// list, closing a sidebar overlay. On an agent it limits the list to that
    /// agent's mail. From the list it focuses the reader, which in the narrow
    /// layout opens it in place of the list and so opens the message.
    ///
    /// # Errors
    ///
    /// Returns the store's error when reloading or opening fails.
    fn enter(&mut self, store: &Store) -> Result<()> {
        match self.pane {
            Pane::Channels => {
                self.sidebar_open = false;
                self.pane = Pane::Messages;
            }
            Pane::Agents => {
                if let Some(agent) = self.agents.get(self.agent_idx) {
                    self.agent_filter = Some(agent.name.clone());
                    self.sidebar_open = false;
                    self.pane = Pane::Messages;
                    self.body_scroll = 0;
                    self.apply_filter();
                    self.reload_chain(store)?;
                }
            }
            Pane::Messages => {
                self.pane = Pane::Body;
                self.open_selected(store)?;
            }
            Pane::Body => {}
        }
        Ok(())
    }

    /// `esc` in normal mode, which undoes the most recent kind of thing
    /// first: it closes a sidebar overlay, then returns from the reader to
    /// the list in the narrow layout, then clears the agent filter, then the
    /// text filter.
    ///
    /// # Errors
    ///
    /// Returns the store's error when reloading the chain fails.
    fn escape(&mut self, store: &Store) -> Result<()> {
        if self.sidebar_open && self.mode != Mode::Wide {
            self.toggle_sidebar();
        } else if self.mode == Mode::Narrow && self.pane == Pane::Body {
            self.pane = Pane::Messages;
        } else if self.agent_filter.take().is_some() || self.filter.take().is_some() {
            self.body_scroll = 0;
            self.apply_filter();
            self.reload_chain(store)?;
        }
        Ok(())
    }

    /// Shows or hides the sidebar overlay. Opening it focuses the channels;
    /// closing it returns focus to the message list.
    fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
        self.pane = if self.sidebar_open {
            Pane::Channels
        } else {
            Pane::Messages
        };
    }

    /// Whether `u` has somewhere to go: a message the human has not opened
    /// or one with unread recipients, other than the selected one.
    pub fn has_unread(&self) -> bool {
        self.messages
            .iter()
            .enumerate()
            .any(|(i, m)| i != self.message_idx && (m.human_unopened || m.unread > 0))
    }

    /// `u`: selects the next message down the list, wrapping, that the human
    /// has not opened. With none, it selects the next with unread
    /// recipients. The message counts as opened. With neither, the status
    /// line says so.
    ///
    /// # Errors
    ///
    /// Returns the store's error when the selection fails to reload.
    fn next_unread(&mut self, store: &Store) -> Result<()> {
        let len = self.messages.len();
        let after = |pick: &dyn Fn(&ChannelMessage) -> bool| {
            (1..len)
                .map(|step| (self.message_idx + step) % len)
                .find(|&i| pick(&self.messages[i]))
        };
        let target = after(&|m| m.human_unopened).or_else(|| after(&|m| m.unread > 0));
        match target {
            Some(idx) => {
                self.select_message(store, idx)?;
                self.open_selected(store)
            }
            None => {
                self.status = Some("no other unread mail".into());
                Ok(())
            }
        }
    }

    /// Moves the selection in `pane`'s list by `delta` rows, stopping at the
    /// ends, or scrolls the body one row up or down when `pane` is the body:
    /// only the sign of `delta` matters there. Callers pass 1 or -1. A body
    /// can scroll past its last row here; `sync_offsets` pulls it back before
    /// the next draw. A new message selection counts as the human opening it.
    ///
    /// # Errors
    ///
    /// Returns the store's error when a selection change fails to reload.
    fn move_in(&mut self, store: &Store, pane: Pane, delta: i32) -> Result<()> {
        match pane {
            Pane::Body => {
                self.body_scroll = if delta < 0 {
                    self.body_scroll.saturating_sub(1)
                } else {
                    self.body_scroll.saturating_add(1)
                };
                Ok(())
            }
            Pane::Channels => {
                let len = self.channels.len();
                if len == 0 {
                    return Ok(());
                }
                self.select_channel(store, step(self.channel_idx, delta, len))
            }
            Pane::Agents => {
                if !self.agents.is_empty() {
                    self.agent_idx = step(self.agent_idx, delta, self.agents.len());
                }
                Ok(())
            }
            Pane::Messages => {
                let len = self.messages.len();
                if len == 0 {
                    return Ok(());
                }
                self.select_message(store, step(self.message_idx, delta, len))?;
                self.open_selected(store)
            }
        }
    }

    /// Selects channel `idx` and its newest message, and reloads everything for
    /// it. The filters stay applied in the new channel, except the agent
    /// filter, whose agent belongs to the old one.
    fn select_channel(&mut self, store: &Store, idx: usize) -> Result<()> {
        if idx != self.channel_idx {
            self.agent_filter = None;
            self.agent_idx = 0;
        }
        self.channel_idx = idx;
        self.message_idx = 0;
        self.body_scroll = 0;
        self.refresh(store)
    }

    /// Selects message `idx` and loads its chain. The body scroll returns to the
    /// top, since the scroll position belongs to the message it was set on.
    fn select_message(&mut self, store: &Store, idx: usize) -> Result<()> {
        self.message_idx = idx;
        self.body_scroll = 0;
        self.reload_chain(store)
    }

    /// Selects message `id` in `channel` and opens it, switching channel when
    /// needed and clearing the filters when they hide it. A toast click, the
    /// header's inbox count and an ancestor line in the reader use it. In the
    /// narrow layout the reader opens.
    ///
    /// # Errors
    ///
    /// Returns the store's error when a reload fails.
    pub fn jump_to(&mut self, store: &Store, channel: &str, id: i64) -> Result<()> {
        if self.current_channel() != Some(channel) {
            let Some(idx) = self.channels.iter().position(|c| c.name == channel) else {
                return Ok(());
            };
            self.select_channel(store, idx)?;
        }
        if !self.messages.iter().any(|m| m.summary.id == id) {
            self.filter = None;
            self.agent_filter = None;
            self.apply_filter();
        }
        let Some(idx) = self.messages.iter().position(|m| m.summary.id == id) else {
            self.status = Some(format!(
                "#{id} is not in the newest {MESSAGE_LIMIT} messages"
            ));
            return Ok(());
        };
        self.sidebar_open = false;
        self.pane = if self.mode == Mode::Narrow {
            Pane::Body
        } else {
            Pane::Messages
        };
        self.select_message(store, idx)?;
        self.open_selected(store)
    }

    /// Opens the compose form, empty for a new message or filled in for a reply
    /// to `reply_to`. A reply takes the store's defaults for a reply from
    /// `human`: the recipients from `reply_recipient_names`, which are the
    /// message's own recipients when the human sent it and its sender
    /// otherwise, joined with `, `; and the subject from `reply_subject`, with
    /// one `Re: ` prefix in any letter case. Focus starts in the body. A new
    /// message starts in the recipients field. With no channel selected there is
    /// nowhere to send, so the form stays closed and the status line says so.
    fn open_compose(&mut self, reply_to: Option<&MessageSummary>) {
        if self.current_channel().is_none() {
            self.status = Some("no channel selected".into());
            return;
        }
        let compose = match reply_to {
            Some(m) => Compose {
                to: reply_recipient_names(&Sender::Human, m).join(", "),
                subject: reply_subject(&m.subject),
                body: String::new(),
                urgent: false,
                in_reply_to: Some(m.id),
                field: ComposeField::Body,
            },
            None => Compose {
                to: String::new(),
                subject: String::new(),
                body: String::new(),
                urgent: false,
                in_reply_to: None,
                field: ComposeField::To,
            },
        };
        self.compose = Some(compose);
    }

    /// Handles a key while the compose form is open. `esc` discards the draft and
    /// `ctrl-s` sends it. `tab` moves to the next field and `ctrl-u` toggles
    /// urgent. `enter` adds a line break in the body and moves to the next field
    /// elsewhere. Backspace and characters without Ctrl or Alt edit the focused
    /// field; other keys are ignored, so a stray Ctrl combination types nothing.
    ///
    /// # Errors
    ///
    /// Returns what `submit_compose` returns.
    fn handle_compose_key(&mut self, store: &Store, key: KeyEvent) -> Result<()> {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                self.compose = None;
                return Ok(());
            }
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => return self.submit_compose(store),
            _ => {}
        }
        let Some(compose) = self.compose.as_mut() else {
            return Ok(());
        };
        match (key.code, key.modifiers) {
            (KeyCode::Tab, _) => compose.field = compose.field.next(),
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => compose.urgent = !compose.urgent,
            (KeyCode::Enter, _) => match compose.field {
                ComposeField::Body => compose.body.push('\n'),
                other => compose.field = other.next(),
            },
            (KeyCode::Backspace, _) => {
                Self::field_mut(compose).pop();
            }
            (KeyCode::Char(c), m) if m.is_empty() || m == KeyModifiers::SHIFT => {
                Self::field_mut(compose).push(c)
            }
            _ => {}
        }
        Ok(())
    }

    /// The text of the field that has focus.
    fn field_mut(compose: &mut Compose) -> &mut String {
        match compose.field {
            ComposeField::To => &mut compose.to,
            ComposeField::Subject => &mut compose.subject,
            ComposeField::Body => &mut compose.body,
        }
    }

    /// Sends the draft to the selected channel as `human`. The recipients field
    /// is comma-separated names with blanks dropped, read with
    /// `Recipients::from_names`, so `all` and `human` mean what they mean in
    /// the `send` tool: `all, human` is a broadcast that the human also gets.
    ///
    /// If the store rejects the message (an empty subject or an unknown recipient,
    /// for instance), the error goes to the status line and the form stays open, so
    /// the draft is not lost. On success the form closes, the status line shows
    /// `sent #<id>`, the lists reload and the new message becomes the selection,
    /// so that a reply goes to it.
    ///
    /// # Errors
    ///
    /// Returns the store's error when reloading after a successful send fails. A
    /// rejected send is shown on the status line and returns `Ok`.
    fn submit_compose(&mut self, store: &Store) -> Result<()> {
        let Some(compose) = self.compose.clone() else {
            return Ok(());
        };
        let Some(channel) = self.current_channel().map(str::to_string) else {
            return Ok(());
        };
        let to = Recipients::from_names(
            compose
                .to
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        );
        let importance = if compose.urgent {
            Importance::Urgent
        } else {
            Importance::Normal
        };
        match store.send_message(
            &channel,
            &NewMessage {
                importance,
                in_reply_to: compose.in_reply_to,
                ..NewMessage::new(Sender::Human, to, compose.subject, compose.body)
            },
        ) {
            Ok(sent) => {
                self.compose = None;
                self.status = Some(format!("sent #{}", sent.id));
                self.refresh(store)?;
                // Select the new message so a follow-up reply targets it.
                if let Some(idx) = self.messages.iter().position(|m| m.summary.id == sent.id) {
                    self.select_message(store, idx)?;
                }
                Ok(())
            }
            Err(e) => {
                self.status = Some(e.to_string());
                Ok(())
            }
        }
    }

    /// Handles a key while the filter prompt is open. `esc` closes the prompt and
    /// leaves the applied filter alone. `enter` applies the trimmed text as the
    /// filter, where empty text removes it, and resets the body scroll. Backspace
    /// and characters without Ctrl or Alt edit the text; other keys are ignored.
    ///
    /// # Errors
    ///
    /// Returns the store's error when reloading the chain fails.
    fn handle_filter_key(&mut self, store: &Store, key: KeyEvent) -> Result<()> {
        let Some(input) = self.filter_input.as_mut() else {
            return Ok(());
        };
        match key.code {
            KeyCode::Esc => self.filter_input = None,
            KeyCode::Enter => {
                let text = input.trim().to_string();
                self.filter = if text.is_empty() { None } else { Some(text) };
                self.filter_input = None;
                self.body_scroll = 0;
                self.apply_filter();
                self.reload_chain(store)?;
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(c)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                input.push(c)
            }
            _ => {}
        }
        Ok(())
    }

    /// The first line and the line count of message `idx` in the list,
    /// counting the day rule directly above it when it is the first message
    /// of its day, so scrolling up to it shows its day.
    pub fn message_span(&self, idx: usize) -> Option<(usize, usize)> {
        let mut line = 0;
        let mut rule: Option<usize> = None;
        for row in &self.rows {
            match *row {
                ListRow::Day(_) => rule = Some(line),
                ListRow::Message(i) if i == idx => {
                    let start = rule.unwrap_or(line);
                    return Some((start, line + 2 - start));
                }
                ListRow::Message(_) => rule = None,
            }
            line += row.lines();
        }
        None
    }

    /// The message drawn on `line` of the list, or `None` for a day rule or a
    /// line past the end.
    pub fn message_at_line(&self, line: usize) -> Option<usize> {
        let mut start = 0;
        for row in &self.rows {
            let end = start + row.lines();
            if line < end {
                return match *row {
                    ListRow::Message(i) => Some(i),
                    ListRow::Day(_) => None,
                };
            }
            start = end;
        }
        None
    }

    /// The lines the agent at `idx` takes in the agents box: its name row,
    /// its prefix and last-seen row, its task row when it has a task, and a
    /// blank row after it unless it is the last.
    pub fn agent_lines(&self, idx: usize) -> usize {
        let Some(agent) = self.agents.get(idx) else {
            return 0;
        };
        let task = usize::from(agent.task.is_some());
        let gap = usize::from(idx + 1 < self.agents.len());
        2 + task + gap
    }

    /// The agent drawn on `line` of the agents box, gaps included.
    pub fn agent_at_line(&self, line: usize) -> Option<usize> {
        let mut start = 0;
        for idx in 0..self.agents.len() {
            let end = start + self.agent_lines(idx);
            if line < end {
                return Some(idx);
            }
            start = end;
        }
        None
    }

    /// Keeps each list's selection in view, the body scroll within the body,
    /// and focus on a pane the layout shows. The run loop calls this with the
    /// frame's `Areas` before drawing, so the offsets match the rectangles
    /// that are about to be drawn and that clicks will be tested against. It
    /// also records the layout mode the keys depend on.
    ///
    /// The body scroll is clamped so the last body row can reach the top of
    /// the body area and no further. The row count is the number of lines
    /// `markdown::render` gives at the body width, which is what `view` draws.
    pub fn sync_offsets(&mut self, areas: &Areas) {
        self.mode = areas.mode;
        if !self.panes().contains(&self.pane) {
            self.pane = self.panes()[0];
        }
        self.channel_offset = keep_in_view(
            self.channel_offset,
            (self.channel_idx, 1),
            self.channels.len(),
            areas.channels.inner.height,
        );
        let agent_start: usize = (0..self.agent_idx).map(|i| self.agent_lines(i)).sum();
        let agent_total: usize = (0..self.agents.len()).map(|i| self.agent_lines(i)).sum();
        self.agent_offset = keep_in_view(
            self.agent_offset,
            (agent_start, self.agent_lines(self.agent_idx).max(1)),
            agent_total,
            areas.agents.inner.height,
        );
        let total: usize = self.rows.iter().map(|r| r.lines()).sum();
        let span = self.message_span(self.message_idx).unwrap_or((0, 0));
        self.message_offset = keep_in_view(
            self.message_offset,
            span,
            total,
            areas.messages.inner.height,
        );
        let rows = self.chain.last().map_or(0, |selected| {
            markdown::render(&selected.body, areas.reader_body.width, &self.theme).len()
        });
        let rows = u16::try_from(rows).unwrap_or(u16::MAX);
        self.body_scroll = self.body_scroll.min(rows.saturating_sub(1));
    }

    /// Applies a left click or a scroll-wheel notch; other mouse events are
    /// ignored. Positions are tested against `areas`, the rectangles of the
    /// frame on screen, so a click lands on what the user sees.
    ///
    /// # Errors
    ///
    /// Returns the store's error when the action the mouse event ran, such as
    /// selecting a channel, fails to reload.
    pub fn handle_mouse(&mut self, store: &Store, event: MouseEvent, areas: &Areas) -> Result<()> {
        let at = Position::new(event.column, event.row);
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => self.click(store, at, areas),
            MouseEventKind::ScrollDown => self.wheel(store, at, areas, 1),
            MouseEventKind::ScrollUp => self.wheel(store, at, areas, -1),
            _ => Ok(()),
        }
    }

    /// A left click. The keymap bar runs its entry's key in any mode. With
    /// an overlay open the click goes to that overlay: it focuses a compose
    /// field, is ignored by the filter prompt, and closes help when it lands
    /// outside it. A click outside the compose form or the filter prompt does
    /// nothing, so a stray click cannot discard a draft. Next come toasts,
    /// the header's inbox count and a sidebar overlay, which a click outside
    /// closes. Otherwise it focuses the pane under it and selects the row it
    /// hits; an ancestor line in the reader selects that message.
    fn click(&mut self, store: &Store, at: Position, areas: &Areas) -> Result<()> {
        if let Some(placed) = areas.bar_entry_at(at) {
            return self.handle_key(store, placed.entry.key);
        }
        self.status = None;
        if let Some(help) = areas.help.filter(|_| self.show_help) {
            if !help.frame.outer.contains(at) {
                self.show_help = false;
            }
            return Ok(());
        }
        if let Some(compose) = self.compose.as_mut() {
            if let Some(field) = areas.compose.and_then(|c| c.field_at(at)) {
                compose.field = field;
            }
            return Ok(());
        }
        if self.filter_input.is_some() {
            return Ok(());
        }
        if let Some(toast) = areas
            .toasts
            .iter()
            .position(|r| r.contains(at))
            .and_then(|i| self.toasts.get(i))
        {
            let (channel, id) = (toast.channel.clone(), toast.message_id);
            return self.jump_to(store, &channel, id);
        }
        if areas.header_inbox.is_some_and(|r| r.contains(at)) {
            return self.open_oldest_for_human(store);
        }
        if areas.sidebar_overlay
            && !areas.channels.outer.contains(at)
            && !areas.agents.outer.contains(at)
        {
            self.toggle_sidebar();
            return Ok(());
        }
        if let Some(&(_, id)) = areas.ancestors.iter().find(|(r, _)| r.contains(at)) {
            let Some(channel) = self.current_channel().map(str::to_string) else {
                return Ok(());
            };
            return self.jump_to(store, &channel, id);
        }
        let Some(pane) = pane_at(areas, at) else {
            return Ok(());
        };
        self.pane = pane;
        match pane {
            Pane::Channels => {
                let row = line_at(areas.channels.inner, at, self.channel_offset);
                if let Some(idx) = row.filter(|&i| i < self.channels.len() && i != self.channel_idx)
                {
                    self.select_channel(store, idx)?;
                }
            }
            Pane::Agents => {
                let line = line_at(areas.agents.inner, at, self.agent_offset);
                if let Some(idx) = line.and_then(|l| self.agent_at_line(l)) {
                    self.agent_idx = idx;
                }
            }
            Pane::Messages => {
                let line = line_at(areas.messages.inner, at, self.message_offset);
                if let Some(idx) = line
                    .and_then(|l| self.message_at_line(l))
                    .filter(|&i| i != self.message_idx)
                {
                    self.select_message(store, idx)?;
                    self.open_selected(store)?;
                }
            }
            Pane::Body => {}
        }
        Ok(())
    }

    /// Selects the oldest message in the selected channel that the human has
    /// not opened, as a click on the header's inbox count asks.
    ///
    /// # Errors
    ///
    /// Returns the store's error when a reload fails.
    fn open_oldest_for_human(&mut self, store: &Store) -> Result<()> {
        let Some(channel) = self.current_channel().map(str::to_string) else {
            return Ok(());
        };
        let oldest = self
            .unfiltered
            .iter()
            .rev()
            .find(|m| m.human_unopened)
            .map(|m| m.summary.id);
        match oldest {
            Some(id) => self.jump_to(store, &channel, id),
            None => Ok(()),
        }
    }

    /// A scroll-wheel notch over a list moves its selection by one; over the
    /// reader it scrolls the body. Ignored while an overlay is open.
    fn wheel(&mut self, store: &Store, at: Position, areas: &Areas, delta: i32) -> Result<()> {
        let overlay = self.show_help || self.compose.is_some() || self.filter_input.is_some();
        match pane_at(areas, at) {
            Some(pane) if !overlay => self.move_in(store, pane, delta),
            _ => Ok(()),
        }
    }
}

/// The message list for `messages`, newest first, with a day rule before the
/// first message of each local date. A time that does not parse keeps the
/// day of the message above it.
fn list_rows(messages: &[ChannelMessage]) -> Vec<ListRow> {
    let mut rows = Vec::with_capacity(messages.len() + 4);
    let mut day = None;
    for (i, m) in messages.iter().enumerate() {
        let date = text::local_date(&m.summary.created_at);
        if date.is_some() && date != day {
            day = date;
            if let Some(d) = date {
                rows.push(ListRow::Day(d));
            }
        }
        rows.push(ListRow::Message(i));
    }
    rows
}

/// The pane whose rectangle contains `at`. A hidden pane has an empty
/// rectangle, so it is never hit.
fn pane_at(areas: &Areas, at: Position) -> Option<Pane> {
    [
        (areas.channels.outer, Pane::Channels),
        (areas.agents.outer, Pane::Agents),
        (areas.messages.outer, Pane::Messages),
        (areas.reader.outer, Pane::Body),
    ]
    .into_iter()
    .find(|(rect, _)| rect.contains(at))
    .map(|(_, pane)| pane)
}

/// The line drawn at `at` in a list whose lines start at `inner.y` and show
/// from line `offset`, or `None` when `at` is outside the lines.
fn line_at(inner: Rect, at: Position, offset: usize) -> Option<usize> {
    inner
        .contains(at)
        .then(|| offset + usize::from(at.y - inner.y))
}

/// The offset that shows the selected item, which starts at line `span.0` and
/// takes `span.1` lines, in a `len`-line list `height` rows tall, moving
/// `offset` as little as possible. The list is kept full when it shrinks. An
/// item taller than the view shows from its start.
fn keep_in_view(offset: usize, span: (usize, usize), len: usize, height: u16) -> usize {
    let height = usize::from(height);
    let (start, lines) = span;
    let offset = offset.min(len.saturating_sub(height));
    if start < offset {
        start
    } else if height > 0 && start + lines > offset + height {
        (start + lines).saturating_sub(height).min(start)
    } else {
        offset
    }
}

/// `idx` moved by `delta` and kept within `0..len`.
///
/// # Panics
///
/// Panics when `len` is 0, because the range is then empty. Callers return
/// before calling it for an empty list.
fn step(idx: usize, delta: i32, len: usize) -> usize {
    let next = i64::try_from(idx).unwrap_or(0) + i64::from(delta);
    let max = i64::try_from(len).unwrap_or(1) - 1;
    usize::try_from(next.clamp(0, max)).unwrap_or(0)
}
/// Tests for the reducer: key, mouse and store-event handling on an in-memory
/// store. Rendering is covered in `view`.
#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::Rect;

    use super::{App, ComposeField, ListRow, Pane, list_rows};
    use crate::store::{
        ChannelMessage, Importance, MessageSummary, NewMessage, Recipients, Sender, Store,
    };
    use crate::tui::bar_click::BarClickGuard;
    use crate::tui::layout::{self, Areas, Mode};

    /// A key press of `c` with no modifiers.
    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    /// Channel `repo` with agents `a` and `b` and two messages: `first` from `a` to
    /// `b` (normal, body `body one`), then `second` from `b` to `a` (urgent, body
    /// `body two`). The newest, `second`, is selected on load. Returns the store
    /// and the two agent names, `a` first.
    fn seeded() -> (Store, String, String) {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        let b = store.register_agent("repo", "b", None, None).unwrap().name;
        store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "first",
                    "body one",
                ),
            )
            .unwrap();
        store
            .send_message(
                "repo",
                &NewMessage {
                    importance: Importance::Urgent,
                    ..NewMessage::new(
                        Sender::Agent(b.clone()),
                        Recipients::named(vec![a.clone()]),
                        "second",
                        "body two",
                    )
                },
            )
            .unwrap();
        (store, a, b)
    }

    /// Case: `load` selects the first channel and its newest message and loads
    /// that message's chain. Fixture: `seeded`.
    #[test]
    fn loads_channels_and_newest_message_first() {
        let (store, _, _) = seeded();
        let app = App::load(&store).unwrap();
        assert_eq!(app.channels[0].name, "repo");
        assert_eq!(app.messages[0].summary.subject, "second");
        assert_eq!(app.chain.last().unwrap().body, "body two");
    }

    /// Case: focus starts on the channel list, `tab` goes round the four
    /// panes of the wide layout in order, `j` and `k` in the message list
    /// move the message selection and load the chain, and `q` sets `quit`.
    /// Fixture: `seeded`.
    #[test]
    fn navigation_moves_selection_and_pane() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        assert_eq!(app.pane, Pane::Channels);
        let mut seen = Vec::new();
        for _ in 0..4 {
            tab(&store, &mut app, 1);
            seen.push(app.pane);
        }
        assert_eq!(
            seen,
            [Pane::Agents, Pane::Messages, Pane::Body, Pane::Channels]
        );
        app.pane = Pane::Messages;
        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(app.message_idx, 1);
        assert_eq!(app.chain.last().unwrap().summary.subject, "first");
        app.handle_key(&store, key('k')).unwrap();
        assert_eq!(app.message_idx, 0);
        app.handle_key(&store, key('q')).unwrap();
        assert!(app.quit);
    }

    /// Case: typing `fir` at the `/` prompt and pressing `enter` leaves only the
    /// matching message, and `esc` removes the filter. Fixture: `seeded`.
    #[test]
    fn filter_narrows_messages() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('/')).unwrap();
        for c in "fir".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(&store, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].summary.subject, "first");
        app.handle_key(&store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.messages.len(), 2);
    }

    /// Case: a message composed to agent `a` is sent from `human` and reaches
    /// that agent's inbox, and replying to it addresses the same recipient, as
    /// the store's reply rule does for a message the replier sent, prefixes the
    /// subject with `Re: ` and links `in_reply_to`. Fixture: `seeded`, with the
    /// compose form filled in by key presses.
    #[test]
    fn compose_sends_as_human_and_reply_links() {
        let (store, a, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('c')).unwrap();
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.field, ComposeField::To);
        for c in a.chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(&store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .unwrap();
        for c in "stop".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(&store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .unwrap();
        for c in "please pause".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(
            &store,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        )
        .unwrap();
        assert!(app.compose.is_none());
        let inbox = store.inbox("repo", &a, true, 10).unwrap();
        let sent = inbox.iter().find(|m| m.subject == "stop").unwrap();
        assert_eq!(sent.from, "human");

        // The newest message is now the one the human sent. Replying to it
        // pre-fills the link, addresses its recipient, and prefixes the subject.
        app.handle_key(&store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .unwrap();
        app.handle_key(&store, key('r')).unwrap();
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(app.messages[0].summary.from, "human");
        assert_eq!(compose.in_reply_to, Some(app.messages[0].summary.id));
        assert_eq!(compose.to, a);
        assert_eq!(compose.subject, "Re: stop");
    }

    /// Types `text` into the focused field of the open compose form.
    fn type_text(app: &mut App, store: &Store, text: &str) {
        for c in text.chars() {
            app.handle_key(store, key(c)).unwrap();
        }
    }

    /// Composes a message with the form, `to`, `subject` and `body` typed
    /// into its fields, and sends it with `ctrl-s`.
    fn compose_and_send(app: &mut App, store: &Store, to: &str, subject: &str, body: &str) {
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        app.handle_key(store, key('c')).unwrap();
        type_text(app, store, to);
        app.handle_key(store, tab).unwrap();
        type_text(app, store, subject);
        app.handle_key(store, tab).unwrap();
        type_text(app, store, body);
        app.handle_key(
            store,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        )
        .unwrap();
    }

    /// Case: the recipients field takes `human`, so the developer can write a
    /// note to the human recipient, and the message reaches no agent.
    /// Fixture: `seeded` and a message composed to `human`.
    #[test]
    fn compose_should_accept_human_as_a_recipient() {
        let (store, a, _) = seeded();
        let mut app = App::load(&store).unwrap();

        compose_and_send(&mut app, &store, "human", "note", "to self");

        assert!(app.compose.is_none(), "{:?}", app.status);
        assert_eq!(app.messages[0].summary.subject, "note");
        assert_eq!(app.messages[0].summary.to, vec!["human".to_string()]);
        assert_eq!(store.inbox("repo", &a, true, 10).unwrap().len(), 1);
    }

    /// Case: replying to the human's own broadcast to `all, human` pre-fills
    /// the same recipients, as the store's reply rule does, instead of
    /// widening or narrowing them. Fixture: `seeded` and a message composed to
    /// `all, human`, then `r` on it.
    #[test]
    fn reply_to_the_humans_own_message_should_address_its_recipients() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        compose_and_send(&mut app, &store, "all, human", "plan", "read this");
        assert!(app.compose.is_none(), "{:?}", app.status);

        app.handle_key(&store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .unwrap();
        app.handle_key(&store, key('r')).unwrap();

        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.to, "all, human");
    }

    /// Case: a reply to an agent goes to that agent, and the subject gets one
    /// `Re: ` even when the parent's prefix is in another letter case.
    /// Fixture: a message from `a` to `b` with subject `re: plan`, selected
    /// and replied to with `r`.
    #[test]
    fn reply_should_address_the_sender_and_not_stack_re_in_any_case() {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        let b = store.register_agent("repo", "b", None, None).unwrap().name;
        store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b]),
                    "re: plan",
                    "",
                ),
            )
            .unwrap();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .unwrap();

        app.handle_key(&store, key('r')).unwrap();

        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.to, a);
        assert_eq!(compose.subject, "Re: plan");
    }

    /// Case: after a new message is sent, applying the store event reloads the
    /// list and the selected message stays selected by id. Fixture: `seeded` with
    /// the older message selected and a third message sent from `a` to `b`.
    #[test]
    fn store_event_refreshes_without_losing_selection() {
        let (store, a, b) = seeded();
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Messages;
        app.handle_key(&store, key('j')).unwrap();
        let selected = app.messages[app.message_idx].summary.id;
        let mut events = store.subscribe();
        store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::named(vec![b]), "third", ""),
            )
            .unwrap();
        let event = events.try_recv().unwrap();
        app.on_event(&event, Instant::now());
        app.refresh(&store).unwrap();
        assert_eq!(app.messages.len(), 3);
        assert_eq!(app.messages[app.message_idx].summary.id, selected);
    }

    /// Case: sending to an unknown agent leaves the form open with its draft, puts
    /// the store's error on the status line and adds no message. Fixture:
    /// `seeded` with the recipient `nobody`.
    #[test]
    fn failed_send_keeps_compose_open_and_reports_the_error() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('c')).unwrap();
        for c in "nobody".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(&store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .unwrap();
        for c in "hello".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(&store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .unwrap();
        for c in "text".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(
            &store,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        )
        .unwrap();
        assert!(app.compose.is_some());
        assert_eq!(
            app.status,
            Some(crate::error::Error::UnknownAgent("nobody".into()).to_string())
        );
        assert_eq!(app.messages.len(), 2);
    }

    /// Case: applying and then removing a filter that matches the selected message
    /// keeps that message selected and its chain loaded. Fixture: `seeded` with the
    /// older message `first` selected and the filter `fir`.
    #[test]
    fn filter_changes_keep_the_selected_message() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Messages;
        app.handle_key(&store, key('j')).unwrap();
        let selected = app.messages[app.message_idx].summary.id;
        assert_eq!(app.messages[app.message_idx].summary.subject, "first");

        app.handle_key(&store, key('/')).unwrap();
        for c in "fir".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(&store, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.messages[app.message_idx].summary.id, selected);
        assert_eq!(app.chain.last().unwrap().summary.id, selected);

        app.handle_key(&store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.messages.len(), 2);
        assert_eq!(app.messages[app.message_idx].summary.id, selected);
        assert_eq!(app.chain.last().unwrap().summary.id, selected);
    }

    /// Case: a filter that hides the selected message selects the first remaining
    /// one. Fixture: `seeded` with `first` selected and the filter `sec`.
    #[test]
    fn filter_falls_back_to_the_first_message_when_the_selection_is_hidden() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Messages;
        app.handle_key(&store, key('j')).unwrap();
        app.handle_key(&store, key('/')).unwrap();
        for c in "sec".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(&store, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.message_idx, 0);
        assert_eq!(app.messages[0].summary.subject, "second");
    }

    /// Case: a Ctrl combination typed at the filter prompt adds no text. Fixture:
    /// `seeded` with the prompt open, `a` typed and then `ctrl-x`.
    #[test]
    fn control_keys_do_not_type_into_the_filter() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('/')).unwrap();
        app.handle_key(&store, key('a')).unwrap();
        app.handle_key(
            &store,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        )
        .unwrap();
        assert_eq!(app.filter_input.as_deref(), Some("a"));
    }

    /// Case: `j` in the channels pane switches channel and shows its first
    /// message, and a later store event in another channel leaves the selected
    /// channel alone. Fixture: `seeded` plus a `zeta` channel with one message, with
    /// the second `repo` message selected before moving to the channels pane.
    #[test]
    fn channels_pane_selects_a_channel_and_events_keep_it() {
        let (store, a, b) = seeded();
        let z = store.register_agent("zeta", "z", None, None).unwrap().name;
        store
            .send_message(
                "zeta",
                &NewMessage::new(Sender::Agent(z.clone()), Recipients::all(), "zmsg", ""),
            )
            .unwrap();
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Messages;
        assert_eq!(app.current_channel(), Some("repo"));

        // Select the second repo message, then go back to the channel list.
        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(app.message_idx, 1);
        for _ in 0..2 {
            app.handle_key(&store, KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
                .unwrap();
        }
        assert_eq!(app.pane, Pane::Channels);

        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(app.current_channel(), Some("zeta"));
        assert_eq!(app.message_idx, 0);
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].summary.subject, "zmsg");

        let mut events = store.subscribe();
        store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::named(vec![b]), "third", ""),
            )
            .unwrap();
        let event = events.try_recv().unwrap();
        app.on_event(&event, Instant::now());
        app.refresh(&store).unwrap();
        assert_eq!(app.current_channel(), Some("zeta"));
        assert_eq!(app.messages.len(), 1);
    }

    /// Case: movement, focus and reply keys do nothing on a store with no channels,
    /// and `c` leaves the form closed with the status `no channel selected`.
    /// Fixture: an empty store.
    #[test]
    fn keys_on_an_empty_store_do_not_panic() {
        let store = Store::open_in_memory().unwrap();
        let mut app = App::load(&store).unwrap();
        for code in [
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Tab,
            KeyCode::Enter,
            KeyCode::Char('r'),
        ] {
            app.handle_key(&store, KeyEvent::new(code, KeyModifiers::NONE))
                .unwrap();
        }
        assert!(app.compose.is_none());
        app.handle_key(&store, key('c')).unwrap();
        assert!(app.compose.is_none());
        assert_eq!(app.status.as_deref(), Some("no channel selected"));
    }

    /// Case: an error passed to `report` becomes the status text and the app does
    /// not quit. Fixture: an empty store and `Error::NotVisible(3)`.
    #[test]
    fn report_should_put_a_store_error_in_the_status_line() {
        let store = Store::open_in_memory().unwrap();
        let mut app = App::load(&store).unwrap();
        app.report(Err(crate::error::Error::NotVisible(3)));
        assert_eq!(
            app.status.as_deref(),
            Some("message 3 is not visible to this agent")
        );
        assert!(!app.quit);
    }

    /// Case: `report` with `Ok` keeps the existing status. Fixture: an empty store
    /// with the status `sent #1`.
    #[test]
    fn report_should_leave_the_status_alone_on_success() {
        let store = Store::open_in_memory().unwrap();
        let mut app = App::load(&store).unwrap();
        app.status = Some("sent #1".into());
        app.report(Ok(()));
        assert_eq!(app.status.as_deref(), Some("sent #1"));
    }

    /// Presses `Tab` `times` times, moving focus forward that many panes.
    fn tab(store: &Store, app: &mut App, times: usize) {
        for _ in 0..times {
            app.handle_key(store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
                .unwrap();
        }
    }

    /// Case: with the body pane focused, `j`, `k` and the arrows change
    /// `body_scroll` by one row and leave the message selection alone. Fixture:
    /// `seeded` with focus moved to the body.
    #[test]
    fn body_pane_j_and_k_scroll_the_body_and_keep_the_selection() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        tab(&store, &mut app, 3);
        assert_eq!(app.pane, Pane::Body);
        app.handle_key(&store, key('j')).unwrap();
        app.handle_key(&store, key('j')).unwrap();
        app.handle_key(&store, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.body_scroll, 3);
        assert_eq!(app.message_idx, 0);
        app.handle_key(&store, key('k')).unwrap();
        app.handle_key(&store, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.body_scroll, 1);
        assert_eq!(app.message_idx, 0);
    }

    /// Case: `k` at the top of the body leaves `body_scroll` at 0. Fixture:
    /// `seeded` with the body pane focused.
    #[test]
    fn body_scroll_stops_at_zero_when_scrolling_up() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Body;
        app.handle_key(&store, key('k')).unwrap();
        assert_eq!(app.body_scroll, 0);
    }

    /// Case: selecting another message, or reselecting a channel, sets `body_scroll`
    /// back to 0. Fixture: `seeded` with the body scrolled one row before each
    /// change. The channel change is `j` in the channels pane; with one channel
    /// that reselects it, which resets the scroll.
    #[test]
    fn changing_the_selection_resets_the_body_scroll() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Body;
        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(app.body_scroll, 1);
        // Messages pane: j moves the selection and clears the scroll.
        app.pane = Pane::Messages;
        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(app.message_idx, 1);
        assert_eq!(app.body_scroll, 0);

        // A channel change clears it too.
        app.pane = Pane::Body;
        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(app.body_scroll, 1);
        app.pane = Pane::Channels;
        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(app.body_scroll, 0);
    }

    /// Case: applying a filter sets `body_scroll` back to 0 even though the same
    /// message stays selected. Fixture: `seeded` with the body scrolled one row and
    /// the filter `s`, which matches both messages.
    #[test]
    fn applying_a_filter_resets_the_body_scroll() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Body;
        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(app.body_scroll, 1);
        app.handle_key(&store, key('/')).unwrap();
        app.handle_key(&store, key('s')).unwrap();
        app.handle_key(&store, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.body_scroll, 0);
    }

    /// Case: sending a message selects it and sets `body_scroll` back to 0.
    /// Fixture: `seeded` with the body scrolled one row, then a message composed
    /// to agent `a`.
    #[test]
    fn sending_a_message_resets_the_body_scroll() {
        let (store, a, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Body;
        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(app.body_scroll, 1);
        app.handle_key(&store, key('c')).unwrap();
        for c in a.chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        app.handle_key(&store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .unwrap();
        app.handle_key(&store, key('x')).unwrap();
        app.handle_key(
            &store,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        )
        .unwrap();
        assert!(app.compose.is_none());
        assert_eq!(app.body_scroll, 0);
    }

    /// The screen size the layout-dependent tests use.
    const SCREEN: Rect = Rect::new(0, 0, 120, 30);

    /// Lays out the screen and syncs the offsets, as the run loop does before
    /// each draw.
    fn areas_for(app: &mut App) -> Areas {
        let areas = layout::areas(SCREEN, app);
        app.sync_offsets(&areas);
        areas
    }

    /// A mouse event of `kind` at the cell `column`, `row`, with no modifiers.
    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// Sends a left click at `column`, `row` straight to `App::handle_mouse`.
    fn click(store: &Store, app: &mut App, areas: &Areas, column: u16, row: u16) {
        let event = mouse(MouseEventKind::Down(MouseButton::Left), column, row);
        app.handle_mouse(store, event, areas).unwrap();
    }

    /// Sends one wheel notch, down or up, at the top row of `rect`, one column
    /// in.
    fn wheel(store: &Store, app: &mut App, areas: &Areas, down: bool, rect: Rect) {
        let kind = if down {
            MouseEventKind::ScrollDown
        } else {
            MouseEventKind::ScrollUp
        };
        app.handle_mouse(store, mouse(kind, rect.x + 1, rect.y), areas)
            .unwrap();
    }

    /// `seeded` plus a `zeta` channel, which sorts after `repo`.
    fn two_channels() -> (Store, App) {
        let (store, _, _) = seeded();
        let z = store.register_agent("zeta", "z", None, None).unwrap().name;
        store
            .send_message(
                "zeta",
                &NewMessage::new(Sender::Agent(z), Recipients::all(), "zmsg", ""),
            )
            .unwrap();
        let app = App::load(&store).unwrap();
        (store, app)
    }

    /// `count` messages in `repo`, subjects `m01` up; the newest is first.
    fn many(count: usize) -> (Store, App) {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        for n in 1..=count {
            store
                .send_message(
                    "repo",
                    &NewMessage::new(
                        Sender::Agent(a.clone()),
                        Recipients::all(),
                        format!("m{n:02}"),
                        "",
                    ),
                )
                .unwrap();
        }
        let app = App::load(&store).unwrap();
        (store, app)
    }

    /// One message whose body is 40 short lines.
    fn long_body() -> (Store, App) {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        let body = (1..=40)
            .map(|i| format!("line {i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::all(), "long", &body),
            )
            .unwrap();
        let app = App::load(&store).unwrap();
        (store, app)
    }

    /// Case: a click on a channel row selects that channel and focuses the channels
    /// pane. Fixture: `two_channels` with focus on the messages pane and a click on
    /// the second row.
    #[test]
    fn clicking_a_channel_row_selects_it_and_focuses_the_pane() {
        let (store, mut app) = two_channels();
        let areas = areas_for(&mut app);
        let list = areas.channels.inner;
        click(&store, &mut app, &areas, list.x + 1, list.y + 1);
        assert_eq!(app.pane, Pane::Channels);
        assert_eq!(app.current_channel(), Some("zeta"));
        assert_eq!(app.messages[0].summary.subject, "zmsg");
    }

    /// Case: a click on a message row selects it, loads its chain and focuses the
    /// messages pane. Fixture: `seeded` with a click on the fourth line, the
    /// first of the second message under the day rule.
    #[test]
    fn clicking_a_message_row_selects_it_and_loads_its_chain() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        let areas = areas_for(&mut app);
        let list = areas.messages.inner;
        app.pane = Pane::Body;
        click(&store, &mut app, &areas, list.x + 1, list.y + 3);
        assert_eq!(app.pane, Pane::Messages);
        assert_eq!(app.message_idx, 1);
        assert_eq!(app.chain.last().unwrap().summary.subject, "first");
    }

    /// Case: a click in the message pane below the last row focuses the pane and
    /// leaves the selection. Fixture: `seeded` with a click on the sixth row of the
    /// list.
    #[test]
    fn clicking_below_the_last_row_only_focuses_the_pane() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        let areas = areas_for(&mut app);
        let list = areas.messages.inner;
        click(&store, &mut app, &areas, list.x + 1, list.y + 5);
        assert_eq!(app.pane, Pane::Messages);
        assert_eq!(app.message_idx, 0);
    }

    /// Case: a click in the right pane focuses the body. Fixture: `seeded`.
    #[test]
    fn clicking_the_body_pane_focuses_it() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        let areas = areas_for(&mut app);
        let body = areas.reader_body;
        click(&store, &mut app, &areas, body.x + 1, body.y);
        assert_eq!(app.pane, Pane::Body);
    }

    /// Case: after the list has scrolled, a click selects the message drawn under
    /// the pointer, not the one at that row of the whole list. Fixture: `many(40)`
    /// with the 36th message selected, then a click on the fourth visible row.
    #[test]
    fn clicking_a_scrolled_message_list_selects_the_row_under_the_pointer() {
        let (store, mut app) = many(40);
        app.pane = Pane::Messages;
        for _ in 0..35 {
            app.handle_key(&store, key('j')).unwrap();
        }
        let areas = areas_for(&mut app);
        let list = areas.messages.inner;
        // The selection's second line is the last visible line.
        let (start, lines) = app.message_span(35).unwrap();
        assert_eq!(app.message_offset, start + lines - usize::from(list.height));
        let expected = app.message_at_line(app.message_offset + 3).unwrap();
        click(&store, &mut app, &areas, list.x + 1, list.y + 3);
        assert_eq!(app.message_idx, expected);
        assert_eq!(
            app.chain.last().unwrap().summary.subject,
            app.messages[expected].summary.subject
        );
    }

    /// Case: moving the selection up past the top of the view scrolls the list so
    /// the selection is the first visible row. Fixture: `many(40)` moved down 35
    /// rows and back up 30, with `sync_offsets` after each batch of moves.
    #[test]
    fn sync_offsets_keeps_the_selected_message_in_view_when_moving_up() {
        let (store, mut app) = many(40);
        app.pane = Pane::Messages;
        for _ in 0..35 {
            app.handle_key(&store, key('j')).unwrap();
        }
        areas_for(&mut app);
        for _ in 0..30 {
            app.handle_key(&store, key('k')).unwrap();
        }
        areas_for(&mut app);
        assert_eq!(app.message_offset, app.message_span(5).unwrap().0);
    }

    /// Case: the wheel over the message list moves its selection by one and leaves
    /// focus where it was. Fixture: `seeded`, one notch down and one up.
    #[test]
    fn scroll_wheel_over_the_message_list_moves_the_selection() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        let areas = areas_for(&mut app);
        wheel(&store, &mut app, &areas, true, areas.messages.inner);
        assert_eq!(app.message_idx, 1);
        assert_eq!(app.chain.last().unwrap().summary.subject, "first");
        app.pane = Pane::Body;
        wheel(&store, &mut app, &areas, false, areas.messages.inner);
        assert_eq!(app.message_idx, 0);
        assert_eq!(app.pane, Pane::Body);
    }

    /// Case: the wheel over the channel list selects the next channel. Fixture:
    /// `two_channels`.
    #[test]
    fn scroll_wheel_over_the_channel_list_moves_the_selection() {
        let (store, mut app) = two_channels();
        let areas = areas_for(&mut app);
        wheel(&store, &mut app, &areas, true, areas.channels.inner);
        assert_eq!(app.current_channel(), Some("zeta"));
    }

    /// Case: the wheel over the right pane scrolls the body one row per notch and
    /// leaves the message selection alone. Fixture: `long_body`, two notches down
    /// and one up.
    #[test]
    fn scroll_wheel_over_the_body_scrolls_it() {
        let (store, mut app) = long_body();
        let areas = areas_for(&mut app);
        wheel(&store, &mut app, &areas, true, areas.reader_body);
        wheel(&store, &mut app, &areas, true, areas.reader_body);
        assert_eq!(app.body_scroll, 2);
        wheel(&store, &mut app, &areas, false, areas.reader_body);
        assert_eq!(app.body_scroll, 1);
        assert_eq!(app.message_idx, 0);
    }

    /// Case: a body scrolled far past its end is pulled back to its last line.
    /// Fixture: `long_body` (40 lines) with `body_scroll` set to 1000.
    #[test]
    fn sync_offsets_stops_the_body_at_its_last_line() {
        let (_store, mut app) = long_body();
        app.body_scroll = 1000;
        areas_for(&mut app);
        assert_eq!(app.body_scroll, 39);
    }

    /// Case: the scroll limit counts the rows a long line wraps to, not the number
    /// of lines. Fixture: a one-line body of 200 words, with `body_scroll` set to
    /// 1000.
    #[test]
    fn sync_offsets_counts_wrapped_body_rows() {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        // One line of 200 short words wraps to several rows in the body.
        let body = vec!["word"; 200].join(" ");
        store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::all(), "wide", &body),
            )
            .unwrap();
        let mut app = App::load(&store).unwrap();
        app.body_scroll = 1000;
        let areas = areas_for(&mut app);
        let rows = crate::tui::markdown::render(&body, areas.reader_body.width, &app.theme).len();
        assert!(rows > 1, "{rows}");
        assert_eq!(usize::from(app.body_scroll), rows - 1);
    }

    /// Case: a click on the `compose` bar entry opens the form. Fixture: `seeded`.
    #[test]
    fn clicking_a_bar_entry_performs_it() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        let areas = areas_for(&mut app);
        let compose = areas
            .keymap_entries
            .iter()
            .find(|e| e.entry.action == "compose")
            .unwrap();
        click(&store, &mut app, &areas, compose.area.x, compose.area.y);
        assert!(app.compose.is_some());
    }

    /// Case: a click on the `tab` entry of the compose bar moves to the subject
    /// field. Fixture: `seeded` with the form open.
    #[test]
    fn clicking_a_bar_entry_works_while_composing() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('c')).unwrap();
        let areas = areas_for(&mut app);
        let next = areas
            .keymap_entries
            .iter()
            .find(|e| e.entry.keys == "tab")
            .unwrap();
        click(&store, &mut app, &areas, next.area.x + 1, next.area.y);
        assert_eq!(app.compose.as_ref().unwrap().field, ComposeField::Subject);
    }

    /// Case: a click inside the body field focuses it. Fixture: `seeded` with the
    /// form open.
    #[test]
    fn clicking_a_compose_field_focuses_it() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('c')).unwrap();
        let areas = areas_for(&mut app);
        let body = areas.compose.unwrap().body.inner;
        click(&store, &mut app, &areas, body.x + 1, body.y);
        assert_eq!(app.compose.as_ref().unwrap().field, ComposeField::Body);
    }

    /// Case: clicks outside the form, including on a message row, keep the draft and
    /// change neither focus nor selection. Fixture: `seeded` with the form open and
    /// `bob` typed.
    #[test]
    fn clicking_outside_compose_keeps_the_draft() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('c')).unwrap();
        for c in "bob".chars() {
            app.handle_key(&store, key(c)).unwrap();
        }
        let areas = areas_for(&mut app);
        let list = areas.messages.inner;
        click(&store, &mut app, &areas, 1, 1);
        click(&store, &mut app, &areas, list.x + 1, list.y + 1);
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.to, "bob");
        assert_eq!(compose.field, ComposeField::To);
        assert_eq!((app.pane, app.message_idx), (Pane::Channels, 0));
    }

    /// Case: a click inside the help overlay keeps it open and a click outside
    /// closes it. Fixture: `seeded` with help open.
    #[test]
    fn clicking_outside_the_help_overlay_closes_it() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('?')).unwrap();
        let areas = areas_for(&mut app);
        let overlay = areas.help.unwrap().frame.inner;
        click(&store, &mut app, &areas, overlay.x + 1, overlay.y);
        assert!(app.show_help);
        click(&store, &mut app, &areas, 1, 1);
        assert!(!app.show_help);
    }

    /// Case: the second click of a double-click on `reply` lands on the compose bar
    /// and is dropped, so nothing is sent. Fixture: `seeded` with the messages pane
    /// focused, a `BarClickGuard`, and the second click 150 ms after the first.
    #[test]
    fn double_clicking_reply_in_the_bar_does_not_send() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        let mut guard = BarClickGuard::default();
        let start = Instant::now();
        let areas = areas_for(&mut app);
        let reply = areas
            .keymap_entries
            .iter()
            .find(|e| e.entry.action == "reply")
            .unwrap()
            .area;
        let down = mouse(
            MouseEventKind::Down(MouseButton::Left),
            reply.x + 1,
            reply.y,
        );
        guard
            .handle_mouse(&mut app, &store, down, &areas, start)
            .unwrap();
        assert!(app.compose.is_some());
        // The second click of the double-click, against the redrawn bar.
        let areas = areas_for(&mut app);
        let later = start + Duration::from_millis(150);
        guard
            .handle_mouse(&mut app, &store, down, &areas, later)
            .unwrap();
        assert!(app.compose.is_some());
        assert_eq!(store.channel_messages("repo", 10).unwrap().len(), 2);
    }

    /// Double-clicks the bar entry named `action` through the guard, as the
    /// run loop would: the second click lands 150 ms later on the redrawn bar.
    fn double_click_bar(store: &Store, app: &mut App, action: &str) {
        let mut guard = BarClickGuard::default();
        let start = Instant::now();
        let areas = areas_for(app);
        let cell = areas
            .keymap_entries
            .iter()
            .find(|e| e.entry.action == action)
            .unwrap()
            .area;
        let down = mouse(MouseEventKind::Down(MouseButton::Left), cell.x + 1, cell.y);
        guard.handle_mouse(app, store, down, &areas, start).unwrap();
        let areas = areas_for(app);
        let later = start + Duration::from_millis(150);
        guard.handle_mouse(app, store, down, &areas, later).unwrap();
    }

    /// Case: a double-click on the `help` entry leaves help open instead of closing
    /// it again. Fixture: `seeded` and `double_click_bar`.
    #[test]
    fn double_clicking_help_in_the_bar_leaves_help_open() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        double_click_bar(&store, &mut app, "help");
        assert!(app.show_help);
    }

    /// Case: right clicks, button releases, drags and moves change nothing.
    /// Fixture: `seeded`, each event sent over the second message row.
    #[test]
    fn other_mouse_events_are_ignored() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        let areas = areas_for(&mut app);
        let list = areas.messages.inner;
        for kind in [
            MouseEventKind::Down(MouseButton::Right),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Moved,
        ] {
            app.handle_mouse(&store, mouse(kind, list.x + 1, list.y + 1), &areas)
                .unwrap();
        }
        assert_eq!((app.pane, app.message_idx), (Pane::Channels, 0));
    }

    /// Case: `?` opens help, `q`, `c` and `tab` do nothing while it is open, and `?`
    /// or `esc` closes it. Fixture: `seeded`.
    #[test]
    fn help_key_opens_the_overlay_and_other_keys_are_ignored_until_it_closes() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('?')).unwrap();
        assert!(app.show_help);
        app.handle_key(&store, key('q')).unwrap();
        app.handle_key(&store, key('c')).unwrap();
        app.handle_key(&store, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .unwrap();
        assert!(!app.quit);
        assert!(app.compose.is_none());
        assert_eq!(app.pane, Pane::Channels);
        app.handle_key(&store, key('?')).unwrap();
        assert!(!app.show_help);
        app.handle_key(&store, key('?')).unwrap();
        app.handle_key(&store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert!(!app.show_help);
    }

    /// Case: `?` is text in the filter prompt and the compose form and does not open
    /// help. Fixture: `seeded`, with each input opened in turn.
    #[test]
    fn question_mark_types_into_compose_and_the_filter() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('/')).unwrap();
        app.handle_key(&store, key('?')).unwrap();
        assert_eq!(app.filter_input.as_deref(), Some("?"));
        app.handle_key(&store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        app.handle_key(&store, key('c')).unwrap();
        app.handle_key(&store, key('?')).unwrap();
        assert_eq!(app.compose.as_ref().unwrap().to, "?");
        assert!(!app.show_help);
    }

    /// A list entry with id `id` sent at the RFC 3339 time `at`.
    fn listed(id: i64, at: &str) -> ChannelMessage {
        ChannelMessage {
            summary: MessageSummary {
                id,
                from: "a--x".into(),
                to: vec!["b--y".into()],
                subject: format!("m{id}"),
                importance: Importance::Normal,
                in_reply_to: None,
                reply_expected: true,
                created_at: at.into(),
                read: false,
            },
            unread: 0,
            human_unopened: false,
        }
    }

    /// Case: a day rule comes before the first message of each date, rules
    /// take one line and messages two, a rule's line selects nothing, and a
    /// message's span takes in the rule above it. Fixture: two messages on
    /// 2026-10-21 and one on 2026-10-20, newest first, at noon UTC so the
    /// local dates differ in any zone.
    #[test]
    fn list_rows_should_put_a_day_rule_before_each_date() {
        let messages = [
            listed(3, "2026-10-21T12:00:00Z"),
            listed(2, "2026-10-21T11:00:00Z"),
            listed(1, "2026-10-20T12:00:00Z"),
        ];
        let rows = list_rows(&messages);
        assert!(matches!(
            rows.as_slice(),
            [
                ListRow::Day(_),
                ListRow::Message(0),
                ListRow::Message(1),
                ListRow::Day(_),
                ListRow::Message(2),
            ]
        ));
        let store = Store::open_in_memory().unwrap();
        let mut app = App::load(&store).unwrap();
        app.messages = messages.to_vec();
        app.rows = rows;
        assert_eq!(app.message_at_line(5), None);
        assert_eq!(app.message_at_line(6), Some(2));
        assert_eq!(app.message_span(2), Some((5, 3)));
        assert_eq!(app.message_span(1), Some((3, 2)));
    }

    /// Case: the agents box lists the most recently seen agent first.
    /// Fixture: `seeded`, then agent `a` seen again.
    #[test]
    fn agents_should_be_listed_most_recently_seen_first() {
        let (store, a, _) = seeded();
        // Times are stored to the millisecond and ties sort by name, so the
        // touch has to land in a later millisecond than `b`'s registration.
        std::thread::sleep(Duration::from_millis(5));
        store.touch_agent("repo", &a).unwrap();
        let app = App::load(&store).unwrap();
        assert_eq!(app.agents[0].name, a);
    }

    /// Case: `enter` on an agent limits the list to mail it sent or received
    /// and `esc` brings the rest back. Fixture: `seeded` plus agent `c`
    /// writing to `b`, with `a` selected in the agents box.
    #[test]
    fn enter_on_an_agent_should_filter_its_mail_and_esc_should_clear_it() {
        let (store, a, b) = seeded();
        let c = store.register_agent("repo", "c", None, None).unwrap().name;
        store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(c), Recipients::named(vec![b]), "cb", ""),
            )
            .unwrap();
        let mut app = App::load(&store).unwrap();
        app.pane = Pane::Agents;
        app.agent_idx = app.agents.iter().position(|x| x.name == a).unwrap();

        app.handle_key(&store, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();

        let subjects: Vec<&str> = app
            .messages
            .iter()
            .map(|m| m.summary.subject.as_str())
            .collect();
        assert_eq!(subjects, ["second", "first"]);
        assert_eq!(app.pane, Pane::Messages);
        app.handle_key(&store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.messages.len(), 3);
    }

    /// Two messages from agent `a` to the human, `h1` then `h2`, in `repo`.
    fn mail_for_human() -> (Store, App) {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        for subject in ["h1", "h2"] {
            store
                .send_message(
                    "repo",
                    &NewMessage::new(Sender::Agent(a.clone()), Recipients::human(), subject, ""),
                )
                .unwrap();
        }
        let app = App::load(&store).unwrap();
        (store, app)
    }

    /// The subjects of the messages the human has not opened, newest first.
    fn unopened(app: &App) -> Vec<String> {
        app.messages
            .iter()
            .filter(|m| m.human_unopened)
            .map(|m| m.summary.subject.clone())
            .collect()
    }

    /// Case: the selection `load` makes opens nothing, and selecting a
    /// message with `j` opens it for the human. Fixture: `mail_for_human`.
    #[test]
    fn selecting_mail_for_the_human_should_open_it_and_load_should_not() {
        let (store, mut app) = mail_for_human();
        app.pane = Pane::Messages;
        assert_eq!(unopened(&app), ["h2", "h1"]);

        app.handle_key(&store, key('j')).unwrap();

        assert_eq!(unopened(&app), ["h2"]);
        assert_eq!(app.channels[0].human_unread, 1);
    }

    /// Case: in the narrow layout `j` does not open a message, `enter` opens
    /// the reader and the message, and `esc` returns to the list. Fixture:
    /// `mail_for_human` with the mode set to narrow.
    #[test]
    fn narrow_layout_should_open_on_enter_only() {
        let (store, mut app) = mail_for_human();
        // As `sync_offsets` does: the narrow layout hides the channels.
        app.mode = Mode::Narrow;
        app.pane = Pane::Messages;
        app.handle_key(&store, key('j')).unwrap();
        assert_eq!(unopened(&app), ["h2", "h1"]);

        app.handle_key(&store, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.pane, Pane::Body);
        assert_eq!(unopened(&app), ["h2"]);

        app.handle_key(&store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.pane, Pane::Messages);
    }

    /// Case: `u` jumps from the selected message to the next one the human
    /// has not opened, and opens it. Fixture: `mail_for_human`, `h2` selected.
    #[test]
    fn u_should_jump_to_the_next_unopened_message() {
        let (store, mut app) = mail_for_human();
        app.pane = Pane::Messages;
        app.handle_key(&store, key('u')).unwrap();
        assert_eq!(app.selected().unwrap().summary.subject, "h1");
        assert_eq!(unopened(&app), ["h2"]);
    }

    /// The `MessageSent` event for a message from `from` to `to` in `repo`,
    /// sent through `store` and read back from a subscriber.
    fn sent_event(
        store: &Store,
        from: Sender,
        to: Recipients,
        importance: Importance,
    ) -> crate::store::Event {
        let mut events = store.subscribe();
        store
            .send_message(
                "repo",
                &NewMessage {
                    importance,
                    ..NewMessage::new(from, to, "subject", "")
                },
            )
            .unwrap();
        events.try_recv().unwrap()
    }

    /// Case: mail to the human gets a toast without the bell, the human's own
    /// mail gets none, and urgent mail between agents gets a toast and the
    /// bell. Fixture: `seeded` and three messages.
    #[test]
    fn on_event_should_toast_mail_for_the_human_and_urgent_mail() {
        let (store, a, b) = seeded();
        let mut app = App::load(&store).unwrap();
        let now = Instant::now();

        let to_human = sent_event(
            &store,
            Sender::Agent(a.clone()),
            Recipients::human(),
            Importance::Normal,
        );
        app.on_event(&to_human, now);
        assert_eq!(app.toasts.len(), 1);
        assert!(!app.take_bell());

        let own = sent_event(
            &store,
            Sender::Human,
            Recipients::human(),
            Importance::Urgent,
        );
        app.on_event(&own, now);
        assert_eq!(app.toasts.len(), 1);

        let urgent = sent_event(
            &store,
            Sender::Agent(a),
            Recipients::named(vec![b]),
            Importance::Urgent,
        );
        app.on_event(&urgent, now);
        assert_eq!(app.toasts.len(), 2);
        assert!(app.toasts.get(0).unwrap().urgent);
        assert!(app.take_bell());
        assert!(!app.take_bell());
    }

    /// Case: a new agent puts `joined` with its name on the status line.
    /// Fixture: `seeded` and agent `c` registering.
    #[test]
    fn on_event_should_report_a_new_agent() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        let mut events = store.subscribe();
        let c = store.register_agent("repo", "c", None, None).unwrap().name;
        app.on_event(&events.try_recv().unwrap(), Instant::now());
        assert_eq!(app.status, Some(format!("+ {c} joined")));
    }

    /// Case: a click on a toast for mail in another channel switches to that
    /// channel and selects the message. Fixture: `two_channels` with `repo`
    /// selected and a message to the human sent in `zeta`.
    #[test]
    fn clicking_a_toast_should_select_its_message() {
        let (store, mut app) = two_channels();
        let z = store.list_agents("zeta").unwrap()[0].name.clone();
        let mut events = store.subscribe();
        let sent = store
            .send_message(
                "zeta",
                &NewMessage::new(Sender::Agent(z), Recipients::human(), "ping", ""),
            )
            .unwrap();
        app.on_event(&events.try_recv().unwrap(), Instant::now());
        app.refresh(&store).unwrap();
        let areas = areas_for(&mut app);
        let toast = areas.toasts[0];

        click(&store, &mut app, &areas, toast.x + 2, toast.y + 1);

        assert_eq!(app.current_channel(), Some("zeta"));
        assert_eq!(app.selected().unwrap().summary.id, sent.id);
        assert!(!app.selected().unwrap().human_unopened);
    }

    /// Case: a click on the header's inbox count selects the oldest message
    /// the human has not opened. Fixture: `mail_for_human`.
    #[test]
    fn clicking_the_inbox_count_should_open_the_oldest_mail_for_the_human() {
        let (store, mut app) = mail_for_human();
        let areas = areas_for(&mut app);
        let inbox = areas.header_inbox.unwrap();

        click(&store, &mut app, &areas, inbox.x, inbox.y);

        assert_eq!(app.selected().unwrap().summary.subject, "h1");
        assert_eq!(unopened(&app), ["h2"]);
    }

    /// Case: `s` shows the sidebar over the list in the compact layout and
    /// focuses the channels, a second `s` hides it, and in the wide layout
    /// `s` does nothing. Fixture: `seeded`.
    #[test]
    fn s_should_toggle_the_sidebar_outside_the_wide_layout() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.handle_key(&store, key('s')).unwrap();
        assert!(!app.sidebar_open);

        app.mode = Mode::Compact;
        app.handle_key(&store, key('s')).unwrap();
        assert!(app.sidebar_open);
        assert_eq!(app.pane, Pane::Channels);
        app.handle_key(&store, key('s')).unwrap();
        assert!(!app.sidebar_open);
        assert_eq!(app.pane, Pane::Messages);
    }

    /// Case: an hour after the agents were last seen both are away, and an
    /// agent with an events stream open counts as active and online until
    /// the stream closes. Fixture: `seeded` with the clock moved an hour on
    /// and a stream opened for `a`.
    #[test]
    fn a_watching_agent_should_count_as_active_whenever_it_was_last_seen() {
        let (store, a, _) = seeded();
        let mut app = App::load(&store).unwrap();
        app.tick(crate::tui::Now {
            instant: Instant::now(),
            wall: chrono::Utc::now() + chrono::TimeDelta::hours(1),
        });
        assert_eq!(app.online(), 0);

        store.watch_opened("repo", &a);
        app.refresh(&store).unwrap();

        let agent = app.agents.iter().find(|x| x.name == a).unwrap();
        assert_eq!(app.presence(agent), crate::tui::text::Presence::Active);
        assert_eq!(app.online(), 1);

        store.watch_closed("repo", &a);
        app.refresh(&store).unwrap();
        assert_eq!(app.online(), 0);
    }

    /// Case: focus starts on the channel list in the wide layout, and moves
    /// to the message list in a layout that hides the channels. Fixture:
    /// `seeded`, laid out at 120 by 30 and at 90 by 24.
    #[test]
    fn focus_should_start_on_the_channels_unless_they_are_hidden() {
        let (store, _, _) = seeded();
        let mut app = App::load(&store).unwrap();
        areas_for(&mut app);
        assert_eq!(app.pane, Pane::Channels);

        let mut app = App::load(&store).unwrap();
        let areas = layout::areas(Rect::new(0, 0, 90, 24), &app);
        app.sync_offsets(&areas);
        assert_eq!(app.pane, Pane::Messages);
    }
}
