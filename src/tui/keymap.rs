//! The keys the TUI handles, by context. `entries` is the one key list: the
//! keymap bar (placed by `layout`, drawn by `view`), clicks on the bar
//! (`App::click` sends an entry's `key` to `App::handle_key`) and the help
//! overlay (`GROUPS`, built from the same constants) all read these entries.
//! A label therefore cannot name a key the bar does not send, and the bar,
//! the help and a click cannot drift apart. The test
//! `every_entry_changes_state_in_its_context` checks that each entry listed
//! for a context does something in `App::handle_key`.
//!
//! `layout` calls `entries_for` and `is_pinned`, and `bar_click` calls `entries`;
//! `view` reads `GROUPS`, `HELP_LEFT_GROUPS` and `MOUSE`. This module reads `App` state
//! to pick the context and does not change it.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::app::{App, ComposeField, Pane};
use super::layout::Mode;

/// One key and what it does. `keys` is the label shown; `key` is the event a
/// click on the label sends to `App::handle_key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// The key as shown to the user, such as `ctrl-s` or `↓`.
    pub keys: &'static str,
    /// A word or two for what the key does, such as `send`.
    pub action: &'static str,
    /// The event `App::handle_key` receives when the user presses the key or
    /// clicks the entry.
    pub key: KeyEvent,
}

/// A named set of entries in the help overlay.
pub struct Group {
    /// The heading shown above the group.
    pub name: &'static str,
    /// The group's keys, in the order shown.
    pub entries: &'static [Entry],
}

/// An entry for `code` pressed with no modifiers.
const fn plain(keys: &'static str, action: &'static str, code: KeyCode) -> Entry {
    Entry {
        keys,
        action,
        key: KeyEvent::new(code, KeyModifiers::NONE),
    }
}

/// An entry for the character `c` pressed with Ctrl.
const fn ctrl(keys: &'static str, action: &'static str, c: char) -> Entry {
    Entry {
        keys,
        action,
        key: KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL),
    }
}

/// `j` and `k` as one bar entry. A click on it moves down, as `j` does.
const MOVE: Entry = plain("j/k", "move", KeyCode::Char('j'));
/// `j` or the down arrow, which `App::handle_key` treats the same: moves the
/// selection down, or scrolls the body down when the reader has focus.
const DOWN: Entry = plain("j ↓", "down", KeyCode::Char('j'));
/// `k` or the up arrow: the upward counterpart of `DOWN`.
const UP: Entry = plain("k ↑", "up", KeyCode::Char('k'));
/// `tab`: moves focus to the next pane on screen, wrapping.
const NEXT_PANE: Entry = plain("tab", "pane", KeyCode::Tab);
/// `shift-tab`: moves focus to the previous pane.
const PREV_PANE: Entry = plain("shift-tab", "pane back", KeyCode::BackTab);
/// `enter`: focuses the message list from the channels, and the reader from
/// the list. It is not listed when the reader already has focus.
const OPEN: Entry = plain("enter", "open", KeyCode::Enter);
/// `enter` in the agents box: limits the list to the selected agent's mail.
const AGENT_MAIL: Entry = plain("enter", "their mail", KeyCode::Enter);
/// `esc` in the narrow layout's reader: returns to the list.
const BACK: Entry = plain("esc", "back", KeyCode::Esc);
/// `esc` while the sidebar is shown over the list: hides it.
const CLOSE_SIDEBAR: Entry = plain("esc", "close", KeyCode::Esc);
/// `s` in the compact and narrow layouts: shows or hides the sidebar.
const SIDEBAR: Entry = plain("s", "sidebar", KeyCode::Char('s'));
/// `u`: selects the next message the human has not opened, or else the next
/// with unread recipients. Listed only when there is one.
const UNREAD: Entry = plain("u", "unread", KeyCode::Char('u'));
/// `c`: opens an empty compose form.
const COMPOSE: Entry = plain("c", "compose", KeyCode::Char('c'));
/// `r`: opens a compose form replying to the selected message. It is listed
/// only when the message list, after any filter, is not empty.
const REPLY: Entry = plain("r", "reply", KeyCode::Char('r'));
/// `/`: opens the filter prompt.
const FILTER: Entry = plain("/", "filter", KeyCode::Char('/'));
/// `esc`: removes the agent filter, or else the text filter. It is listed
/// only while one is applied.
const CLEAR_FILTER: Entry = plain("esc", "clear filter", KeyCode::Esc);
/// `q`: ends the TUI, which also ends `serve`.
const QUIT: Entry = plain("q", "quit", KeyCode::Char('q'));
/// `?`: opens the help overlay. `is_pinned` keeps it on the bar.
const HELP: Entry = plain("?", "help", KeyCode::Char('?'));

/// `?` while the help overlay is open: closes it.
const CLOSE_HELP: Entry = plain("?", "close", KeyCode::Char('?'));
/// `esc` while the help overlay is open: closes it.
const CLOSE_HELP_ESC: Entry = plain("esc", "close", KeyCode::Esc);

/// `tab` in the compose form: moves to the next field, wrapping from the body
/// to the recipients.
const NEXT_FIELD: Entry = plain("tab", "next field", KeyCode::Tab);
/// `enter` in the compose recipients or subject field: moves to the next field.
const ENTER_NEXT_FIELD: Entry = plain("enter", "next field", KeyCode::Enter);
/// `enter` in the compose body field: adds a line break.
const NEW_LINE: Entry = plain("enter", "new line", KeyCode::Enter);
/// `ctrl-u` in the compose form: toggles the message's urgent importance.
const URGENT: Entry = ctrl("ctrl-u", "urgent", 'u');
/// `ctrl-s` in the compose form: sends the message as `human`.
const SEND: Entry = ctrl("ctrl-s", "send", 's');
/// `esc` in the compose form: discards the draft and closes the form.
const CANCEL_COMPOSE: Entry = plain("esc", "cancel", KeyCode::Esc);

/// `enter` in the filter prompt: applies the typed text as the filter. An
/// empty text removes the filter.
const APPLY_FILTER: Entry = plain("enter", "apply", KeyCode::Enter);
/// `esc` in the filter prompt: closes the prompt and leaves the applied filter
/// as it was.
const CANCEL_FILTER: Entry = plain("esc", "cancel", KeyCode::Esc);

/// Every key, grouped by context, for the help overlay. The view draws the
/// first `HELP_LEFT_GROUPS` in the left column. The groups reuse the entry
/// constants above, so the help text and the bar share their labels.
pub const GROUPS: &[Group] = &[
    Group {
        name: "navigation",
        entries: &[
            DOWN, UP, NEXT_PANE, PREV_PANE, OPEN, AGENT_MAIL, BACK, SIDEBAR, HELP, QUIT,
        ],
    },
    Group {
        name: "message list",
        entries: &[COMPOSE, REPLY, FILTER, CLEAR_FILTER, UNREAD],
    },
    Group {
        name: "compose",
        entries: &[
            NEXT_FIELD,
            ENTER_NEXT_FIELD,
            NEW_LINE,
            URGENT,
            SEND,
            CANCEL_COMPOSE,
        ],
    },
    Group {
        name: "filter",
        entries: &[APPLY_FILTER, CANCEL_FILTER],
    },
];

/// How many of `GROUPS` the help overlay draws in its left column.
pub const HELP_LEFT_GROUPS: usize = 2;

/// Mouse actions for the help overlay: where to click and what it does.
pub const MOUSE: &[(&str, &str)] = &[
    ("click", "focus a pane, select a row"),
    ("wheel", "move or scroll"),
    ("click a key", "run it"),
    ("click a field", "edit it"),
    ("click a toast", "open its message"),
    ("click for you", "open your oldest mail"),
    ("click outside", "close help or sidebar"),
];

/// The keys that apply now, for the layout `app` was last drawn in. See
/// `entries_for`.
pub fn entries(app: &App) -> Vec<Entry> {
    entries_for(app, app.mode)
}

/// The keys that apply in layout `mode`: the help overlay, the compose form,
/// the filter prompt, or normal mode for the focused pane, in that order of
/// precedence, which is the order in which `App::handle_key` gives them the
/// keys. `layout::areas` passes the mode it is about to draw, so the bar
/// matches the frame.
///
/// In normal mode the list depends on the state: `enter` reads `their mail`
/// in the agents box and is left out in the reader; `esc` closes a sidebar
/// overlay, returns from the narrow reader, or clears a filter, and is left
/// out when it would do none of these; `r` needs a message, `u` an unread
/// one, and `s` a layout that hides the sidebar.
pub fn entries_for(app: &App, mode: Mode) -> Vec<Entry> {
    if app.show_help {
        return vec![CLOSE_HELP_ESC, CLOSE_HELP];
    }
    if let Some(compose) = &app.compose {
        let enter = if compose.field == ComposeField::Body {
            NEW_LINE
        } else {
            ENTER_NEXT_FIELD
        };
        return vec![NEXT_FIELD, enter, URGENT, SEND, CANCEL_COMPOSE];
    }
    if app.filter_input.is_some() {
        return vec![APPLY_FILTER, CANCEL_FILTER];
    }
    let mut entries = vec![MOVE, NEXT_PANE];
    match app.pane {
        Pane::Agents if !app.agents.is_empty() => entries.push(AGENT_MAIL),
        Pane::Agents | Pane::Body => {}
        Pane::Channels | Pane::Messages => entries.push(OPEN),
    }
    if app.sidebar_open && mode != Mode::Wide {
        entries.push(CLOSE_SIDEBAR);
    } else if mode == Mode::Narrow && app.pane == Pane::Body {
        entries.push(BACK);
    } else if app.filter.is_some() || app.agent_filter.is_some() {
        entries.push(CLEAR_FILTER);
    }
    entries.push(COMPOSE);
    if !app.messages.is_empty() {
        entries.push(REPLY);
    }
    entries.push(FILTER);
    if app.has_unread() {
        entries.push(UNREAD);
    }
    if mode != Mode::Wide {
        entries.push(SIDEBAR);
    }
    entries.extend([QUIT, HELP]);
    entries
}

/// Whether the bar keeps `entry` when it runs out of room: the `?` key, so
/// help is always one press or click away, and the `s` key, since the
/// narrow terminals that drop entries are the ones whose sidebar is hidden.
/// `s` is only listed where it applies, so pinning it never adds it.
/// `layout::areas` applies it when placing entries.
pub fn is_pinned(entry: &Entry) -> bool {
    matches!(entry.key.code, KeyCode::Char('?' | 's'))
}

/// Tests for the context-dependent key list, built on a seeded `App`.
#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::{Entry, entries};
    use crate::store::{NewMessage, Recipients, Sender, Store};
    use crate::tui::app::{App, Pane};
    use crate::tui::layout::Mode;

    /// Three channels and three messages in `repo`, with the middle channel
    /// and the middle message selected so `j` and `k` both move.
    fn seeded() -> (Store, App) {
        let store = Store::open_in_memory().unwrap();
        for channel in ["alpha", "repo", "zeta"] {
            store.register_agent(channel, "a", None, None).unwrap();
        }
        let a = store.register_agent("repo", "b", None, None).unwrap().name;
        // `#` cannot appear in generated agent names, so a `#` filter keeps
        // all three messages whatever the names are.
        for subject in ["#one", "#two", "#three"] {
            store
                .send_message(
                    "repo",
                    &NewMessage::new(Sender::Agent(a.clone()), Recipients::all(), subject, "text"),
                )
                .unwrap();
        }
        let mut app = App::load(&store).unwrap();
        app.channel_idx = app.channels.iter().position(|c| c.name == "repo").unwrap();
        app.refresh(&store).unwrap();
        app.message_idx = 1;
        app.refresh(&store).unwrap();
        (store, app)
    }

    /// The `App` fields a key can change, as one string. Two snapshots differ
    /// when a key did something.
    fn snapshot(app: &App) -> String {
        format!(
            "{:?} {:?}",
            (
                app.pane,
                app.channel_idx,
                app.message_idx,
                app.body_scroll,
                app.agent_idx,
                &app.agent_filter,
                app.sidebar_open,
            ),
            (
                app.show_help,
                &app.filter,
                &app.filter_input,
                &app.compose,
                &app.status,
                app.quit,
            )
        )
    }

    /// Puts a seeded `App` into one context.
    type Setup = fn(&Store, &mut App);

    /// Every context the bar has, each set up on a fresh seeded `App`.
    fn contexts() -> Vec<(&'static str, Setup)> {
        vec![
            ("channels", |_, app| app.pane = Pane::Channels),
            ("messages", |_, app| app.pane = Pane::Messages),
            ("body", |_, app| {
                app.pane = Pane::Body;
                app.body_scroll = 1;
            }),
            ("filtered", |store, app| {
                app.pane = Pane::Messages;
                app.filter_input = Some("#".into());
                app.handle_key(store, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                    .unwrap();
            }),
            ("filter prompt", |_, app| {
                app.filter_input = Some(String::new())
            }),
            ("compose", |store, app| {
                app.handle_key(store, super::COMPOSE.key).unwrap()
            }),
            ("compose body", |store, app| {
                app.pane = Pane::Messages;
                app.handle_key(store, super::REPLY.key).unwrap();
            }),
            ("agents", |_, app| app.pane = Pane::Agents),
            ("agent filter", |store, app| {
                app.pane = Pane::Agents;
                app.handle_key(store, super::AGENT_MAIL.key).unwrap();
            }),
            ("compact", |_, app| app.mode = Mode::Compact),
            ("sidebar overlay", |store, app| {
                app.mode = Mode::Compact;
                app.handle_key(store, super::SIDEBAR.key).unwrap();
            }),
            ("narrow reader", |_, app| {
                app.mode = Mode::Narrow;
                app.pane = Pane::Body;
            }),
            ("help", |store, app| {
                app.handle_key(store, super::HELP.key).unwrap()
            }),
        ]
    }

    /// The `action` of each entry, in order.
    fn actions(entries: &[Entry]) -> Vec<&'static str> {
        entries.iter().map(|e| e.action).collect()
    }

    /// The entries `keymap::entries` returns after the context called `name` in
    /// `contexts` is set up on a fresh `seeded` app.
    fn entries_in(name: &str) -> Vec<Entry> {
        let (store, mut app) = seeded();
        let (_, setup) = contexts().into_iter().find(|(n, _)| *n == name).unwrap();
        setup(&store, &mut app);
        entries(&app)
    }

    /// Case: normal mode, the filter prompt and the compose form each get their own
    /// entries. Fixture: the `messages`, `filter prompt` and `compose` contexts.
    #[test]
    fn normal_filter_prompt_and_compose_have_different_entries() {
        let normal = actions(&entries_in("messages"));
        let filter = actions(&entries_in("filter prompt"));
        let compose = actions(&entries_in("compose"));
        assert!(normal.contains(&"compose"), "{normal:?}");
        assert_eq!(filter, ["apply", "cancel"]);
        assert!(compose.contains(&"send"), "{compose:?}");
        assert_ne!(normal, compose);
        assert_ne!(filter, compose);
    }

    /// Case: `open` is listed for the channels pane and not for the body pane, and
    /// `reply` is listed in both. Fixture: the `channels` and `body` contexts.
    #[test]
    fn normal_entries_depend_on_the_focused_pane() {
        let channels = actions(&entries_in("channels"));
        let body = actions(&entries_in("body"));
        assert!(channels.contains(&"open"), "{channels:?}");
        assert!(channels.contains(&"reply"), "{channels:?}");
        assert!(!body.contains(&"open"), "{body:?}");
        assert!(body.contains(&"reply"), "{body:?}");
    }

    /// Case: a channel with no messages has no `reply` entry. Fixture: a store
    /// with one agent and no mail.
    #[test]
    fn reply_is_not_listed_without_a_message() {
        let store = Store::open_in_memory().unwrap();
        store.register_agent("repo", "a", None, None).unwrap();
        let app = App::load(&store).unwrap();
        assert!(!actions(&entries(&app)).contains(&"reply"));
    }

    /// Case: `enter` reads `their mail` in the agents box, and `esc` clears
    /// the agent filter once it is set. Fixture: the `agents` and `agent
    /// filter` contexts.
    #[test]
    fn agents_box_offers_their_mail_and_esc_clears_it() {
        assert!(actions(&entries_in("agents")).contains(&"their mail"));
        assert!(actions(&entries_in("agent filter")).contains(&"clear filter"));
    }

    /// Case: `s` is listed in the compact layout and not the wide one, an open
    /// sidebar lists `esc close`, and the narrow reader lists `esc back`.
    /// Fixture: the `messages`, `compact`, `sidebar overlay` and `narrow
    /// reader` contexts.
    #[test]
    fn layout_keys_follow_the_mode() {
        assert!(!actions(&entries_in("messages")).contains(&"sidebar"));
        assert!(actions(&entries_in("compact")).contains(&"sidebar"));
        assert!(actions(&entries_in("sidebar overlay")).contains(&"close"));
        assert!(actions(&entries_in("narrow reader")).contains(&"back"));
    }

    /// Case: `clear filter` appears once a filter is applied and not before.
    /// Fixture: the `filtered` and `messages` contexts.
    #[test]
    fn clear_filter_is_listed_only_while_a_filter_is_applied() {
        assert!(actions(&entries_in("filtered")).contains(&"clear filter"));
        assert!(!actions(&entries_in("messages")).contains(&"clear filter"));
    }

    /// Case: `enter` reads `next field` in the recipients field and `new line` in
    /// the body field. Fixture: the `compose` and `compose body` contexts.
    #[test]
    fn compose_enter_is_next_field_or_new_line_by_field() {
        assert!(actions(&entries_in("compose")).contains(&"next field"));
        assert!(actions(&entries_in("compose body")).contains(&"new line"));
    }

    /// Case: normal mode lists `help`, and the open overlay lists two `close`
    /// entries. Fixture: the `channels` and `help` contexts.
    #[test]
    fn help_is_listed_in_normal_mode_and_closes_the_overlay() {
        assert!(actions(&entries_in("channels")).contains(&"help"));
        assert_eq!(actions(&entries_in("help")), ["close", "close"]);
    }

    /// Case: pressing each listed entry's key changes the `App` state in the
    /// context it is listed for, so the bar never offers a key that does nothing.
    /// Fixture: every context from `contexts`, each set up afresh per entry.
    #[test]
    fn every_entry_changes_state_in_its_context() {
        for (name, setup) in contexts() {
            let (store, mut app) = seeded();
            setup(&store, &mut app);
            for entry in entries(&app) {
                let (store, mut app) = seeded();
                setup(&store, &mut app);
                let before = snapshot(&app);
                app.handle_key(&store, entry.key).unwrap();
                assert_ne!(
                    snapshot(&app),
                    before,
                    "{name}: {} {} did nothing",
                    entry.keys,
                    entry.action
                );
            }
        }
    }
}
