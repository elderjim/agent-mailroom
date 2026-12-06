//! Agent rows: registering an agent under a generated name, listing a
//! channel's agents, updating an agent's profile, and recording that an agent
//! was seen. A name is `<prefix>--<role>` with the role given at registration,
//! and is unique within a channel; `update_agent` changes the role, task,
//! program or model but not the name. The MCP `register` tool calls
//! `register_agent_profile` for a new agent and `update_agent` when it is
//! given an existing `name`. The MCP `list_agents` tool and the `unknown_agent`
//! suggestions and the TUI call `recent_agents`; the MCP resource listing calls
//! `list_agents`. The MCP tools and the events route call `touch_agent`. The
//! events route also calls `watch_opened` and `watch_closed` around each
//! stream, and the TUI calls `watching` to count those agents as active. The
//! `messages` module calls `agent_id` to resolve senders and recipients. This
//! file calls `names` for the prefix and role check.

use std::collections::hash_map::Entry;

use rusqlite::{Connection, OptionalExtension, params};

use super::{Agent, AgentProfile, AgentUpdate, Event, MAX_TASK_CHARS, Store, now, write_tx};
use crate::error::{Error, Result};
use crate::names;

/// How many prefixes `register_agent` tries before it gives up with
/// `NameExhausted`.
const MAX_PREFIX_ATTEMPTS: u32 = 10;

/// The `agents` columns read into an `Agent`, in the order `row_to_agent`
/// expects.
const AGENT_COLUMNS: &str = "name, role, task, program, model, registered_at, last_seen_at";

/// The task as stored: trimmed, with an empty or blank task as `None`.
/// Rejects a task longer than `MAX_TASK_CHARS` characters.
fn checked_task(task: Option<&str>) -> Result<Option<&str>> {
    let Some(task) = task.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let chars = task.chars().count();
    if chars > MAX_TASK_CHARS {
        return Err(Error::InvalidArgument {
            field: "task",
            reason: format!(
                "is {chars} characters; the limit is {MAX_TASK_CHARS}. Keep it to a few words"
            ),
        });
    }
    Ok(Some(task))
}

/// Builds an `Agent` from a row selected with `AGENT_COLUMNS`.
fn row_to_agent(r: &rusqlite::Row<'_>) -> rusqlite::Result<Agent> {
    Ok(Agent {
        name: r.get(0)?,
        role: r.get(1)?,
        task: r.get(2)?,
        program: r.get(3)?,
        model: r.get(4)?,
        registered_at: r.get(5)?,
        last_seen_at: r.get(6)?,
    })
}

impl Store {
    /// Registers a new agent in `channel` with `role`, `program` and `model`
    /// and no task. Shorthand for `register_agent_profile`, which documents
    /// the rules and errors.
    ///
    /// # Errors
    ///
    /// As `register_agent_profile`.
    pub fn register_agent(
        &self,
        channel: &str,
        role: &str,
        program: Option<&str>,
        model: Option<&str>,
    ) -> Result<Agent> {
        self.register_agent_profile(
            channel,
            &AgentProfile {
                program,
                model,
                ..AgentProfile::new(role)
            },
        )
    }

    /// Registers a new agent in `channel` with `profile` and returns it,
    /// creating the channel if needed.
    ///
    /// The role and task are checked before the channel is touched, so a
    /// rejected call leaves no channel row behind. The task is trimmed, a
    /// blank one is stored as none, and it is at most `MAX_TASK_CHARS`
    /// characters. The server picks the prefix. It retries
    /// with a new prefix when the name is already taken in the channel (the
    /// `UNIQUE (channel_id, name)` constraint) and gives up after
    /// `MAX_PREFIX_ATTEMPTS`. `last_seen_at` starts equal to `registered_at`.
    /// The insert and the read-back run in one `BEGIN IMMEDIATE` transaction.
    /// Publishes `Event::ChannelCreated` if this call created the channel, then
    /// `Event::AgentRegistered`, both after the lock is released.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidRole` when the role is not valid,
    /// `Error::InvalidArgument` when the task is too long,
    /// `Error::NameExhausted` when every attempt collided, and `Error::Db` for
    /// any other database failure.
    pub fn register_agent_profile(&self, channel: &str, profile: &AgentProfile) -> Result<Agent> {
        let role = profile.role;
        if !names::is_valid_role(role) {
            return Err(Error::InvalidRole(role.to_string()));
        }
        let task = checked_task(profile.task)?;
        let channel_row = self.ensure_channel(channel)?;
        let agent = {
            let mut conn = self.conn();
            let tx = write_tx(&mut conn)?;
            let mut inserted = None;
            for _ in 0..MAX_PREFIX_ATTEMPTS {
                let name = format!("{}--{role}", names::random_prefix());
                let ts = now();
                // A failed statement leaves the transaction open, so a
                // collision can be retried inside it.
                let result = tx.execute(
                    "INSERT INTO agents (channel_id, name, role, task, program, model, registered_at, last_seen_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                    params![
                        channel_row.id,
                        name,
                        role,
                        task,
                        profile.program,
                        profile.model,
                        ts
                    ],
                );
                match result {
                    Ok(_) => {
                        inserted = Some(name);
                        break;
                    }
                    Err(rusqlite::Error::SqliteFailure(e, _))
                        if e.code == rusqlite::ErrorCode::ConstraintViolation => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let name = inserted
                .ok_or_else(|| Error::NameExhausted(role.to_string(), MAX_PREFIX_ATTEMPTS))?;
            let agent = Self::agent_by_name(&tx, channel_row.id, &name)?
                .ok_or_else(|| Error::UnknownAgent(name))?;
            tx.commit()?;
            agent
        };
        self.publish(Event::AgentRegistered {
            channel: channel.to_string(),
            agent: agent.name.clone(),
        });
        Ok(agent)
    }

    /// Agents in `channel`, sorted by name. An unknown channel lists nothing and
    /// is not created. The MCP resource listing and the TUI call this; the MCP
    /// `list_agents` tool uses `recent_agents` instead.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when the query fails.
    pub fn list_agents(&self, channel: &str) -> Result<Vec<Agent>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {AGENT_COLUMNS} FROM agents
              WHERE channel_id = (SELECT id FROM channels WHERE name = ?1)
              ORDER BY name"
        ))?;
        let rows = stmt.query_map(params![channel], row_to_agent)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(Into::into)
    }

    /// Agents in `channel`, most recently seen first, with ties in name order.
    /// With `active_within_minutes`, only agents whose `last_seen_at` falls
    /// within that many minutes of now. An unknown channel lists nothing and
    /// is not created. The MCP `list_agents` tool uses this order so the
    /// agents still at work come first, and the `unknown_agent` suggestions
    /// use it to pick which names to show.
    ///
    /// # Errors
    ///
    /// Returns `Error::Db` when the query fails.
    pub fn recent_agents(
        &self,
        channel: &str,
        active_within_minutes: Option<u32>,
    ) -> Result<Vec<Agent>> {
        // Timestamps share one fixed format, so text comparison orders them by
        // time and the cutoff can be compared as text.
        let cutoff = active_within_minutes.map(|minutes| {
            (chrono::Utc::now() - chrono::TimeDelta::minutes(i64::from(minutes)))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {AGENT_COLUMNS} FROM agents
              WHERE channel_id = (SELECT id FROM channels WHERE name = ?1)
                AND (?2 IS NULL OR last_seen_at >= ?2)
              ORDER BY last_seen_at DESC, name"
        ))?;
        let rows = stmt.query_map(params![channel, cutoff], row_to_agent)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(Into::into)
    }

    /// Sets `last_seen_at` for `agent` to now and returns the agent. Every MCP
    /// tool that takes an `agent` argument, and the opening of an agent's
    /// events stream, calls this first, so it also confirms the agent is
    /// registered in the channel before anything else happens. The lookup is
    /// a plain read; only the update and read-back for a known agent run in a
    /// `BEGIN IMMEDIATE` transaction. Publishes `Event::AgentSeen` after the
    /// lock is released, and publishes nothing when the agent is unknown.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when the channel does not exist or the
    /// agent is not registered in it, and `Error::Db` when a query fails.
    pub fn touch_agent(&self, channel: &str, agent: &str) -> Result<Agent> {
        let touched = {
            let mut conn = self.conn();
            // An unknown channel or agent is found with plain reads, so a call
            // that is going to fail never waits for SQLite's write lock.
            let channel_id = Self::channel_id_for_agent(&conn, channel, agent)?;
            Self::agent_id(&conn, channel_id, agent)?;
            let tx = write_tx(&mut conn)?;
            let changed = tx.execute(
                "UPDATE agents SET last_seen_at = ?1 WHERE channel_id = ?2 AND name = ?3",
                params![now(), channel_id, agent],
            )?;
            if changed == 0 {
                return Err(Error::UnknownAgent(agent.to_string()));
            }
            let touched = Self::agent_by_name(&tx, channel_id, agent)?
                .ok_or_else(|| Error::UnknownAgent(agent.to_string()))?;
            tx.commit()?;
            touched
        };
        self.publish(Event::AgentSeen {
            channel: channel.to_string(),
            agent: agent.to_string(),
        });
        Ok(touched)
    }

    /// Applies `update` to `agent` and returns the agent. A field left `None`
    /// keeps its current value, and an empty or blank `task` clears the task,
    /// so a resumed session that passes only its name changes nothing. The
    /// name stays as it is, even when it ends in an old role, so the agent's
    /// events stream and the address other agents use keep working. The MCP
    /// `register` tool calls this when given an existing `name`. A new role
    /// and task are checked as `register_agent_profile` checks them. Also
    /// sets `last_seen_at` to now, since the agent just made a call, and
    /// publishes `Event::AgentSeen` after the lock is released. A rejected
    /// call changes nothing and publishes nothing.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidRole` when the role is not valid,
    /// `Error::InvalidArgument` when the task is too long,
    /// `Error::UnknownAgent` when the channel does not exist or the agent is
    /// not registered in it, and `Error::Db` when a query fails.
    pub fn update_agent(&self, channel: &str, agent: &str, update: &AgentUpdate) -> Result<Agent> {
        if let Some(role) = update.role
            && !names::is_valid_role(role)
        {
            return Err(Error::InvalidRole(role.to_string()));
        }
        // `?2` says whether a task was given at all; `?3` is the task to
        // store, NULL when the given one was blank.
        let task_given = update.task.is_some();
        let task = checked_task(update.task)?;
        let updated = {
            let mut conn = self.conn();
            let tx = write_tx(&mut conn)?;
            let channel_id = Self::channel_id_for_agent(&tx, channel, agent)?;
            let changed = tx.execute(
                "UPDATE agents
                    SET role = COALESCE(?1, role),
                        task = CASE WHEN ?2 THEN ?3 ELSE task END,
                        program = COALESCE(?4, program),
                        model = COALESCE(?5, model),
                        last_seen_at = ?6
                  WHERE channel_id = ?7 AND name = ?8",
                params![
                    update.role,
                    task_given,
                    task,
                    update.program,
                    update.model,
                    now(),
                    channel_id,
                    agent
                ],
            )?;
            if changed == 0 {
                return Err(Error::UnknownAgent(agent.to_string()));
            }
            let updated = Self::agent_by_name(&tx, channel_id, agent)?
                .ok_or_else(|| Error::UnknownAgent(agent.to_string()))?;
            tx.commit()?;
            updated
        };
        self.publish(Event::AgentSeen {
            channel: channel.to_string(),
            agent: agent.to_string(),
        });
        Ok(updated)
    }

    /// The id of the agent `name` in the channel `channel_id`. Used to resolve
    /// senders, recipients and the agent a call is made as.
    ///
    /// # Errors
    ///
    /// Returns `Error::UnknownAgent` when no such agent is registered in the
    /// channel, and `Error::Db` when the query fails.
    pub(super) fn agent_id(conn: &Connection, channel_id: i64, name: &str) -> Result<i64> {
        conn.query_row(
            "SELECT id FROM agents WHERE channel_id = ?1 AND name = ?2",
            params![channel_id, name],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| Error::UnknownAgent(name.to_string()))
    }

    /// The agent `name` in the channel `channel_id`, or `None` when it is not
    /// registered there.
    fn agent_by_name(conn: &Connection, channel_id: i64, name: &str) -> Result<Option<Agent>> {
        conn.query_row(
            &format!("SELECT {AGENT_COLUMNS} FROM agents WHERE channel_id = ?1 AND name = ?2"),
            params![channel_id, name],
            row_to_agent,
        )
        .optional()
        .map_err(Into::into)
    }
}

impl Store {
    /// Records that an events stream for `agent` in `channel` opened, and
    /// publishes `Event::WatchOpened` when it is the agent's only open
    /// stream. An agent can briefly have two while `watch` reconnects, so the
    /// streams are counted. The caller has already checked that the agent is
    /// registered.
    pub fn watch_opened(&self, channel: &str, agent: &str) {
        let first = {
            let mut watches = self.watches();
            let count = watches
                .entry((channel.to_string(), agent.to_string()))
                .or_insert(0);
            *count += 1;
            *count == 1
        };
        if first {
            self.publish(Event::WatchOpened {
                channel: channel.to_string(),
                agent: agent.to_string(),
            });
        }
    }

    /// Records that an events stream for `agent` in `channel` closed, and
    /// publishes `Event::WatchClosed` when it was the agent's last. A close
    /// with no open stream counted changes nothing.
    pub fn watch_closed(&self, channel: &str, agent: &str) {
        let last = {
            let mut watches = self.watches();
            match watches.entry((channel.to_string(), agent.to_string())) {
                Entry::Occupied(mut open) => {
                    *open.get_mut() -= 1;
                    let last = *open.get() == 0;
                    if last {
                        open.remove();
                    }
                    last
                }
                Entry::Vacant(_) => false,
            }
        };
        if last {
            self.publish(Event::WatchClosed {
                channel: channel.to_string(),
                agent: agent.to_string(),
            });
        }
    }

    /// The agents in `channel` with at least one open events stream, sorted.
    pub fn watching(&self, channel: &str) -> Vec<String> {
        let mut agents: Vec<String> = self
            .watches()
            .keys()
            .filter(|(c, _)| c == channel)
            .map(|(_, a)| a.clone())
            .collect();
        agents.sort();
        agents
    }
}

/// Tests for registering, listing and touching agents.
#[cfg(test)]
mod tests {
    use crate::error::Error;
    use crate::store::{Agent, AgentProfile, AgentUpdate, Event, MAX_TASK_CHARS, Store};

    /// Case: two registrations with one role get distinct names ending in the
    /// role, and publish `ChannelCreated` then `AgentRegistered`. Fixture: an
    /// in-memory store with one subscriber.
    #[test]
    fn register_returns_prefixed_unique_names() {
        let store = Store::open_in_memory().unwrap();
        let mut events = store.subscribe();
        let a = store
            .register_agent("repo", "backend", Some("claude-code"), None)
            .unwrap();
        let b = store.register_agent("repo", "backend", None, None).unwrap();
        assert!(a.name.ends_with("--backend"), "{}", a.name);
        assert_ne!(a.name, b.name);
        assert_eq!(a.program.as_deref(), Some("claude-code"));
        assert!(matches!(
            events.try_recv(),
            Ok(Event::ChannelCreated { .. })
        ));
        assert!(
            matches!(events.try_recv(), Ok(Event::AgentRegistered { agent, .. }) if agent == a.name)
        );
    }

    /// Case: `Human` and `human` are rejected as roles. Fixture: an empty
    /// in-memory store.
    #[test]
    fn register_rejects_bad_roles() {
        let store = Store::open_in_memory().unwrap();
        assert!(matches!(
            store.register_agent("repo", "Human", None, None),
            Err(Error::InvalidRole(_))
        ));
        assert!(matches!(
            store.register_agent("repo", "human", None, None),
            Err(Error::InvalidRole(_))
        ));
    }

    /// Case: listing is scoped to one channel, and touching an unknown agent or
    /// an agent from another channel fails with `UnknownAgent`. Fixture: one
    /// agent in `repo` and one in `other`.
    #[test]
    fn list_and_touch() {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "backend", None, None).unwrap();
        store
            .register_agent("other", "backend", None, None)
            .unwrap();
        let listed = store.list_agents("repo").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, a.name);
        let touched = store.touch_agent("repo", &a.name).unwrap();
        assert!(touched.last_seen_at >= a.last_seen_at);
        assert!(matches!(
            store.touch_agent("repo", "nobody--x"),
            Err(Error::UnknownAgent(_))
        ));
        assert!(matches!(
            store.touch_agent("other", &a.name),
            Err(Error::UnknownAgent(_))
        ));
    }

    /// Case: a successful touch publishes exactly one `AgentSeen`. Fixture: one
    /// registered agent, subscribed after registration.
    #[test]
    fn touch_agent_should_publish_agent_seen_on_success() {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "backend", None, None).unwrap();
        let mut events = store.subscribe();
        store.touch_agent("repo", &a.name).unwrap();
        assert!(matches!(
            events.try_recv(),
            Ok(Event::AgentSeen { channel, agent }) if channel == "repo" && agent == a.name
        ));
        assert!(events.try_recv().is_err());
    }

    /// Case: a touch that fails publishes no event. Fixture: an unknown agent in
    /// a known channel, then an unknown channel.
    #[test]
    fn touch_agent_should_publish_nothing_for_an_unknown_agent() {
        let store = Store::open_in_memory().unwrap();
        store.register_agent("repo", "backend", None, None).unwrap();
        let mut events = store.subscribe();
        assert!(store.touch_agent("repo", "nobody--x").is_err());
        assert!(store.touch_agent("missing", "nobody--x").is_err());
        assert!(events.try_recv().is_err());
    }

    /// An agent in `repo` registered with role `backend`, a task, a program
    /// and a model. Returns the store and the agent.
    fn full_agent() -> (Store, Agent) {
        let store = Store::open_in_memory().unwrap();
        let agent = store
            .register_agent_profile(
                "repo",
                &AgentProfile {
                    task: Some("old task"),
                    program: Some("claude-code"),
                    model: Some("opus"),
                    ..AgentProfile::new("backend")
                },
            )
            .unwrap();
        (store, agent)
    }

    /// Case: `update_agent` with nothing set keeps every field and the name,
    /// moves `last_seen_at` and publishes `AgentSeen`. Fixture: `full_agent`,
    /// subscribed after registration.
    #[test]
    fn update_agent_should_keep_the_fields_it_is_not_given() {
        let (store, a) = full_agent();
        let mut events = store.subscribe();
        let updated = store
            .update_agent("repo", &a.name, &AgentUpdate::default())
            .unwrap();
        assert_eq!(
            (updated.name.as_str(), updated.role.as_str()),
            (a.name.as_str(), "backend")
        );
        assert_eq!(updated.task.as_deref(), Some("old task"));
        assert_eq!(updated.program.as_deref(), Some("claude-code"));
        assert_eq!(updated.model.as_deref(), Some("opus"));
        assert!(updated.last_seen_at >= a.last_seen_at);
        assert!(matches!(
            events.try_recv(),
            Ok(Event::AgentSeen { channel, agent }) if channel == "repo" && agent == a.name
        ));
        assert!(events.try_recv().is_err());
    }

    /// Case: `update_agent` changes only the fields it is given and keeps the
    /// name. Fixture: `full_agent`, updated with a new role and task.
    #[test]
    fn update_agent_should_change_only_the_given_fields() {
        let (store, a) = full_agent();
        let updated = store
            .update_agent(
                "repo",
                &a.name,
                &AgentUpdate {
                    role: Some("reviewer"),
                    task: Some("reviewing the parser"),
                    ..AgentUpdate::default()
                },
            )
            .unwrap();
        assert_eq!(updated.name, a.name);
        assert_eq!(updated.role, "reviewer");
        assert_eq!(updated.task.as_deref(), Some("reviewing the parser"));
        assert_eq!(updated.program.as_deref(), Some("claude-code"));
        assert_eq!(store.list_agents("repo").unwrap()[0], updated);
    }

    /// Case: an empty or blank `task` clears the stored task. Fixture:
    /// `full_agent`, updated with `task: "  "`.
    #[test]
    fn update_agent_should_clear_the_task_when_given_an_empty_one() {
        let (store, a) = full_agent();
        let updated = store
            .update_agent(
                "repo",
                &a.name,
                &AgentUpdate {
                    task: Some("  "),
                    ..AgentUpdate::default()
                },
            )
            .unwrap();
        assert_eq!(updated.task, None);
        assert_eq!(updated.model.as_deref(), Some("opus"));
    }

    /// Case: `update_agent` rejects a role `register_agent` would reject, a
    /// task over `MAX_TASK_CHARS` and an unknown agent or channel, changes
    /// nothing and publishes nothing. Fixture: one registered agent,
    /// subscribed after registration.
    #[test]
    fn update_agent_should_reject_bad_input_and_unknown_agents() {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "backend", None, None).unwrap();
        let mut events = store.subscribe();
        let role = |role| AgentUpdate {
            role: Some(role),
            ..AgentUpdate::default()
        };
        assert!(matches!(
            store.update_agent("repo", &a.name, &role("human")),
            Err(Error::InvalidRole(_))
        ));
        assert!(matches!(
            store.update_agent("repo", &a.name, &role("Bad Role")),
            Err(Error::InvalidRole(_))
        ));
        let long = "x".repeat(MAX_TASK_CHARS + 1);
        assert!(matches!(
            store.update_agent(
                "repo",
                &a.name,
                &AgentUpdate {
                    task: Some(&long),
                    ..AgentUpdate::default()
                }
            ),
            Err(Error::InvalidArgument { field: "task", .. })
        ));
        assert!(matches!(
            store.update_agent("repo", "nobody--x", &role("ok")),
            Err(Error::UnknownAgent(_))
        ));
        assert!(matches!(
            store.update_agent("missing", &a.name, &role("ok")),
            Err(Error::UnknownAgent(_))
        ));
        assert_eq!(store.list_agents("repo").unwrap()[0].role, "backend");
        assert!(events.try_recv().is_err());
    }

    /// Case: registering with a task over `MAX_TASK_CHARS` characters is
    /// rejected with the limit in the message and creates nothing, while one
    /// at the limit is accepted. Fixture: an empty in-memory store.
    #[test]
    fn register_agent_profile_should_limit_the_task_length() {
        let store = Store::open_in_memory().unwrap();
        let register = |task: &str| {
            store.register_agent_profile(
                "repo",
                &AgentProfile {
                    task: Some(task),
                    ..AgentProfile::new("backend")
                },
            )
        };
        let err = register(&"é".repeat(MAX_TASK_CHARS + 1)).unwrap_err();
        assert!(
            matches!(&err, Error::InvalidArgument { field: "task", reason } if reason.contains("200")),
            "{err}"
        );
        assert!(store.list_channels().unwrap().is_empty());
        assert!(register(&"é".repeat(MAX_TASK_CHARS)).is_ok());
    }

    /// Case: a task given at registration is stored and listed, and one left
    /// out reads as `None`. Fixture: two agents in `repo`, one with a task.
    #[test]
    fn register_agent_profile_should_store_the_task() {
        let store = Store::open_in_memory().unwrap();
        let with_task = store
            .register_agent_profile(
                "repo",
                &AgentProfile {
                    task: Some("fixing login"),
                    ..AgentProfile::new("backend")
                },
            )
            .unwrap();
        let without = store
            .register_agent("repo", "frontend", None, None)
            .unwrap();
        assert_eq!(with_task.task.as_deref(), Some("fixing login"));
        assert_eq!(without.task, None);
    }

    /// Sets `last_seen_at` of `name` in `repo` to `ts`, so a test can age an
    /// agent without waiting.
    fn set_last_seen(store: &Store, name: &str, ts: &str) {
        store
            .conn()
            .execute(
                "UPDATE agents SET last_seen_at = ?1 WHERE name = ?2",
                rusqlite::params![ts, name],
            )
            .unwrap();
    }

    /// Case: `recent_agents` lists the most recently seen agent first and
    /// breaks ties by name. Fixture: three agents in `repo` with fixed
    /// `last_seen_at` values, two of them equal.
    #[test]
    fn recent_agents_should_list_the_most_recently_seen_first() {
        let store = Store::open_in_memory().unwrap();
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        let b = store.register_agent("repo", "b", None, None).unwrap().name;
        let c = store.register_agent("repo", "c", None, None).unwrap().name;
        set_last_seen(&store, &a, "2026-01-01T00:00:00.000Z");
        set_last_seen(&store, &b, "2026-01-03T00:00:00.000Z");
        set_last_seen(&store, &c, "2026-01-01T00:00:00.000Z");
        let mut tied = vec![a, c];
        tied.sort();
        let names: Vec<String> = store
            .recent_agents("repo", None)
            .unwrap()
            .into_iter()
            .map(|x| x.name)
            .collect();
        assert_eq!(names, [vec![b], tied].concat());
    }

    /// Case: `recent_agents` with a window leaves out agents last seen before
    /// it. Fixture: one agent seen now and one last seen in 2020.
    #[test]
    fn recent_agents_should_leave_out_agents_idle_longer_than_the_window() {
        let store = Store::open_in_memory().unwrap();
        let fresh = store.register_agent("repo", "a", None, None).unwrap().name;
        let stale = store.register_agent("repo", "b", None, None).unwrap().name;
        set_last_seen(&store, &stale, "2020-01-01T00:00:00.000Z");
        let names: Vec<String> = store
            .recent_agents("repo", Some(5))
            .unwrap()
            .into_iter()
            .map(|x| x.name)
            .collect();
        assert_eq!(names, vec![fresh]);
        assert_eq!(store.recent_agents("repo", None).unwrap().len(), 2);
    }

    /// Case: `recent_agents` for a channel that does not exist is empty and
    /// does not create it. Fixture: an empty in-memory store.
    #[test]
    fn recent_agents_should_be_empty_for_an_unknown_channel() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.recent_agents("missing", None).unwrap().is_empty());
        assert!(store.list_channels().unwrap().is_empty());
    }

    /// Case: a second stream for the same agent publishes nothing, the first
    /// close publishes nothing while one stream is still open, and the last
    /// close publishes `WatchClosed`. Fixture: an in-memory store, one
    /// subscriber and two opens and two closes for one agent.
    #[test]
    fn watch_should_publish_on_the_first_open_and_the_last_close_only() {
        let store = Store::open_in_memory().unwrap();
        let mut events = store.subscribe();

        store.watch_opened("repo", "a--x");
        store.watch_opened("repo", "a--x");
        assert!(matches!(
            events.try_recv(),
            Ok(Event::WatchOpened { channel, agent }) if channel == "repo" && agent == "a--x"
        ));
        assert!(events.try_recv().is_err());

        store.watch_closed("repo", "a--x");
        assert!(events.try_recv().is_err());
        store.watch_closed("repo", "a--x");
        assert!(matches!(events.try_recv(), Ok(Event::WatchClosed { .. })));
        store.watch_closed("repo", "a--x");
        assert!(events.try_recv().is_err());
    }

    /// Case: `watching` lists the agents with an open stream in the channel
    /// asked for, sorted, and drops an agent once its stream closes.
    /// Fixture: streams for two agents in `repo` and one in `other`.
    #[test]
    fn watching_should_list_agents_with_an_open_stream_per_channel() {
        let store = Store::open_in_memory().unwrap();
        store.watch_opened("repo", "b--y");
        store.watch_opened("repo", "a--x");
        store.watch_opened("other", "c--z");
        assert_eq!(store.watching("repo"), ["a--x", "b--y"]);

        store.watch_closed("repo", "a--x");

        assert_eq!(store.watching("repo"), ["b--y"]);
        assert_eq!(store.watching("other"), ["c--z"]);
    }
}
