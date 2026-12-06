//! The MCP side of Agent Mailroom: the seven tools, the per-agent inbox
//! resource and the server instructions that MCP clients show to agents. The
//! `http` router mounts `Mailroom` under `/channels/{name}/mcp` and attaches
//! the channel name to each request; every handler here reads that name and
//! forwards to `Mailroom::call`, which takes and returns plain JSON so tests
//! can drive it without a transport. `call` resolves which agent is calling
//! (the name `register` bound to the session, or the `agent` argument),
//! validates arguments, turns `Error` values into the codes in the spec with
//! messages that tell the agent what to do next, and calls the `store` for
//! everything else. The handlers run `call` and the store reads on the
//! blocking thread pool, so a slow database call never stalls the executor.

use std::sync::{Arc, Mutex, PoisonError};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::Error;
use crate::store::{
    ALL, Agent, AgentProfile, AgentUpdate, HUMAN, Importance, NewMessage, Recipients, Sender, Store,
};

/// The channel name taken from the URL path. The `http` router has already
/// checked it against the channel name pattern and stores it in the request
/// extensions, which is the only way a handler learns its channel: the channel
/// is never a tool argument.
#[derive(Debug, Clone)]
pub struct ChannelName(pub String);

/// The text MCP clients show to the model when the server connects. It covers
/// the order of use: `register` first, which binds the name to the session
/// when the client keeps one (`bound: true`), so the other tools can go
/// without `agent`; passing `agent` on every call when it does not
/// (`bound: false`); and `register` with `name` to bind the name again after
/// the server restarts.
const INSTRUCTIONS: &str = "Mail between the coding agents working in this project. \
Call `register` once per session with a short kebab-case role. It returns your full name. With \
`bound: true` the name is bound to this session and later calls can leave out `agent`; with \
`bound: false` this client keeps no session, so pass your name as `agent` on every call. If a \
call says `agent` is required in a session that had a bound name (for example after the server \
restarted), call `register` again with `name` set to your full name to bind it again. Use \
`inbox` for unread mail, `read` to read a message and mark it read, and `send` with \
`in_reply_to` to reply.";

/// The note `register` adds to its result when the request has no session
/// (`Session::None`), so the agent knows the name was not bound.
const UNBOUND_NOTE: &str =
    "This client keeps no MCP session, so the name is not bound. Pass it as `agent` on every call.";

/// The request header that carries the MCP session id. rmcp serves a request
/// without it on a service of its own, so nothing `register` binds outlasts
/// that request.
const SESSION_HEADER: &str = "mcp-session-id";

/// How many messages `inbox` and `search` return when the caller gives no
/// `limit`.
const DEFAULT_LIMIT: u32 = 50;

/// How many agent names an `unknown_agent` error for `to` lists at most.
const MAX_SUGGESTED_NAMES: usize = 10;

/// The agent a session registered as. `register` sets it and every tool that
/// acts as an agent falls back to it when `agent` is left out. The channel is
/// kept with the name because the session id is not tied to a channel path,
/// so a binding only counts in the channel it was made in.
#[derive(Debug, Clone)]
struct Binding {
    /// The channel `register` was called in.
    channel: String,
    /// The full agent name `register` returned.
    name: String,
}

/// Whether the request a tool runs for belongs to an MCP session that rmcp
/// keeps between requests. It decides whether `register` binds its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    /// The request carried an `mcp-session-id`, so the same `Mailroom` serves
    /// the session's later requests and a binding lasts. `Mailroom::call`
    /// assumes this.
    Kept,
    /// The request had no session id. rmcp serves such a request, which is
    /// how clients on the `2026-07-28` protocol send every request, on a
    /// fresh `Mailroom` that it drops afterwards, so a binding would be lost.
    None,
}

/// The MCP service. The streamable HTTP service builds one per MCP session,
/// so the name bound by `register` belongs to that session alone. A request
/// without a session gets a `Mailroom` of its own, which binds nothing (see
/// `Session`). The channel comes from each request.
#[derive(Clone)]
pub struct Mailroom {
    /// The shared store every tool reads and writes.
    store: Arc<Store>,
    /// The name this session registered as, if any. Shared by clones of this
    /// value, which all serve the same session.
    binding: Arc<Mutex<Option<Binding>>>,
    /// The tools declared in the `#[tool_router]` block, used by the
    /// `#[tool_handler]` implementation to list and call them.
    tool_router: ToolRouter<Self>,
}

// The doc comments on the `*Params` types and their fields become the JSON
// schema descriptions that MCP clients show to agents, so they are written for
// the agent and kept short. Developer notes use `//`. The types also derive
// `Serialize` so each tool wrapper can hand its arguments to `call` as JSON.

/// Arguments of `register`.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RegisterParams {
    /// Short kebab-case description of what this agent works on, like `backend` or `ui-tests`. Required without `name`; with `name`, omit to keep the current role.
    pub role: Option<String>,
    /// Your existing full name. Pass only this to resume it in a new session; any other field you pass updates it.
    pub name: Option<String>,
    /// What you are working on now, at most 200 characters. Shown by `list_agents`. `""` clears it.
    pub task: Option<String>,
    /// The agent program, like `claude-code`.
    pub program: Option<String>,
    /// The model the agent runs on.
    pub model: Option<String>,
}

/// Arguments of `list_agents`.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListAgentsParams {
    /// Only agents that made a call within this many minutes.
    pub active_within_minutes: Option<u32>,
}

/// Who a message goes to.
// `untagged` makes the wire form a bare string or a bare array. Both go
// through `Recipients::from_names`, so `all` and `human` mean the same in
// either form.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum To {
    /// One recipient: a full agent name, `all` or `human`.
    One(String),
    /// Several recipients: full agent names, `all` or `human`.
    Many(Vec<String>),
}

/// Arguments of `send`.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SendParams {
    /// Your full name. Needed unless `register` returned `bound: true` in this session.
    pub agent: Option<String>,
    /// Full agent names, `all` (every other agent) or `human` (the developer). `all` combines only with `human`. Optional with `in_reply_to`: defaults to the parent's sender, or its recipients if you sent it.
    pub to: Option<To>,
    /// One short line, at most 200 characters. Optional with `in_reply_to`: defaults to `Re: <parent subject>`.
    pub subject: Option<String>,
    /// Markdown body, at most 64 KiB.
    pub body: String,
    /// `normal` (default) or `urgent`.
    pub importance: Option<Importance>,
    /// Id of the message this replies to.
    pub in_reply_to: Option<i64>,
    /// Set false for a notice that needs no reply. Default true.
    pub reply_expected: Option<bool>,
}

/// Arguments of `inbox`.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InboxParams {
    /// Your full name. Needed unless `register` returned `bound: true` in this session.
    pub agent: Option<String>,
    /// Only unread messages. Default true.
    pub unread_only: Option<bool>,
    /// Only messages with a greater id. Pass the last id of the previous page.
    pub after_id: Option<i64>,
    /// Default 50.
    pub limit: Option<u32>,
}

/// Arguments of `read`.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReadParams {
    /// Your full name. Needed unless `register` returned `bound: true` in this session.
    pub agent: Option<String>,
    /// Id of the message to read.
    pub message_id: i64,
    /// Also return `thread`: the earlier messages this one replies to that you can see, oldest first.
    pub include_thread: Option<bool>,
}

/// Arguments of `mark_read`.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MarkReadParams {
    /// Your full name. Needed unless `register` returned `bound: true` in this session.
    pub agent: Option<String>,
    /// Ids of the messages to mark read.
    pub message_ids: Vec<i64>,
}

/// Arguments of `search`.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchParams {
    /// Your full name. Needed unless `register` returned `bound: true` in this session.
    pub agent: Option<String>,
    /// Substring matched against subject and body.
    pub query: String,
    /// Default 50.
    pub limit: Option<u32>,
}

/// Why a tool call failed, before `call` turns it into `{"error": ...}`.
#[derive(Debug)]
enum Failure {
    /// An error reported with its own code and `Display` text.
    Error(Error),
    /// An unknown agent name, reported as `unknown_agent` with a message
    /// that names the argument it came from and says what to do instead.
    UnknownAgent(String),
}

impl Failure {
    /// The code reported to the client: the error's own code, or
    /// `unknown_agent`.
    fn code(&self) -> &'static str {
        match self {
            Failure::Error(e) => e.code(),
            Failure::UnknownAgent(_) => "unknown_agent",
        }
    }
}

impl From<Error> for Failure {
    /// Wraps a store or argument error unchanged.
    fn from(e: Error) -> Self {
        Failure::Error(e)
    }
}

/// The JSON form of a failed call: `{"error": {"code", "message"}}`. The code
/// is a stable string from `Failure::code`; the message never includes SQL.
fn error_value(code: &str, message: &str) -> Value {
    json!({ "error": { "code": code, "message": message } })
}

/// The JSON form of a successful call: `{"ok": <value>}`.
fn ok_value<T: serde::Serialize>(v: T) -> Value {
    json!({ "ok": v })
}

/// Deserialises a tool's arguments. A failure becomes `invalid_argument`. Calls
/// that arrive through MCP were already deserialised into the tool's parameter
/// type by rmcp, so in practice this only rejects arguments passed to `call`
/// directly.
fn parse<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, Error> {
    serde_json::from_value(args).map_err(|e| Error::InvalidArgument {
        field: "arguments",
        reason: e.to_string(),
    })
}

/// Serialises a tool's arguments or result to JSON. Only for the `*Params`
/// types and the store's result types (agents, inbox pages, message summaries
/// and details); the `expect` below relies on that.
#[expect(
    clippy::expect_used,
    reason = "every argument and result type derives Serialize over strings, numbers, bools, options and unit enums, which serde_json always accepts"
)]
fn to_json<T: serde::Serialize>(v: T) -> Value {
    serde_json::to_value(v).expect("tool arguments and results serialise to JSON")
}

/// The names in `agents` that `wanted` could have meant: those whose prefix
/// (`<prefix>--`) or role (`--<role>`, or the agent's current role) equals
/// `wanted`. When `wanted` is itself a full name, its prefix and role parts
/// are matched separately, so a typo in one part still finds the agent. The
/// comparison ignores ASCII case. The order of `agents` is kept.
fn similar_names<'a>(wanted: &str, agents: &'a [Agent]) -> Vec<&'a str> {
    let wanted = wanted.trim().to_ascii_lowercase();
    let (want_prefix, want_role) = wanted
        .split_once("--")
        .unwrap_or((wanted.as_str(), wanted.as_str()));
    agents
        .iter()
        .filter(|agent| {
            let (prefix, role) = agent.name.split_once("--").unwrap_or((&agent.name, ""));
            prefix == want_prefix || role == want_role || agent.role == want_role
        })
        .map(|agent| agent.name.as_str())
        .collect()
}

/// The message for an unknown name in `to`, given the channel's other agents,
/// most recently seen first. One similar name (see `similar_names`) becomes a
/// "did you mean"; otherwise the message lists up to `MAX_SUGGESTED_NAMES`
/// names and how many more `list_agents` would show.
fn unknown_recipient_message(wanted: &str, others: &[Agent]) -> String {
    if let [only] = similar_names(wanted, others).as_slice() {
        return format!("to: no agent {wanted:?} in this channel; did you mean {only:?}?");
    }
    if others.is_empty() {
        return format!(
            "to: no agent {wanted:?} in this channel, and no other agent is registered. Use \"human\" to write to the developer."
        );
    }
    let shown: Vec<String> = others
        .iter()
        .take(MAX_SUGGESTED_NAMES)
        .map(|a| format!("{:?}", a.name))
        .collect();
    let rest = others.len().saturating_sub(MAX_SUGGESTED_NAMES);
    let more = if rest > 0 {
        format!(" and {rest} more (see list_agents)")
    } else {
        String::new()
    };
    format!(
        "to: no agent {wanted:?} in this channel. Agents here, most recently active first: {}{more}. Use a full name, \"all\" or \"human\".",
        shown.join(", ")
    )
}

impl Mailroom {
    /// Builds a service over `store` with no name bound. The streamable HTTP
    /// service calls it through a factory closure for each new MCP session.
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store,
            binding: Arc::default(),
            tool_router: Self::tool_router(),
        }
    }

    /// Runs `tool` in `channel` with JSON `args` and returns `{"ok": ...}` or
    /// `{"error": {"code", "message"}}`. It never fails: every error becomes
    /// an error value, so callers need no error path of their own. Only
    /// database and I/O failures are logged. The other codes are expected
    /// outcomes that the caller can act on, such as a bad role or an unknown
    /// agent. A successful `register` binds the name to this session, the
    /// same binding the MCP tools use. It is `call_in` with `Session::Kept`.
    pub fn call(&self, channel: &str, tool: &str, args: Value) -> Value {
        self.call_in(channel, tool, args, Session::Kept)
    }

    /// `call` for a request in `session`. With `Session::None`, `register`
    /// binds nothing and its result says `bound: false` with a note to pass
    /// `agent` on every call; with `Session::Kept` it binds the name and says
    /// `bound: true`. The other tools do not depend on `session`.
    pub fn call_in(&self, channel: &str, tool: &str, args: Value, session: Session) -> Value {
        match self.dispatch(channel, tool, args, session) {
            Ok(v) => ok_value(v),
            Err(failure) => {
                let message = match &failure {
                    Failure::Error(e) => {
                        if matches!(e, Error::Db(_) | Error::Io(_)) {
                            // Display text only: rusqlite's Debug output can carry SQL.
                            tracing::error!(error = %e, code = e.code(), tool, channel, "tool failed");
                        }
                        e.to_string()
                    }
                    Failure::UnknownAgent(message) => message.clone(),
                };
                error_value(failure.code(), &message)
            }
        }
    }

    /// Parses the arguments for `tool`, runs the matching store call and
    /// returns its result as JSON. Every tool that acts as an agent calls
    /// `caller` first, which picks the agent and records `last_seen_at`. An
    /// unknown tool name is `invalid_argument`. `session` only matters to
    /// `register`; see `call_in`.
    fn dispatch(
        &self,
        channel: &str,
        tool: &str,
        args: Value,
        session: Session,
    ) -> Result<Value, Failure> {
        let store = &self.store;
        match tool {
            "register" => {
                let p: RegisterParams = parse(args)?;
                let agent = match p.name.as_deref() {
                    // Resuming: only the fields given change, so `{name}`
                    // alone keeps the agent as it was.
                    Some(name) => {
                        let update = AgentUpdate {
                            role: p.role.as_deref(),
                            task: p.task.as_deref(),
                            program: p.program.as_deref(),
                            model: p.model.as_deref(),
                        };
                        store
                            .update_agent(channel, name, &update)
                            .map_err(|e| match e {
                                Error::UnknownAgent(name) => Failure::UnknownAgent(format!(
                                    "name: {name:?} is not registered in this channel. Leave out name and pass role to register as a new agent."
                                )),
                                e => e.into(),
                            })?
                    }
                    None => {
                        let role = p.role.as_deref().ok_or(Error::InvalidArgument {
                            field: "role",
                            reason: "is required unless name is set".into(),
                        })?;
                        let profile = AgentProfile {
                            role,
                            task: p.task.as_deref(),
                            program: p.program.as_deref(),
                            model: p.model.as_deref(),
                        };
                        store.register_agent_profile(channel, &profile)?
                    }
                };
                match session {
                    Session::Kept => {
                        self.bind(channel, &agent.name);
                        Ok(json!({ "name": agent.name, "bound": true }))
                    }
                    Session::None => Ok(json!({
                        "name": agent.name,
                        "bound": false,
                        "note": UNBOUND_NOTE,
                    })),
                }
            }
            "list_agents" => {
                let p: ListAgentsParams = parse(args)?;
                // Lists take no agent, so nothing else would create the channel.
                store.ensure_channel(channel)?;
                Ok(to_json(
                    store.recent_agents(channel, p.active_within_minutes)?,
                ))
            }
            "send" => {
                let p: SendParams = parse(args)?;
                let agent = self.caller(channel, p.agent)?;
                let to_given = p.to.is_some();
                let given: Vec<String> = match p.to {
                    Some(To::One(name)) => vec![name],
                    Some(To::Many(names)) => names,
                    None => Vec::new(),
                };
                // `from_names` would drop agent names next to `all`; here that
                // is a mistake to report, not to fix silently.
                if given.iter().any(|n| n == ALL) && given.iter().any(|n| n != ALL && n != HUMAN) {
                    return Err(Error::InvalidArgument {
                        field: "to",
                        reason: "mixes \"all\" with agent names. Use either \"all\" (optionally with \"human\") or a list of names".into(),
                    }
                    .into());
                }
                let to = to_given.then(|| Recipients::from_names(given.iter().cloned()));
                let message = NewMessage {
                    sender: Sender::Agent(agent.clone()),
                    to,
                    subject: p.subject,
                    body: p.body,
                    importance: p.importance.unwrap_or_default(),
                    in_reply_to: p.in_reply_to,
                    reply_expected: p.reply_expected.unwrap_or(true),
                };
                // Only a name the caller wrote in `to` gets the `to` message
                // and suggestions. Reply defaults come from stored rows of
                // agents that still exist, so in practice they never miss, but
                // if one did it would be reported as the plain store error.
                let sent = store.send_message(channel, &message).map_err(|e| match e {
                    Error::UnknownAgent(name) if given.contains(&name) => {
                        self.unknown_recipient(channel, &agent, &name)
                    }
                    e => e.into(),
                })?;
                Ok(json!({ "message_id": sent.id }))
            }
            "inbox" => {
                let p: InboxParams = parse(args)?;
                let agent = self.caller(channel, p.agent)?;
                let page = store.inbox_page(
                    channel,
                    &agent,
                    p.unread_only.unwrap_or(true),
                    p.after_id,
                    p.limit.unwrap_or(DEFAULT_LIMIT),
                )?;
                Ok(to_json(page))
            }
            "read" => {
                let p: ReadParams = parse(args)?;
                let agent = self.caller(channel, p.agent)?;
                let mut detail = to_json(store.read_message(channel, &agent, p.message_id)?);
                if p.include_thread == Some(true) {
                    let thread = store.message_chain_visible(channel, &agent, p.message_id)?;
                    detail["thread"] = to_json(thread);
                }
                Ok(detail)
            }
            "mark_read" => {
                let p: MarkReadParams = parse(args)?;
                let agent = self.caller(channel, p.agent)?;
                Ok(json!({ "marked": store.mark_read(channel, &agent, &p.message_ids)? }))
            }
            "search" => {
                let p: SearchParams = parse(args)?;
                let agent = self.caller(channel, p.agent)?;
                let rows =
                    store.search(channel, &agent, &p.query, p.limit.unwrap_or(DEFAULT_LIMIT))?;
                Ok(to_json(rows))
            }
            other => Err(Error::InvalidArgument {
                field: "tool",
                reason: format!("unknown tool {other:?}"),
            }
            .into()),
        }
    }

    /// The name this session registered as in `channel`, if any.
    fn bound_name(&self, channel: &str) -> Option<String> {
        // A poisoned lock only means another call panicked; the binding is a
        // plain value and still valid.
        let binding = self.binding.lock().unwrap_or_else(PoisonError::into_inner);
        binding
            .as_ref()
            .filter(|b| b.channel == channel)
            .map(|b| b.name.clone())
    }

    /// Binds `name` in `channel` to this session, replacing any earlier
    /// binding.
    fn bind(&self, channel: &str, name: &str) {
        let mut binding = self.binding.lock().unwrap_or_else(PoisonError::into_inner);
        *binding = Some(Binding {
            channel: channel.to_string(),
            name: name.to_string(),
        });
    }

    /// The agent a call acts as, after recording that it was seen. A session
    /// with a bound name uses it, and an `agent` argument must then equal it;
    /// a session without one must pass `agent`. Any other agent name would
    /// let one session act as another by accident.
    ///
    /// # Errors
    ///
    /// `invalid_argument` when `given` differs from the bound name or neither
    /// exists, `unknown_agent` (saying to call `register`) when the name is
    /// not registered in `channel`, and a database failure from the store.
    fn caller(&self, channel: &str, given: Option<String>) -> Result<String, Failure> {
        let name = match (given, self.bound_name(channel)) {
            (Some(given), Some(bound)) if given != bound => {
                return Err(Error::InvalidArgument {
                    field: "agent",
                    reason: format!(
                        "{given:?} is not the name this session registered as ({bound:?}). Leave out agent or pass {bound:?}"
                    ),
                }
                .into());
            }
            (Some(name), _) | (None, Some(name)) => name,
            (None, None) => {
                return Err(Error::InvalidArgument {
                    field: "agent",
                    reason: "is required: pass your full name as agent (call register with role first if you have no name yet). A client that keeps an MCP session can instead call register with name once and leave agent out after that".into(),
                }
                .into());
            }
        };
        self.store
            .touch_agent(channel, &name)
            .map_err(|e| match e {
                Error::UnknownAgent(name) => Failure::UnknownAgent(format!(
                    "agent: {name:?} is not registered in this channel. Call register to get a name."
                )),
                e => e.into(),
            })?;
        Ok(name)
    }

    /// The failure for an unknown name in `send`'s `to`, with a suggestion
    /// built from the channel's agents other than `sender` (see
    /// `unknown_recipient_message`). If listing the agents fails, that error
    /// is returned instead.
    fn unknown_recipient(&self, channel: &str, sender: &str, wanted: &str) -> Failure {
        match self.store.recent_agents(channel, None) {
            Ok(mut agents) => {
                agents.retain(|a| a.name != sender);
                Failure::UnknownAgent(unknown_recipient_message(wanted, &agents))
            }
            Err(e) => e.into(),
        }
    }

    /// The channel name `http::router` attached to this request. It is missing
    /// only when the service is mounted somewhere other than
    /// `/channels/{name}/mcp`, which is a server fault, so it is an internal
    /// error.
    fn channel(ctx: &RequestContext<RoleServer>) -> Result<String, ErrorData> {
        ctx.extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<ChannelName>())
            .map(|c| c.0.clone())
            .ok_or_else(|| {
                ErrorData::internal_error(
                    "request has no channel; connect via /channels/{name}/mcp",
                    None,
                )
            })
    }

    /// Whether this request belongs to a session rmcp keeps: it does when the
    /// request carries an `mcp-session-id` header. rmcp serves a request
    /// without one on a fresh `Mailroom` (see `Session::None`).
    fn session(ctx: &RequestContext<RoleServer>) -> Session {
        let has_id = ctx
            .extensions
            .get::<http::request::Parts>()
            .is_some_and(|parts| parts.headers.contains_key(SESSION_HEADER));
        if has_id { Session::Kept } else { Session::None }
    }

    /// Runs a tool for the current request and shapes the result for MCP.
    /// The request counts as `Session::Kept` when it carries an
    /// `mcp-session-id` header, and as `Session::None` otherwise.
    ///
    /// A failed call returns a tool result with `isError` set and the
    /// `{code, message}` object as structured content (`structured_error`),
    /// not a JSON-RPC error. The model sees the failure as the tool's output
    /// and can act on the code, while JSON-RPC errors stay for protocol faults
    /// such as a missing channel or arguments that fail the schema. A success
    /// is the result as compact JSON text, which costs the model fewer tokens
    /// than pretty-printed JSON.
    ///
    /// `call` runs on the blocking thread pool (`off_executor`), since it waits on
    /// the store's connection lock and on SQLite.
    async fn respond<T: Serialize>(
        &self,
        ctx: &RequestContext<RoleServer>,
        tool: &'static str,
        params: T,
    ) -> Result<CallToolResult, ErrorData> {
        let channel = Self::channel(ctx)?;
        let session = Self::session(ctx);
        let args = to_json(params);
        let this = self.clone();
        let result = off_executor(move || this.call_in(&channel, tool, args, session)).await?;
        if let Some(err) = result.get("error") {
            return Ok(CallToolResult::structured_error(err.clone()));
        }
        let ok = result.get("ok").cloned().unwrap_or(Value::Null);
        Ok(CallToolResult::success(vec![ContentBlock::text(
            ok.to_string(),
        )]))
    }
}

// Each tool is a thin wrapper: it hands its parameters to `respond` as JSON,
// so that `call` stays the single place where tools are run. The
// `description` strings are what MCP clients show to the agent.
#[tool_router]
impl Mailroom {
    /// The `register` tool: creates an agent in the channel, or updates the
    /// one named by `name`, and binds the name to this session.
    #[tool(
        description = "Register with a `role` and get your full name (`<prefix>--<role>`); others address you by that full name, not the role. `bound: true`: the name is bound to this session and other tools no longer need `agent`. `bound: false`: this client keeps no session, so pass `agent` on every call. To resume an existing name in a new session, pass only `name`."
    )]
    async fn register(
        &self,
        Parameters(p): Parameters<RegisterParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.respond(&ctx, "register", p).await
    }

    /// The `list_agents` tool: the channel's agents, most recently seen first.
    #[tool(
        description = "List the agents in this channel, most recently active first, with role and current task."
    )]
    async fn list_agents(
        &self,
        Parameters(p): Parameters<ListAgentsParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.respond(&ctx, "list_agents", p).await
    }

    /// The `send` tool: sends a message to named agents, everyone or the
    /// developer.
    #[tool(
        description = "Send a message to agents by full name, to `all`, or to `human` (the developer). Keep the subject short, address only who needs it, and use `all` sparingly. Set `in_reply_to` to reply; `to` and `subject` then default to the parent's."
    )]
    async fn send(
        &self,
        Parameters(p): Parameters<SendParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.respond(&ctx, "send", p).await
    }

    /// The `inbox` tool: one page of the agent's messages, unread by default.
    /// It marks nothing read.
    #[tool(
        description = "Your messages, oldest first, as `{messages, more}`. Unread only by default. Does not mark anything read. When `more` is true, pass the last id as `after_id` for the next page."
    )]
    async fn inbox(
        &self,
        Parameters(p): Parameters<InboxParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.respond(&ctx, "inbox", p).await
    }

    /// The `read` tool: one message in full, marked read when the agent is a
    /// recipient, optionally with its visible thread.
    #[tool(description = "Read one message in full. Marks it read only when you are a recipient.")]
    async fn read(
        &self,
        Parameters(p): Parameters<ReadParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.respond(&ctx, "read", p).await
    }

    /// The `mark_read` tool: marks messages read without returning them.
    #[tool(description = "Mark messages read without returning them.")]
    async fn mark_read(
        &self,
        Parameters(p): Parameters<MarkReadParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.respond(&ctx, "mark_read", p).await
    }

    /// The `search` tool: substring search over the agent's own mail.
    #[tool(description = "Search subject and body of messages you sent or received.")]
    async fn search(
        &self,
        Parameters(p): Parameters<SearchParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.respond(&ctx, "search", p).await
    }
}

/// Runs `work` on the blocking thread pool, so a tool call that waits on the
/// store's connection lock or on SQLite does not stall the async executor
/// that serves every other request. `Mailroom::call` stays synchronous, which
/// keeps the unit tests free of a runtime. A call that panics is reported as
/// an internal error and logged.
///
/// `http::blocking` does the same for the events and delivered routes, but
/// takes a closure returning the store's `Result` and maps a panic to
/// `Error::Io`. This one takes any closure and maps a panic to the MCP
/// `ErrorData` that tool and resource handlers return.
async fn off_executor<T, F>(work: F) -> Result<T, ErrorData>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work).await.map_err(|e| {
        tracing::error!(error = %e, "tool call panicked");
        ErrorData::internal_error("the tool call failed inside the server", None)
    })
}

/// The URI prefix of the inbox resource: `mailroom://inbox/{agent}`.
const RESOURCE_PREFIX: &str = "mailroom://inbox/";

// The tool list and tool calls come from `tool_router`; the resource methods
// below are written by hand.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for Mailroom {
    /// Advertises tools and resources, plus the instructions text.
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_instructions(INSTRUCTIONS)
    }

    /// Lists one `mailroom://inbox/{agent}` resource for each agent in the
    /// request's channel.
    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let channel = Self::channel(&ctx)?;
        let (store, name) = (self.store.clone(), channel.clone());
        let agents = off_executor(move || store.list_agents(&name)).await?;
        let agents = agents.map_err(|e| {
            // Display text only: rusqlite's Debug output can carry SQL.
            tracing::error!(error = %e, code = e.code(), channel, "listing resources failed");
            ErrorData::internal_error(e.to_string(), None)
        })?;
        let resources = agents
            .into_iter()
            .map(|a| {
                Resource::new(
                    format!("{RESOURCE_PREFIX}{}", a.name),
                    format!("Inbox of {}", a.name),
                )
            })
            .collect();
        Ok(ListResourcesResult::with_all_items(resources))
    }

    /// Returns the same compact JSON as the `inbox` tool called with only
    /// `agent` set, for the agent in the URI: `{messages, more}` with unread
    /// messages only, at most `DEFAULT_LIMIT`. It reads the store directly
    /// rather than through `call("inbox")`, which would update the agent's
    /// `last_seen_at`: the reader may be another agent or no agent at all, so
    /// a resource read must not make the agent in the URI look active. The
    /// session's bound name plays no part, since the agent comes from the
    /// URI. A URI outside the prefix, or an agent that is not registered, is
    /// `resource_not_found`; any other failure is an internal error.
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let channel = Self::channel(&ctx)?;
        let Some(agent) = request.uri.strip_prefix(RESOURCE_PREFIX) else {
            return Err(ErrorData::resource_not_found(
                format!("unknown resource {}", request.uri),
                None,
            ));
        };
        let (store, agent) = (self.store.clone(), agent.to_string());
        let page =
            off_executor(move || store.inbox_page(&channel, &agent, true, None, DEFAULT_LIMIT))
                .await?;
        let page = page.map_err(|e| match e {
            // Only an unknown agent means the resource does not exist; anything
            // else is a server fault.
            Error::UnknownAgent(_) => ErrorData::resource_not_found(e.to_string(), None),
            e => {
                // Display text only: rusqlite's Debug output can carry SQL.
                tracing::error!(error = %e, code = e.code(), "reading a resource failed");
                ErrorData::internal_error(e.to_string(), None)
            }
        })?;
        let text = to_json(page).to_string();
        Ok(ReadResourceResult::new(vec![ResourceContents::text(text, request.uri)]).into())
    }
}

/// Tests for `Mailroom::call`, the tool list and the tool descriptions. They
/// use an in-memory store and no transport; the HTTP path is covered by
/// `tests/mcp.rs`. Each `Mailroom` stands for one MCP session, so a test with
/// several agents gives each its own `Mailroom` over one shared store.
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::{Mailroom, Session, unknown_recipient_message};
    use crate::store::{Agent, Store};

    /// An empty in-memory store, shared by the sessions of one test.
    fn store() -> Arc<Store> {
        Arc::new(Store::open_in_memory().unwrap())
    }

    /// A `Mailroom` over an empty in-memory store: one session on its own.
    fn mailroom() -> Mailroom {
        Mailroom::new(store())
    }

    /// The `ok` payload of a `call` result. Panics with the whole value when
    /// the call returned an error.
    fn ok(v: Value) -> Value {
        v.get("ok")
            .cloned()
            .unwrap_or_else(|| panic!("expected ok, got {v}"))
    }

    /// The `error` object of a `call` result. Panics with the whole value when
    /// the call succeeded.
    fn err(v: Value) -> Value {
        v.get("error")
            .cloned()
            .unwrap_or_else(|| panic!("expected error, got {v}"))
    }

    /// Calls `register` in `repo` through session `m` with `args` and returns
    /// the agent's name. The session is bound to that name afterwards.
    fn register(m: &Mailroom, args: Value) -> String {
        ok(m.call("repo", "register", args))["name"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// A new session over `store` registered in `repo` with `role`. Returns the
    /// session and the agent's name.
    fn agent(store: &Arc<Store>, role: &str) -> (Mailroom, String) {
        let m = Mailroom::new(store.clone());
        let name = register(&m, json!({ "role": role }));
        (m, name)
    }

    /// Case: the main flow through the tools without `agent`, a bare-string
    /// `to`, and that `read` drains the inbox. Fixture: two sessions in one
    /// channel, each registered, and one directed message.
    #[test]
    fn register_send_inbox_read_roundtrip() {
        let store = store();
        let (sa, _a) = agent(&store, "backend");
        let sb = Mailroom::new(store.clone());
        let b = register(&sb, json!({"role": "frontend", "program": "claude-code"}));
        let sent = ok(sa.call(
            "repo",
            "send",
            json!({"to": b, "subject": "hi", "body": "there"}),
        ));
        let id = sent["message_id"].as_i64().unwrap();
        let inbox = ok(sb.call("repo", "inbox", json!({})));
        assert_eq!(inbox["messages"].as_array().unwrap().len(), 1);
        assert_eq!(inbox["messages"][0]["id"].as_i64(), Some(id));
        assert_eq!(inbox["messages"][0]["importance"], "normal");
        assert_eq!(inbox["more"], false);
        let read = ok(sb.call("repo", "read", json!({"message_id": id})));
        assert_eq!(read["body"], "there");
        assert_eq!(read["read"], true);
        let again = ok(sb.call("repo", "inbox", json!({})));
        assert!(again["messages"].as_array().unwrap().is_empty());
    }

    /// Case: an urgent broadcast shows as `["all"]` in search, `mark_read`
    /// counts what it marked, and `list_agents` sees both agents. Fixture: two
    /// sessions in one channel, one `all` message with subject "deploy".
    #[test]
    fn broadcast_and_search_and_mark_read() {
        let store = store();
        let (sa, _) = agent(&store, "a");
        let (sb, _) = agent(&store, "b");
        let sent = ok(sa.call(
            "repo",
            "send",
            json!({"to": "all", "subject": "deploy", "body": "", "importance": "urgent"}),
        ));
        let id = sent["message_id"].as_i64().unwrap();
        let found = ok(sb.call("repo", "search", json!({"query": "dep"})));
        assert_eq!(found[0]["to"], json!(["all"]));
        assert_eq!(found[0]["importance"], "urgent");
        let marked = ok(sb.call("repo", "mark_read", json!({"message_ids": [id]})));
        assert_eq!(marked["marked"], 1);
        let agents = ok(sb.call("repo", "list_agents", json!({})));
        assert_eq!(agents.as_array().unwrap().len(), 2);
    }

    /// Case: each failure maps to its spec code. Fixture: an invalid role, an
    /// unregistered agent, a `send` with missing fields and an unknown tool
    /// name, each on a fresh session.
    #[test]
    fn errors_carry_codes() {
        let m = mailroom();
        let e = m.call("repo", "register", json!({"role": "Bad Role"}));
        assert_eq!(e["error"]["code"], "invalid_role");
        let e = m.call("repo", "inbox", json!({"agent": "nobody--x"}));
        assert_eq!(e["error"]["code"], "unknown_agent");
        let e = m.call("repo", "send", json!({"agent": "x"}));
        assert_eq!(e["error"]["code"], "invalid_argument");
        let e = m.call("repo", "nope", json!({}));
        assert_eq!(e["error"]["code"], "invalid_argument");
    }

    /// Case: an agent registered in one channel is unknown in another, and the
    /// session's binding does not carry over. Fixture: agent `a` registered in
    /// channel `one`, then `inbox` in `two` with and without `agent`.
    #[test]
    fn channels_are_isolated() {
        let m = mailroom();
        let a = ok(m.call("one", "register", json!({"role": "a"})))["name"]
            .as_str()
            .unwrap()
            .to_string();
        let e = m.call("two", "inbox", json!({"agent": a}));
        assert_eq!(e["error"]["code"], "unknown_agent");
        let e = m.call("two", "inbox", json!({}));
        assert_eq!(e["error"]["code"], "invalid_argument");
    }

    /// Case: every tool that acts as an agent advances that agent's
    /// `last_seen_at`. Fixture: sessions for `a` and `b` and one message from
    /// `a` to `b`, then `send`, `inbox`, `read`, `mark_read` and `search` in
    /// `b`'s session, each after a short sleep.
    #[test]
    fn every_agent_call_updates_last_seen_at() {
        let store = store();
        let (sa, _) = agent(&store, "a");
        let (sb, b) = agent(&store, "b");
        let id = ok(sa.call(
            "repo",
            "send",
            json!({"to": [b], "subject": "hi", "body": "there"}),
        ))["message_id"]
            .as_i64()
            .unwrap();
        let last_seen = || {
            let agents = ok(sb.call("repo", "list_agents", json!({})));
            let agent = agents
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["name"] == json!(b))
                .unwrap();
            agent["last_seen_at"].as_str().unwrap().to_string()
        };
        let calls = [
            ("send", json!({"to": "all", "subject": "s", "body": ""})),
            ("inbox", json!({})),
            ("read", json!({"message_id": id})),
            ("mark_read", json!({"message_ids": [id]})),
            ("search", json!({"query": "hi"})),
        ];
        let mut previous = last_seen();
        for (tool, args) in calls {
            // Timestamps have millisecond precision.
            std::thread::sleep(std::time::Duration::from_millis(5));
            ok(sb.call("repo", tool, args));
            let now = last_seen();
            assert!(now > previous, "{tool} did not advance last_seen_at");
            previous = now;
        }
    }

    /// Case: a session that has not called `register` must pass `agent`, and
    /// the error says to call `register`. Fixture: an agent registered in one
    /// session, and `inbox` without `agent` in a second session.
    #[test]
    fn agent_should_be_required_without_a_binding() {
        let store = store();
        let (_sa, a) = agent(&store, "a");
        let other = Mailroom::new(store.clone());
        let e = err(other.call("repo", "inbox", json!({})));
        assert_eq!(e["code"], "invalid_argument");
        let message = e["message"].as_str().unwrap();
        assert!(message.contains("pass your full name as agent"), "{e}");
        assert!(message.contains("register"), "{e}");
        assert!(
            other
                .call("repo", "inbox", json!({"agent": a}))
                .get("ok")
                .is_some()
        );
    }

    /// Case: `register` in a kept session answers `bound: true` and no note.
    /// Fixture: a fresh session registering with role `a`.
    #[test]
    fn register_in_a_session_should_report_bound() {
        let result = ok(mailroom().call("repo", "register", json!({"role": "a"})));
        assert_eq!(result["bound"], true, "{result}");
        assert!(result.get("note").is_none(), "{result}");
    }

    /// Case: `register` for a request without a session answers
    /// `bound: false` with a note saying to pass `agent`, and binds nothing.
    /// Fixture: a fresh `Mailroom` called with `Session::None`, then `inbox`
    /// on the same value without `agent`.
    #[test]
    fn register_without_a_session_should_report_unbound() {
        let m = mailroom();
        let result = ok(m.call_in("repo", "register", json!({"role": "a"}), Session::None));
        assert_eq!(result["bound"], false, "{result}");
        assert!(
            result["note"].as_str().unwrap().contains("`agent`"),
            "{result}"
        );
        assert_eq!(
            err(m.call("repo", "inbox", json!({})))["code"],
            "invalid_argument"
        );
    }

    /// Case: an `agent` that differs from the session's name is
    /// `invalid_argument`, and one equal to it is accepted. Fixture: sessions
    /// for `a` and `b`, then `inbox` in `a`'s session as each.
    #[test]
    fn agent_should_match_the_binding_when_given() {
        let store = store();
        let (sa, a) = agent(&store, "a");
        let (_sb, b) = agent(&store, "b");
        let e = err(sa.call("repo", "inbox", json!({"agent": b})));
        assert_eq!(e["code"], "invalid_argument");
        assert!(e["message"].as_str().unwrap().contains(&a), "{e}");
        assert!(
            sa.call("repo", "inbox", json!({"agent": a}))
                .get("ok")
                .is_some()
        );
    }

    /// Registers a full profile in `repo` through a session of its own and
    /// returns the name: role `backend`, task `fix login`, program
    /// `claude-code` and model `opus`.
    fn full_profile(store: &Arc<Store>) -> String {
        register(
            &Mailroom::new(store.clone()),
            json!({"role": "backend", "task": "fix login", "program": "claude-code", "model": "opus"}),
        )
    }

    /// The one agent listed in `repo`, as `list_agents` returns it.
    fn only_agent(m: &Mailroom) -> Value {
        let agents = ok(m.call("repo", "list_agents", json!({})));
        assert_eq!(agents.as_array().unwrap().len(), 1, "{agents}");
        agents[0].clone()
    }

    /// Case: `register` with only `name` keeps the name, role, task, program
    /// and model, and binds the new session. Fixture: `full_profile`, resumed
    /// from a second session.
    #[test]
    fn register_with_only_name_should_resume_and_keep_the_profile() {
        let store = store();
        let name = full_profile(&store);
        let resumed = Mailroom::new(store.clone());
        assert_eq!(register(&resumed, json!({"name": name})), name);
        assert!(resumed.call("repo", "inbox", json!({})).get("ok").is_some());
        let agent = only_agent(&resumed);
        assert_eq!(agent["role"], "backend");
        assert_eq!(agent["task"], "fix login");
        assert_eq!(agent["program"], "claude-code");
        assert_eq!(agent["model"], "opus");
    }

    /// Case: `register` with `name` and a new `task` changes only the task.
    /// Fixture: `full_profile`, resumed with `task` set.
    #[test]
    fn register_with_name_and_task_should_change_only_the_task() {
        let store = store();
        let name = full_profile(&store);
        let resumed = Mailroom::new(store.clone());
        register(&resumed, json!({"name": name, "task": "review the parser"}));
        let agent = only_agent(&resumed);
        assert_eq!(agent["task"], "review the parser");
        assert_eq!(agent["role"], "backend");
        assert_eq!(agent["program"], "claude-code");
        assert_eq!(agent["model"], "opus");
    }

    /// Case: `register` with `name` and `task: ""` clears the task. Fixture:
    /// `full_profile`, resumed with an empty task.
    #[test]
    fn register_with_name_and_an_empty_task_should_clear_it() {
        let store = store();
        let name = full_profile(&store);
        let resumed = Mailroom::new(store.clone());
        register(&resumed, json!({"name": name, "task": ""}));
        assert_eq!(only_agent(&resumed)["task"], Value::Null);
    }

    /// Case: `register` with `name` and a new `role` changes the role and keeps
    /// the name. Fixture: `full_profile`, resumed with role `reviewer`.
    #[test]
    fn register_with_name_and_role_should_change_the_role() {
        let store = store();
        let name = full_profile(&store);
        let resumed = Mailroom::new(store.clone());
        assert_eq!(
            register(&resumed, json!({"name": name, "role": "reviewer"})),
            name
        );
        assert_eq!(only_agent(&resumed)["role"], "reviewer");
    }

    /// Case: `register` with neither `name` nor `role` is `invalid_argument`
    /// naming `role`. Fixture: a fresh session.
    #[test]
    fn register_without_name_or_role_should_be_invalid_argument() {
        let e = err(mailroom().call("repo", "register", json!({})));
        assert_eq!(e["code"], "invalid_argument");
        assert!(e["message"].as_str().unwrap().contains("role"), "{e}");
    }

    /// Case: a task over 200 characters is `invalid_argument` naming the
    /// limit. Fixture: a fresh session registering with a 201-character task.
    #[test]
    fn register_should_reject_a_task_over_the_limit() {
        let e = err(mailroom().call(
            "repo",
            "register",
            json!({"role": "a", "task": "x".repeat(201)}),
        ));
        assert_eq!(e["code"], "invalid_argument");
        assert!(e["message"].as_str().unwrap().contains("200"), "{e}");
    }

    /// Case: a `to` list that mixes `all` with agent names is rejected, while
    /// `all` with `human` is a broadcast that also reaches the developer.
    /// Fixture: agents `a` and `b`, sends from `a`.
    #[test]
    fn send_should_reject_all_mixed_with_agent_names() {
        let store = store();
        let (sa, _) = agent(&store, "a");
        let (sb, b) = agent(&store, "b");
        let e = err(sa.call(
            "repo",
            "send",
            json!({"to": ["all", b], "subject": "s", "body": ""}),
        ));
        assert_eq!(e["code"], "invalid_argument");
        assert!(e["message"].as_str().unwrap().contains("all"), "{e}");
        ok(sa.call(
            "repo",
            "send",
            json!({"to": ["all", "human"], "subject": "s", "body": ""}),
        ));
        let inbox = ok(sb.call("repo", "inbox", json!({})));
        assert_eq!(inbox["messages"][0]["to"], json!(["all", "human"]));
    }

    /// Case: `inbox` with `limit: 0` still returns one message, so paging with
    /// `after_id` always moves forward. Fixture: agents `a` and `b` and two
    /// messages from `a` to `b`, paged with `limit: 0`.
    #[test]
    fn inbox_with_limit_zero_should_still_advance() {
        let store = store();
        let (sa, _) = agent(&store, "a");
        let (sb, b) = agent(&store, "b");
        for subject in ["one", "two"] {
            ok(sa.call(
                "repo",
                "send",
                json!({"to": b, "subject": subject, "body": ""}),
            ));
        }
        let first = ok(sb.call("repo", "inbox", json!({"limit": 0})));
        assert_eq!(first["messages"][0]["subject"], "one");
        assert_eq!(first["more"], true);
        let after = first["messages"][0]["id"].as_i64().unwrap();
        let second = ok(sb.call("repo", "inbox", json!({"limit": 0, "after_id": after})));
        assert_eq!(second["messages"][0]["subject"], "two");
        assert_eq!(second["more"], false);
    }

    /// Case: `register` with a name not registered in the channel is
    /// `unknown_agent`, says to leave out `name`, and binds nothing. Fixture:
    /// a fresh session and the name `ghost--x`.
    #[test]
    fn register_with_an_unknown_name_should_be_unknown_agent() {
        let m = mailroom();
        let e = err(m.call("repo", "register", json!({"name": "ghost--x"})));
        assert_eq!(e["code"], "unknown_agent");
        assert!(e["message"].as_str().unwrap().contains("name"), "{e}");
        assert_eq!(
            err(m.call("repo", "inbox", json!({})))["code"],
            "invalid_argument"
        );
    }

    /// Case: an unknown `agent` names the field and says to call `register`.
    /// Fixture: a fresh session and `inbox` as `ghost--x`.
    #[test]
    fn unknown_agent_should_say_to_register() {
        let e = err(mailroom().call("repo", "inbox", json!({"agent": "ghost--x"})));
        assert_eq!(e["code"], "unknown_agent");
        let message = e["message"].as_str().unwrap();
        assert!(message.starts_with("agent:"), "{message}");
        assert!(message.contains("register"), "{message}");
    }

    /// Case: a `to` that is another agent's role suggests that agent's full
    /// name. Fixture: agents `backend` and `frontend`, and a send from the
    /// first to `frontend`.
    #[test]
    fn unknown_to_should_suggest_the_agent_with_that_role() {
        let store = store();
        let (sa, _) = agent(&store, "backend");
        let (_sb, b) = agent(&store, "frontend");
        let e = err(sa.call(
            "repo",
            "send",
            json!({"to": "frontend", "subject": "s", "body": ""}),
        ));
        assert_eq!(e["code"], "unknown_agent");
        let message = e["message"].as_str().unwrap();
        assert!(message.starts_with("to:"), "{message}");
        assert!(
            message.contains(&format!("did you mean {b:?}")),
            "{message}"
        );
    }

    /// Case: a `to` that is another agent's prefix suggests that agent's full
    /// name. Fixture: agents `backend` and `frontend`, and a send from the
    /// first to the second's prefix.
    #[test]
    fn unknown_to_should_suggest_the_agent_with_that_prefix() {
        let store = store();
        let (sa, _) = agent(&store, "backend");
        let (_sb, b) = agent(&store, "frontend");
        let prefix = b.split_once("--").unwrap().0;
        let e = err(sa.call(
            "repo",
            "send",
            json!({"to": [prefix], "subject": "s", "body": ""}),
        ));
        let message = e["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("did you mean {b:?}")),
            "{message}"
        );
    }

    /// Case: a `to` with no single match lists the other agents, the most
    /// recently seen first, and leaves out the sender. Fixture: a sender and
    /// two `worker` agents, the second of them seen last, and a send to
    /// `worker`.
    #[test]
    fn unknown_to_without_one_match_should_list_the_agents_most_recent_first() {
        let store = store();
        let (sa, a) = agent(&store, "lead");
        let (_s1, w1) = agent(&store, "worker");
        let (s2, w2) = agent(&store, "worker");
        std::thread::sleep(std::time::Duration::from_millis(5));
        ok(s2.call("repo", "inbox", json!({})));
        let e = err(sa.call(
            "repo",
            "send",
            json!({"to": "worker", "subject": "s", "body": ""}),
        ));
        let message = e["message"].as_str().unwrap();
        let first = message.find(&w2).unwrap_or_else(|| panic!("{message}"));
        let second = message.find(&w1).unwrap_or_else(|| panic!("{message}"));
        assert!(first < second, "{message}");
        assert!(!message.contains(&a), "{message}");
    }

    /// Case: with more than ten other agents and no single match, the message
    /// lists the first ten and counts the rest; with none it points at
    /// `human`. Fixture: twelve agents built in memory, in the order
    /// `recent_agents` would return them.
    #[test]
    fn unknown_recipient_message_should_cap_the_list_at_ten() {
        let agents: Vec<Agent> = (0..12)
            .map(|i| Agent {
                name: format!("p{i}--worker"),
                role: "worker".into(),
                task: None,
                program: None,
                model: None,
                registered_at: String::new(),
                last_seen_at: String::new(),
            })
            .collect();
        let message = unknown_recipient_message("nobody", &agents);
        assert!(message.contains("\"p9--worker\""), "{message}");
        assert!(!message.contains("\"p10--worker\""), "{message}");
        assert!(message.contains("and 2 more"), "{message}");
        let alone = unknown_recipient_message("nobody", &[]);
        assert!(alone.contains("\"human\""), "{alone}");
    }

    /// Case: `to` accepts `human`, and a reply with only `in_reply_to` and
    /// `body` goes to the parent's sender under `Re:`. Fixture: agents `a` and
    /// `b`, a message from `a` to `b` and to the human, and `b`'s reply.
    #[test]
    fn send_should_accept_human_and_take_reply_defaults() {
        let store = store();
        let (sa, _a) = agent(&store, "a");
        let (sb, b) = agent(&store, "b");
        let parent = ok(sa.call(
            "repo",
            "send",
            json!({"to": [b, "human"], "subject": "plan", "body": ""}),
        ))["message_id"]
            .as_i64()
            .unwrap();
        ok(sb.call("repo", "send", json!({"in_reply_to": parent, "body": "ok"})));
        let inbox = ok(sa.call("repo", "inbox", json!({})));
        assert_eq!(inbox["messages"][0]["subject"], "Re: plan");
        assert_eq!(inbox["messages"][0]["from"], json!(b));
        assert_eq!(inbox["messages"][0]["in_reply_to"].as_i64(), Some(parent));
    }

    /// Case: `reply_expected: false` reaches the recipient's inbox, and a send
    /// without it defaults to true. Fixture: agents `a` and `b` and two
    /// messages from `a` to `b`.
    #[test]
    fn send_should_carry_reply_expected() {
        let store = store();
        let (sa, _) = agent(&store, "a");
        let (sb, b) = agent(&store, "b");
        ok(sa.call(
            "repo",
            "send",
            json!({"to": b, "subject": "fyi", "body": "", "reply_expected": false}),
        ));
        ok(sa.call("repo", "send", json!({"to": b, "subject": "q", "body": ""})));
        let inbox = ok(sb.call("repo", "inbox", json!({})));
        assert_eq!(inbox["messages"][0]["reply_expected"], false);
        assert_eq!(inbox["messages"][1]["reply_expected"], true);
    }

    /// Case: a subject over the limit is `invalid_argument` naming the limit.
    /// Fixture: agents `a` and `b` and a 201-character subject.
    #[test]
    fn send_should_reject_a_subject_over_the_limit() {
        let store = store();
        let (sa, _) = agent(&store, "a");
        let (_sb, b) = agent(&store, "b");
        let e = err(sa.call(
            "repo",
            "send",
            json!({"to": b, "subject": "x".repeat(201), "body": ""}),
        ));
        assert_eq!(e["code"], "invalid_argument");
        assert!(e["message"].as_str().unwrap().contains("200"), "{e}");
    }

    /// Case: `read` with `include_thread` adds the visible ancestors oldest
    /// first, and without it there is no `thread`. Fixture: agents `a` and
    /// `b`, a message from `a` to `b` and `b`'s reply, read by `a`.
    #[test]
    fn read_with_include_thread_should_list_the_ancestors() {
        let store = store();
        let (sa, _) = agent(&store, "a");
        let (sb, b) = agent(&store, "b");
        let first = ok(sa.call(
            "repo",
            "send",
            json!({"to": b, "subject": "q", "body": "?"}),
        ))["message_id"]
            .as_i64()
            .unwrap();
        let reply =
            ok(sb.call("repo", "send", json!({"in_reply_to": first, "body": "!"})))["message_id"]
                .as_i64()
                .unwrap();
        let read = ok(sa.call(
            "repo",
            "read",
            json!({"message_id": reply, "include_thread": true}),
        ));
        assert_eq!(read["body"], "!");
        let thread = read["thread"].as_array().unwrap();
        assert_eq!(thread.len(), 1);
        assert_eq!(thread[0]["id"].as_i64(), Some(first));
        assert_eq!(thread[0]["body"], "?");
        let plain = ok(sa.call("repo", "read", json!({"message_id": reply})));
        assert!(plain.get("thread").is_none(), "{plain}");
    }

    /// Case: `inbox` pages with `limit`, `more` and `after_id`. Fixture:
    /// agents `a` and `b` and three messages from `a` to `b`.
    #[test]
    fn inbox_should_page_with_after_id_and_more() {
        let store = store();
        let (sa, _) = agent(&store, "a");
        let (sb, b) = agent(&store, "b");
        for subject in ["one", "two", "three"] {
            ok(sa.call(
                "repo",
                "send",
                json!({"to": b, "subject": subject, "body": ""}),
            ));
        }
        let page = ok(sb.call("repo", "inbox", json!({"limit": 2})));
        assert_eq!(page["messages"].as_array().unwrap().len(), 2);
        assert_eq!(page["more"], true);
        let last = page["messages"][1]["id"].as_i64().unwrap();
        let rest = ok(sb.call("repo", "inbox", json!({"limit": 2, "after_id": last})));
        assert_eq!(rest["messages"].as_array().unwrap().len(), 1);
        assert_eq!(rest["messages"][0]["subject"], "three");
        assert_eq!(rest["more"], false);
    }

    /// Case: `list_agents` puts the most recently seen agent first, shows each
    /// agent's task, and keeps agents seen within `active_within_minutes`.
    /// Fixture: agents `a` (with a task) and `b`, then a call by `a` so it is
    /// seen last.
    #[test]
    fn list_agents_should_list_the_most_recent_first_with_tasks() {
        let store = store();
        let sa = Mailroom::new(store.clone());
        let a = register(&sa, json!({"role": "a", "task": "writing docs"}));
        let (_sb, b) = agent(&store, "b");
        std::thread::sleep(std::time::Duration::from_millis(5));
        ok(sa.call("repo", "inbox", json!({})));
        let agents = ok(sa.call("repo", "list_agents", json!({})));
        assert_eq!(agents[0]["name"], json!(a));
        assert_eq!(agents[0]["task"], "writing docs");
        assert_eq!(agents[1]["name"], json!(b));
        let active = ok(sa.call("repo", "list_agents", json!({"active_within_minutes": 60})));
        assert_eq!(active.as_array().unwrap().len(), 2);
    }

    /// Case: the tool router exposes exactly the seven tools in the spec.
    /// Fixture: a fresh `Mailroom`; names are sorted before comparing.
    #[test]
    fn router_lists_the_seven_tools() {
        let mut names: Vec<String> = mailroom()
            .tool_router
            .list_all()
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "inbox",
                "list_agents",
                "mark_read",
                "read",
                "register",
                "search",
                "send"
            ]
        );
    }

    /// Case: the `read` tool description states that only a recipient's read
    /// marks the message, because agents rely on it. Fixture: the description
    /// string from the tool router.
    #[test]
    fn read_description_should_say_it_marks_read_only_for_a_recipient() {
        let tools = mailroom().tool_router.list_all();
        let read = tools.iter().find(|t| t.name == "read").unwrap();
        let description = read.description.as_deref().unwrap();
        assert!(
            description.contains("only when you are a recipient"),
            "{description}"
        );
    }
}
