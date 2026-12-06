//! Channel rows: creating a channel on first use, listing channels with their
//! unread counts, and resolving a channel name to its id for the other store
//! modules. `agents` and `messages` call `channel_id` and `channel_id_for_agent`
//! and use `ensure_channel` when registering or sending. The MCP handlers call
//! `ensure_channel`, and the TUI calls `list_channels`.

use rusqlite::{OptionalExtension, params};

use super::{Channel, ChannelSummary, Event, Store, now, write_tx};
use crate::error::{Error, Result};

impl Store {
    /// Returns the channel named `name`, creating it if needed. A channel row
    /// is created the first time an agent registers, lists agents or sends in
    /// it, so no separate setup step is needed. Publishes
    /// `Event::ChannelCreated` only when this call inserted the row. An
    /// existing channel is found with a plain read, so the common case never
    /// waits for SQLite's write lock. A missing one is looked up again and
    /// inserted in one `BEGIN IMMEDIATE` transaction, so two calls cannot both
    /// create it.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when a query fails.
    pub fn ensure_channel(&self, name: &str) -> Result<Channel> {
        let created = {
            let mut conn = self.conn();
            if let Some(id) = Self::find_channel(&conn, name)? {
                return Ok(Channel {
                    id,
                    name: name.to_string(),
                });
            }
            let tx = write_tx(&mut conn)?;
            match Self::find_channel(&tx, name)? {
                Some(id) => {
                    return Ok(Channel {
                        id,
                        name: name.to_string(),
                    });
                }
                None => {
                    tx.execute(
                        "INSERT INTO channels (name, created_at) VALUES (?1, ?2)",
                        params![name, now()],
                    )?;
                    let channel = Channel {
                        id: tx.last_insert_rowid(),
                        name: name.to_string(),
                    };
                    tx.commit()?;
                    channel
                }
            }
        };
        self.publish(Event::ChannelCreated {
            channel: name.to_string(),
        });
        Ok(created)
    }

    /// Every channel, sorted by name, with its count of unread recipient rows
    /// and of mail the human has not opened. The unread count covers all
    /// agents in the channel, so one message to three agents adds three until
    /// each reads it. The human's counts are per message: `human_unread` has
    /// every message to `human` with no `human_read_at`, and `human_urgent`
    /// the urgent ones among them. A channel with no mail has 0 in each.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when the query fails.
    pub fn list_channels(&self) -> Result<Vec<ChannelSummary>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT c.name,
                    (SELECT COUNT(*) FROM recipients r
                       JOIN messages m ON m.id = r.message_id
                      WHERE m.channel_id = c.id AND r.read_at IS NULL),
                    (SELECT COUNT(*) FROM messages m
                      WHERE m.channel_id = c.id AND m.to_human = 1
                        AND m.human_read_at IS NULL),
                    (SELECT COUNT(*) FROM messages m
                      WHERE m.channel_id = c.id AND m.to_human = 1
                        AND m.human_read_at IS NULL AND m.importance = 'urgent')
               FROM channels c ORDER BY c.name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ChannelSummary {
                name: r.get(0)?,
                unread: r.get(1)?,
                human_unread: r.get(2)?,
                human_urgent: r.get(3)?,
            })
        })?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(Into::into)
    }

    /// The id of the channel named `name`, or `None` when there is none.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when the query fails.
    fn find_channel(conn: &rusqlite::Connection, name: &str) -> Result<Option<i64>> {
        conn.query_row(
            "SELECT id FROM channels WHERE name = ?1",
            params![name],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// The id of the channel named `name`. Does not create the channel.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidArgument` with field `channel` when no channel has
    /// that name, and `Error::Db` when the query fails.
    pub(super) fn channel_id(conn: &rusqlite::Connection, name: &str) -> Result<i64> {
        Self::find_channel(conn, name)?.ok_or_else(|| Error::InvalidArgument {
            field: "channel",
            reason: format!("unknown channel {name:?}"),
        })
    }

    /// The channel's id for a call made as `agent`. The channel comes from the
    /// URL, not from a tool argument, so the only argument the caller can have
    /// got wrong is `agent`: an agent cannot be registered in a channel that has
    /// no row. An unknown channel therefore maps to `UnknownAgent`, the code the
    /// tool reports for an unregistered agent. Any other error, such as a
    /// database failure, propagates unchanged.
    pub(super) fn channel_id_for_agent(
        conn: &rusqlite::Connection,
        channel: &str,
        agent: &str,
    ) -> Result<i64> {
        match Self::channel_id(conn, channel) {
            Err(Error::InvalidArgument {
                field: "channel", ..
            }) => Err(Error::UnknownAgent(agent.to_string())),
            other => other,
        }
    }
}

/// Tests for channel creation, listing and id lookup.
#[cfg(test)]
mod tests {
    use crate::error::Error;
    use crate::store::{Event, Importance, NewMessage, Recipients, Sender, Store};

    /// Case: a channel that does not exist maps to `UnknownAgent` carrying the
    /// agent's name. Fixture: an empty in-memory store.
    #[test]
    fn channel_id_for_agent_maps_an_unknown_channel_to_unknown_agent() {
        let store = Store::open_in_memory().unwrap();
        let conn = store.conn();
        let result = Store::channel_id_for_agent(&conn, "missing-channel", "x--y");
        assert!(matches!(result, Err(Error::UnknownAgent(name)) if name == "x--y"));
    }

    /// Case: a second `ensure_channel` returns the same row and publishes no
    /// second event. Fixture: an in-memory store with one subscriber.
    #[test]
    fn ensure_channel_is_idempotent_and_publishes_once() {
        let store = Store::open_in_memory().unwrap();
        let mut events = store.subscribe();
        let a = store.ensure_channel("repo-a").unwrap();
        let b = store.ensure_channel("repo-a").unwrap();
        assert_eq!(a.id, b.id);
        assert_eq!(a.name, "repo-a");
        assert!(
            matches!(events.try_recv(), Ok(Event::ChannelCreated { channel }) if channel == "repo-a")
        );
        assert!(events.try_recv().is_err());
    }

    /// Case: channels list in name order with no unread mail. Fixture: two
    /// channels created in reverse alphabetical order.
    #[test]
    fn list_channels_is_sorted_by_name_with_zero_unread() {
        let store = Store::open_in_memory().unwrap();
        store.ensure_channel("zeta").unwrap();
        store.ensure_channel("alpha").unwrap();
        let names: Vec<_> = store
            .list_channels()
            .unwrap()
            .into_iter()
            .map(|c| (c.name, c.unread))
            .collect();
        assert_eq!(
            names,
            vec![("alpha".to_string(), 0), ("zeta".to_string(), 0)]
        );
    }

    /// Case: `human_unread` counts messages to the human until the human opens
    /// them, broadcasts that include the human among them, and
    /// `human_urgent` counts only the urgent ones. Mail without the human
    /// counts in neither. Fixture: one agent in `repo` sending to `human`
    /// (urgent), to `all, human`, and to `all`, then the human opening the
    /// urgent one.
    #[test]
    fn list_channels_should_count_unopened_and_urgent_mail_for_the_human() {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        store.register_agent("repo", "b", None, None).unwrap();
        let send = |to: Recipients, importance: Importance| {
            store
                .send_message(
                    "repo",
                    &NewMessage {
                        importance,
                        ..NewMessage::new(Sender::Agent(a.clone()), to, "s", "")
                    },
                )
                .unwrap()
                .id
        };
        let urgent = send(Recipients::human(), Importance::Urgent);
        send(Recipients::from_names(["all", "human"]), Importance::Normal);
        send(Recipients::all(), Importance::Normal);
        let counts = |store: &Store| {
            let c = &store.list_channels().unwrap()[0];
            (c.human_unread, c.human_urgent)
        };
        assert_eq!(counts(&store), (2, 1));

        store.mark_human_read("repo", urgent).unwrap();

        assert_eq!(counts(&store), (1, 0));
    }
}
