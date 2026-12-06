//! Message and recipient rows: sending, the inbox, reading, marking read,
//! search, reply chains, and the unscoped views the TUI uses. A message is
//! visible to an agent when the agent sent it or has a recipient row for it,
//! and every per-agent query is scoped by that rule. The human is a recipient
//! through the `to_human` column, not a recipient row, so a message only to
//! the human is visible to its sender alone among agents. The MCP tool
//! handlers call the per-agent methods, the events route calls
//! `unread_messages` and `unread_backlog`, the delivered route calls
//! `mark_delivered`, and the TUI calls `channel_messages`, `message_chain`,
//! `receipts` and `mark_human_read`. The human's opened state is the
//! `human_read_at` column, set only from the TUI. The reply defaults live here: `send_message` fills a
//! reply's unset recipients and subject from `reply_recipient_names` and
//! `reply_subject`, and the TUI pre-fills its reply form from the same two
//! functions, so a reply from an agent and one from the TUI follow one rule.
//! This file calls `channels` and `agents` to resolve ids and publishes an
//! `Event` through `Store::publish`.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension, params};

use super::{
    ALL, AgentRecipients, ChannelMessage, Event, HUMAN, Importance, InboxPage, MAX_BODY_BYTES,
    MAX_SUBJECT_CHARS, MessageDetail, MessageSummary, NewMessage, Receipt, Recipients, Sender,
    Store, UnreadBacklog, now, write_tx,
};
use crate::error::{Error, Result};

/// The start of every message query. It selects the columns `row_to_detail`
/// reads, summary fields then `body`, and leaves the `WHERE` clause to the
/// caller. `?1` is the viewing agent's id, or NULL for a view with no agent. The
/// `read` column is NULL when that agent has no recipient row for the message,
/// which `row_to_detail` turns into `false`.
const SUMMARY_SELECT: &str = "
    SELECT m.id,
           COALESCE(s.name, 'human'),
           m.broadcast,
           m.to_human,
           m.subject,
           m.importance,
           m.in_reply_to,
           m.reply_expected,
           m.created_at,
           (SELECT read_at IS NOT NULL FROM recipients r WHERE r.message_id = m.id AND r.agent_id = ?1),
           m.body
      FROM messages m
      LEFT JOIN agents s ON s.id = m.sender_id";

/// How a message row was addressed. `row_to_detail` reads it next to the
/// summary, and `fill_to` turns it into the summary's `to`.
#[derive(Debug, Clone, Copy)]
struct Addressing {
    /// The `broadcast` column: the message went to every other agent.
    broadcast: bool,
    /// The `to_human` column: the human is a recipient.
    to_human: bool,
}

/// Builds a `MessageDetail` from a row selected with `SUMMARY_SELECT`, and
/// returns how it was addressed. `to` is left empty because it needs a second
/// query; `fill_to` completes it.
fn row_to_detail(r: &rusqlite::Row<'_>) -> rusqlite::Result<(MessageDetail, Addressing)> {
    let addressing = Addressing {
        broadcast: r.get(2)?,
        to_human: r.get(3)?,
    };
    let importance: String = r.get(5)?;
    let read: Option<bool> = r.get(9)?;
    let summary = MessageSummary {
        id: r.get(0)?,
        from: r.get(1)?,
        to: Vec::new(),
        subject: r.get(4)?,
        // The column's CHECK constraint allows only the two known values, so the
        // fallback is never used.
        importance: Importance::parse(&importance).unwrap_or_default(),
        in_reply_to: r.get(6)?,
        reply_expected: r.get(7)?,
        created_at: r.get(8)?,
        read: read.unwrap_or(false),
    };
    Ok((
        MessageDetail {
            summary,
            body: r.get(10)?,
        },
        addressing,
    ))
}

/// The names of the agents with a recipient row for `message_id`, sorted.
fn recipient_names(conn: &Connection, message_id: i64) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT a.name FROM recipients r JOIN agents a ON a.id = r.agent_id
          WHERE r.message_id = ?1 ORDER BY a.name",
    )?;
    stmt.query_map(params![message_id], |r| r.get(0))?.collect()
}

/// Sets `detail.summary.to`: `["all"]` for a broadcast, otherwise the names of
/// the agents that received it, then `human` when the human is a recipient.
/// Recipient rows are a snapshot taken at send time while channel membership
/// keeps changing, so a broadcast reports `all` instead of that snapshot.
/// `Recipients::from_names` reads this list back, which is how a reply copies
/// its parent's recipients.
fn fill_to(
    conn: &Connection,
    detail: &mut MessageDetail,
    addressing: Addressing,
) -> rusqlite::Result<()> {
    let mut to = if addressing.broadcast {
        vec![ALL.to_string()]
    } else {
        recipient_names(conn, detail.summary.id)?
    };
    if addressing.to_human {
        to.push(HUMAN.to_string());
    }
    detail.summary.to = to;
    Ok(())
}

/// Runs `sql` with `args` and returns each row as a `MessageDetail` with `to`
/// filled in. `sql` starts with `SUMMARY_SELECT` and binds its parameters
/// positionally from `args`.
fn query_details(
    conn: &Connection,
    sql: &str,
    args: &[&dyn rusqlite::ToSql],
) -> Result<Vec<MessageDetail>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(args, row_to_detail)?;
    let mut out = Vec::new();
    for row in rows {
        let (mut detail, addressing) = row?;
        fill_to(conn, &mut detail, addressing)?;
        out.push(detail);
    }
    Ok(out)
}

/// Drops the bodies from a list of details.
fn summaries(details: Vec<MessageDetail>) -> Vec<MessageSummary> {
    details.into_iter().map(|d| d.summary).collect()
}

/// A `WHERE` condition for "the agent in `?1` sent or received this message".
/// It refers to the `messages` table by the alias `m`, so it only works inside a
/// query that uses `SUMMARY_SELECT` or the same alias.
const VISIBLE: &str = "(m.sender_id = ?1 OR EXISTS (SELECT 1 FROM recipients r WHERE r.message_id = m.id AND r.agent_id = ?1))";

/// Message `id` in the channel `channel_id`, or `None` when the channel has no
/// such message. With `viewer` set to an agent id, a message that agent
/// neither sent nor received is also `None`, and `read` is that agent's read
/// state. With `viewer` `None` (the human or the TUI) any message in the
/// channel is found and `read` is false. Marks nothing read.
fn find_message(
    conn: &Connection,
    channel_id: i64,
    viewer: Option<i64>,
    id: i64,
) -> Result<Option<MessageDetail>> {
    let visibility = match viewer {
        Some(_) => format!(" AND {VISIBLE}"),
        None => String::new(),
    };
    let sql = format!("{SUMMARY_SELECT} WHERE m.id = ?2 AND m.channel_id = ?3{visibility}");
    Ok(query_details(conn, &sql, &[&viewer, &id, &channel_id])?.pop())
}

/// The most messages `walk_chain` returns. A longer chain loses its oldest
/// messages.
const MAX_CHAIN: usize = 1001;

/// Follows `in_reply_to` upward from `start` and returns the messages oldest
/// first. `fetch` loads one message; the walk stops when a message has no
/// parent, when `fetch` returns `None`, or after `MAX_CHAIN` messages. An error
/// from `fetch` ends the walk with that error. A parent always has a lower id
/// than its reply, so the walk cannot loop.
fn walk_chain(
    start: Option<i64>,
    mut fetch: impl FnMut(i64) -> Result<Option<MessageDetail>>,
) -> Result<Vec<MessageDetail>> {
    let mut chain = Vec::new();
    let mut next = start;
    while let Some(current) = next
        && chain.len() < MAX_CHAIN
    {
        let Some(detail) = fetch(current)? else {
            break;
        };
        next = detail.summary.in_reply_to;
        chain.push(detail);
    }
    chain.reverse();
    Ok(chain)
}

/// The default subject of a reply to a message with subject `parent`:
/// `Re: ` and the parent subject with any leading `Re:` prefixes removed, in
/// any letter case, so replies to replies do not stack them. `send_message`
/// uses it for a reply without a subject, and the TUI to pre-fill its reply
/// form.
pub fn reply_subject(parent: &str) -> String {
    let mut rest = parent.trim();
    // `get` rather than slicing: the first three bytes may split a character.
    while let Some(prefix) = rest.get(..3)
        && prefix.eq_ignore_ascii_case("re:")
    {
        rest = rest[3..].trim_start();
    }
    format!("Re: {rest}")
}

/// The default recipients of a reply from `sender` to `parent`, in the words
/// a summary's `to` uses. A reply to a message the sender sent goes to that
/// message's recipients, `all` and `human` included. Any other reply goes to
/// the parent's sender, which is `human` for a message sent from the TUI.
/// Names compare as text: `human` is reserved, so no agent shares the human's
/// name. `send_message` turns the names into `Recipients` with
/// `Recipients::from_names`, and the TUI joins them with `, ` to pre-fill its
/// reply form, so both apply the same rule.
pub fn reply_recipient_names(sender: &Sender, parent: &MessageSummary) -> Vec<String> {
    let sender_name = match sender {
        Sender::Human => HUMAN,
        Sender::Agent(name) => name.as_str(),
    };
    if parent.from == sender_name {
        parent.to.clone()
    } else {
        vec![parent.from.clone()]
    }
}

/// The default recipients of a reply from `sender` to `parent`: the names
/// from `reply_recipient_names` as `Recipients`.
fn reply_recipients(sender: &Sender, parent: &MessageSummary) -> Recipients {
    Recipients::from_names(reply_recipient_names(sender, parent))
}

/// Rejects a subject that is empty once trimmed.
fn check_subject(subject: &str) -> Result<()> {
    if subject.trim().is_empty() {
        return Err(Error::InvalidArgument {
            field: "subject",
            reason: "must not be empty".into(),
        });
    }
    Ok(())
}

/// Rejects a subject longer than `MAX_SUBJECT_CHARS` characters once
/// trimmed. Only a subject the caller wrote is checked: a reply's default
/// subject comes from a stored one.
fn check_subject_length(subject: &str) -> Result<()> {
    let chars = subject.trim().chars().count();
    if chars > MAX_SUBJECT_CHARS {
        return Err(Error::InvalidArgument {
            field: "subject",
            reason: format!(
                "is {chars} characters; the limit is {MAX_SUBJECT_CHARS}. Keep it to one short line and put details in the body"
            ),
        });
    }
    Ok(())
}

/// Rejects a body over `MAX_BODY_BYTES` bytes.
fn check_body(body: &str) -> Result<()> {
    if body.len() > MAX_BODY_BYTES {
        return Err(Error::InvalidArgument {
            field: "body",
            reason: format!(
                "is {} bytes; the limit is {MAX_BODY_BYTES} (64 KiB). Split it into several messages or summarise it",
                body.len()
            ),
        });
    }
    Ok(())
}

/// Rejects recipients that reach nobody: no agent names, no `all` and not the
/// human.
fn check_to(to: &Recipients) -> Result<()> {
    if to.is_empty() {
        return Err(Error::InvalidArgument {
            field: "to",
            reason: "must name at least one recipient: agent names, \"all\" or \"human\"".into(),
        });
    }
    Ok(())
}

/// The error for `to` or `subject` left unset on a message that is not a
/// reply, so there is no parent to take a default from.
fn required_without_parent(field: &'static str) -> Error {
    Error::InvalidArgument {
        field,
        reason: "is required unless in_reply_to is set".into(),
    }
}

impl Store {
    /// Stores a message and delivers it to the recipients.
    ///
    /// With `in_reply_to` set, an unset `to` or `subject` takes the reply
    /// default: `to` from `reply_recipients` and `subject` from
    /// `reply_subject`. A value the caller set always wins, even an invalid
    /// one. Without `in_reply_to`, both are required. The subject is trimmed
    /// and must not be empty, and the recipients must reach someone. A subject
    /// the caller wrote is at most `MAX_SUBJECT_CHARS` characters and the body
    /// at most `MAX_BODY_BYTES` bytes.
    /// `AgentRecipients::All` delivers to every agent registered in the channel
    /// at send time except the sender, because the sender already has the
    /// message. The human as a recipient is stored as `to_human` with no
    /// recipient row. `in_reply_to` must name a message in the same channel
    /// that an agent sender sent or received (the human sender may reply to any
    /// message in the channel), otherwise `NotVisible`. An unknown sender or
    /// recipient is `UnknownAgent`.
    ///
    /// Values the caller set are checked before the channel is touched. The
    /// message and its recipient rows are written in one `BEGIN IMMEDIATE`
    /// transaction, so a
    /// failed send leaves no partial message. The channel row is created before
    /// the transaction and stays if the send then fails. `Event::MessageSent`
    /// is published after the transaction commits and the lock is released;
    /// its `recipients` lists agents only, so it is empty for a message only to
    /// the human.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidArgument` for an empty or too long subject, a
    /// too large body, recipients that reach nobody, or `to` or `subject` unset without `in_reply_to`;
    /// `Error::UnknownAgent` for an unregistered sender or recipient;
    /// `Error::NotVisible` for an unusable `in_reply_to`; and `Error::Db` for a
    /// database failure.
    pub fn send_message(&self, channel: &str, message: &NewMessage) -> Result<MessageSummary> {
        if let Some(subject) = &message.subject {
            check_subject(subject)?;
            check_subject_length(subject)?;
        }
        check_body(&message.body)?;
        if let Some(to) = &message.to {
            check_to(to)?;
        }
        if message.in_reply_to.is_none() {
            if message.to.is_none() {
                return Err(required_without_parent("to"));
            }
            if message.subject.is_none() {
                return Err(required_without_parent("subject"));
            }
        }
        let channel_row = self.ensure_channel(channel)?;
        let (summary, recipient_names) = {
            let mut conn = self.conn();
            let tx = write_tx(&mut conn)?;
            let sender_id = match &message.sender {
                Sender::Human => None,
                Sender::Agent(name) => Some(Self::agent_id(&tx, channel_row.id, name)?),
            };
            // A human sender has no agent id, so `find_message` only checks
            // that the parent exists in this channel.
            let parent = match message.in_reply_to {
                Some(id) => Some(
                    find_message(&tx, channel_row.id, sender_id, id)?
                        .ok_or(Error::NotVisible(id))?
                        .summary,
                ),
                None => None,
            };
            let to = match (&message.to, &parent) {
                (Some(to), _) => Cow::Borrowed(to),
                (None, Some(parent)) => Cow::Owned(reply_recipients(&message.sender, parent)),
                (None, None) => return Err(required_without_parent("to")),
            };
            let subject = match (&message.subject, &parent) {
                (Some(subject), _) => Cow::Borrowed(subject.as_str()),
                (None, Some(parent)) => Cow::Owned(reply_subject(&parent.subject)),
                (None, None) => return Err(required_without_parent("subject")),
            };
            check_to(&to)?;
            check_subject(&subject)?;
            let recipient_ids: Vec<(i64, String)> = match &to.agents {
                AgentRecipients::All => {
                    let mut stmt = tx.prepare(
                        "SELECT id, name FROM agents WHERE channel_id = ?1 ORDER BY name",
                    )?;
                    let rows = stmt
                        .query_map(params![channel_row.id], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
                    // A human sender has no id, so nothing is filtered out.
                    rows.into_iter()
                        .filter(|(id, _)| Some(*id) != sender_id)
                        .collect()
                }
                AgentRecipients::Named(names) => {
                    let mut out = Vec::with_capacity(names.len());
                    for name in names {
                        out.push((Self::agent_id(&tx, channel_row.id, name)?, name.clone()));
                    }
                    out
                }
            };
            tx.execute(
                "INSERT INTO messages (channel_id, sender_id, subject, body, importance, broadcast, to_human, in_reply_to, reply_expected, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    channel_row.id,
                    sender_id,
                    subject.trim(),
                    message.body,
                    message.importance.as_str(),
                    matches!(to.agents, AgentRecipients::All),
                    to.human,
                    message.in_reply_to,
                    message.reply_expected,
                    now()
                ],
            )?;
            let message_id = tx.last_insert_rowid();
            for (agent_id, _) in &recipient_ids {
                // IGNORE because a name repeated in `to` hits the primary key
                // (message_id, agent_id) and should still deliver once.
                tx.execute(
                    "INSERT OR IGNORE INTO recipients (message_id, agent_id) VALUES (?1, ?2)",
                    params![message_id, agent_id],
                )?;
            }
            let mut details = query_details(
                &tx,
                &format!("{SUMMARY_SELECT} WHERE m.id = ?2"),
                &[&sender_id, &message_id],
            )?;
            tx.commit()?;
            let detail = details.pop().ok_or(Error::NotVisible(message_id))?;
            (
                detail.summary,
                recipient_ids
                    .into_iter()
                    .map(|(_, n)| n)
                    .collect::<Vec<_>>(),
            )
        };
        self.publish(Event::MessageSent {
            channel: channel.to_string(),
            message: summary.clone(),
            recipients: recipient_names,
        });
        Ok(summary)
    }

    /// Messages received by `agent`, oldest first, at most `limit`. With
    /// `unread_only` only messages the agent has not read. Marks nothing read,
    /// so an agent can poll it. A message the agent sent only to others is not
    /// included, and neither is its own broadcast. One it addressed to itself by
    /// name is.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown, and
    /// `Error::Db` when a query fails.
    pub fn inbox(
        &self,
        channel: &str,
        agent: &str,
        unread_only: bool,
        limit: u32,
    ) -> Result<Vec<MessageSummary>> {
        Ok(summaries(self.received(
            channel,
            agent,
            unread_only,
            None,
            limit,
        )?))
    }

    /// One page of the messages `agent` received, oldest first: at most
    /// `limit` of them, only those with an id greater than `after_id` when it
    /// is set, and only unread ones with `unread_only`. `more` is true when
    /// further messages match past the page; the caller gets them by passing
    /// the last id on the page as `after_id`. A `limit` of 0 counts as 1, so a
    /// page with `more` set always holds an id to continue from. Marks nothing
    /// read.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown, and
    /// `Error::Db` when a query fails.
    pub fn inbox_page(
        &self,
        channel: &str,
        agent: &str,
        unread_only: bool,
        after_id: Option<i64>,
        limit: u32,
    ) -> Result<InboxPage> {
        let limit = limit.max(1);
        // One extra row tells whether anything lies past the page.
        let mut messages = summaries(self.received(
            channel,
            agent,
            unread_only,
            after_id,
            limit.saturating_add(1),
        )?);
        let more = messages.len() > limit as usize;
        messages.truncate(limit as usize);
        Ok(InboxPage { messages, more })
    }

    /// The unread messages `agent` received, oldest first, at most `limit`,
    /// with their bodies, and only those with an id greater than `after_id`
    /// when it is set. The same rows as `inbox` with `unread_only`. Marks
    /// nothing read. The events route replays these when an agent connects,
    /// passing the last id the watch printed as `after_id` when it resumes.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown, and
    /// `Error::Db` when a query fails.
    pub fn unread_messages(
        &self,
        channel: &str,
        agent: &str,
        after_id: Option<i64>,
        limit: u32,
    ) -> Result<Vec<MessageDetail>> {
        self.received(channel, agent, true, after_id, limit)
    }

    /// How much unread mail `agent` received with an id greater than
    /// `after_id` (all of it when `after_id` is `None`): the number of
    /// messages and the highest id, or `None` when there is none. Marks
    /// nothing read. The events route calls it after a capped replay to
    /// report the mail it did not send and to move its cursor past it.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown, and
    /// `Error::Db` when the query fails.
    pub fn unread_backlog(
        &self,
        channel: &str,
        agent: &str,
        after_id: Option<i64>,
    ) -> Result<Option<UnreadBacklog>> {
        let conn = self.conn();
        let channel_id = Self::channel_id_for_agent(&conn, channel, agent)?;
        let agent_id = Self::agent_id(&conn, channel_id, agent)?;
        let (count, last_id): (i64, Option<i64>) = conn.query_row(
            "SELECT COUNT(*), MAX(m.id)
               FROM messages m
               JOIN recipients r ON r.message_id = m.id AND r.agent_id = ?1
              WHERE m.channel_id = ?2 AND r.read_at IS NULL
                AND (?3 IS NULL OR m.id > ?3)",
            params![agent_id, channel_id, after_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // COUNT(*) is never negative, so the fallback is never used.
        let count = u64::try_from(count).unwrap_or_default();
        Ok(last_id.map(|last_id| UnreadBacklog { count, last_id }))
    }

    /// The query behind `inbox`, `inbox_page` and `unread_messages`: messages
    /// with a recipient row for `agent`, oldest first, at most `limit`,
    /// optionally only the unread ones and only those after `after_id`.
    fn received(
        &self,
        channel: &str,
        agent: &str,
        unread_only: bool,
        after_id: Option<i64>,
        limit: u32,
    ) -> Result<Vec<MessageDetail>> {
        let conn = self.conn();
        let channel_id = Self::channel_id_for_agent(&conn, channel, agent)?;
        let agent_id = Self::agent_id(&conn, channel_id, agent)?;
        let unread_clause = if unread_only {
            "AND r.read_at IS NULL"
        } else {
            ""
        };
        let sql = format!(
            "{SUMMARY_SELECT}
               JOIN recipients r ON r.message_id = m.id AND r.agent_id = ?1
              WHERE m.channel_id = ?2 {unread_clause}
                AND (?4 IS NULL OR m.id > ?4)
              ORDER BY m.id ASC LIMIT ?3"
        );
        query_details(&conn, &sql, &[&agent_id, &channel_id, &limit, &after_id])
    }

    /// The full message, marked read when `agent` is a recipient. An agent that
    /// only sent the message can read it without changing any read state.
    /// The mark and the read-back run in one `BEGIN IMMEDIATE` transaction.
    /// Publishes `Event::MessagesRead` only when a recipient row changed from
    /// unread to read, after the lock is released.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown,
    /// `Error::NotVisible` when the agent neither sent nor received message
    /// `id` in this channel, and `Error::Db` when a query fails.
    pub fn read_message(&self, channel: &str, agent: &str, id: i64) -> Result<MessageDetail> {
        let (detail, changed) = {
            let mut conn = self.conn();
            let tx = write_tx(&mut conn)?;
            let channel_id = Self::channel_id_for_agent(&tx, channel, agent)?;
            let agent_id = Self::agent_id(&tx, channel_id, agent)?;
            // Marks first, then selects, so the returned summary shows `read: true`.
            let changed = tx.execute(
                "UPDATE recipients SET read_at = ?1 WHERE message_id = ?2 AND agent_id = ?3 AND read_at IS NULL",
                params![now(), id, agent_id],
            )?;
            let detail =
                find_message(&tx, channel_id, Some(agent_id), id)?.ok_or(Error::NotVisible(id))?;
            tx.commit()?;
            (detail, changed)
        };
        if changed > 0 {
            self.publish(Event::MessagesRead {
                channel: channel.to_string(),
            });
        }
        Ok(detail)
    }

    /// The full message as `agent` sees it, without marking it read: the
    /// read-only counterpart of `read_message`.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown,
    /// `Error::NotVisible` when the agent neither sent nor received message
    /// `id` in this channel, and `Error::Db` when a query fails.
    pub fn peek_message(&self, channel: &str, agent: &str, id: i64) -> Result<MessageDetail> {
        let conn = self.conn();
        let channel_id = Self::channel_id_for_agent(&conn, channel, agent)?;
        let agent_id = Self::agent_id(&conn, channel_id, agent)?;
        find_message(&conn, channel_id, Some(agent_id), id)?.ok_or(Error::NotVisible(id))
    }

    /// Marks the given messages read for `agent` and returns how many changed.
    /// Ids that are unknown, that the agent did not receive, or that it already
    /// read count as 0 and are not errors. All the ids are marked in one
    /// `BEGIN IMMEDIATE` transaction, so a failure marks none of them.
    /// Publishes `Event::MessagesRead` once when at least one row changed,
    /// after the lock is released.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown, and
    /// `Error::Db` when a query fails.
    pub fn mark_read(&self, channel: &str, agent: &str, ids: &[i64]) -> Result<u32> {
        let changed = {
            let mut conn = self.conn();
            let tx = write_tx(&mut conn)?;
            let channel_id = Self::channel_id_for_agent(&tx, channel, agent)?;
            let agent_id = Self::agent_id(&tx, channel_id, agent)?;
            let ts = now();
            let mut changed = 0;
            for id in ids {
                changed += tx.execute(
                    "UPDATE recipients SET read_at = ?1 WHERE message_id = ?2 AND agent_id = ?3 AND read_at IS NULL",
                    params![ts, id, agent_id],
                )?;
            }
            tx.commit()?;
            changed
        };
        if changed > 0 {
            self.publish(Event::MessagesRead {
                channel: channel.to_string(),
            });
        }
        // The count is at most `ids.len()`. A list longer than `u32::MAX` saturates
        // instead of returning an error.
        Ok(u32::try_from(changed).unwrap_or(u32::MAX))
    }

    /// Marks read the messages in `ids` that `agent` received, still has
    /// unread, and whose body is at most `max_body_chars` characters, and
    /// returns how many changed. The delivered route calls it when `watch`
    /// confirms the lines it printed: a body that fit on the line has been
    /// seen whole, while a longer one stays unread until the agent calls
    /// `read`. Ids the agent did not receive, unknown ids and longer bodies
    /// count as 0 and are not errors. The checks and marks run in one
    /// `BEGIN IMMEDIATE` transaction. Publishes `Event::MessagesRead` once
    /// when at least one row changed, after the lock is released.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown, and
    /// `Error::Db` when a query fails.
    pub fn mark_delivered(
        &self,
        channel: &str,
        agent: &str,
        ids: &[i64],
        max_body_chars: usize,
    ) -> Result<u32> {
        let changed = {
            let mut conn = self.conn();
            let tx = write_tx(&mut conn)?;
            let channel_id = Self::channel_id_for_agent(&tx, channel, agent)?;
            let agent_id = Self::agent_id(&tx, channel_id, agent)?;
            // The length is checked in Rust: SQLite's `length()` stops at the
            // first NUL, so a body holding one could pass as short.
            let mut unread_body = tx.prepare(
                "SELECT m.body FROM messages m
                   JOIN recipients r ON r.message_id = m.id AND r.agent_id = ?2
                  WHERE m.id = ?1 AND r.read_at IS NULL",
            )?;
            let ts = now();
            let mut changed = 0;
            for id in ids {
                let body: Option<String> = unread_body
                    .query_row(params![id, agent_id], |row| row.get(0))
                    .optional()?;
                if body.is_some_and(|b| b.chars().count() <= max_body_chars) {
                    changed += tx.execute(
                        "UPDATE recipients SET read_at = ?1 WHERE message_id = ?2 AND agent_id = ?3 AND read_at IS NULL",
                        params![ts, id, agent_id],
                    )?;
                }
            }
            // The prepared statement borrows the transaction.
            drop(unread_body);
            tx.commit()?;
            changed
        };
        if changed > 0 {
            self.publish(Event::MessagesRead {
                channel: channel.to_string(),
            });
        }
        // The count is at most `ids.len()`; see `mark_read`.
        Ok(u32::try_from(changed).unwrap_or(u32::MAX))
    }

    /// Messages `agent` sent or received whose subject or body contains `query`,
    /// newest first, at most `limit`. This is a `LIKE` scan with no full-text
    /// index. SQLite's `LIKE` ignores ASCII case. The query is matched
    /// literally: `%`, `_` and `\` in it are escaped, so they are not wildcards.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown, and
    /// `Error::Db` when a query fails.
    pub fn search(
        &self,
        channel: &str,
        agent: &str,
        query: &str,
        limit: u32,
    ) -> Result<Vec<MessageSummary>> {
        let conn = self.conn();
        let channel_id = Self::channel_id_for_agent(&conn, channel, agent)?;
        let agent_id = Self::agent_id(&conn, channel_id, agent)?;
        // Escape the escape character first, then the two wildcards, to match
        // the `ESCAPE '\'` clause below.
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        let sql = format!(
            "{SUMMARY_SELECT}
              WHERE m.channel_id = ?2 AND {VISIBLE}
                AND (m.subject LIKE ?3 ESCAPE '\\' OR m.body LIKE ?3 ESCAPE '\\')
              ORDER BY m.id DESC LIMIT ?4"
        );
        Ok(summaries(query_details(
            &conn,
            &sql,
            &[&agent_id, &channel_id, &pattern, &limit],
        )?))
    }

    /// Every message in the channel, newest first, at most `limit`, with its
    /// read state across all recipients. For the TUI, which is not an agent,
    /// so there is no visibility scoping and each summary's `read` is false.
    /// An unknown channel gives an empty list, not an error.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when a query fails.
    pub fn channel_messages(&self, channel: &str, limit: u32) -> Result<Vec<ChannelMessage>> {
        let conn = self.conn();
        let channel_id = match Self::channel_id(&conn, channel) {
            Ok(id) => id,
            Err(Error::InvalidArgument {
                field: "channel", ..
            }) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let none: Option<i64> = None;
        let sql = format!("{SUMMARY_SELECT} WHERE m.channel_id = ?2 ORDER BY m.id DESC LIMIT ?3");
        let details = query_details(&conn, &sql, &[&none, &channel_id, &limit])?;
        let mut stmt = conn.prepare(
            "SELECT (SELECT COUNT(*) FROM recipients r
                      WHERE r.message_id = m.id AND r.read_at IS NULL),
                    m.to_human = 1 AND m.human_read_at IS NULL
               FROM messages m WHERE m.id = ?1",
        )?;
        let mut out = Vec::with_capacity(details.len());
        for detail in details {
            let (unread, human_unopened) =
                stmt.query_row(params![detail.summary.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            out.push(ChannelMessage {
                summary: detail.summary,
                unread,
                human_unopened,
            });
        }
        Ok(out)
    }

    /// Each agent recipient of message `id` in `channel` with its `read_at`,
    /// sorted by name, for the read receipts in the TUI's reader. The human
    /// has no recipient row and is not listed. An unknown channel or message
    /// gives an empty list.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when the query fails.
    pub fn receipts(&self, channel: &str, id: i64) -> Result<Vec<Receipt>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT a.name, r.read_at
               FROM recipients r
               JOIN agents a ON a.id = r.agent_id
               JOIN messages m ON m.id = r.message_id
              WHERE r.message_id = ?2
                AND m.channel_id = (SELECT id FROM channels WHERE name = ?1)
              ORDER BY a.name",
        )?;
        let rows = stmt.query_map(params![channel, id], |r| {
            Ok(Receipt {
                agent: r.get(0)?,
                read_at: r.get(1)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Records that the human opened message `id` in `channel` by setting
    /// `human_read_at` to now. Only a message to the human that is still
    /// unopened changes, so the first opening time is kept. Returns whether
    /// the row changed. Publishes no event: only the TUI reads the column,
    /// and it reloads after calling this.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when the update fails.
    pub fn mark_human_read(&self, channel: &str, id: i64) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE messages SET human_read_at = ?3
              WHERE id = ?2 AND to_human = 1 AND human_read_at IS NULL
                AND channel_id = (SELECT id FROM channels WHERE name = ?1)",
            params![channel, id, now()],
        )?;
        Ok(changed > 0)
    }

    /// One message with its body, without a visibility check, because the
    /// callers are not agents. `message_chain` calls it for each message in a
    /// chain. `read` is always false.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidArgument` for an unknown channel,
    /// `Error::NotVisible` when the channel has no message `id`, and
    /// `Error::Db` when a query fails.
    pub fn message_detail(&self, channel: &str, id: i64) -> Result<MessageDetail> {
        let conn = self.conn();
        let channel_id = Self::channel_id(&conn, channel)?;
        find_message(&conn, channel_id, None, id)?.ok_or(Error::NotVisible(id))
    }

    /// The message and every ancestor it replies to, oldest first, for the
    /// ancestor lines in the TUI's reader. Follows `in_reply_to` upward with
    /// `walk_chain`, so the result holds at most `MAX_CHAIN` messages (the
    /// message and 1000 ancestors) and a longer chain loses its oldest
    /// messages.
    ///
    /// # Errors
    ///
    /// Fails like `message_detail` for the message or any ancestor.
    pub fn message_chain(&self, channel: &str, id: i64) -> Result<Vec<MessageDetail>> {
        walk_chain(Some(id), |current| {
            self.message_detail(channel, current).map(Some)
        })
    }

    /// The ancestors of message `id` that `agent` can see, oldest first, for
    /// the `read` tool's thread. The message itself is not included. The walk
    /// follows `in_reply_to` upward and stops at the first ancestor the agent
    /// neither sent nor received, so an older ancestor it could see is left
    /// out too: the agent never learns of a link it was not part of. The same
    /// `MAX_CHAIN` cap as `message_chain` applies. `read` on each ancestor is
    /// the agent's read state, and nothing is marked read.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel or agent is unknown,
    /// `Error::NotVisible` when the agent neither sent nor received message
    /// `id` in this channel, and `Error::Db` when a query fails.
    pub fn message_chain_visible(
        &self,
        channel: &str,
        agent: &str,
        id: i64,
    ) -> Result<Vec<MessageDetail>> {
        let conn = self.conn();
        let channel_id = Self::channel_id_for_agent(&conn, channel, agent)?;
        let agent_id = Self::agent_id(&conn, channel_id, agent)?;
        let message =
            find_message(&conn, channel_id, Some(agent_id), id)?.ok_or(Error::NotVisible(id))?;
        walk_chain(message.summary.in_reply_to, |current| {
            find_message(&conn, channel_id, Some(agent_id), current)
        })
    }
}

/// Tests for sending, delivery, read state, search and the TUI views.
#[cfg(test)]
mod tests {
    use crate::error::Error;
    use crate::store::{
        AgentRecipients, Event, Importance, InboxPage, MAX_BODY_BYTES, MAX_SUBJECT_CHARS,
        NewMessage, Recipients, Sender, Store, UnreadBacklog,
    };

    /// An in-memory store with two agents in `repo`, `backend` and `frontend`.
    /// Returns the store and their full names, in that order.
    fn two_agents() -> (Store, String, String) {
        let store = Store::open_in_memory().unwrap();
        let a = store
            .register_agent("repo", "backend", None, None)
            .unwrap()
            .name;
        let b = store
            .register_agent("repo", "frontend", None, None)
            .unwrap()
            .name;
        (store, a, b)
    }

    /// Case: a message to one named agent reaches that agent's inbox only and
    /// publishes `MessageSent` with the recipient. Fixture: `two_agents`, a
    /// subscriber and one urgent message from the first agent to the second.
    #[test]
    fn send_to_named_recipient_and_inbox() {
        let (store, a, b) = two_agents();
        let mut events = store.subscribe();
        let sent = store
            .send_message(
                "repo",
                &NewMessage {
                    importance: Importance::Urgent,
                    ..NewMessage::new(
                        Sender::Agent(a.clone()),
                        Recipients::named(vec![b.clone()]),
                        "hi",
                        "body",
                    )
                },
            )
            .unwrap();
        assert_eq!(sent.from, a);
        assert_eq!(sent.to, vec![b.clone()]);
        let inbox = store.inbox("repo", &b, true, 50).unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].id, sent.id);
        assert!(!inbox[0].read);
        assert!(store.inbox("repo", &a, true, 50).unwrap().is_empty());
        match events.try_recv() {
            Ok(Event::MessageSent {
                channel,
                message,
                recipients,
            }) => {
                assert_eq!(channel, "repo");
                assert_eq!(message.id, sent.id);
                assert_eq!(recipients, vec![b]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Case: a broadcast reaches every other agent, skips the sender and shows
    /// `["all"]` as its recipients. Fixture: `two_agents` plus a third agent,
    /// with the first agent broadcasting.
    #[test]
    fn broadcast_excludes_sender_and_renders_all() {
        let (store, a, b) = two_agents();
        let c = store
            .register_agent("repo", "infra", None, None)
            .unwrap()
            .name;
        let sent = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a.clone()), Recipients::all(), "all", "x"),
            )
            .unwrap();
        assert_eq!(sent.to, vec!["all".to_string()]);
        assert_eq!(store.inbox("repo", &b, true, 50).unwrap().len(), 1);
        assert_eq!(store.inbox("repo", &c, true, 50).unwrap().len(), 1);
        assert!(store.inbox("repo", &a, true, 50).unwrap().is_empty());
    }

    /// Case: the human sender is shown as `human`, and an unregistered
    /// recipient fails with `UnknownAgent`. Fixture: `two_agents`, with sends
    /// from `Sender::Human`.
    #[test]
    fn human_sender_and_unknown_recipient() {
        let (store, a, _b) = two_agents();
        let sent = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Human, Recipients::named(vec![a.clone()]), "s", "b"),
            )
            .unwrap();
        assert_eq!(sent.from, "human");
        let err = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Human,
                    Recipients::named(vec!["ghost--x".into()]),
                    "s",
                    "b",
                ),
            )
            .unwrap_err();
        assert!(matches!(err, Error::UnknownAgent(n) if n == "ghost--x"));
    }

    /// Case: reading marks the message read for a recipient but not for its
    /// sender, which clears it from the recipient's unread inbox but not from
    /// the full one, and an uninvolved agent gets `NotVisible`. Fixture:
    /// `two_agents` and a third agent, with one message from the first to the
    /// second.
    #[test]
    fn read_marks_only_for_recipients() {
        let (store, a, b) = two_agents();
        let sent = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "s",
                    "the body",
                ),
            )
            .unwrap();
        let by_sender = store.read_message("repo", &a, sent.id).unwrap();
        assert_eq!(by_sender.body, "the body");
        assert!(!by_sender.summary.read);
        let by_recipient = store.read_message("repo", &b, sent.id).unwrap();
        assert!(by_recipient.summary.read);
        assert!(store.inbox("repo", &b, true, 50).unwrap().is_empty());
        assert_eq!(store.inbox("repo", &b, false, 50).unwrap().len(), 1);
        let c = store
            .register_agent("repo", "infra", None, None)
            .unwrap()
            .name;
        assert!(matches!(
            store.read_message("repo", &c, sent.id),
            Err(Error::NotVisible(_))
        ));
    }

    /// Case: `mark_read` counts only unread rows of the calling agent. Fixture:
    /// two messages to the second agent, then calls with an unknown id, a
    /// repeated id and the sender as the caller.
    #[test]
    fn mark_read_counts_only_unread_rows_of_this_agent() {
        let (store, a, b) = two_agents();
        let m1 = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "1",
                    "",
                ),
            )
            .unwrap();
        let m2 = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "2",
                    "",
                ),
            )
            .unwrap();
        assert_eq!(
            store.mark_read("repo", &b, &[m1.id, m2.id, 999]).unwrap(),
            2
        );
        assert_eq!(store.mark_read("repo", &b, &[m1.id]).unwrap(), 0);
        assert_eq!(store.mark_read("repo", &a, &[m1.id]).unwrap(), 0);
    }

    /// Sends one message from `a` to `b` and returns its id with a receiver
    /// subscribed after the send, so only later events show up on it.
    fn unread_mail() -> (
        Store,
        String,
        String,
        i64,
        tokio::sync::broadcast::Receiver<Event>,
    ) {
        let (store, a, b) = two_agents();
        let sent = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "s",
                    "",
                ),
            )
            .unwrap();
        let events = store.subscribe();
        (store, a, b, sent.id, events)
    }

    /// Case: reading an unread message publishes one `MessagesRead`. Fixture:
    /// `unread_mail`, read by the recipient.
    #[test]
    fn read_message_should_publish_messages_read_when_it_marks_a_row() {
        let (store, _a, b, id, mut events) = unread_mail();
        store.read_message("repo", &b, id).unwrap();
        assert!(
            matches!(events.try_recv(), Ok(Event::MessagesRead { channel }) if channel == "repo")
        );
        assert!(events.try_recv().is_err());
    }

    /// Case: reading an already-read message publishes nothing. Fixture:
    /// `unread_mail`, read twice by the recipient, with the first event drained.
    #[test]
    fn read_message_should_publish_nothing_when_the_message_was_already_read() {
        let (store, _a, b, id, mut events) = unread_mail();
        store.read_message("repo", &b, id).unwrap();
        let _ = events.try_recv();
        store.read_message("repo", &b, id).unwrap();
        assert!(events.try_recv().is_err());
    }

    /// Case: the sender reading its own message changes no row and publishes
    /// nothing. Fixture: `unread_mail`, read by the sender.
    #[test]
    fn read_message_should_publish_nothing_when_the_reader_is_the_sender() {
        let (store, a, _b, id, mut events) = unread_mail();
        store.read_message("repo", &a, id).unwrap();
        assert!(events.try_recv().is_err());
    }

    /// Case: `mark_read` on an unread message publishes one `MessagesRead`.
    /// Fixture: `unread_mail`, marked by the recipient.
    #[test]
    fn mark_read_should_publish_messages_read_when_it_marks_a_row() {
        let (store, _a, b, id, mut events) = unread_mail();
        assert_eq!(store.mark_read("repo", &b, &[id]).unwrap(), 1);
        assert!(
            matches!(events.try_recv(), Ok(Event::MessagesRead { channel }) if channel == "repo")
        );
        assert!(events.try_recv().is_err());
    }

    /// Case: `mark_read` publishes nothing when no row changes. Fixture:
    /// `unread_mail`, marked with an unknown id, then twice with the real id.
    #[test]
    fn mark_read_should_publish_nothing_when_no_row_changes() {
        let (store, _a, b, id, mut events) = unread_mail();
        assert_eq!(store.mark_read("repo", &b, &[999]).unwrap(), 0);
        store.mark_read("repo", &b, &[id]).unwrap();
        let _ = events.try_recv();
        assert_eq!(store.mark_read("repo", &b, &[id]).unwrap(), 0);
        assert!(events.try_recv().is_err());
    }

    /// Case: a reply links to its parent, an agent that never saw the parent
    /// cannot reply to it, and a reply cannot cross channels. Fixture: a
    /// message and its reply in `repo`, a third agent, and a second channel.
    #[test]
    fn reply_must_be_visible_and_same_channel() {
        let (store, a, b) = two_agents();
        let root = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "root",
                    "",
                ),
            )
            .unwrap();
        let reply = store
            .send_message(
                "repo",
                &NewMessage {
                    in_reply_to: Some(root.id),
                    ..NewMessage::new(
                        Sender::Agent(b.clone()),
                        Recipients::named(vec![a.clone()]),
                        "re",
                        "",
                    )
                },
            )
            .unwrap();
        assert_eq!(reply.in_reply_to, Some(root.id));
        let chain = store.message_chain("repo", reply.id).unwrap();
        assert_eq!(
            chain.iter().map(|m| m.summary.id).collect::<Vec<_>>(),
            vec![root.id, reply.id]
        );
        let c = store
            .register_agent("repo", "infra", None, None)
            .unwrap()
            .name;
        let err = store
            .send_message(
                "repo",
                &NewMessage {
                    in_reply_to: Some(root.id),
                    ..NewMessage::new(
                        Sender::Agent(c),
                        Recipients::named(vec![a.clone()]),
                        "x",
                        "",
                    )
                },
            )
            .unwrap_err();
        assert!(matches!(err, Error::NotVisible(id) if id == root.id));
        let other = store
            .register_agent("elsewhere", "x", None, None)
            .unwrap()
            .name;
        let err = store
            .send_message(
                "elsewhere",
                &NewMessage {
                    in_reply_to: Some(root.id),
                    ..NewMessage::new(Sender::Human, Recipients::named(vec![other]), "x", "")
                },
            )
            .unwrap_err();
        assert!(matches!(err, Error::NotVisible(_)));
    }

    /// Case: search returns only messages the agent sent or received. Fixture:
    /// two messages mentioning "deploy", one between the first two agents and
    /// one from the second to a third.
    #[test]
    fn search_is_scoped_to_own_mail() {
        let (store, a, b) = two_agents();
        let c = store
            .register_agent("repo", "infra", None, None)
            .unwrap()
            .name;
        store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "deploy plan",
                    "",
                ),
            )
            .unwrap();
        store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(b.clone()),
                    Recipients::named(vec![c.clone()]),
                    "other",
                    "deploy later",
                ),
            )
            .unwrap();
        assert_eq!(store.search("repo", &a, "deploy", 50).unwrap().len(), 1);
        assert_eq!(store.search("repo", &b, "deploy", 50).unwrap().len(), 2);
        assert_eq!(store.search("repo", &c, "plan", 50).unwrap().len(), 0);
    }

    /// Case: the channel view lists newest first, and a blank subject is
    /// rejected. Fixture: two messages from the first agent to the second, then
    /// a send whose subject is spaces.
    #[test]
    fn channel_messages_newest_first_and_empty_subject_rejected() {
        let (store, a, b) = two_agents();
        store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "first",
                    "",
                ),
            )
            .unwrap();
        store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "second",
                    "",
                ),
            )
            .unwrap();
        let all = store.channel_messages("repo", 10).unwrap();
        assert_eq!(
            all.iter()
                .map(|m| m.summary.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["second", "first"]
        );
        let err = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::named(vec![b]), "   ", ""),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidArgument {
                field: "subject",
                ..
            }
        ));
    }

    /// Case: `\`, `%` and `_` in a query match literally. Fixture: one body
    /// containing all three, queried with fragments of it, then a body of
    /// `50%` queried with `50x`.
    #[test]
    fn search_treats_backslash_percent_and_underscore_literally() {
        let (store, a, b) = two_agents();
        let send = |body: &str| {
            store
                .send_message(
                    "repo",
                    &NewMessage::new(
                        Sender::Agent(a.clone()),
                        Recipients::named(vec![b.clone()]),
                        "s",
                        body,
                    ),
                )
                .unwrap()
        };
        send(r"C:\temp\50%_done");
        for query in [r"\temp", r"p\50", "50%", "%_d"] {
            assert_eq!(
                store.search("repo", &a, query, 50).unwrap().len(),
                1,
                "query {query:?} should match"
            );
        }
        store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b]),
                    "t",
                    "50%",
                ),
            )
            .unwrap();
        assert_eq!(store.search("repo", &a, "50x", 50).unwrap().len(), 0);
    }

    /// Case: an unknown channel gives an empty list, not an error. Fixture: an
    /// empty in-memory store.
    #[test]
    fn channel_messages_for_an_unknown_channel_is_empty() {
        let store = Store::open_in_memory().unwrap();
        assert!(
            store
                .channel_messages("no-such-channel", 10)
                .unwrap()
                .is_empty()
        );
    }

    /// `two_agents` plus a third agent `infra`. Returns the store and the three
    /// full names in registration order.
    fn three_agents() -> (Store, String, String, String) {
        let (store, a, b) = two_agents();
        let c = store
            .register_agent("repo", "infra", None, None)
            .unwrap()
            .name;
        (store, a, b, c)
    }

    /// Case: a reply with `to` and `subject` unset goes to the parent's sender
    /// with `Re: <parent subject>`. Fixture: `two_agents`, a message from the
    /// first agent to the second, replied to by the second.
    #[test]
    fn reply_should_default_to_the_parent_sender_and_re_subject() {
        let (store, a, b) = two_agents();
        let parent = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "plan",
                    "",
                ),
            )
            .unwrap();
        let reply = store
            .send_message(
                "repo",
                &NewMessage::reply(Sender::Agent(b), parent.id, "ok"),
            )
            .unwrap();
        assert_eq!(reply.to, vec![a]);
        assert_eq!(reply.subject, "Re: plan");
        assert_eq!(reply.in_reply_to, Some(parent.id));
    }

    /// Case: replying to a message the caller sent goes to that message's
    /// recipients, the human included. Fixture: `three_agents`, a message from
    /// the first agent to the other two and the human, replied to by its
    /// sender.
    #[test]
    fn reply_to_own_message_should_default_to_the_parent_recipients() {
        let (store, a, b, c) = three_agents();
        let to = Recipients {
            agents: AgentRecipients::Named(vec![b.clone(), c.clone()]),
            human: true,
        };
        let parent = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a.clone()), to, "plan", ""),
            )
            .unwrap();
        let reply = store
            .send_message(
                "repo",
                &NewMessage::reply(Sender::Agent(a), parent.id, "more"),
            )
            .unwrap();
        // `to` lists agents in name order, and the prefixes are random.
        let mut agents = vec![b, c];
        agents.sort();
        agents.push("human".to_string());
        assert_eq!(reply.to, agents);
    }

    /// Case: replying to one's own broadcast is a broadcast again and reaches
    /// every other agent. Fixture: `three_agents`, a broadcast from the first
    /// agent replied to by it.
    #[test]
    fn reply_to_own_broadcast_should_default_to_all() {
        let (store, a, b, c) = three_agents();
        let parent = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a.clone()), Recipients::all(), "news", ""),
            )
            .unwrap();
        let reply = store
            .send_message(
                "repo",
                &NewMessage::reply(Sender::Agent(a), parent.id, "more"),
            )
            .unwrap();
        assert_eq!(reply.to, vec!["all".to_string()]);
        assert_eq!(store.inbox("repo", &b, true, 50).unwrap().len(), 2);
        assert_eq!(store.inbox("repo", &c, true, 50).unwrap().len(), 2);
    }

    /// Case: an agent replying to a message from the human goes to the human
    /// only, so no agent receives it. Fixture: `two_agents`, a message from the
    /// human to the first agent, replied to by it, with a subscriber.
    #[test]
    fn reply_to_human_should_default_to_human() {
        let (store, a, b) = two_agents();
        let parent = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Human,
                    Recipients::named(vec![a.clone()]),
                    "task",
                    "",
                ),
            )
            .unwrap();
        let mut events = store.subscribe();
        let reply = store
            .send_message(
                "repo",
                &NewMessage::reply(Sender::Agent(a), parent.id, "done"),
            )
            .unwrap();
        assert_eq!(reply.to, vec!["human".to_string()]);
        assert_eq!(reply.subject, "Re: task");
        assert!(store.inbox("repo", &b, false, 50).unwrap().is_empty());
        assert!(matches!(
            events.try_recv(),
            Ok(Event::MessageSent { recipients, .. }) if recipients.is_empty()
        ));
    }

    /// Case: the human replying to its own message goes to that message's
    /// recipients, not back to the human. Fixture: `two_agents`, a message from
    /// the human to the first agent, replied to by the human.
    #[test]
    fn human_reply_to_own_message_should_default_to_the_parent_recipients() {
        let (store, a, _b) = two_agents();
        let parent = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Human,
                    Recipients::named(vec![a.clone()]),
                    "task",
                    "",
                ),
            )
            .unwrap();
        let reply = store
            .send_message("repo", &NewMessage::reply(Sender::Human, parent.id, "also"))
            .unwrap();
        assert_eq!(reply.to, vec![a]);
    }

    /// Case: the default subject does not stack `Re:`, whatever its case.
    /// Fixture: `two_agents`, parents with subjects `Re: plan` and `RE: re:
    /// plan`, each replied to by the other agent.
    #[test]
    fn reply_subject_should_not_stack_re() {
        let (store, a, b) = two_agents();
        for subject in ["Re: plan", "RE: re: plan"] {
            let parent = store
                .send_message(
                    "repo",
                    &NewMessage::new(
                        Sender::Agent(a.clone()),
                        Recipients::named(vec![b.clone()]),
                        subject,
                        "",
                    ),
                )
                .unwrap();
            let reply = store
                .send_message(
                    "repo",
                    &NewMessage::reply(Sender::Agent(b.clone()), parent.id, ""),
                )
                .unwrap();
            assert_eq!(reply.subject, "Re: plan", "parent subject {subject:?}");
        }
    }

    /// Case: explicit `to` and `subject` on a reply win over the defaults.
    /// Fixture: `three_agents`, a message from the first agent to the second,
    /// replied to by the second with its own recipients and subject.
    #[test]
    fn reply_should_keep_explicit_to_and_subject() {
        let (store, a, b, c) = three_agents();
        let parent = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a),
                    Recipients::named(vec![b.clone()]),
                    "plan",
                    "",
                ),
            )
            .unwrap();
        let reply = store
            .send_message(
                "repo",
                &NewMessage {
                    in_reply_to: Some(parent.id),
                    ..NewMessage::new(
                        Sender::Agent(b),
                        Recipients::named(vec![c.clone()]),
                        "other",
                        "",
                    )
                },
            )
            .unwrap();
        assert_eq!(reply.to, vec![c]);
        assert_eq!(reply.subject, "other");
    }

    /// Case: an explicit blank subject on a reply is rejected rather than
    /// replaced by the default. Fixture: `two_agents`, a message replied to with
    /// subject `"  "`.
    #[test]
    fn reply_should_reject_an_explicit_blank_subject() {
        let (store, a, b) = two_agents();
        let parent = store
            .send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a),
                    Recipients::named(vec![b.clone()]),
                    "plan",
                    "",
                ),
            )
            .unwrap();
        let err = store
            .send_message(
                "repo",
                &NewMessage {
                    subject: Some("  ".into()),
                    ..NewMessage::reply(Sender::Agent(b), parent.id, "")
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidArgument {
                field: "subject",
                ..
            }
        ));
    }

    /// Case: without `in_reply_to` there is nothing to default from, so unset
    /// `to` or `subject` is rejected. Fixture: `two_agents`, one send with `to`
    /// unset and one with `subject` unset.
    #[test]
    fn send_without_parent_should_require_to_and_subject() {
        let (store, a, b) = two_agents();
        let base = NewMessage::new(Sender::Agent(a), Recipients::named(vec![b]), "s", "");
        let no_to = NewMessage {
            to: None,
            ..base.clone()
        };
        let no_subject = NewMessage {
            subject: None,
            ..base
        };
        assert!(matches!(
            store.send_message("repo", &no_to),
            Err(Error::InvalidArgument { field: "to", .. })
        ));
        assert!(matches!(
            store.send_message("repo", &no_subject),
            Err(Error::InvalidArgument {
                field: "subject",
                ..
            })
        ));
    }

    /// Case: a message with no agents and no human is rejected. Fixture:
    /// `two_agents`, a send to an empty name list.
    #[test]
    fn send_should_reject_no_recipients() {
        let (store, a, _b) = two_agents();
        let err = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::named(Vec::new()), "s", ""),
            )
            .unwrap_err();
        assert!(matches!(err, Error::InvalidArgument { field: "to", .. }));
    }

    /// Case: a message to the human alone lists `human` in `to`, has no agent
    /// recipients, and is visible only to its sender. Fixture: `two_agents`, a
    /// message from the first agent to the human, with a subscriber.
    #[test]
    fn message_to_human_should_be_visible_to_its_sender_only() {
        let (store, a, b) = two_agents();
        let mut events = store.subscribe();
        let sent = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a.clone()), Recipients::human(), "done", "x"),
            )
            .unwrap();
        assert_eq!(sent.to, vec!["human".to_string()]);
        assert!(matches!(
            events.try_recv(),
            Ok(Event::MessageSent { recipients, .. }) if recipients.is_empty()
        ));
        assert_eq!(store.read_message("repo", &a, sent.id).unwrap().body, "x");
        assert!(matches!(
            store.read_message("repo", &b, sent.id),
            Err(Error::NotVisible(_))
        ));
        assert!(store.inbox("repo", &b, false, 50).unwrap().is_empty());
        assert_eq!(
            store.channel_messages("repo", 10).unwrap()[0].summary.to,
            vec!["human".to_string()]
        );
    }

    /// Case: a message to an agent and the human lists both in `to`, agents
    /// first, and reaches the agent. Fixture: `two_agents`, a message from the
    /// first agent to the second and the human.
    #[test]
    fn message_to_agent_and_human_should_list_both() {
        let (store, a, b) = two_agents();
        let to = Recipients {
            agents: AgentRecipients::Named(vec![b.clone()]),
            human: true,
        };
        let sent = store
            .send_message("repo", &NewMessage::new(Sender::Agent(a), to, "s", ""))
            .unwrap();
        assert_eq!(sent.to, vec![b.clone(), "human".to_string()]);
        assert_eq!(store.inbox("repo", &b, true, 50).unwrap()[0].to, sent.to);
    }

    /// Case: `reply_expected` is stored and returned by the send, the inbox and
    /// `read`, and defaults to true. Fixture: `two_agents`, one message with
    /// `reply_expected: false` and one with the default.
    #[test]
    fn reply_expected_should_round_trip() {
        let (store, a, b) = two_agents();
        let base = NewMessage::new(
            Sender::Agent(a),
            Recipients::named(vec![b.clone()]),
            "s",
            "",
        );
        let notice = store
            .send_message(
                "repo",
                &NewMessage {
                    reply_expected: false,
                    ..base.clone()
                },
            )
            .unwrap();
        let normal = store.send_message("repo", &base).unwrap();
        assert!(!notice.reply_expected);
        assert!(normal.reply_expected);
        let inbox = store.inbox("repo", &b, true, 50).unwrap();
        assert_eq!(
            inbox.iter().map(|m| m.reply_expected).collect::<Vec<_>>(),
            vec![false, true]
        );
        assert!(
            !store
                .read_message("repo", &b, notice.id)
                .unwrap()
                .summary
                .reply_expected
        );
    }

    /// Case: the visible chain lists the ancestors an agent sent or received,
    /// oldest first, and stops at the first one it cannot see even when an
    /// older one is visible. A message the agent cannot see is `NotVisible`.
    /// Fixture: `three_agents` and the chain m0 (first to second and third),
    /// m1 (first to second), m2 (second to third), m3 (third to second), each
    /// replying to the one before.
    #[test]
    fn message_chain_visible_should_stop_at_the_first_invisible_ancestor() {
        let (store, a, b, c) = three_agents();
        let send = |from: &str, to: Vec<String>, parent: Option<i64>| {
            store
                .send_message(
                    "repo",
                    &NewMessage {
                        in_reply_to: parent,
                        ..NewMessage::new(
                            Sender::Agent(from.to_string()),
                            Recipients::named(to),
                            "s",
                            "",
                        )
                    },
                )
                .unwrap()
                .id
        };
        let m0 = send(&a, vec![b.clone(), c.clone()], None);
        let m1 = send(&a, vec![b.clone()], Some(m0));
        let m2 = send(&b, vec![c.clone()], Some(m1));
        let m3 = send(&c, vec![b.clone()], Some(m2));
        let ids = |agent: &str| {
            store
                .message_chain_visible("repo", agent, m3)
                .unwrap()
                .iter()
                .map(|m| m.summary.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&c), vec![m2]);
        assert_eq!(ids(&b), vec![m0, m1, m2]);
        assert!(matches!(
            store.message_chain_visible("repo", &a, m3),
            Err(Error::NotVisible(id)) if id == m3
        ));
    }

    /// Case: a message with no parent has an empty visible chain. Fixture:
    /// `unread_mail`, viewed by the recipient.
    #[test]
    fn message_chain_visible_should_be_empty_without_a_parent() {
        let (store, _a, b, id, _events) = unread_mail();
        assert!(
            store
                .message_chain_visible("repo", &b, id)
                .unwrap()
                .is_empty()
        );
    }

    /// Case: `unread_messages` returns the unread mail an agent received, oldest
    /// first, with bodies, and leaves out read mail and mail it only sent.
    /// Fixture: `two_agents`, three messages to the second agent with the
    /// first one read, and one from the second agent to the first.
    #[test]
    fn unread_messages_should_list_unread_received_mail_with_bodies() {
        let (store, a, b) = two_agents();
        let send = |from: &str, to: &str, body: &str| {
            store
                .send_message(
                    "repo",
                    &NewMessage::new(
                        Sender::Agent(from.to_string()),
                        Recipients::named(vec![to.to_string()]),
                        "s",
                        body,
                    ),
                )
                .unwrap()
                .id
        };
        let first = send(&a, &b, "one");
        send(&a, &b, "two");
        send(&b, &a, "mine");
        send(&a, &b, "three");
        store.mark_read("repo", &b, &[first]).unwrap();
        let bodies: Vec<_> = store
            .unread_messages("repo", &b, None, 50)
            .unwrap()
            .into_iter()
            .map(|m| m.body)
            .collect();
        assert_eq!(bodies, vec!["two", "three"]);
    }

    /// Case: `unread_messages` with `after_id` leaves out unread mail with an
    /// id at or below it, which is how the events route resumes from the highest
    /// id a watch printed. Fixture: `two_agents` and three unread messages to
    /// the second agent, resumed after the first.
    #[test]
    fn unread_messages_should_start_after_the_given_id() {
        let (store, a, b) = two_agents();
        let ids: Vec<i64> = ["one", "two", "three"]
            .into_iter()
            .map(|body| {
                store
                    .send_message(
                        "repo",
                        &NewMessage::new(
                            Sender::Agent(a.clone()),
                            Recipients::named(vec![b.clone()]),
                            "s",
                            body,
                        ),
                    )
                    .unwrap()
                    .id
            })
            .collect();
        let bodies: Vec<_> = store
            .unread_messages("repo", &b, Some(ids[0]), 50)
            .unwrap()
            .into_iter()
            .map(|m| m.body)
            .collect();
        assert_eq!(bodies, vec!["two", "three"]);
    }

    /// Case: `mark_delivered` marks read only the given messages the agent
    /// received whose body fits the limit, and counts them; a longer body, a
    /// message the agent only sent and another agent's message stay unread.
    /// Fixture: `three_agents`; to the second agent a 3-character and a
    /// 4-character body, from it one to the first agent, and one to the
    /// third agent, delivered with a limit of 3.
    #[test]
    fn mark_delivered_should_mark_only_received_messages_that_fit() {
        let (store, a, b, c) = three_agents();
        let send = |from: &str, to: &str, body: &str| {
            store
                .send_message(
                    "repo",
                    &NewMessage::new(
                        Sender::Agent(from.to_string()),
                        Recipients::named(vec![to.to_string()]),
                        "s",
                        body,
                    ),
                )
                .unwrap()
                .id
        };
        let fits = send(&a, &b, "\u{e9}\u{e9}\u{e9}");
        let long = send(&a, &b, "abcd");
        let sent_by_b = send(&b, &a, "x");
        let for_c = send(&a, &c, "x");

        let marked = store
            .mark_delivered("repo", &b, &[fits, long, sent_by_b, for_c], 3)
            .unwrap();

        let unread = |agent: &str| -> Vec<i64> {
            store
                .unread_messages("repo", agent, None, 50)
                .unwrap()
                .iter()
                .map(|m| m.summary.id)
                .collect()
        };
        assert_eq!(marked, 1);
        assert_eq!(unread(&b), vec![long]);
        assert_eq!(unread(&a), vec![sent_by_b]);
        assert_eq!(unread(&c), vec![for_c]);
    }

    /// Case: `peek_message` returns the body without marking the message read,
    /// and an uninvolved agent gets `NotVisible`. Fixture: `unread_mail` and a
    /// third agent.
    #[test]
    fn peek_message_should_not_mark_read() {
        let (store, _a, b, id, mut events) = unread_mail();
        let peeked = store.peek_message("repo", &b, id).unwrap();
        assert_eq!(peeked.summary.id, id);
        assert!(!peeked.summary.read);
        assert_eq!(store.inbox("repo", &b, true, 50).unwrap().len(), 1);
        assert!(events.try_recv().is_err());
        let c = store
            .register_agent("repo", "infra", None, None)
            .unwrap()
            .name;
        assert!(matches!(
            store.peek_message("repo", &c, id),
            Err(Error::NotVisible(_))
        ));
    }

    /// Sends `count` messages from `from` to `to` in `repo` with subjects
    /// `m0`, `m1` and so on, and returns their ids in send order.
    fn send_many(store: &Store, from: &str, to: &str, count: usize) -> Vec<i64> {
        (0..count)
            .map(|i| {
                store
                    .send_message(
                        "repo",
                        &NewMessage::new(
                            Sender::Agent(from.to_string()),
                            Recipients::named(vec![to.to_string()]),
                            format!("m{i}"),
                            "",
                        ),
                    )
                    .unwrap()
                    .id
            })
            .collect()
    }

    /// Case: `unread_backlog` counts the unread mail above the given id and
    /// names the highest id, leaves out read mail, and is `None` when nothing
    /// is unread above the id. Fixture: `two_agents` and five messages to the
    /// second agent, the fourth of them read.
    #[test]
    fn unread_backlog_should_count_unread_mail_above_the_id() {
        let (store, a, b) = two_agents();
        let ids = send_many(&store, &a, &b, 5);
        store.mark_read("repo", &b, &[ids[3]]).unwrap();

        let backlog = store.unread_backlog("repo", &b, Some(ids[0])).unwrap();
        let all = store.unread_backlog("repo", &b, None).unwrap();
        let none = store.unread_backlog("repo", &b, Some(ids[4])).unwrap();

        assert_eq!(
            backlog,
            Some(UnreadBacklog {
                count: 3,
                last_id: ids[4]
            })
        );
        assert_eq!(all.map(|b| b.count), Some(4));
        assert_eq!(none, None);
    }

    /// Case: a page holds at most `limit` messages, `more` says whether others
    /// match, and `after_id` continues after the last id of a page. Fixture:
    /// `two_agents` and five messages from the first agent to the second.
    #[test]
    fn inbox_page_should_page_with_after_id_and_more() {
        let (store, a, b) = two_agents();
        let ids = send_many(&store, &a, &b, 5);
        let ids_of = |page: &InboxPage| page.messages.iter().map(|m| m.id).collect::<Vec<_>>();
        let first = store.inbox_page("repo", &b, true, None, 2).unwrap();
        assert_eq!(ids_of(&first), ids[..2]);
        assert!(first.more);
        let last = store.inbox_page("repo", &b, true, Some(ids[2]), 2).unwrap();
        assert_eq!(ids_of(&last), ids[3..]);
        assert!(!last.more);
        let exact = store.inbox_page("repo", &b, true, None, 5).unwrap();
        assert_eq!(exact.messages.len(), 5);
        assert!(!exact.more);
    }

    /// Case: a subject over `MAX_SUBJECT_CHARS` characters is rejected with
    /// the limit in the message, and one at the limit is accepted. Characters
    /// count, not bytes. Fixture: `two_agents` and subjects of 200 and 201
    /// two-byte characters.
    #[test]
    fn send_should_limit_the_subject_length() {
        let (store, a, b) = two_agents();
        let send = |subject: String| {
            store.send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    subject,
                    "",
                ),
            )
        };
        assert!(send("é".repeat(MAX_SUBJECT_CHARS)).is_ok());
        let err = send("é".repeat(MAX_SUBJECT_CHARS + 1)).unwrap_err();
        assert!(
            matches!(&err, Error::InvalidArgument { field: "subject", reason } if reason.contains("200")),
            "{err}"
        );
    }

    /// Case: a body over `MAX_BODY_BYTES` bytes is rejected with the limit and
    /// a hint to split or summarise, and one at the limit is accepted.
    /// Fixture: `two_agents` and bodies of 65536 and 65537 bytes.
    #[test]
    fn send_should_limit_the_body_size() {
        let (store, a, b) = two_agents();
        let send = |body: String| {
            store.send_message(
                "repo",
                &NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::named(vec![b.clone()]),
                    "s",
                    body,
                ),
            )
        };
        assert!(send("x".repeat(MAX_BODY_BYTES)).is_ok());
        let err = send("x".repeat(MAX_BODY_BYTES + 1)).unwrap_err();
        assert!(
            matches!(&err, Error::InvalidArgument { field: "body", reason } if reason.contains("64 KiB") && reason.contains("Split")),
            "{err}"
        );
    }

    /// Case: a channel row counts the recipient rows still unread, so a
    /// broadcast to two agents starts at 2 and drops to 1 when one reads it.
    /// Fixture: `three_agents` and one broadcast from the first agent.
    #[test]
    fn channel_messages_should_count_unread_recipient_rows() {
        let (store, a, b, _) = three_agents();
        let sent = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::all(), "hello", ""),
            )
            .unwrap();
        assert_eq!(store.channel_messages("repo", 10).unwrap()[0].unread, 2);

        store.read_message("repo", &b, sent.id).unwrap();

        assert_eq!(store.channel_messages("repo", 10).unwrap()[0].unread, 1);
    }

    /// Case: a message to the human is unopened until `mark_human_read`, and a
    /// message without the human never is. Fixture: `two_agents`, one message
    /// to `human` and one to the second agent.
    #[test]
    fn channel_messages_should_report_human_unopened() {
        let (store, a, b) = two_agents();
        let to_human = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a.clone()), Recipients::human(), "h", ""),
            )
            .unwrap();
        store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::named(vec![b]), "b", ""),
            )
            .unwrap();
        let unopened = |store: &Store| {
            store
                .channel_messages("repo", 10)
                .unwrap()
                .iter()
                .map(|m| m.human_unopened)
                .collect::<Vec<_>>()
        };
        assert_eq!(unopened(&store), vec![false, true]);

        store.mark_human_read("repo", to_human.id).unwrap();

        assert_eq!(unopened(&store), vec![false, false]);
    }

    /// Case: `mark_human_read` changes a message to the human once, keeping
    /// the first time, and changes nothing for a message without the human or
    /// in another channel. Fixture: `two_agents`, a message to `human` and one
    /// to the second agent, and a channel `other`.
    #[test]
    fn mark_human_read_should_set_the_column_once_and_only_for_mail_to_human() {
        let (store, a, b) = two_agents();
        store.ensure_channel("other").unwrap();
        let to_human = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a.clone()), Recipients::human(), "h", ""),
            )
            .unwrap();
        let to_agent = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::named(vec![b]), "b", ""),
            )
            .unwrap();

        assert!(!store.mark_human_read("other", to_human.id).unwrap());
        assert!(store.mark_human_read("repo", to_human.id).unwrap());
        assert!(!store.mark_human_read("repo", to_human.id).unwrap());
        assert!(!store.mark_human_read("repo", to_agent.id).unwrap());
    }

    /// Case: receipts list each agent recipient by name with its `read_at`,
    /// set for the one that read the message and empty for the other.
    /// Fixture: `three_agents` and a broadcast from the first agent, read by
    /// the second.
    #[test]
    fn receipts_should_list_each_recipient_with_read_at() {
        let (store, a, b, c) = three_agents();
        let sent = store
            .send_message(
                "repo",
                &NewMessage::new(Sender::Agent(a), Recipients::all(), "hello", ""),
            )
            .unwrap();
        store.read_message("repo", &b, sent.id).unwrap();

        let receipts = store.receipts("repo", sent.id).unwrap();

        let shape: Vec<(String, bool)> = receipts
            .into_iter()
            .map(|r| (r.agent, r.read_at.is_some()))
            .collect();
        let mut expected = vec![(b, true), (c, false)];
        expected.sort();
        assert_eq!(shape, expected);
    }
}
