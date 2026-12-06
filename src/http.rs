//! The HTTP layer of Agent Mailroom: an axum router with four routes, the
//! MCP service at `/channels/{name}/mcp`, the per-agent Server-Sent Events
//! stream at `/channels/{name}/agents/{agent}/events`,
//! `/channels/{name}/agents/{agent}/delivered`, where `watch` confirms the
//! lines it printed, and `/healthz`, which says that this is an agent-mailroom
//! server and which database it serves. `cli::serve` calls `serve_until` and
//! probes `/healthz` when its port is taken; the integration tests call
//! `serve` and `serve_until`. `cli::watch` is the only client of the two agent
//! routes. The router mounts `mcp::Mailroom`, reads from the `Store` and
//! subscribes to its event broadcast. Every route answers only to loopback
//! `Host` headers, and the channel routes only for valid channel names. The
//! MCP route refuses request bodies over `MAX_REQUEST_BYTES`.
//!
//! One `CancellationToken` stops the server: cancelling it ends every events
//! stream and MCP session, then `axum::serve` finishes the requests in flight
//! and returns.
//!
//! The events route replays the agent's oldest unread mail when it connects,
//! at most `MAX_REPLAY` messages followed by one backlog event counting the
//! rest, then streams new mail, one SSE event per message with the message id
//! as the event id. A per-stream task does the store calls on the blocking thread
//! pool and hands each line to the response through a small queue. Nothing is
//! marked read until `watch` confirms it printed the line, so a stream that
//! dies loses no mail: what it sent but `watch` never printed is still unread
//! and is replayed. While a stream is open the store counts its agent as
//! watching (`WatchGuard`), which the TUI shows as present.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_stream::Stream;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::mcp::{ChannelName, Mailroom};
use crate::names::is_valid_channel_name;
use crate::store::{Event, MessageDetail, Store};

/// Host names the server answers to, whatever the port. The server has no
/// authentication and trusts anything that reaches the loopback socket, so a
/// request whose `Host` names another host is a DNS-rebinding attempt: a page
/// on another origin whose name resolves to 127.0.0.1. Every route checks it.
/// The MCP route gets the list through rmcp's config. The events, delivered
/// and healthz routes are plain axum, so `require_loopback_host` makes the
/// same check there.
const ALLOWED_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// The most characters of a body that a watch line carries. A longer body is
/// cut to this many characters, and the line says so with `truncated`.
pub const LINE_BODY_CHARS: usize = 400;

/// How many unread messages the events route reads per query when new mail
/// wakes a stream. It pages through all of them; this only bounds one query.
const CATCH_UP_PAGE: u32 = 100;

/// The most unread messages the events route replays when a stream opens,
/// oldest first. Unread mail beyond them is reported in one `backlog_line`
/// and left unread, so a large backlog does not flood the Claude Code
/// Monitor, which stops or suppresses a monitor that prints too many lines.
pub const MAX_REPLAY: usize = 20;

/// How many lines wait between a stream's delivery task and its response.
/// Queuing a line marks nothing read, so the size only bounds memory and how
/// far the task runs ahead of a slow client.
const STREAM_QUEUE: usize = 16;

/// The most ids one request to the delivered route may confirm. `watch`
/// sends its unconfirmed ids in batches of at most this many.
pub const MAX_DELIVERED_IDS: usize = 1000;

/// The largest request body the MCP route accepts: 1 MiB. Tool arguments are
/// bounded far below this (a message body is at most `MAX_BODY_BYTES`), so a
/// larger request is a fault or abuse, and it is refused before rmcp buffers
/// and parses it.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// The `name` that `/healthz` reports. `cli::serve` compares it when probing a
/// port that is already taken.
pub const HEALTHZ_NAME: &str = env!("CARGO_PKG_NAME");

/// The interval between SSE keep-alive comments. `watch` treats three missed
/// keep-alives as a dropped connection, so it times out after 45 seconds.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// The body as it goes on a watch line: at most `LINE_BODY_CHARS`
/// characters, cut on a character boundary, and whether it was cut.
fn line_body(body: &str) -> (&str, bool) {
    match body.char_indices().nth(LINE_BODY_CHARS) {
        Some((end, _)) => (&body[..end], true),
        None => (body, false),
    }
}

/// The JSON line for one message: the payload of an SSE event and the line
/// `watch` prints. It is one compact JSON object with these fields, in this
/// order: `id` (to pass to `read`), `from`, `to` (agent names or
/// `["all"]`, then `human` when the developer is a recipient), `subject`,
/// `importance`, `in_reply_to`, `reply_expected`, `body` (see `line_body`)
/// and `truncated`. The skill that `setup` installs documents the same set.
pub fn event_line(message: &MessageDetail) -> String {
    let (body, truncated) = line_body(&message.body);
    let summary = &message.summary;
    json!({
        "id": summary.id,
        "from": summary.from,
        "to": summary.to,
        "subject": summary.subject,
        "importance": summary.importance,
        "in_reply_to": summary.in_reply_to,
        "reply_expected": summary.reply_expected,
        "body": body,
        "truncated": truncated,
    })
    .to_string()
}

/// The JSON line that reports unread mail the replay left out: `{"backlog":N}`
/// with `N` the number of those messages. Its SSE event has no id, so `watch`
/// prints it but neither confirms it nor moves its cursor. The skill that
/// `setup` installs tells the agent to page through the messages with
/// `inbox`.
pub fn backlog_line(count: u64) -> String {
    json!({ "backlog": count }).to_string()
}

/// The 400 status and plain-text body for a channel name outside the allowed
/// pattern. Every route answers with it, so the response is the same wherever
/// the bad name appears.
const INVALID_CHANNEL_NAME: (StatusCode, &str) = (
    StatusCode::BAD_REQUEST,
    "invalid channel name: use only letters, digits, '.', '_' and '-'",
);

/// Middleware for the MCP route. It rejects a channel name outside the
/// pattern with 400 before the MCP service sees the request, so an invalid name
/// never reaches a handler or creates a channel. A valid name is attached to
/// the request as `ChannelName`, which is how the MCP handlers learn their
/// channel.
async fn attach_channel(Path(name): Path<String>, mut request: Request, next: Next) -> Response {
    if !is_valid_channel_name(&name) {
        return INVALID_CHANNEL_NAME.into_response();
    }
    request.extensions_mut().insert(ChannelName(name));
    next.run(request).await
}

/// Middleware for the MCP route that refuses a request body over
/// `MAX_REQUEST_BYTES` with 413 before the MCP service reads it. A declared
/// `Content-Length` over the limit is refused without reading anything; a
/// body without one (chunked) is read up to the limit and refused as soon as
/// it passes it. A body within the limit is passed on whole. A body that
/// cannot be read, such as one the client abandons, is a 400.
///
/// rmcp's own limit (`StreamableHttpServerConfig::max_request_body_bytes`)
/// does not replace this: it counts bytes as they arrive and never reads
/// `Content-Length`, so a request that declares an oversized body would wait
/// for that body before getting its 413.
async fn limit_body(request: Request, next: Next) -> Response {
    const TOO_LARGE: (StatusCode, &str) = (
        StatusCode::PAYLOAD_TOO_LARGE,
        "request body is larger than 1 MiB",
    );
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX_REQUEST_BYTES as u64) {
        return TOO_LARGE.into_response();
    }
    let (parts, body) = request.into_parts();
    let mut chunks = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let Ok(chunk) = chunk else {
            return (StatusCode::BAD_REQUEST, "could not read the request body").into_response();
        };
        if bytes.len() + chunk.len() > MAX_REQUEST_BYTES {
            return TOO_LARGE.into_response();
        }
        bytes.extend_from_slice(&chunk);
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

/// The state the plain axum routes share: the store and the server's
/// shutdown token. The events route needs both; the other routes take the
/// store alone through `FromRef`.
#[derive(Clone)]
struct AppState {
    /// The shared store.
    store: Arc<Store>,
    /// Cancelled when the server shuts down. Each events stream ends when it
    /// fires.
    shutdown: CancellationToken,
}

/// Lets a handler take `State<Arc<Store>>` from `AppState`.
impl FromRef<AppState> for Arc<Store> {
    fn from_ref(state: &AppState) -> Self {
        state.store.clone()
    }
}

/// What the events stream does with one item from the store's broadcast once
/// the replay is done.
#[derive(Debug, PartialEq, Eq)]
enum LiveStep {
    /// Query the database for unread mail above the cursor and send it.
    Wake,
    /// Send nothing: the item is for another channel or agent, is not a
    /// message, or is at or below the cursor.
    Skip,
    /// Close the stream.
    End,
}

/// Maps one broadcast item to what the stream does for `agent` in `channel`.
/// A `MessageSent` in `channel` that lists `agent` among its recipients and
/// has an id above `cursor` wakes the stream; the store decides the recipient
/// list, so a broadcast reaches the agents registered when it was sent, not
/// its sender. A message at or below `cursor` was already sent by this stream
/// or was read when the stream last queried, so it is skipped; this is what
/// keeps a message sent during the replay from going out twice.
///
/// The event only signals that there is mail: `Delivery::catch_up` reads the
/// messages from the database. A lagged receiver therefore wakes the stream
/// too, since the query finds whatever the missed events carried. A closed
/// broadcast means the store is gone and ends the stream.
fn live_step(
    item: std::result::Result<Event, RecvError>,
    channel: &str,
    agent: &str,
    cursor: i64,
) -> LiveStep {
    match item {
        Ok(Event::MessageSent {
            channel: c,
            message,
            recipients,
        }) if c == channel && recipients.iter().any(|r| r == agent) => {
            if message.id > cursor {
                LiveStep::Wake
            } else {
                LiveStep::Skip
            }
        }
        Ok(_) => LiveStep::Skip,
        Err(RecvError::Lagged(skipped)) => {
            tracing::debug!(skipped, %channel, %agent, "events stream lagged; catching up");
            LiveStep::Wake
        }
        Err(RecvError::Closed) => LiveStep::End,
    }
}

/// Runs a store call on the blocking thread pool, so a call that waits on the
/// connection lock or on SQLite does not stall the async executor. A call
/// that panics comes back as an `Error::Io`. The MCP handlers use
/// `mcp::off_executor` instead, which returns MCP's `ErrorData`.
async fn blocking<T, F>(call: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(call)
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?
}

/// One line for the SSE response: the message id, sent as the event id, and
/// the JSON `watch` prints, sent as its data.
#[derive(Debug)]
struct Line {
    /// The message id, or `None` for the `backlog_line`, which stands for no
    /// single message.
    id: Option<i64>,
    /// The JSON line `watch` prints: `event_line` or `backlog_line`.
    json: String,
}

/// Marks an agent as watching for as long as it lives: `new` calls
/// `Store::watch_opened` and dropping it calls `Store::watch_closed`. The
/// delivery task owns it, so the watch ends on every way out of the task:
/// the client going away, the broadcast closing, shutdown, a store error or
/// a panic.
struct WatchGuard {
    /// The store that counts open streams.
    store: Arc<Store>,
    /// The channel of the stream.
    channel: String,
    /// The agent the stream belongs to.
    agent: String,
}

impl WatchGuard {
    /// Records the stream as open.
    fn new(store: Arc<Store>, channel: &str, agent: &str) -> WatchGuard {
        store.watch_opened(channel, agent);
        WatchGuard {
            store,
            channel: channel.to_string(),
            agent: agent.to_string(),
        }
    }
}

impl Drop for WatchGuard {
    /// Records the stream as closed.
    fn drop(&mut self) {
        self.store.watch_closed(&self.channel, &self.agent);
    }
}

/// The delivery task behind one events stream. It replays the agent's unread
/// mail above a cursor, oldest first and at most `MAX_REPLAY` messages, then
/// sends the unread mail above the cursor each time the broadcast says new
/// mail arrived. It marks nothing read: `watch` confirms
/// the lines it printed through the delivered route, so read state means
/// "printed by a watch" and unread mail is never lost to a stream that died.
struct Delivery {
    /// The store to read messages from.
    store: Arc<Store>,
    /// The channel of the stream.
    channel: String,
    /// The agent the stream belongs to.
    agent: String,
    /// The queue into the SSE response. Closed when the client goes away.
    lines: mpsc::Sender<Line>,
    /// The server's shutdown token. When it fires the task returns, which
    /// drops `lines` and so ends the response body cleanly.
    shutdown: CancellationToken,
    /// Keeps the agent counted as watching until the task ends.
    _watch: WatchGuard,
}

impl Delivery {
    /// Replays the unread mail with an id above `after` (from the oldest
    /// unread message when `after` is `None`; see `replay`), then waits on
    /// `receiver` and catches up on each wake-up, until the client disconnects, the broadcast closes, the server
    /// shuts down or a store call fails. A store failure is logged and ends
    /// the stream, and `watch` reconnects. At shutdown the work in progress is
    /// dropped; nothing is lost, since a line counts as delivered only when
    /// `watch` confirms it.
    ///
    /// The receiver was subscribed before this runs, so a message sent during
    /// the replay is in the replay, on the receiver, or both, and the cursor
    /// keeps it from going out twice. Every line comes from a database query
    /// for unread mail above the cursor, so lines go out in id order even when
    /// two sends reach the broadcast out of order, and a lagged receiver loses
    /// nothing.
    async fn run(self, after: Option<i64>, mut receiver: broadcast::Receiver<Event>) {
        let result = tokio::select! {
            result = self.stream(after, &mut receiver) => result,
            () = self.shutdown.cancelled() => Ok(()),
        };
        if let Err(e) = result {
            tracing::error!(error = %e, code = e.code(), channel = %self.channel,
                agent = %self.agent, "events stream failed");
        }
    }

    /// The body of `run`. Returns `Ok` when the stream ends normally: the
    /// client went away or the broadcast closed.
    async fn stream(
        &self,
        after: Option<i64>,
        receiver: &mut broadcast::Receiver<Event>,
    ) -> Result<()> {
        let mut cursor = after;
        if !self.replay(&mut cursor).await? {
            return Ok(());
        }
        loop {
            let item = tokio::select! {
                () = self.lines.closed() => return Ok(()),
                item = receiver.recv() => item,
            };
            match live_step(item, &self.channel, &self.agent, cursor.unwrap_or(0)) {
                LiveStep::Wake => {
                    if !self.catch_up(&mut cursor).await? {
                        return Ok(());
                    }
                }
                LiveStep::Skip => {}
                LiveStep::End => return Ok(()),
            }
        }
    }

    /// The replay that opens the stream. Queues the oldest `MAX_REPLAY`
    /// unread messages with an id above `cursor` and moves `cursor` to the
    /// last one queued. When unread mail remains above that, it queues one
    /// `backlog_line` with its count and moves `cursor` to the highest id in
    /// it, so the live part of the stream starts above the backlog: the
    /// backlog stays unread, for the agent to page through with `inbox`, and
    /// new mail still flows. Returns `false` when the client has gone away.
    async fn replay(&self, cursor: &mut Option<i64>) -> Result<bool> {
        // `MAX_REPLAY` is a small constant, so the cast cannot truncate.
        let replayed = self.send_unread(cursor, MAX_REPLAY as u32).await?;
        let Some(count) = replayed else {
            return Ok(false);
        };
        if count < MAX_REPLAY {
            return Ok(true);
        }
        let after = *cursor;
        let (store, channel, agent) =
            (self.store.clone(), self.channel.clone(), self.agent.clone());
        let backlog = blocking(move || store.unread_backlog(&channel, &agent, after)).await?;
        let Some(backlog) = backlog else {
            return Ok(true);
        };
        *cursor = Some(backlog.last_id);
        let line = Line {
            id: None,
            json: backlog_line(backlog.count),
        };
        Ok(self.lines.send(line).await.is_ok())
    }

    /// Queues every unread message with an id above `cursor`, oldest first,
    /// reading `CATCH_UP_PAGE` at a time, and moves `cursor` to the last one
    /// queued. This is how the stream sends new mail after the replay.
    /// Returns `false` when the client has gone away.
    async fn catch_up(&self, cursor: &mut Option<i64>) -> Result<bool> {
        loop {
            let Some(count) = self.send_unread(cursor, CATCH_UP_PAGE).await? else {
                return Ok(false);
            };
            if count < CATCH_UP_PAGE as usize {
                return Ok(true);
            }
        }
    }

    /// Queues at most `limit` unread messages with an id above `cursor`,
    /// oldest first, as `event_line`s, and moves `cursor` to the last one
    /// queued. Returns how many it queued, or `None` when the client has
    /// gone away.
    async fn send_unread(&self, cursor: &mut Option<i64>, limit: u32) -> Result<Option<usize>> {
        let after = *cursor;
        let (store, channel, agent) =
            (self.store.clone(), self.channel.clone(), self.agent.clone());
        let page = blocking(move || store.unread_messages(&channel, &agent, after, limit)).await?;
        let count = page.len();
        for message in page {
            let id = message.summary.id;
            *cursor = Some(id);
            let line = Line {
                id: Some(id),
                json: event_line(&message),
            };
            if self.lines.send(line).await.is_err() {
                return Ok(None);
            }
        }
        Ok(Some(count))
    }
}

/// The query string of the events route.
#[derive(Debug, Deserialize)]
struct EventsQuery {
    /// Replay only unread mail with an id greater than this. The
    /// `Last-Event-ID` header takes precedence when both are given.
    after: Option<i64>,
}

/// The id to resume after: the `Last-Event-ID` header when present and not
/// empty, otherwise `?after=`. An empty header means no id, as in the SSE
/// specification. A header that is not an integer is rejected with 400,
/// since the route only ever sends message ids.
fn resume_after(
    headers: &HeaderMap,
    query: Option<i64>,
) -> std::result::Result<Option<i64>, (StatusCode, &'static str)> {
    const BAD_ID: (StatusCode, &str) = (
        StatusCode::BAD_REQUEST,
        "invalid Last-Event-ID: expected a message id",
    );
    let Some(value) = headers.get("last-event-id") else {
        return Ok(query);
    };
    let value = value.to_str().map_err(|_| BAD_ID)?.trim();
    if value.is_empty() {
        return Ok(query);
    }
    value.parse().map(Some).map_err(|_| BAD_ID)
}

/// The host part of a `Host` header value: the port is removed and an IPv6
/// address loses its brackets, so `[::1]:7777` becomes `::1`.
fn host_name(host: &str) -> &str {
    match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => host.split(':').next().unwrap_or(host),
    }
}

/// Middleware for the events, delivered and healthz routes. It answers 403
/// unless the request has a `Host` header naming `ALLOWED_HOSTS`, compared
/// without regard to case. A missing header, or one that is not plain text,
/// is rejected the same way.
async fn require_loopback_host(request: Request, next: Next) -> Response {
    let allowed = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(host_name)
        .is_some_and(|h| ALLOWED_HOSTS.iter().any(|a| a.eq_ignore_ascii_case(h)));
    if allowed {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// Maps a store error from an agent route to its response: 404 for an
/// unknown agent, which `watch` reports as "not registered", and otherwise a
/// logged 500 with an empty body.
fn agent_route_error(e: Error) -> (StatusCode, &'static str) {
    match e {
        Error::UnknownAgent(_) => (StatusCode::NOT_FOUND, ""),
        e => {
            tracing::error!(error = %e, code = e.code(), "agent route failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "")
        }
    }
}

/// Handler for the events route: an SSE stream for `agent` in `channel`. It
/// first replays the agent's unread mail, oldest first, then streams mail as
/// it is sent, with no message twice; see `Delivery`. A fresh connection
/// replays from the oldest unread message. `Last-Event-ID` or `?after=`
/// limits the replay to ids above the given one, which is how `watch`
/// resumes from the highest id it printed. The replay sends at most
/// `MAX_REPLAY` messages; when more unread mail remains, one event without an
/// id carries `backlog_line` and that mail is skipped. Each message event's id
/// is the message id and its data is `event_line`. The route marks nothing
/// read; see `delivered`.
///
/// An agent that is not registered gets 404, which `watch` reports as "not
/// registered", and a store failure is a logged 500 with an empty body.
/// Opening the stream counts as the agent being seen, and the agent counts as
/// watching until the stream ends (`WatchGuard`). An SSE comment goes out
/// every `KEEP_ALIVE` so that idle connections stay open and `watch` can
/// tell a quiet stream from a dead one.
async fn events(
    State(AppState { store, shutdown }): State<AppState>,
    Path((channel, agent)): Path<(String, String)>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> std::result::Result<
    Sse<impl Stream<Item = std::result::Result<SseEvent, Infallible>>>,
    (StatusCode, &'static str),
> {
    if !is_valid_channel_name(&channel) {
        return Err(INVALID_CHANNEL_NAME);
    }
    let after = resume_after(&headers, query.after)?;
    // Subscribe before the replay query, so a message sent while the route is
    // opening is either replayed or on the receiver.
    let receiver = store.subscribe();
    {
        let (store, channel, agent) = (store.clone(), channel.clone(), agent.clone());
        blocking(move || store.touch_agent(&channel, &agent))
            .await
            .map_err(agent_route_error)?;
    }
    let (lines, queue) = mpsc::channel(STREAM_QUEUE);
    let watch = WatchGuard::new(store.clone(), &channel, &agent);
    let delivery = Delivery {
        store,
        channel,
        agent,
        lines,
        shutdown,
        _watch: watch,
    };
    tokio::spawn(delivery.run(after, receiver));
    let stream = ReceiverStream::new(queue).map(|line| {
        let event = SseEvent::default().data(line.json);
        Ok(match line.id {
            Some(id) => event.id(id.to_string()),
            None => event,
        })
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(KEEP_ALIVE)))
}

/// The JSON body of the delivered route.
#[derive(Debug, Deserialize)]
struct DeliveredBody {
    /// The ids of the messages `watch` printed.
    ids: Vec<i64>,
}

/// Handler for the delivered route, `POST
/// /channels/{name}/agents/{agent}/delivered` with `{"ids": [...]}`: `watch`
/// confirms the lines it printed. Marks read those ids the agent received
/// whose body fits on the watch line (`LINE_BODY_CHARS`), since the agent has
/// then seen the whole message; a truncated one stays unread until `read`.
/// Answers `{"marked": n}` with the number that changed. More than
/// `MAX_DELIVERED_IDS` ids or a bad channel name is a 400, an unknown agent a
/// 404, and a store failure a logged 500. Confirming does not count as the
/// agent being seen: opening the stream already did.
async fn delivered(
    State(store): State<Arc<Store>>,
    Path((channel, agent)): Path<(String, String)>,
    Json(body): Json<DeliveredBody>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, &'static str)> {
    if !is_valid_channel_name(&channel) {
        return Err(INVALID_CHANNEL_NAME);
    }
    if body.ids.len() > MAX_DELIVERED_IDS {
        return Err((
            StatusCode::BAD_REQUEST,
            "too many ids in one request: send them in smaller batches",
        ));
    }
    let marked =
        blocking(move || store.mark_delivered(&channel, &agent, &body.ids, LINE_BODY_CHARS))
            .await
            .map_err(agent_route_error)?;
    Ok(Json(json!({ "marked": marked })))
}

/// Handler for `GET /healthz`: `{"name", "version", "database"}`, with the
/// package name (`HEALTHZ_NAME`), its version and the path of the database
/// file, or `null` for an in-memory store. `cli::serve` reads it to tell a
/// running agent-mailroom from another program on the same port. It touches
/// no table, so it answers while the database is busy.
async fn healthz(State(store): State<Arc<Store>>) -> Json<serde_json::Value> {
    Json(json!({
        "name": HEALTHZ_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "database": store.path().map(|p| p.display().to_string()),
    }))
}

/// Builds the router for `store`. The returned `Router` serves every route and
/// can be run by `axum::serve` or called directly in tests. Cancelling
/// `shutdown` ends the events streams and closes every MCP session.
pub fn router(store: Arc<Store>, shutdown: CancellationToken) -> Router {
    let mcp_store = store.clone();
    // rmcp does the Host check for this route. `with_json_response` asks it to
    // answer simple calls with plain JSON instead of an SSE body; rmcp applies
    // that only to requests it serves statelessly, so session-mode clients
    // still get an SSE body. The token rmcp gets is a child, so rmcp can
    // close its sessions on shutdown but cannot cancel the server's token.
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(ALLOWED_HOSTS)
        .with_json_response(true)
        .with_cancellation_token(shutdown.child_token());
    let mcp = StreamableHttpService::new(
        move || Ok::<_, std::io::Error>(Mailroom::new(mcp_store.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    // The channel name check and the body limit are layers on this route
    // rather than inside the service, so they run before rmcp creates a
    // session or reads the body. The last layer added runs first: the channel
    // check, then the limit. `route_layer` keeps them off the fallback, so an
    // unknown path is a plain 404.
    let mcp_routes = Router::new()
        .route_service("/channels/{name}/mcp", mcp)
        .route_layer(middleware::from_fn(limit_body))
        .route_layer(middleware::from_fn(attach_channel));
    Router::new()
        .merge(mcp_routes)
        .route(
            "/channels/{name}/agents/{agent}/events",
            get(events).layer(middleware::from_fn(require_loopback_host)),
        )
        .route(
            "/channels/{name}/agents/{agent}/delivered",
            post(delivered).layer(middleware::from_fn(require_loopback_host)),
        )
        .route(
            "/healthz",
            get(healthz).layer(middleware::from_fn(require_loopback_host)),
        )
        .with_state(AppState { store, shutdown })
}

/// `serve_until` with a token that is never cancelled: the server runs until
/// its task is aborted or the runtime stops. The integration tests use it.
///
/// # Errors
///
/// Returns the I/O error if the port cannot be bound.
pub async fn serve(store: Arc<Store>, port: u16) -> std::io::Result<(SocketAddr, JoinHandle<()>)> {
    serve_until(store, port, CancellationToken::new()).await
}

/// Binds `127.0.0.1:port` and serves the router from a background task until
/// `shutdown` is cancelled. Port 0 picks a free port, which tests use; the
/// bound address is returned. The server has no authentication. Its controls
/// are the loopback binding and the `Host` check on every route.
///
/// Cancelling `shutdown` ends every events stream and MCP session, stops
/// accepting connections, and lets the requests in flight finish; the task
/// then returns. It also returns if the server fails, after logging the
/// error, so the caller can watch the returned handle either way.
///
/// # Errors
///
/// Returns the I/O error if the port cannot be bound; `AddrInUse` when
/// another program holds it.
pub async fn serve_until(
    store: Arc<Store>,
    port: u16,
    shutdown: CancellationToken,
) -> std::io::Result<(SocketAddr, JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    let app = router(store, shutdown.clone());
    let handle = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(shutdown.cancelled_owned());
        if let Err(e) = server.await {
            tracing::error!(error = %e, "http server stopped");
        }
    });
    Ok((addr, handle))
}

/// Tests for `event_line`, `live_step` and the `Delivery` task, the pieces of
/// the events stream that need no HTTP server. The route itself is covered by `tests/mcp.rs`.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Importance, MessageSummary};

    /// Message id 7 in `repo`, sent by `a--x` to `to` with `body`.
    fn message(to: &[&str], body: &str) -> MessageDetail {
        MessageDetail {
            summary: MessageSummary {
                id: 7,
                from: "a--x".into(),
                to: to.iter().map(|r| r.to_string()).collect(),
                subject: "hi".into(),
                importance: Importance::Normal,
                in_reply_to: None,
                reply_expected: true,
                created_at: String::new(),
                read: false,
            },
            body: body.into(),
        }
    }

    /// A `MessageSent` event in `channel` for message `id`, delivered to
    /// `recipients`.
    fn message_sent(channel: &str, id: i64, recipients: &[&str]) -> Event {
        let mut summary = message(recipients, "").summary;
        summary.id = id;
        Event::MessageSent {
            channel: channel.to_string(),
            message: summary,
            recipients: recipients.iter().map(|r| r.to_string()).collect(),
        }
    }

    /// Case: the line is compact JSON with the documented fields in their
    /// documented order. Fixture: `message(["b--y", "human"], "hello")`.
    #[test]
    fn event_line_should_list_the_fields_in_order() {
        let line = event_line(&message(&["b--y", "human"], "hello"));
        assert_eq!(
            line,
            concat!(
                r#"{"id":7,"from":"a--x","to":["b--y","human"],"subject":"hi","#,
                r#""importance":"normal","in_reply_to":null,"reply_expected":true,"#,
                r#""body":"hello","truncated":false}"#,
            )
        );
    }

    /// Case: a body of exactly `LINE_BODY_CHARS` characters goes on the line
    /// whole. Fixture: 400 two-byte characters.
    #[test]
    fn event_line_should_keep_a_body_at_the_limit() {
        let body = "\u{e9}".repeat(LINE_BODY_CHARS);
        let line: serde_json::Value =
            serde_json::from_str(&event_line(&message(&["b--y"], &body))).unwrap();
        assert_eq!(line["body"], body);
        assert_eq!(line["truncated"], false);
    }

    /// Case: a longer body is cut to `LINE_BODY_CHARS` characters on a
    /// character boundary and marked truncated. Fixture: 401 two-byte
    /// characters.
    #[test]
    fn event_line_should_cut_a_longer_body_on_a_character_boundary() {
        let body = "\u{e9}".repeat(LINE_BODY_CHARS + 1);
        let line: serde_json::Value =
            serde_json::from_str(&event_line(&message(&["b--y"], &body))).unwrap();
        assert_eq!(line["body"], "\u{e9}".repeat(LINE_BODY_CHARS));
        assert_eq!(line["truncated"], true);
    }

    /// Case: a message in the stream's channel that lists the agent and has an
    /// id past the cursor wakes the stream. Fixture: message 7 to `b--y` in
    /// `repo`, cursor at 6.
    #[test]
    fn live_step_should_wake_for_a_new_message_for_a_recipient_in_the_channel() {
        let step = live_step(Ok(message_sent("repo", 7, &["b--y"])), "repo", "b--y", 6);
        assert_eq!(step, LiveStep::Wake);
    }

    /// Case: a message at or below the cursor is skipped, since the stream
    /// already sent it or found it read. Fixture: message 7 to `b--y`, cursor
    /// at 7.
    #[test]
    fn live_step_should_skip_a_message_at_or_below_the_cursor() {
        let step = live_step(Ok(message_sent("repo", 7, &["b--y"])), "repo", "b--y", 7);
        assert_eq!(step, LiveStep::Skip);
    }

    /// Case: the same message is skipped for another channel and for an agent
    /// that is not a recipient. Fixture: a message to `b--y` in `other`, and
    /// one to `c--z` in `repo`, both seen by `b--y` in `repo`.
    #[test]
    fn live_step_should_skip_other_channels_and_other_recipients() {
        assert_eq!(
            live_step(Ok(message_sent("other", 7, &["b--y"])), "repo", "b--y", 0),
            LiveStep::Skip
        );
        assert_eq!(
            live_step(Ok(message_sent("repo", 7, &["c--z"])), "repo", "b--y", 0),
            LiveStep::Skip
        );
    }

    /// Case: every event kind other than `MessageSent` is skipped. Fixture: one
    /// each of `ChannelCreated`, `AgentRegistered`, `MessagesRead`,
    /// `AgentSeen`, `WatchOpened` and `WatchClosed`.
    #[test]
    fn live_step_should_skip_events_that_are_not_messages() {
        for event in [
            Event::ChannelCreated {
                channel: "repo".into(),
            },
            Event::AgentRegistered {
                channel: "repo".into(),
                agent: "b--y".into(),
            },
            Event::MessagesRead {
                channel: "repo".into(),
            },
            Event::AgentSeen {
                channel: "repo".into(),
                agent: "b--y".into(),
            },
            Event::WatchOpened {
                channel: "repo".into(),
                agent: "b--y".into(),
            },
            Event::WatchClosed {
                channel: "repo".into(),
                agent: "b--y".into(),
            },
        ] {
            assert_eq!(live_step(Ok(event), "repo", "b--y", 0), LiveStep::Skip);
        }
    }

    /// Case: a lagged receiver wakes the stream, so the query finds what the
    /// missed events carried, and a closed broadcast ends it. Fixture:
    /// `Lagged(3)` and `Closed` errors.
    #[test]
    fn live_step_should_wake_on_lag_and_end_when_closed() {
        assert_eq!(
            live_step(Err(RecvError::Lagged(3)), "repo", "b--y", 0),
            LiveStep::Wake
        );
        assert_eq!(
            live_step(Err(RecvError::Closed), "repo", "b--y", 0),
            LiveStep::End
        );
    }

    /// An in-memory store with agents `a` and `b` in `repo`. Returns the
    /// store and the two full names.
    fn store_with_two_agents() -> (Arc<Store>, String, String) {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let a = store.register_agent("repo", "a", None, None).unwrap().name;
        let b = store.register_agent("repo", "b", None, None).unwrap().name;
        (store, a, b)
    }

    /// Sends a message with `body` from `from` to `to` in `repo` and returns
    /// its summary.
    fn send(store: &Store, from: &str, to: &str, body: &str) -> MessageSummary {
        store
            .send_message(
                "repo",
                &crate::store::NewMessage::new(
                    crate::store::Sender::Agent(from.to_string()),
                    crate::store::Recipients::named(vec![to.to_string()]),
                    "s",
                    body,
                ),
            )
            .unwrap()
    }

    /// Spawns the delivery task for `agent` with no resume id, fed by
    /// `receiver`, and returns the queue its lines arrive on.
    fn start_delivery(
        store: Arc<Store>,
        agent: &str,
        receiver: broadcast::Receiver<Event>,
    ) -> mpsc::Receiver<Line> {
        let (lines, queue) = mpsc::channel(STREAM_QUEUE);
        let watch = WatchGuard::new(store.clone(), "repo", agent);
        let delivery = Delivery {
            store,
            channel: "repo".into(),
            agent: agent.into(),
            lines,
            shutdown: CancellationToken::new(),
            _watch: watch,
        };
        tokio::spawn(delivery.run(None, receiver));
        queue
    }

    /// The message id of the next line on `queue`; panics after 2 seconds or
    /// when the line is not a message.
    async fn next_id(queue: &mut mpsc::Receiver<Line>) -> i64 {
        tokio::time::timeout(Duration::from_secs(2), queue.recv())
            .await
            .expect("a line within 2s")
            .expect("the delivery task is running")
            .id
            .expect("a message line")
    }

    /// Asserts that no line arrives on `queue` within 200 ms.
    async fn assert_quiet(queue: &mut mpsc::Receiver<Line>) {
        let extra = tokio::time::timeout(Duration::from_millis(200), queue.recv()).await;
        assert!(
            extra.is_err(),
            "unexpected line: {:?}",
            extra.map(|l| l.map(|l| l.id))
        );
    }

    /// Case: a replay of exactly `MAX_REPLAY` unread messages sends them all
    /// and no backlog line, since nothing is left out. Fixture: `MAX_REPLAY`
    /// messages to `b` sent before the delivery task starts.
    #[tokio::test]
    async fn delivery_should_send_no_backlog_line_at_exactly_the_cap() {
        let (store, a, b) = store_with_two_agents();
        let ids: Vec<i64> = (0..MAX_REPLAY)
            .map(|_| send(&store, &a, &b, "hi").id)
            .collect();
        let receiver = store.subscribe();

        let mut queue = start_delivery(store, &b, receiver);

        for id in ids {
            assert_eq!(next_id(&mut queue).await, id);
        }
        assert_quiet(&mut queue).await;
    }

    /// Case: the agent counts as watching while its delivery task runs and
    /// stops counting once the client goes away. Fixture: `store_with_two_agents`
    /// and a delivery for the second agent whose queue is then dropped.
    #[tokio::test]
    async fn delivery_should_count_the_agent_as_watching_until_the_client_leaves() {
        let (store, _, b) = store_with_two_agents();
        let queue = start_delivery(store.clone(), &b, store.subscribe());
        assert_eq!(store.watching("repo"), std::slice::from_ref(&b));

        drop(queue);

        tokio::time::timeout(Duration::from_secs(2), async {
            while !store.watching("repo").is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    /// Case: a message that is both unread in the database when the replay
    /// runs and waiting on the receiver goes out once. Fixture: a
    /// subscription taken before one message to `b` is sent, then the
    /// delivery task started on it.
    #[tokio::test]
    async fn delivery_should_send_a_message_in_the_replay_and_on_the_receiver_once() {
        let (store, a, b) = store_with_two_agents();
        let receiver = store.subscribe();
        let sent = send(&store, &a, &b, "hi");

        let mut queue = start_delivery(store, &b, receiver);

        assert_eq!(next_id(&mut queue).await, sent.id);
        assert_quiet(&mut queue).await;
    }

    /// Case: broadcast events that arrive out of id order still produce lines
    /// in id order, each once, because a wake-up queries the database for
    /// everything above the cursor. Fixture: a private broadcast channel; one
    /// message replayed and its line awaited, so the replay is over, then two
    /// more stored and their events sent newest first.
    #[tokio::test]
    async fn delivery_should_send_out_of_order_events_in_id_order_once() {
        let (store, a, b) = store_with_two_agents();
        let replayed = send(&store, &a, &b, "zero");
        let (events, receiver) = broadcast::channel(16);
        let mut queue = start_delivery(store.clone(), &b, receiver);
        // The replay query ran before this line was queued, so the next two
        // messages can only come from wake-ups.
        assert_eq!(next_id(&mut queue).await, replayed.id);
        let first = send(&store, &a, &b, "one");
        let second = send(&store, &a, &b, "two");

        for message in [&second, &first] {
            events
                .send(Event::MessageSent {
                    channel: "repo".into(),
                    message: message.clone(),
                    recipients: vec![b.clone()],
                })
                .unwrap();
        }

        assert_eq!(next_id(&mut queue).await, first.id);
        assert_eq!(next_id(&mut queue).await, second.id);
        assert_quiet(&mut queue).await;
    }

    /// Case: a receiver that lagged keeps the stream open and catches up from
    /// the database, so the message whose event was lost still goes out.
    /// Fixture: a private broadcast channel of capacity 1; one message
    /// replayed, then a second stored with no event of its own while three
    /// other events overflow the channel.
    #[tokio::test]
    async fn delivery_should_catch_up_after_the_receiver_lagged() {
        let (store, a, b) = store_with_two_agents();
        let replayed = send(&store, &a, &b, "one");
        let (events, receiver) = broadcast::channel(1);
        let mut queue = start_delivery(store.clone(), &b, receiver);
        // The replay query ran before this line was queued, so the next
        // message can only come from a catch-up.
        assert_eq!(next_id(&mut queue).await, replayed.id);
        let missed = send(&store, &a, &b, "two");

        for _ in 0..3 {
            events
                .send(Event::MessagesRead {
                    channel: "repo".into(),
                })
                .unwrap();
        }

        assert_eq!(next_id(&mut queue).await, missed.id);
    }
}
