//! Plain data the store takes and returns. Everything that implements
//! `Serialize` becomes the JSON an MCP tool returns, so its field names are
//! part of the tool contract. The `store` submodules build these values from
//! query rows; the MCP handlers, the events route and the TUI consume them.

use serde::{Deserialize, Serialize};

/// A channel row: one project's mail space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Channel {
    /// The row id that other tables reference.
    pub id: i64,
    /// The unique channel name. The store does not check it against
    /// `names::is_valid_channel_name`; the HTTP router and `setup` validate
    /// names before they reach the store.
    pub name: String,
}

/// A channel with its unread counts, for the TUI's channel list, header and
/// terminal title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChannelSummary {
    /// The channel name.
    pub name: String,
    /// Recipient rows in this channel with no `read_at`.
    pub unread: u32,
    /// Messages in this channel to the human that the human has not opened
    /// in the TUI (`to_human` set, `human_read_at` empty).
    pub human_unread: u32,
    /// The urgent ones among `human_unread`.
    pub human_urgent: u32,
}

/// A registered agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Agent {
    /// The full name, `<prefix>--<role>`. Unique within a channel.
    pub name: String,
    /// The role the agent gave when it registered, or the one it set later
    /// through `update_agent`. The name keeps the role it was registered
    /// with.
    pub role: String,
    /// What the agent says it is working on now, in its own words, when it
    /// supplied it.
    pub task: Option<String>,
    /// The client program, such as `claude-code`, when the agent supplied it.
    pub program: Option<String>,
    /// The model name, when the agent supplied it.
    pub model: Option<String>,
    /// When the agent registered, as an ISO 8601 UTC timestamp.
    pub registered_at: String,
    /// When the agent last made a call, as an ISO 8601 UTC timestamp. Equal to
    /// `registered_at` until the first call after registering.
    pub last_seen_at: String,
}

/// What an agent says about itself when it registers or updates its entry:
/// everything on the agent row except the name and the timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentProfile<'a> {
    /// The role, checked with `names::is_valid_role`. A new agent's name ends
    /// in it.
    pub role: &'a str,
    /// Free text saying what the agent is working on now. Empty or blank
    /// counts as no task.
    pub task: Option<&'a str>,
    /// The client program, such as `claude-code`.
    pub program: Option<&'a str>,
    /// The model name.
    pub model: Option<&'a str>,
}

impl<'a> AgentProfile<'a> {
    /// A profile with `role` and nothing else. Set the other fields on the
    /// result.
    pub fn new(role: &'a str) -> Self {
        AgentProfile {
            role,
            task: None,
            program: None,
            model: None,
        }
    }
}

/// Changes to an existing agent's entry, for `update_agent`. A field left
/// `None` keeps its current value. `task` set to an empty or blank string
/// clears the task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentUpdate<'a> {
    /// The new role, checked with `names::is_valid_role`. The name keeps the
    /// role it was registered with.
    pub role: Option<&'a str>,
    /// The new task; empty or blank clears it.
    pub task: Option<&'a str>,
    /// The new client program.
    pub program: Option<&'a str>,
    /// The new model name.
    pub model: Option<&'a str>,
}

/// How urgently the recipient should act: `normal` or `urgent`.
// schemars puts the doc comment above into the `send` tool's schema, which
// agents read, so the storage detail lives here: the `messages.importance`
// column stores the same two lowercase values.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Importance {
    /// Ordinary mail. The default. Handle it at the next natural pause.
    #[default]
    Normal,
    // The installed skill (`setup`) tells agents the same: act on urgent mail
    // before continuing the current task.
    /// Act on it before continuing your current task.
    Urgent,
}

impl Importance {
    /// The lowercase text stored in `messages.importance`, which the column's
    /// CHECK constraint limits to these two values.
    pub fn as_str(self) -> &'static str {
        match self {
            Importance::Normal => "normal",
            Importance::Urgent => "urgent",
        }
    }

    /// The inverse of `as_str`. Returns `None` for any other text.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "normal" => Some(Importance::Normal),
            "urgent" => Some(Importance::Urgent),
            _ => None,
        }
    }
}

/// Who sent a message. The human sender is the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sender {
    /// The human at the TUI. Stored with no sender id and shown as `human`.
    Human,
    /// An agent, by its full name. It must be registered in the channel.
    Agent(String),
}

/// Which agents receive a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRecipients {
    /// Every agent registered in the channel when the message is sent, except
    /// an agent sender. Agents that register later do not receive it.
    All,
    /// The listed agents, by full name. Each name must be registered in the
    /// channel. May be empty only when the human is a recipient.
    Named(Vec<String>),
}

/// Who receives a message: agents, the human at the TUI, or both. A message
/// must have at least one recipient, so `Named` with no names is valid only
/// when `human` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipients {
    /// The agents that get a recipient row and see the message in their inbox.
    pub agents: AgentRecipients,
    /// Whether the human is a recipient. Stored as `messages.to_human`; the
    /// human has no agent row, so no recipient row is written for it.
    pub human: bool,
}

impl Recipients {
    /// A broadcast to every other agent in the channel, without the human.
    pub fn all() -> Self {
        Recipients {
            agents: AgentRecipients::All,
            human: false,
        }
    }

    /// The named agents, without the human.
    pub fn named(names: Vec<String>) -> Self {
        Recipients {
            agents: AgentRecipients::Named(names),
            human: false,
        }
    }

    /// The human alone, with no agent recipients.
    pub fn human() -> Self {
        Recipients {
            agents: AgentRecipients::Named(Vec::new()),
            human: true,
        }
    }

    /// Recipients from the names a caller wrote, in the same words a summary's
    /// `to` uses: `human` sets `human`, `all` makes the message a broadcast and
    /// any other name is an agent. With `all` present the other agent names are
    /// dropped, because the broadcast already reaches them. The names are not
    /// checked here; `send_message` rejects an unknown agent and an empty
    /// result.
    pub fn from_names<I>(names: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        let mut human = false;
        let mut all = false;
        let mut agents = Vec::new();
        for name in names {
            let name = name.into();
            match name.as_str() {
                HUMAN => human = true,
                ALL => all = true,
                _ => agents.push(name),
            }
        }
        Recipients {
            agents: if all {
                AgentRecipients::All
            } else {
                AgentRecipients::Named(agents)
            },
            human,
        }
    }

    /// Whether nobody would receive the message: no agents named, no
    /// broadcast and not the human. `send_message` rejects such a message.
    pub fn is_empty(&self) -> bool {
        !self.human && matches!(&self.agents, AgentRecipients::Named(names) if names.is_empty())
    }
}

/// The name the human goes by: the sender name of a message from the TUI, and
/// the entry in `to` when the human is a recipient. The role `human` is
/// reserved, so no agent name can equal it.
pub const HUMAN: &str = "human";

/// The entry in `to` for a broadcast.
pub const ALL: &str = "all";

/// The longest subject `send_message` accepts, in characters after trimming.
/// A subject is one line that lists and watch lines show whole.
pub const MAX_SUBJECT_CHARS: usize = 200;

/// The longest task an agent can give, in characters after trimming. The
/// task is a few words that `list_agents` shows next to the name.
pub const MAX_TASK_CHARS: usize = 200;

/// The largest body `send_message` accepts, in bytes (64 KiB). Longer text
/// belongs in a file in the project, or split over several messages.
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// A message to send, as `send_message` takes it. `to` and `subject` are
/// `None` when the caller left them unset; with `in_reply_to` set the store
/// fills them from the parent message, and without it both are required. A
/// value the caller gave always wins over the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMessage {
    /// Who sends it.
    pub sender: Sender,
    /// Who receives it, or `None` to take the reply default.
    pub to: Option<Recipients>,
    /// The subject line, or `None` to take the reply default. It is trimmed and
    /// must not be empty once defaults are applied.
    pub subject: Option<String>,
    /// The message text. May be empty.
    pub body: String,
    /// How urgently the recipients should act.
    pub importance: Importance,
    /// The id of the message this one replies to, in the same channel.
    pub in_reply_to: Option<i64>,
    /// Whether the sender expects a reply. Agents are told not to reply to a
    /// message with `false`, such as a notice.
    pub reply_expected: bool,
}

impl NewMessage {
    /// A new message with explicit recipients and subject, normal importance,
    /// no parent and a reply expected. Set the other fields on the result.
    pub fn new(
        sender: Sender,
        to: Recipients,
        subject: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        NewMessage {
            sender,
            to: Some(to),
            subject: Some(subject.into()),
            body: body.into(),
            importance: Importance::Normal,
            in_reply_to: None,
            reply_expected: true,
        }
    }

    /// A reply to message `in_reply_to` with recipients and subject left unset,
    /// so `send_message` fills them from the parent. Normal importance and a
    /// reply expected.
    pub fn reply(sender: Sender, in_reply_to: i64, body: impl Into<String>) -> Self {
        NewMessage {
            sender,
            to: None,
            subject: None,
            body: body.into(),
            importance: Importance::Normal,
            in_reply_to: Some(in_reply_to),
            reply_expected: true,
        }
    }
}

/// One row of an inbox, channel view or search result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageSummary {
    /// The message id, increasing in send order.
    pub id: i64,
    /// An agent name or `human`.
    pub from: String,
    /// Agent names, or `["all"]` for a broadcast, followed by `human` when the
    /// human is a recipient.
    pub to: Vec<String>,
    /// The subject line, trimmed.
    pub subject: String,
    /// How urgently the recipients should act.
    pub importance: Importance,
    /// The id of the message this one replies to, in the same channel.
    pub in_reply_to: Option<i64>,
    /// Whether the sender expects a reply. `true` unless the sender said
    /// otherwise; messages stored before schema version 2 read as `true`.
    pub reply_expected: bool,
    /// When the message was sent, as an ISO 8601 UTC timestamp.
    pub created_at: String,
    /// Whether the viewing agent has read it. `false` in views with no agent and
    /// when the viewing agent is not a recipient.
    pub read: bool,
}

/// One row of the TUI's message list: the summary plus the read state across
/// all recipients, which no agent view carries. Not part of any MCP result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelMessage {
    /// The message as an agent view shows it, with `read` always false.
    pub summary: MessageSummary,
    /// Recipient rows for this message with no `read_at`. A message only to
    /// the human has none.
    pub unread: u32,
    /// Whether the message is to the human and the human has not opened it
    /// in the TUI yet.
    pub human_unopened: bool,
}

/// One agent recipient of a message and when it read it, for the TUI's
/// read receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// The recipient's full name.
    pub agent: String,
    /// When the agent read the message, as an ISO 8601 UTC timestamp, or
    /// `None` while it is unread.
    pub read_at: Option<String>,
}

/// One page of an agent's inbox, as the `inbox` tool returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InboxPage {
    /// The messages on this page, oldest first.
    pub messages: Vec<MessageSummary>,
    /// Whether more messages match after the last one on this page. The next
    /// page starts after that message's id.
    pub more: bool,
}

/// The unread mail an agent has above some id, as `Store::unread_backlog`
/// reports it: how many messages, and the highest id among them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreadBacklog {
    /// The number of unread messages.
    pub count: u64,
    /// The highest id among them.
    pub last_id: i64,
}

/// A summary plus the body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageDetail {
    // Flattened so the `read` tool's JSON is the summary fields plus `body`.
    /// The summary fields.
    #[serde(flatten)]
    pub summary: MessageSummary,
    /// The message text.
    pub body: String,
}

/// Tests for building `Recipients`.
#[cfg(test)]
mod tests {
    use super::{AgentRecipients, Recipients};

    /// Case: `human` sets the flag and other names stay agent names in order.
    /// Fixture: the names `b--y`, `human`, `c--z`.
    #[test]
    fn from_names_should_split_out_human() {
        let to = Recipients::from_names(["b--y", "human", "c--z"]);
        assert_eq!(
            to,
            Recipients {
                agents: AgentRecipients::Named(vec!["b--y".into(), "c--z".into()]),
                human: true,
            }
        );
    }

    /// Case: `all` makes a broadcast and drops the other agent names, keeping
    /// `human`. Fixture: the names `all`, `b--y`, `human`.
    #[test]
    fn from_names_should_treat_all_as_a_broadcast() {
        let to = Recipients::from_names(["all", "b--y", "human"]);
        assert_eq!(
            to,
            Recipients {
                agents: AgentRecipients::All,
                human: true,
            }
        );
    }

    /// Case: only a recipient set with no agents and no human is empty.
    /// Fixture: `named([])`, `human()` and `all()`.
    #[test]
    fn is_empty_should_need_no_agents_and_no_human() {
        assert!(Recipients::named(Vec::new()).is_empty());
        assert!(!Recipients::human().is_empty());
        assert!(!Recipients::all().is_empty());
    }
}
