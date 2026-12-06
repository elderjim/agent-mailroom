//! The `watch` command: a Server-Sent Events client that prints each `data:`
//! payload as one line. Built for the Claude Code Monitor tool, which hands
//! the agent every stdout line as an event. Each line is the JSON that
//! `http::event_line` builds for a message, or the `http::backlog_line` that
//! counts unread mail the server did not replay. A failure ends the command with a final
//! `{"error":"..."}` line, since the Monitor does not relay stderr.
//!
//! `main` calls `run` with the parsed `WatchArgs`. `run` fills a missing
//! `--channel` or `--port` with `resolve_target`, which reads the nearest
//! `.mcp.json` that `setup` wrote, and passes the agent's URL under
//! `http::router` to `stream_lines`, which `tests/mcp.rs` also calls with its
//! own `Timings` and writer. `stream_lines` reads the events route, confirms
//! each printed line on the delivered route so the server can mark it read,
//! and reconnects by itself when the stream drops, sending the highest id it
//! printed as `Last-Event-ID`. It gives up only when the server stays
//! unreachable or does not know the agent. With `--exit-after` it also ends
//! cleanly at a deadline set just under the Monitor's 30-minute limit, and
//! `run` prints a last line holding the command that starts it again, so an
//! agent that has lost the skill from its context can still re-arm. The
//! installed skill, written by `setup`, tells agents how to react to each
//! line, the restart line and the error line.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::Value;
use tokio_stream::StreamExt;

use super::{DEFAULT_PORT, WatchArgs};
use crate::error::display_chain;
use crate::http::MAX_DELIVERED_IDS;

/// The error type of the command: any error, shown to the agent through its
/// `Display` text.
type BoxError = Box<dyn std::error::Error>;

/// How long `stream_lines` waits for each thing, when it stops retrying and
/// when it ends on its own. `run` uses the defaults with `exit_after` from
/// `--exit-after`; tests pass shorter ones. There are no command-line flags
/// for the others.
#[derive(Debug, Clone)]
pub struct Timings {
    /// The longest wait for a connection and the response headers. Default
    /// 10 seconds.
    pub connect_timeout: Duration,
    /// How long an open stream may send nothing, not even a keep-alive, before
    /// it counts as dropped. Default 45 seconds: three missed keep-alives,
    /// since the server sends one every 15 seconds.
    pub idle_timeout: Duration,
    /// The waits before successive reconnect attempts; the last one repeats
    /// for every later attempt. Default 1, 2, 4 and 8 seconds, then 15. A
    /// working connection (see `healthy_after`) starts the list again.
    pub retry_delays: Vec<Duration>,
    /// How long a stream must stay open, unless it printed a line sooner, to
    /// count as a working connection that resets the retry delays and the
    /// give-up clock. Default 5 seconds. Without it, a server that accepts
    /// each stream and closes it at once would be retried forever.
    pub healthy_after: Duration,
    /// How long the server may stay unreachable, counted from the first
    /// failure since the last working connection, before `stream_lines`
    /// stops retrying. Default 60 seconds, which the default delays reach on
    /// the seventh attempt.
    pub give_up_after: Duration,
    /// How long after it starts `stream_lines` ends cleanly: it confirms what
    /// it printed and returns `Ok`. The deadline cuts short any wait for the
    /// stream, a reconnect delay, or retrying an unreachable server. Default
    /// `None`: it runs until killed or until a failure ends it.
    pub exit_after: Option<Duration>,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(45),
            retry_delays: [1, 2, 4, 8, 15].map(Duration::from_secs).to_vec(),
            healthy_after: Duration::from_secs(5),
            give_up_after: Duration::from_secs(60),
            exit_after: None,
        }
    }
}

impl Timings {
    /// The wait before reconnect attempt `attempt`, counted from 0: the entry
    /// at that index of `retry_delays`, or its last entry past the end. An
    /// empty list retries at once.
    pub fn retry_delay(&self, attempt: usize) -> Duration {
        self.retry_delays
            .get(attempt)
            .or(self.retry_delays.last())
            .copied()
            .unwrap_or_default()
    }
}

/// The server and channel a watch connects to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The channel name, as it goes into the URL.
    pub channel: String,
    /// The server's port on 127.0.0.1.
    pub port: u16,
}

impl Target {
    /// The URL of `agent` on the server, without a trailing slash: the events
    /// and delivered routes sit under it. It is on `127.0.0.1` because the
    /// server only listens on loopback. The channel and the agent name are
    /// percent-encoded as path segments, so a character such as `/`, `?` or a
    /// space cannot change which route the URL names.
    ///
    /// # Panics
    ///
    /// Never in practice: the base is a fixed `http` URL with a numeric port.
    #[expect(
        clippy::expect_used,
        reason = "http://127.0.0.1:<u16>/ always parses, and an http URL always has path segments"
    )]
    pub fn agent_url(&self, agent: &str) -> String {
        let mut url = reqwest::Url::parse(&format!("http://127.0.0.1:{}/", self.port))
            .expect("a loopback http URL with a numeric port parses");
        url.path_segments_mut()
            .expect("an http URL has path segments")
            .clear()
            .extend(["channels", &self.channel, "agents", agent]);
        url.to_string()
    }
}

/// The error when no channel is given and no `.mcp.json` names one.
const NO_CHANNEL: &str = "no channel to watch: pass --channel (and --port), or run \
     `agent-mailroom setup` in the project so its .mcp.json has an agent-mailroom entry";

/// Fills in the channel and port for `watch`. A flag always wins. When either
/// flag is missing, the `agent-mailroom` entry of the nearest `.mcp.json` at or
/// above `start` supplies it; see `find_mcp_entry`. With both flags given no
/// file is read. A missing port then falls back to `DEFAULT_PORT`.
///
/// # Errors
///
/// Returns a message for the agent when no channel can be found, or when a
/// `.mcp.json` on the way up cannot be read, is not JSON, or has an
/// `agent-mailroom` URL of another shape.
pub fn resolve_target(
    channel: Option<String>,
    port: Option<u16>,
    start: &Path,
) -> Result<Target, String> {
    let root = start.ancestors().last().unwrap_or(start);
    resolve_target_within(channel, port, start, root)
}

/// `resolve_target` with the `.mcp.json` lookup stopping at `stop`, which
/// must be `start` or one of its ancestors. Tests pass a temporary directory
/// so that files above it cannot change the result.
///
/// # Errors
///
/// As for `resolve_target`.
fn resolve_target_within(
    channel: Option<String>,
    port: Option<u16>,
    start: &Path,
    stop: &Path,
) -> Result<Target, String> {
    let from_file = match (&channel, port) {
        (Some(_), Some(_)) => None,
        _ => find_mcp_entry(start, stop)?,
    };
    let (file_channel, file_port) = from_file.unzip();
    let channel = channel
        .or(file_channel)
        .ok_or_else(|| NO_CHANNEL.to_string())?;
    let port = port.or(file_port).unwrap_or(DEFAULT_PORT);
    Ok(Target { channel, port })
}

/// Walks from `start` up to `stop` (the filesystem root for `resolve_target`)
/// and returns the channel and port from the first `.mcp.json` whose
/// `mcpServers.agent-mailroom.url` is set. A `.mcp.json` without that entry,
/// such as one for other MCP servers in a subdirectory, is passed over.
/// `None` when no file has the entry.
///
/// # Errors
///
/// Returns a message naming the file when a `.mcp.json` cannot be read, is
/// not JSON, or has an `agent-mailroom` URL that `parse_mcp_url` rejects.
fn find_mcp_entry(start: &Path, stop: &Path) -> Result<Option<(String, u16)>, String> {
    for dir in start.ancestors() {
        let path = dir.join(".mcp.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if dir == stop {
                    break;
                }
                continue;
            }
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let root: Value = serde_json::from_str(&text)
            .map_err(|e| format!("{} is not valid JSON: {e}", path.display()))?;
        let Some(url) = root.pointer("/mcpServers/agent-mailroom/url") else {
            if dir == stop {
                break;
            }
            continue;
        };
        let parsed = url.as_str().and_then(parse_mcp_url);
        return parsed.map(Some).ok_or_else(|| {
            format!(
                "{}: the agent-mailroom url {url} is not of the form \
                 http://127.0.0.1:<port>/channels/<channel>/mcp; run agent-mailroom setup again",
                path.display()
            )
        });
    }
    Ok(None)
}

/// Reads the channel and port from an MCP URL of the form `setup` writes,
/// `http://<host>[:<port>]/channels/<channel>/mcp`. The host is ignored,
/// since `watch` always connects to 127.0.0.1, and a URL without a port means
/// 80. Returns `None` for any other shape.
fn parse_mcp_url(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = rest.split_once('/')?;
    let port = match authority.rsplit_once(':') {
        // A colon inside brackets belongs to an IPv6 address, not a port.
        Some((_, port)) if !port.contains(']') => port.parse().ok()?,
        _ => 80,
    };
    let channel = path.strip_prefix("channels/")?.strip_suffix("/mcp")?;
    if channel.is_empty() || channel.contains('/') {
        return None;
    }
    Some((channel.to_string(), port))
}

/// Streams the agent's mail to stdout: first its oldest unread mail (at most
/// `http::MAX_REPLAY` messages, then a backlog line if more is unread), then each new
/// message, reconnecting whenever the stream drops. Runs until killed, until
/// the server has been unreachable for a minute, until the server says the
/// agent is not registered, or until `--exit-after` passes. In the last case
/// the final line is `restart_line`, and the command exits with success.
///
/// # Errors
///
/// Returns an error when the channel and port cannot be resolved (see
/// `resolve_target`) or when `stream_lines` ends; either way the error is
/// already printed as the final stdout line.
pub async fn run(args: WatchArgs) -> Result<(), BoxError> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let target = std::env::current_dir()
        .map_err(|e| format!("cannot read the current directory: {e}"))
        .and_then(|dir| resolve_target(args.channel, args.port, &dir));
    let target = match target {
        Ok(target) => target,
        Err(message) => {
            let error: BoxError = message.into();
            print_error(&mut out, &*error);
            return Err(error);
        }
    };
    let timings = Timings {
        exit_after: args.exit_after,
        ..Timings::default()
    };
    stream_lines(&target.agent_url(&args.agent), &timings, &mut out).await?;
    if let Some(exit_after) = args.exit_after {
        writeln!(out, "{}", restart_line(&target, &args.agent, exit_after))?;
        out.flush()?;
    }
    Ok(())
}

/// The instruction the restart line carries next to the command. Agents
/// have stopped watching once their own task was done, taking the end of a
/// watch as a choice; the line reaches the agent even when compaction has
/// dropped the skill, so it states the rule itself.
pub const RESTART_NOTE: &str = "Start the Monitor again with this command, even if your task is \
     finished. Keep watching until the developer tells you to stop.";

/// The last line of a watch that reached its `--exit-after` deadline:
/// `{"restart":"<command>","note":"<RESTART_NOTE>"}`, where the command
/// starts the same watch again with every flag spelled out, so it works from
/// any directory. The skill tells the agent to start the Monitor again with
/// it.
pub fn restart_line(target: &Target, agent: &str, exit_after: Duration) -> String {
    let command = format!(
        "agent-mailroom watch --channel {} --port {} --agent {agent} --exit-after {}",
        target.channel,
        target.port,
        format_duration(exit_after)
    );
    serde_json::json!({ "restart": command, "note": RESTART_NOTE }).to_string()
}

/// Parses a `--exit-after` value: a whole number above zero followed by `s`,
/// `m` or `h`, such as `29m`.
///
/// # Errors
///
/// Returns a message for the command line when the value has another shape
/// or is zero.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let shape =
        || format!("{text:?} is not a duration; write a whole number and s, m or h, such as 29m");
    let text = text.trim();
    let unit = text.chars().last().ok_or_else(shape)?;
    let seconds_per = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        _ => return Err(shape()),
    };
    let count: u64 = text[..text.len() - 1].parse().map_err(|_| shape())?;
    if count == 0 {
        return Err(shape());
    }
    count
        .checked_mul(seconds_per)
        .map(Duration::from_secs)
        .ok_or_else(shape)
}

/// `duration` in the form `parse_duration` reads: whole hours, minutes or
/// seconds, the largest unit that divides it.
fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs > 0 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs > 0 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// Connects to the events route under `agent_url` and writes one line per SSE
/// `data:` payload to `out`. Only events with a message id are confirmed, so
/// the backlog line, which has none, is printed and never confirmed. After the lines from each chunk of the stream
/// are written, it posts their ids to the delivered route under `agent_url`,
/// in batches of at most `MAX_DELIVERED_IDS`, and the server marks read those
/// whose whole body was on the line. A failed confirmation is noted on stderr
/// and its ids are sent again after the next chunk, a keep-alive included, or
/// after a reconnect. Until then the messages stay unread, so a fresh watch
/// prints them again: a duplicate line instead of a lost one.
///
/// When the stream closes, drops, or sends nothing for
/// `timings.idle_timeout`, it reconnects after the next of
/// `timings.retry_delays`, sending the highest id it has printed as
/// `Last-Event-ID` so that the server replays only unread mail above it. A 5xx
/// answer is retried the same way. Each retry is noted on stderr, which the
/// Monitor drops, so the agent sees nothing until there is mail or a final
/// error.
///
/// With `timings.exit_after` set it returns `Ok` once that much time has
/// passed, after confirming what it printed; the caller prints the restart
/// line. Otherwise it returns only on a failure that retrying cannot fix. The
/// error is also
/// written to `out` as a last line, `{"error":"<message>"}`, because the
/// Monitor tool relays stdout and drops stderr. `main` then prints the same
/// error on stderr and exits non-zero. The skill that `setup` installs tells
/// the agent how to react to each error message.
///
/// # Errors
///
/// Returns the error that ended the watch: the server stayed unreachable for
/// `timings.give_up_after` ("cannot reach the agent-mailroom server: ...
/// (retried for ...)", or the last other problem, such as "the
/// agent-mailroom server closed the event stream (retried for ...)", when
/// every connection was accepted and then lost at once), it answered 404 ("the
/// agent is not registered in that channel") or another 4xx, or writing to
/// `out` failed.
pub async fn stream_lines(
    agent_url: &str,
    timings: &Timings,
    out: &mut impl Write,
) -> Result<(), BoxError> {
    let ended = follow(agent_url, timings, out).await;
    if let Err(error) = &ended {
        print_error(out, &**error);
    }
    ended
}

/// Writes `error` to `out` as the final `{"error":"<message>"}` line.
fn print_error(out: &mut impl Write, error: &(dyn std::error::Error + 'static)) {
    // `json!` escapes the message, so the line is valid JSON whatever it holds.
    let line = serde_json::json!({ "error": display_chain(error) });
    // A failed write here changes nothing: the error is returned either way.
    let _ = out
        .write_all(format!("{line}\n").as_bytes())
        .and_then(|()| out.flush());
}

/// The most printed ids kept for confirmation while the delivered route keeps
/// failing: ten full batches. Older ones are dropped: those messages stay
/// unread and a fresh watch prints them again.
const MAX_PENDING: usize = 10 * MAX_DELIVERED_IDS;

/// What `stream_lines` carries from one connection to the next.
struct Session<'a> {
    /// The HTTP client, with `connect_timeout` set.
    client: reqwest::Client,
    /// The events route URL.
    events_url: String,
    /// The delivered route URL.
    delivered_url: String,
    /// The timings in force.
    timings: &'a Timings,
    /// The highest id printed so far, sent as `Last-Event-ID`.
    cursor: Option<i64>,
    /// Printed ids not yet confirmed, oldest first.
    pending: Vec<i64>,
}

/// The connect, relay and reconnect loop behind `stream_lines`. Returns the
/// error that ends it, or `Ok` once `timings.exit_after` has passed, having
/// confirmed what it printed. The give-up clock starts at
/// the first failure after a working connection, which for a dropped stream
/// is the moment it dropped. A connection counts as working once it printed a
/// line or stayed open for `timings.healthy_after`; only then are the clock
/// and the retry delays reset.
async fn follow(agent_url: &str, timings: &Timings, out: &mut impl Write) -> Result<(), BoxError> {
    let deadline = timings.exit_after.map(|after| Instant::now() + after);
    let client = match reqwest::Client::builder()
        .connect_timeout(timings.connect_timeout)
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            return Err(format!("cannot start the HTTP client: {}", display_chain(&e)).into());
        }
    };
    let mut session = Session {
        client,
        events_url: format!("{agent_url}/events"),
        delivered_url: format!("{agent_url}/delivered"),
        timings,
        cursor: None,
        pending: Vec::new(),
    };
    let mut down_since: Option<Instant> = None;
    let mut attempt = 0;
    loop {
        if passed(deadline) {
            confirm(&mut session).await;
            return Ok(());
        }
        let problem = match connect(&session).await {
            Connect::Open(response) => {
                let end = relay(&mut session, response, out, deadline).await?;
                if end.worked {
                    down_since = None;
                    attempt = 0;
                }
                match end.problem {
                    Some(problem) => problem,
                    // The deadline ended the stream; the loop's check
                    // confirms and returns.
                    None => continue,
                }
            }
            Connect::Retry(problem) => problem,
            Connect::Fatal(problem) => return Err(problem.into()),
        };
        let down_for = down_since.get_or_insert_with(Instant::now).elapsed();
        if down_for >= timings.give_up_after {
            return Err(format!("{problem} (retried for {})", describe(down_for)).into());
        }
        let delay = capped(timings.retry_delay(attempt), deadline);
        attempt += 1;
        eprintln!(
            "agent-mailroom watch: {problem}; reconnecting in {}",
            describe(delay)
        );
        tokio::time::sleep(delay).await;
    }
}

/// Whether `deadline` is set and has passed.
fn passed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// `wait`, or the time left until `deadline` when that is shorter.
fn capped(wait: Duration, deadline: Option<Instant>) -> Duration {
    deadline.map_or(wait, |d| {
        wait.min(d.saturating_duration_since(Instant::now()))
    })
}

/// Posts the pending printed ids to the delivered route, oldest first, in
/// batches of at most `MAX_DELIVERED_IDS`, the most the route accepts in one
/// request, and removes each batch once it is accepted. The first failure
/// stops the round: it is noted on stderr and the rest stay pending for the
/// next try. Past `MAX_PENDING` the oldest pending ids are dropped.
async fn confirm(session: &mut Session<'_>) {
    while !session.pending.is_empty() {
        let batch = &session.pending[..session.pending.len().min(MAX_DELIVERED_IDS)];
        let body = serde_json::json!({ "ids": batch }).to_string();
        let sent = batch.len();
        let request = session
            .client
            .post(&session.delivered_url)
            .header("content-type", "application/json")
            .body(body)
            .send();
        let problem = match tokio::time::timeout(session.timings.connect_timeout, request).await {
            Ok(Ok(response)) if response.status().is_success() => {
                session.pending.drain(..sent);
                continue;
            }
            Ok(Ok(response)) => format!("the server answered {}", response.status()),
            Ok(Err(e)) => display_chain(&e),
            Err(_) => format!(
                "no answer within {}",
                describe(session.timings.connect_timeout)
            ),
        };
        eprintln!("agent-mailroom watch: cannot confirm printed messages ({problem}); will retry");
        let excess = session.pending.len().saturating_sub(MAX_PENDING);
        session.pending.drain(..excess);
        return;
    }
}

/// `duration` for a message: whole seconds from one second up, milliseconds
/// below that.
fn describe(duration: Duration) -> String {
    if duration >= Duration::from_secs(1) {
        format!("{} s", duration.as_secs())
    } else {
        format!("{} ms", duration.as_millis())
    }
}

/// The outcome of one connection attempt.
enum Connect {
    /// The server answered with a success status; the body is the stream.
    Open(reqwest::Response),
    /// The attempt failed in a way a later attempt may not: the server could
    /// not be reached, did not answer in time, or answered 5xx. Holds the
    /// message for the agent.
    Retry(String),
    /// The server refused in a way retrying cannot fix: 404 for an agent that
    /// is not registered, or another 4xx. Holds the message for the agent.
    Fatal(String),
}

/// Opens the events stream, sending the session's cursor as `Last-Event-ID`
/// when set. The whole attempt, up to the response headers, is bounded by
/// `connect_timeout`. The messages are worded for the agent that reads them in
/// the final `{"error": ...}` line.
async fn connect(session: &Session<'_>) -> Connect {
    let url = &session.events_url;
    let timings = session.timings;
    let mut request = session
        .client
        .get(url)
        .header("accept", "text/event-stream");
    if let Some(id) = session.cursor {
        request = request.header("last-event-id", id.to_string());
    }
    let response = match tokio::time::timeout(timings.connect_timeout, request.send()).await {
        Ok(Ok(response)) => response,
        // reqwest's error already names the URL.
        Ok(Err(e)) => {
            return Connect::Retry(format!(
                "cannot reach the agent-mailroom server: {}",
                display_chain(&e)
            ));
        }
        Err(_) => {
            return Connect::Retry(format!(
                "cannot reach the agent-mailroom server: no answer from {url} within {}",
                describe(timings.connect_timeout)
            ));
        }
    };
    match response.status() {
        status if status.is_success() => Connect::Open(response),
        // The events route answers 404 only for an unknown agent.
        StatusCode::NOT_FOUND => {
            Connect::Fatal("the agent is not registered in that channel".to_string())
        }
        status if status.is_server_error() => {
            Connect::Retry(format!("the agent-mailroom server answered {status}"))
        }
        status => Connect::Fatal(format!("the agent-mailroom server answered {status}")),
    }
}

/// How a relayed stream ended.
struct RelayEnd {
    /// Why it ended, worded for the stderr note and for the final error if no
    /// reconnect succeeds, or `None` when the `--exit-after` deadline ended it.
    problem: Option<String>,
    /// Whether the connection counted as working: it printed a line or stayed
    /// open for `healthy_after`.
    worked: bool,
}

/// Relays an open stream to `out` until it ends: the server closed it, the
/// connection dropped, nothing arrived for `idle_timeout`, or `deadline`
/// passed. First it
/// retries any confirmations a lost connection left pending. After each chunk,
/// keep-alives included, it confirms whatever is pending.
///
/// # Errors
///
/// Returns the I/O error when writing to `out` fails, which ends the watch.
async fn relay(
    session: &mut Session<'_>,
    response: reqwest::Response,
    out: &mut impl Write,
    deadline: Option<Instant>,
) -> std::io::Result<RelayEnd> {
    let opened = Instant::now();
    let idle_timeout = session.timings.idle_timeout;
    confirm(session).await;
    let mut printed_any = false;
    let mut body = response.bytes_stream();
    // Chunk boundaries fall anywhere, so events are reassembled in a byte
    // buffer: a chunk can end inside a multi-byte character. A partial event
    // left when the stream ends is dropped unprinted; it was never confirmed,
    // so it is still unread and the replay after the reconnect sends it.
    let mut buffer = Vec::new();
    let problem = loop {
        match tokio::time::timeout(capped(idle_timeout, deadline), body.next()).await {
            Ok(Some(Ok(chunk))) => {
                buffer.extend_from_slice(&chunk);
                let before = session.pending.len();
                drain_events(&mut buffer, &mut session.cursor, &mut session.pending, out)?;
                printed_any |= session.pending.len() > before;
                // Any chunk, a keep-alive included, retries what an earlier
                // confirmation left pending.
                confirm(session).await;
            }
            Ok(Some(Err(e))) => {
                break Some(format!(
                    "lost the connection to the agent-mailroom server: {}",
                    display_chain(&e)
                ));
            }
            Ok(None) => {
                break Some("the agent-mailroom server closed the event stream".to_string());
            }
            Err(_) if passed(deadline) => break None,
            Err(_) => {
                break Some(format!(
                    "no data from the agent-mailroom server for {}",
                    describe(idle_timeout)
                ));
            }
        }
    };
    let worked = printed_any || opened.elapsed() >= session.timings.healthy_after;
    Ok(RelayEnd { problem, worked })
}

/// Removes every complete event from the front of `buffer` and writes the
/// payload of each `data:` line to `out`, leaving any partial event in place.
/// For an event with a numeric `id:`, the id is appended to `printed` once the
/// line is written, and `cursor` becomes the highest id printed so far. The
/// highest, not the last: two messages sent at once can reach a stream out of
/// id order, and resuming after the lower one would print the higher one
/// twice. Other lines (comments such as the keep-alive, `event:`) are dropped.
/// The server sends each message as a single `data:` line, so one event is one
/// output line. Each write is flushed so the Monitor sees the line at once.
fn drain_events(
    buffer: &mut Vec<u8>,
    cursor: &mut Option<i64>,
    printed: &mut Vec<i64>,
    out: &mut impl Write,
) -> std::io::Result<()> {
    while let Some((end, separator_len)) = find_separator(buffer) {
        let event = String::from_utf8_lossy(&buffer[..end]).into_owned();
        buffer.drain(..end + separator_len);
        let mut event_id = None;
        let mut wrote = false;
        for line in event.lines() {
            if let Some(payload) = line.strip_prefix("data:") {
                let payload = payload.strip_prefix(' ').unwrap_or(payload);
                out.write_all(format!("{payload}\n").as_bytes())?;
                out.flush()?;
                wrote = true;
            } else if let Some(id) = line.strip_prefix("id:") {
                event_id = id.trim().parse::<i64>().ok();
            }
        }
        if let (true, Some(id)) = (wrote, event_id) {
            printed.push(id);
            *cursor = Some(cursor.map_or(id, |c| c.max(id)));
        }
    }
    Ok(())
}

/// Finds the first blank line, `\n\n` or `\r\n\r\n`. Returns its offset and length.
fn find_separator(buffer: &[u8]) -> Option<(usize, usize)> {
    (0..buffer.len()).find_map(|i| {
        let rest = &buffer[i..];
        if rest.starts_with(b"\n\n") {
            Some((i, 2))
        } else if rest.starts_with(b"\r\n\r\n") {
            Some((i, 4))
        } else {
            None
        }
    })
}

/// Tests for the event framing in `drain_events`, the retry schedule and the
/// resolution of `--channel` and `--port` from `.mcp.json`. The network paths
/// of `stream_lines` are covered by `tests/mcp.rs`.
#[cfg(test)]
mod tests {
    use super::*;

    /// What one `drain` call left behind.
    struct Drained {
        /// The text written to the output.
        out: String,
        /// The bytes left in the buffer.
        rest: Vec<u8>,
        /// The cursor after the call, starting from `None`.
        cursor: Option<i64>,
        /// The ids of the printed events, in print order.
        printed: Vec<i64>,
    }

    /// Runs `drain_events` once over `input` with an empty cursor.
    fn drain(input: &str) -> Drained {
        let mut buffer = input.as_bytes().to_vec();
        let mut out = Vec::new();
        let mut cursor = None;
        let mut printed = Vec::new();
        drain_events(&mut buffer, &mut cursor, &mut printed, &mut out).unwrap();
        Drained {
            out: String::from_utf8(out).unwrap(),
            rest: buffer,
            cursor,
            printed,
        }
    }

    /// Case: two complete events print one line each and leave the buffer
    /// empty. Fixture: two `data:` events separated by blank lines.
    #[test]
    fn drain_events_should_print_each_data_payload_on_its_own_line() {
        let d = drain("data: {\"id\":1}\n\ndata: {\"id\":2}\n\n");
        assert_eq!(d.out, "{\"id\":1}\n{\"id\":2}\n");
        assert!(d.rest.is_empty());
    }

    /// Case: `\r\n\r\n` ends an event as well as `\n\n`. Fixture: two events
    /// with CRLF line endings.
    #[test]
    fn drain_events_should_accept_crlf_separators() {
        let d = drain("data: one\r\n\r\ndata: two\r\n\r\n");
        assert_eq!(d.out, "one\ntwo\n");
        assert!(d.rest.is_empty());
    }

    /// Case: the single space after `data:` is optional. Fixture: `data:one`.
    #[test]
    fn drain_events_should_accept_a_payload_without_a_space_after_the_colon() {
        assert_eq!(drain("data:one\n\n").out, "one\n");
    }

    /// Case: only `data:` lines produce output. Fixture: a keep-alive comment
    /// event, then an event with `event:` and `id:` fields beside its `data:`.
    #[test]
    fn drain_events_should_skip_comments_and_other_fields() {
        let d = drain(": keep-alive\n\nevent: ping\nid: 7\ndata: x\n\n");
        assert_eq!(d.out, "x\n");
    }

    /// Case: the cursor is the highest id printed, not the last, since two
    /// messages sent at once can reach a stream out of id order; every printed
    /// id is listed for confirmation, and an event without an id adds
    /// nothing. Fixture: events with ids 5 and 3, then one without an id.
    #[test]
    fn drain_events_should_keep_the_highest_printed_id_as_the_cursor() {
        let d = drain("id: 5\ndata: a\n\nid: 3\ndata: b\n\ndata: c\n\n");
        assert_eq!(d.cursor, Some(5));
        assert_eq!(d.printed, vec![5, 3]);
    }

    /// Case: an event with no terminating blank line stays in the buffer.
    /// Fixture: one complete event followed by `data: tw`.
    #[test]
    fn drain_events_should_keep_a_partial_event_for_the_next_chunk() {
        let d = drain("data: one\n\ndata: tw");
        assert_eq!(d.out, "one\n");
        assert_eq!(d.rest, b"data: tw");
    }

    /// Case: a multi-byte character split across two chunks prints intact.
    /// Fixture: `data: café` cut after the first byte of `é`, drained in two
    /// calls.
    #[test]
    fn drain_events_should_keep_a_multi_byte_character_split_across_chunks() {
        let bytes = "data: caf\u{e9}\n\n".as_bytes();
        let split = bytes.iter().position(|&b| b == 0xc3).unwrap() + 1;
        let mut buffer = bytes[..split].to_vec();
        let mut out = Vec::new();
        let (mut cursor, mut printed) = (None, Vec::new());
        drain_events(&mut buffer, &mut cursor, &mut printed, &mut out).unwrap();
        buffer.extend_from_slice(&bytes[split..]);
        drain_events(&mut buffer, &mut cursor, &mut printed, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "caf\u{e9}\n");
    }

    /// Case: a backlog line, an event without an id, is printed as it came
    /// but not listed for confirmation and does not move the cursor.
    /// Fixture: a message event with id 4, then `{"backlog":5}` with no id.
    #[test]
    fn drain_events_should_print_a_backlog_line_without_confirming_it() {
        let d = drain("id: 4\ndata: {\"id\":4}\n\ndata: {\"backlog\":5}\n\n");
        assert_eq!(d.out, "{\"id\":4}\n{\"backlog\":5}\n");
        assert_eq!(d.printed, vec![4]);
        assert_eq!(d.cursor, Some(4));
    }

    /// Case: the channel and agent are percent-encoded as path segments, so
    /// a character that means something in a URL stays part of the name.
    /// Fixture: channel `a.b` on port 9000 and the agent name `x y/z?`.
    #[test]
    fn agent_url_should_percent_encode_the_channel_and_agent() {
        let target = Target {
            channel: "a.b".into(),
            port: 9000,
        };
        assert_eq!(
            target.agent_url("x y/z?"),
            "http://127.0.0.1:9000/channels/a.b/agents/x%20y%2Fz%3F"
        );
    }

    /// Case: the default schedule waits 1, 2, 4 and 8 seconds, then 15
    /// seconds for every later attempt. Fixture: `Timings::default()`.
    #[test]
    fn retry_delay_should_back_off_then_stay_at_fifteen_seconds() {
        let timings = Timings::default();
        let delays: Vec<u64> = (0..7).map(|n| timings.retry_delay(n).as_secs()).collect();
        assert_eq!(delays, vec![1, 2, 4, 8, 15, 15, 15]);
    }

    /// Case: the URL `setup` writes gives the channel and port, and other
    /// shapes are rejected. Fixture: literal URLs.
    #[test]
    fn parse_mcp_url_should_read_the_channel_and_port() {
        assert_eq!(
            parse_mcp_url("http://127.0.0.1:9000/channels/repo/mcp"),
            Some(("repo".to_string(), 9000))
        );
        assert_eq!(
            parse_mcp_url("http://localhost/channels/repo/mcp"),
            Some(("repo".to_string(), 80))
        );
        assert_eq!(parse_mcp_url("http://127.0.0.1:9000/mcp"), None);
        assert_eq!(parse_mcp_url("http://127.0.0.1:x/channels/repo/mcp"), None);
        assert_eq!(parse_mcp_url("http://127.0.0.1:1/channels/a/b/mcp"), None);
        assert_eq!(parse_mcp_url("stdio"), None);
    }

    /// Writes `content` to `dir/.mcp.json`.
    fn write_mcp_json(dir: &Path, content: &str) {
        std::fs::write(dir.join(".mcp.json"), content).unwrap();
    }

    /// The `.mcp.json` text `setup` writes for channel `repo` on port 9000.
    const SETUP_MCP_JSON: &str = concat!(
        r#"{"mcpServers":{"agent-mailroom":{"type":"http","#,
        r#""url":"http://127.0.0.1:9000/channels/repo/mcp"}}}"#,
    );

    /// Case: with no flags, the channel and port come from the nearest
    /// `.mcp.json` that has an `agent-mailroom` entry, skipping a nearer one
    /// without it. Fixture: a temporary project with the `setup` file at its
    /// root, an unrelated `.mcp.json` in `sub`, and the search starting in
    /// `sub/deeper`.
    #[test]
    fn resolve_target_should_read_the_nearest_mcp_json_with_an_entry() {
        let root = tempfile::tempdir().unwrap();
        write_mcp_json(root.path(), SETUP_MCP_JSON);
        let sub = root.path().join("sub");
        std::fs::create_dir_all(sub.join("deeper")).unwrap();
        write_mcp_json(&sub, r#"{"mcpServers":{"other":{"type":"stdio"}}}"#);

        let target = resolve_target_within(None, None, &sub.join("deeper"), root.path()).unwrap();

        assert_eq!(
            target,
            Target {
                channel: "repo".into(),
                port: 9000
            }
        );
    }

    /// Case: a flag wins over the file for its own value only. Fixture: the
    /// `setup` file and `--channel other`.
    #[test]
    fn resolve_target_should_let_a_flag_override_the_file() {
        let root = tempfile::tempdir().unwrap();
        write_mcp_json(root.path(), SETUP_MCP_JSON);

        let target =
            resolve_target_within(Some("other".into()), None, root.path(), root.path()).unwrap();

        assert_eq!(
            target,
            Target {
                channel: "other".into(),
                port: 9000
            }
        );
    }

    /// Case: with both flags given the file is not read, so a broken one does
    /// not matter. Fixture: a `.mcp.json` that is not JSON.
    #[test]
    fn resolve_target_should_not_read_the_file_when_both_flags_are_given() {
        let root = tempfile::tempdir().unwrap();
        write_mcp_json(root.path(), "not json");

        let target =
            resolve_target_within(Some("c".into()), Some(1234), root.path(), root.path()).unwrap();

        assert_eq!(
            target,
            Target {
                channel: "c".into(),
                port: 1234
            }
        );
    }

    /// Case: a `.mcp.json` that is not JSON is an error naming the file.
    /// Fixture: `not json` in the temporary directory and no flags.
    #[test]
    fn resolve_target_should_report_a_file_that_is_not_json() {
        let root = tempfile::tempdir().unwrap();
        write_mcp_json(root.path(), "not json");

        let err = resolve_target_within(None, None, root.path(), root.path()).unwrap_err();

        assert!(err.contains(".mcp.json"), "{err}");
    }

    /// Case: with `--channel` and no file the port falls back to
    /// `DEFAULT_PORT`. Fixture: an empty temporary directory as both start and
    /// stop of the lookup.
    #[test]
    fn resolve_target_should_default_the_port_without_a_file() {
        let root = tempfile::tempdir().unwrap();

        let target =
            resolve_target_within(Some("c".into()), None, root.path(), root.path()).unwrap();

        assert_eq!(target.port, DEFAULT_PORT);
    }

    /// Case: with no `--channel` and no file to read it from, the error says
    /// how to provide one. Fixture: an empty temporary directory as both start
    /// and stop of the lookup.
    #[test]
    fn resolve_target_should_explain_a_missing_channel() {
        let root = tempfile::tempdir().unwrap();

        let err = resolve_target_within(None, Some(1), root.path(), root.path()).unwrap_err();

        assert!(err.contains("--channel"), "{err}");
        assert!(err.contains("setup"), "{err}");
    }

    /// Case: `parse_duration` reads seconds, minutes and hours and rejects
    /// zero, a missing or unknown unit, and a non-number. Fixture: values
    /// around `29m`.
    #[test]
    fn parse_duration_should_read_whole_seconds_minutes_and_hours() {
        assert_eq!(parse_duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("29m"), Ok(Duration::from_secs(29 * 60)));
        assert_eq!(parse_duration("1h"), Ok(Duration::from_secs(3600)));
        for bad in ["0m", "29", "29d", "m", "", "1.5m", "-1m"] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
    }

    /// Case: `format_duration` writes what `parse_duration` reads, in the
    /// largest unit that divides the duration. Fixture: 29 minutes, 2 hours
    /// and 90 seconds.
    #[test]
    fn format_duration_should_round_trip_through_parse_duration() {
        for text in ["29m", "2h", "90s"] {
            let duration = parse_duration(text).unwrap();
            assert_eq!(format_duration(duration), text);
        }
    }

    /// Case: the restart line is one JSON object whose `restart` is the
    /// whole command, every flag spelled out, and whose `note` tells the
    /// agent to keep watching. Fixture: channel `repo` on
    /// port 7777, agent `a--b`, 29 minutes.
    #[test]
    fn restart_line_should_hold_the_full_command() {
        let target = Target {
            channel: "repo".into(),
            port: 7777,
        };
        let line = restart_line(&target, "a--b", Duration::from_secs(29 * 60));
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "restart": "agent-mailroom watch --channel repo --port 7777 --agent a--b --exit-after 29m",
                "note": RESTART_NOTE,
            })
        );
        assert!(line.starts_with(r#"{"restart":"#), "{line}");
        assert!(RESTART_NOTE.contains("even if your task is finished"));
    }
}
