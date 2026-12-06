//! Integration tests for the HTTP layer. Each test starts `http::serve` on an
//! ephemeral port with an in-memory store and talks to it over real sockets:
//! raw JSON-RPC to the MCP route the way an MCP client does, plain GETs to
//! the events route and POSTs to the delivered route. They cover the
//! behaviour in the spec's Testing section: two agents exchanging mail,
//! events reaching only recipients, channel isolation, the inbox resource
//! matching the `inbox` tool, 403 for foreign `Host` headers and 400 for
//! invalid channel names. They also check that
//! `register` binds a name to one MCP session only, that a request without a
//! session gets `bound: false` and works with `agent`, that reading the inbox
//! resource does not mark its agent seen, that tool results are compact JSON,
//! and that `tools/list` matches the snapshot in
//! `tests/snapshots/tools.json`. The events tests cover the replay of unread
//! mail on connect with its cap and backlog line, resuming after
//! `Last-Event-ID`, the watch line format, and the agent counting as
//! watching until its stream disconnects;
//! the delivered tests cover which confirmations mark mail read. Further
//! tests cover `/healthz`, the 1 MiB limit on MCP request bodies and how
//! cancelling `serve_until`'s token ends the events streams. The `watch`
//! tests, which also cover the `exit_after` deadline with mail printed and
//! with the server down, call `cli::watch::stream_lines` with short `Timings`
//! against the real
//! server, a server on its own runtime that can be restarted on the same port,
//! or `fake_server`, a bare TCP listener where the server has to misbehave.

// Integration tests fail loudly on setup errors, so unwrap and expect are the
// right handling here. This file is its own crate, so the allowance in `lib.rs`
// does not reach it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_mailroom::cli::watch::{Timings, stream_lines};
use agent_mailroom::http::{self, MAX_DELIVERED_IDS};
use agent_mailroom::store::{Event, Importance, NewMessage, Recipients, Sender, Store};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_stream::{Stream, StreamExt};

/// A minimal MCP client over HTTP. It performs the `initialize` handshake,
/// remembers the session id the server returns and numbers its requests.
struct Mcp {
    /// The HTTP client, shared by every request of this session.
    client: Client,
    /// The `/channels/{name}/mcp` URL this client talks to.
    url: String,
    /// The `mcp-session-id` header value from the `initialize` reply, sent on
    /// every later request.
    session: Option<String>,
    /// The JSON-RPC id for the next request.
    next_id: u64,
}

impl Mcp {
    /// Opens a session on `url`: sends `initialize`, checks it succeeded and
    /// sends the `initialized` notification, as the MCP handshake requires.
    async fn connect(url: String) -> Mcp {
        let mut mcp = Mcp {
            client: Client::new(),
            url,
            session: None,
            next_id: 1,
        };
        let init = mcp
            .rpc(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"}
                }),
            )
            .await;
        assert!(init.get("result").is_some(), "{init}");
        mcp.notify("notifications/initialized").await;
        mcp
    }

    /// A POST to the MCP endpoint carrying the headers every call needs.
    fn post(&self) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .post(&self.url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json");
        if let Some(s) = &self.session {
            req = req.header("mcp-session-id", s);
        }
        req
    }

    /// A POST carrying a JSON-RPC request for `method`, with the next id.
    fn request(&mut self, method: &str, params: Value) -> reqwest::RequestBuilder {
        let body =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        self.next_id += 1;
        self.post().body(body.to_string())
    }

    /// Sends a JSON-RPC request and returns the parsed reply. Keeps the
    /// session id if the reply carries one, and asserts an HTTP success.
    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        let resp = self.request(method, params).send().await.unwrap();
        if let Some(s) = resp.headers().get("mcp-session-id") {
            self.session = Some(s.to_str().unwrap().to_string());
        }
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(status.is_success(), "{status}: {text}");
        parse_response(&text)
    }

    /// Sends a JSON-RPC notification, which has no id and no reply body.
    async fn notify(&mut self, method: &str) {
        let resp = self
            .post()
            .body(json!({"jsonrpc": "2.0", "method": method}).to_string())
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.status());
    }

    /// Calls tool `name` and returns the text of its first content block, as
    /// the server wrote it. Panics when there is none.
    async fn tool_text(&mut self, name: &str, args: Value) -> String {
        let resp = self
            .rpc("tools/call", json!({"name": name, "arguments": args}))
            .await;
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{resp}"))
            .to_string()
    }

    /// Calls tool `name` and returns `{"ok": <result>}` or
    /// `{"error": <structured content>}`, the same shape `Mailroom::call` uses.
    /// A tool failure arrives as a result with `isError` set, not as a
    /// JSON-RPC error.
    async fn tool(&mut self, name: &str, args: Value) -> Value {
        let resp = self
            .rpc("tools/call", json!({"name": name, "arguments": args}))
            .await;
        let result = &resp["result"];
        if result["isError"].as_bool() == Some(true) {
            return json!({"error": result["structuredContent"]});
        }
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{resp}"));
        json!({"ok": serde_json::from_str::<Value>(text).unwrap()})
    }
}

/// The server may answer with plain JSON or with an SSE body holding one JSON event.
fn parse_response(text: &str) -> Value {
    if let Ok(v) = serde_json::from_str(text) {
        return v;
    }
    let data: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
        .collect();
    serde_json::from_str(data.last().expect("an SSE data line")).unwrap()
}

/// Reads an SSE body until a chunk completes a `data:` line or `window` runs
/// out, and returns that line's payload. Returns `None` on timeout or when the
/// stream ends, which the tests use to assert that nothing arrived. Keep-alive
/// comment frames are skipped.
async fn first_data<S, B>(body: &mut S, window: Duration) -> Option<String>
where
    S: Stream<Item = reqwest::Result<B>> + Unpin,
    B: AsRef<[u8]>,
{
    let deadline = Instant::now() + window;
    let mut collected = String::new();
    loop {
        let chunk = tokio::time::timeout_at(deadline, body.next())
            .await
            .ok()??
            .unwrap();
        collected.push_str(std::str::from_utf8(chunk.as_ref()).unwrap());
        if let Some(start) = collected.find("data:") {
            let rest = &collected[start + "data:".len()..];
            if let Some(end) = rest.find('\n') {
                return Some(rest[..end].trim().to_string());
            }
        }
    }
}

/// Case: the full path over HTTP. Fixture: two agents registered through the
/// MCP route in channel `repo`; bob's events stream is open before alice sends.
/// Checks the tool results, the event on the stream, and 404 for an
/// unregistered agent on the events route.
#[tokio::test]
async fn two_agents_exchange_mail_over_http() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let base = format!("http://{addr}");

    let mut alice = Mcp::connect(format!("{base}/channels/repo/mcp")).await;
    let mut bob = Mcp::connect(format!("{base}/channels/repo/mcp")).await;
    let a = alice.tool("register", json!({"role": "backend"})).await["ok"]["name"]
        .as_str()
        .unwrap()
        .to_string();
    let b = bob.tool("register", json!({"role": "frontend"})).await["ok"]["name"]
        .as_str()
        .unwrap()
        .to_string();

    // Open the events stream for bob before alice sends.
    let events_url = format!("{base}/channels/repo/agents/{b}/events");
    let resp = Client::new().get(&events_url).send().await.unwrap();
    assert!(resp.status().is_success());
    let mut body = resp.bytes_stream();

    let sent = alice
        .tool(
            "send",
            json!({"agent": a, "to": [b], "subject": "hello", "body": "world"}),
        )
        .await;
    let id = sent["ok"]["message_id"].as_i64().unwrap();

    let inbox = bob.tool("inbox", json!({"agent": b})).await;
    assert_eq!(inbox["ok"]["messages"][0]["id"].as_i64(), Some(id));
    let read = bob
        .tool("read", json!({"agent": b, "message_id": id}))
        .await;
    assert_eq!(read["ok"]["body"], "world");

    let mut stranger = Mcp::connect(format!("{base}/channels/repo/mcp")).await;
    let err = stranger.tool("inbox", json!({"agent": "ghost--x"})).await;
    assert_eq!(err["error"]["code"], "unknown_agent");

    // The SSE stream carries one data line for the message.
    let line = first_data(&mut body, Duration::from_secs(5))
        .await
        .expect("an event within 5s");
    let event: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(event["id"].as_i64(), Some(id));
    assert_eq!(event["from"], a);
    assert_eq!(event["subject"], "hello");

    // Unknown agent on the events route is a 404.
    let resp = Client::new()
        .get(format!("{base}/channels/repo/agents/nobody--x/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

/// Case: `mailroom://inbox/{agent}` returns the same JSON as the `inbox` tool,
/// an unknown agent's resource is a JSON-RPC error, and a second channel does
/// not see the first channel's agents. Fixture: alice and bob in `repo` with
/// one message between them, and carol in `other`.
#[tokio::test]
async fn inbox_resource_matches_inbox_tool_and_channels_are_isolated() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();
    let base = format!("http://{addr}");

    let mut alice = Mcp::connect(format!("{base}/channels/repo/mcp")).await;
    let mut bob = Mcp::connect(format!("{base}/channels/repo/mcp")).await;
    let a = alice.tool("register", json!({"role": "backend"})).await["ok"]["name"]
        .as_str()
        .unwrap()
        .to_string();
    let b = bob.tool("register", json!({"role": "frontend"})).await["ok"]["name"]
        .as_str()
        .unwrap()
        .to_string();
    alice
        .tool(
            "send",
            json!({"agent": a, "to": [b], "subject": "hello", "body": "world"}),
        )
        .await;

    let inbox = bob.tool("inbox", json!({"agent": b})).await;
    let resource = bob
        .rpc(
            "resources/read",
            json!({"uri": format!("mailroom://inbox/{b}")}),
        )
        .await;
    let text = resource["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{resource}"));
    let from_resource: Value = serde_json::from_str(text).unwrap();
    assert_eq!(from_resource, inbox["ok"]);
    assert_eq!(from_resource["messages"].as_array().map(Vec::len), Some(1));
    assert_eq!(from_resource["more"], false);

    let missing = bob
        .rpc(
            "resources/read",
            json!({"uri": "mailroom://inbox/ghost--x"}),
        )
        .await;
    assert!(missing.get("result").is_none(), "{missing}");
    assert!(missing.get("error").is_some(), "{missing}");

    // A second channel has its own agents: bob does not exist there.
    let mut carol = Mcp::connect(format!("{base}/channels/other/mcp")).await;
    carol.tool("register", json!({"role": "docs"})).await;
    let mut visitor = Mcp::connect(format!("{base}/channels/other/mcp")).await;
    let isolated = visitor.tool("inbox", json!({"agent": b})).await;
    assert_eq!(isolated["error"]["code"], "unknown_agent");
}

/// Case: reading `mailroom://inbox/{agent}` leaves that agent's
/// `last_seen_at` alone, so a resource read by one client does not make
/// another agent look active. Fixture: agent `b` registered through the store,
/// then its inbox resource read from a session that never registered.
#[tokio::test]
async fn reading_the_inbox_resource_should_not_mark_the_agent_seen() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (_, b) = two_agents(&store);
    let last_seen = |store: &Store| {
        let agents = store.list_agents("repo").unwrap();
        agents
            .into_iter()
            .find(|agent| agent.name == b)
            .unwrap()
            .last_seen_at
    };
    let before = last_seen(&store);
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let mut reader = Mcp::connect(format!("http://{addr}/channels/repo/mcp")).await;
    // Timestamps have millisecond precision.
    tokio::time::sleep(Duration::from_millis(5)).await;

    let resource = reader
        .rpc(
            "resources/read",
            json!({"uri": format!("mailroom://inbox/{b}")}),
        )
        .await;

    assert!(resource.get("result").is_some(), "{resource}");
    assert_eq!(last_seen(&store), before);
}

/// Case: `register` binds the returned name to its own MCP session only and
/// says so with `bound: true`.
/// Later calls in that session work without `agent`; a second session in the
/// same channel cannot use the first one's name implicitly until it registers
/// itself. Fixture: alice and bob sessions in `repo`, alice registered first.
#[tokio::test]
async fn register_should_bind_the_name_to_its_own_session_only() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();
    let url = format!("http://{addr}/channels/repo/mcp");

    let mut alice = Mcp::connect(url.clone()).await;
    let mut bob = Mcp::connect(url).await;
    let registered = alice.tool("register", json!({"role": "backend"})).await;
    assert_eq!(registered["ok"]["bound"], true, "{registered}");
    let a = registered["ok"]["name"].as_str().unwrap().to_string();
    assert!(alice.tool("inbox", json!({})).await.get("ok").is_some());

    let unbound = bob.tool("inbox", json!({})).await;
    assert_eq!(unbound["error"]["code"], "invalid_argument", "{unbound}");

    let b = bob.tool("register", json!({"role": "frontend"})).await["ok"]["name"]
        .as_str()
        .unwrap()
        .to_string();
    let sent = alice
        .tool("send", json!({"to": b, "subject": "hi", "body": ""}))
        .await;
    let id = sent["ok"]["message_id"].as_i64().unwrap();
    let inbox = bob.tool("inbox", json!({})).await;
    assert_eq!(inbox["ok"]["messages"][0]["id"].as_i64(), Some(id));
    assert_eq!(inbox["ok"]["messages"][0]["from"], a);
    let alice_inbox = alice.tool("inbox", json!({})).await;
    assert_eq!(alice_inbox["ok"]["messages"], json!([]));
}

/// The protocol version whose requests rmcp serves without a session.
const STATELESS_VERSION: &str = "2026-07-28";

/// Calls tool `name` on `url` the way a client on the `2026-07-28` protocol
/// does: no `initialize`, no `mcp-session-id`, the protocol version and
/// client capabilities in the request's `_meta`, and the version, method and
/// tool name repeated in headers. rmcp serves such a request on a fresh
/// service, so nothing carries over to the next call. Returns `{"ok": ...}`
/// or `{"error": ...}` like `Mcp::tool`.
async fn stateless_tool(url: &str, name: &str, args: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": args,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": STATELESS_VERSION,
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let resp = Client::new()
        .post(url)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", STATELESS_VERSION)
        .header("mcp-method", "tools/call")
        .header("mcp-name", name)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    assert!(
        resp.headers().get("mcp-session-id").is_none(),
        "the request was given a session"
    );
    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert!(status.is_success(), "{status}: {text}");
    let result = &parse_response(&text)["result"];
    if result["isError"].as_bool() == Some(true) {
        return json!({"error": result["structuredContent"]});
    }
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{result}"));
    json!({"ok": serde_json::from_str::<Value>(text).unwrap()})
}

/// Case: `register` from a client without an MCP session reports
/// `bound: false` with a note to pass `agent`, a later call without `agent`
/// is refused with a message that says to pass it, and a later call with
/// `agent` works. Fixture: stateless requests to channel `repo`.
#[tokio::test]
async fn register_without_a_session_should_report_unbound_and_accept_agent() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();
    let url = format!("http://{addr}/channels/repo/mcp");

    let registered = stateless_tool(&url, "register", json!({"role": "backend"})).await;

    assert_eq!(registered["ok"]["bound"], false, "{registered}");
    let note = registered["ok"]["note"].as_str().unwrap_or_default();
    assert!(note.contains("agent"), "{registered}");
    let name = registered["ok"]["name"].as_str().unwrap().to_string();
    let unbound = stateless_tool(&url, "inbox", json!({})).await;
    assert_eq!(unbound["error"]["code"], "invalid_argument", "{unbound}");
    let message = unbound["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("pass your full name as agent"),
        "{message}"
    );
    let inbox = stateless_tool(&url, "inbox", json!({"agent": name})).await;
    assert_eq!(inbox["ok"]["messages"], json!([]), "{inbox}");
}

/// Case: a successful tool result is compact JSON on one line. Fixture: a
/// registered agent and the text of a `list_agents` result.
#[tokio::test]
async fn tool_results_should_be_compact_json() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();
    let mut mcp = Mcp::connect(format!("http://{addr}/channels/repo/mcp")).await;
    mcp.tool("register", json!({"role": "backend"})).await;

    let text = mcp.tool_text("list_agents", json!({})).await;

    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(text, parsed.to_string());
}

/// The golden copy of `tools/list`, relative to the package root.
const TOOLS_SNAPSHOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/snapshots/tools.json");

/// Case: the tools the server lists (names, descriptions and schemas) match
/// `tests/snapshots/tools.json`, so any change to the tool surface shows up in
/// review as a diff of that file. With `UPDATE_SNAPSHOTS=1` set, the test
/// writes the current list there instead; without it, a missing file fails the
/// test, so a deleted snapshot cannot pass unnoticed. Fixture: one session's
/// `tools/list`, sorted by name and pretty-printed.
#[tokio::test]
async fn tools_list_should_match_the_snapshot() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();
    let mut mcp = Mcp::connect(format!("http://{addr}/channels/repo/mcp")).await;

    let listed = mcp.rpc("tools/list", json!({})).await;
    let mut tools = listed["result"]["tools"].as_array().cloned().unwrap();
    tools.sort_by(|x, y| x["name"].as_str().cmp(&y["name"].as_str()));
    let current = format!("{}\n", serde_json::to_string_pretty(&tools).unwrap());

    let path = std::path::Path::new(TOOLS_SNAPSHOT);
    let update = std::env::var_os("UPDATE_SNAPSHOTS").is_some_and(|v| v == "1");
    if update {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &current).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "cannot read tests/snapshots/tools.json ({e}); run with UPDATE_SNAPSHOTS=1 to \
             create it, then review it.\ncurrent:\n{current}"
        )
    });
    assert!(
        current == expected,
        "tools/list differs from tests/snapshots/tools.json; rerun with \
         UPDATE_SNAPSHOTS=1 to accept the change, then review the diff.\ncurrent:\n{current}"
    );
}

/// Case: the MCP route answers 403 to a `Host` that is not loopback.
/// Fixture: a ping POST with `Host: evil.example`.
#[tokio::test]
async fn mcp_route_rejects_a_foreign_host_header() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();

    let resp = Client::new()
        .post(format!("http://{addr}/channels/repo/mcp"))
        .header("host", "evil.example")
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
}

/// Case: the events route answers 403 to a `Host` that is not loopback, even
/// for an agent that exists. Fixture: a registered agent in `repo` and a GET
/// with `Host: evil.example`.
#[tokio::test]
async fn events_route_rejects_a_foreign_host_header() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let agent = store.register_agent("repo", "backend", None, None).unwrap();
    let (addr, _server) = http::serve(store, 0).await.unwrap();

    let resp = Client::new()
        .get(format!(
            "http://{addr}/channels/repo/agents/{}/events",
            agent.name
        ))
        .header("host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
}

/// Case: a directed message reaches only its recipient, once, and not the
/// sender, a bystander in the same channel or an agent in another channel; a
/// later broadcast does reach the bystander. Fixture: three agents in `repo`,
/// one in `other`, an events stream open for each, messages sent through the
/// store directly.
#[tokio::test]
async fn events_reach_only_the_recipients_of_a_message_in_the_channel() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let register = |channel: &str| {
        store
            .register_agent(channel, "worker", None, None)
            .unwrap()
            .name
    };
    let (a, b, c) = (register("repo"), register("repo"), register("repo"));
    let elsewhere = register("other");

    let open = |channel: &'static str, agent: String| {
        let url = format!("http://{addr}/channels/{channel}/agents/{agent}/events");
        async move {
            let resp = Client::new().get(url).send().await.unwrap();
            assert!(resp.status().is_success());
            resp.bytes_stream()
        }
    };
    let mut sender_stream = open("repo", a.clone()).await;
    let mut recipient_stream = open("repo", b.clone()).await;
    let mut bystander_stream = open("repo", c.clone()).await;
    let mut other_channel_stream = open("other", elsewhere).await;

    let sent = store
        .send_message(
            "repo",
            &NewMessage::new(
                Sender::Agent(a.clone()),
                Recipients::named(vec![b]),
                "direct",
                "body",
            ),
        )
        .unwrap();

    let line = first_data(&mut recipient_stream, Duration::from_secs(5))
        .await
        .expect("the recipient gets an event");
    let event: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(event["id"].as_i64(), Some(sent.id));
    assert_eq!(event["subject"], "direct");
    assert_eq!(first_data(&mut recipient_stream, QUIET).await, None);

    assert_eq!(first_data(&mut sender_stream, QUIET).await, None);
    assert_eq!(first_data(&mut bystander_stream, QUIET).await, None);
    assert_eq!(first_data(&mut other_channel_stream, QUIET).await, None);

    // A broadcast reaches the bystander, so its silence above was meaningful.
    let broadcast = store
        .send_message(
            "repo",
            &NewMessage::new(Sender::Agent(a), Recipients::all(), "everyone", "body"),
        )
        .unwrap();
    let line = first_data(&mut bystander_stream, Duration::from_secs(5))
        .await
        .expect("the bystander gets the broadcast");
    let event: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(event["id"].as_i64(), Some(broadcast.id));
    assert_eq!(first_data(&mut other_channel_stream, QUIET).await, None);
}

/// Sends a message from `from` to `to` through the store and returns its id.
/// The subject is the body's first 20 characters, so tests can tell lines
/// apart.
fn send(store: &Store, from: &str, to: Recipients, body: &str) -> i64 {
    let subject: String = body.chars().take(20).collect();
    store
        .send_message(
            "repo",
            &NewMessage::new(Sender::Agent(from.to_string()), to, subject, body),
        )
        .unwrap()
        .id
}

/// Registers two agents in `repo` and returns their names.
fn two_agents(store: &Store) -> (String, String) {
    let a = store.register_agent("repo", "a", None, None).unwrap().name;
    let b = store.register_agent("repo", "b", None, None).unwrap().name;
    (a, b)
}

/// A body longer than the watch line allows: 450 two-byte characters, so a
/// cut in the middle of a character would show.
fn long_body() -> String {
    "\u{e9}".repeat(450)
}

/// One SSE event as the tests see it: the `id:` field, if any, and the
/// `data:` payload.
#[derive(Debug)]
struct Frame {
    /// The event's `id:` field.
    id: Option<String>,
    /// The event's `data:` payload, parsed as JSON.
    data: Value,
}

/// Reads whole SSE events from a response body, keeping any partial event
/// between calls. Events without `data:`, such as keep-alive comments, are
/// skipped.
struct SseReader<S> {
    /// The response body.
    body: S,
    /// Bytes received but not yet parsed into an event.
    buffer: Vec<u8>,
}

impl<S, B> SseReader<S>
where
    S: Stream<Item = reqwest::Result<B>> + Unpin,
    B: AsRef<[u8]>,
{
    /// The next event with a `data:` line, or `None` when `window` passes or
    /// the stream ends first.
    async fn next(&mut self, window: Duration) -> Option<Frame> {
        let deadline = Instant::now() + window;
        loop {
            while let Some(end) = self.buffer.windows(2).position(|w| w == b"\n\n") {
                let event = String::from_utf8(self.buffer.drain(..end + 2).collect()).unwrap();
                let mut id = None;
                let mut data = None;
                for line in event.lines() {
                    if let Some(v) = line.strip_prefix("id:") {
                        id = Some(v.trim().to_string());
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data = Some(serde_json::from_str(v.trim()).unwrap());
                    }
                }
                if let Some(data) = data {
                    return Some(Frame { id, data });
                }
            }
            let chunk = tokio::time::timeout_at(deadline, self.body.next())
                .await
                .ok()??
                .unwrap();
            self.buffer.extend_from_slice(chunk.as_ref());
        }
    }
}

/// Opens the events route at `url` with `last_event_id` as the
/// `Last-Event-ID` header when given, asserts success and returns a reader.
async fn open_events(
    url: String,
    last_event_id: Option<i64>,
) -> SseReader<impl Stream<Item = reqwest::Result<impl AsRef<[u8]>>> + Unpin> {
    let mut request = Client::new().get(url);
    if let Some(id) = last_event_id {
        request = request.header("last-event-id", id.to_string());
    }
    let resp = request.send().await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    SseReader {
        body: resp.bytes_stream(),
        buffer: Vec::new(),
    }
}

/// How long a stream is watched to conclude that nothing more will arrive.
const QUIET: Duration = Duration::from_millis(300);

/// Case: on connect the route replays the agent's unread mail oldest first,
/// then streams new mail, and each event's SSE `id` is the message id. This
/// checks order and that nothing arrives twice; whether the late message
/// lands in the replay or on the live side depends on scheduling, so the race
/// between the two is covered deterministically by
/// `delivery_should_send_a_message_in_the_replay_and_on_the_receiver_once`
/// in `src/http.rs`. Fixture: 15 unread messages to `b`, fewer than
/// `http::MAX_REPLAY` even with the late one, and one more sent from another
/// task as the stream opens.
#[tokio::test]
async fn events_route_should_replay_unread_mail_then_stream_new_mail_once() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let mut ids: Vec<i64> = (0..15)
        .map(|i| {
            send(
                &store,
                &a,
                Recipients::named(vec![b.clone()]),
                &format!("m{i}"),
            )
        })
        .collect();

    let late = {
        let (store, a, b) = (store.clone(), a.clone(), b.clone());
        tokio::spawn(async move { send(&store, &a, Recipients::named(vec![b]), "late") })
    };
    let mut reader = open_events(
        format!("http://{addr}/channels/repo/agents/{b}/events"),
        None,
    )
    .await;
    ids.push(late.await.unwrap());

    let mut seen = Vec::new();
    while seen.len() < ids.len() {
        let frame = reader
            .next(Duration::from_secs(5))
            .await
            .unwrap_or_else(|| panic!("only {} of {} events arrived", seen.len(), ids.len()));
        let id = frame.data["id"].as_i64().unwrap();
        assert_eq!(frame.id, Some(id.to_string()));
        seen.push(id);
    }
    assert_eq!(seen, ids);
    assert!(
        reader.next(QUIET).await.is_none(),
        "a message arrived twice"
    );
}

/// Sends `count` messages from `a` to `b` in `repo` and returns their ids,
/// oldest first.
fn send_many(store: &Store, a: &str, b: &str, count: usize) -> Vec<i64> {
    (0..count)
        .map(|i| {
            send(
                store,
                a,
                Recipients::named(vec![b.to_string()]),
                &format!("m{i}"),
            )
        })
        .collect()
}

/// Case: with more unread mail than `http::MAX_REPLAY`, the route replays
/// the oldest `MAX_REPLAY` messages, then sends one event without an id whose
/// data is `{"backlog":N}` for the rest, and then streams new mail as usual.
/// Fixture: 25 unread messages to `b`, then one more after the backlog event.
#[tokio::test]
async fn events_route_should_cap_the_replay_and_report_the_backlog() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let ids = send_many(&store, &a, &b, 25);
    let mut reader = open_events(
        format!("http://{addr}/channels/repo/agents/{b}/events"),
        None,
    )
    .await;

    let mut replayed = Vec::new();
    for _ in 0..http::MAX_REPLAY {
        let frame = reader.next(Duration::from_secs(5)).await.unwrap();
        replayed.push(frame.data["id"].as_i64().unwrap());
    }
    let backlog = reader.next(Duration::from_secs(5)).await.unwrap();
    let new = send(&store, &a, Recipients::named(vec![b.clone()]), "new");
    let live = reader.next(Duration::from_secs(5)).await.unwrap();

    assert_eq!(replayed, ids[..http::MAX_REPLAY]);
    assert_eq!(backlog.id, None);
    assert_eq!(backlog.data.to_string(), r#"{"backlog":5}"#);
    assert_eq!(live.data["id"].as_i64(), Some(new));
    assert!(reader.next(QUIET).await.is_none(), "an extra event arrived");
}

/// Case: while an agent's events stream is open the store counts it as
/// watching and publishes `WatchOpened`; when the client disconnects it
/// stops counting and `WatchClosed` follows. Fixture: `two_agents`, a
/// subscriber, and a stream for `b` opened and then dropped.
#[tokio::test]
async fn events_route_should_count_the_agent_as_watching_until_it_disconnects() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (_, b) = two_agents(&store);
    let mut events = store.subscribe();
    let reader = open_events(
        format!("http://{addr}/channels/repo/agents/{b}/events"),
        None,
    )
    .await;
    assert_eq!(store.watching("repo"), std::slice::from_ref(&b));

    drop(reader);

    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Event::WatchClosed { agent, .. }) = events.recv().await {
                return agent;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(closed, b);
    assert!(store.watching("repo").is_empty());
}

/// Case: the events route marks nothing read, only `watch`'s confirmation
/// does; a body over 400 characters is cut on a character boundary and the
/// line says `truncated`. Fixture: a short message and a `long_body` message
/// to `b`, replayed when its stream opens.
#[tokio::test]
async fn events_route_should_truncate_long_bodies_and_mark_nothing_read() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let short = send(&store, &a, Recipients::named(vec![b.clone()]), "short");
    let long = send(&store, &a, Recipients::named(vec![b.clone()]), &long_body());

    let mut reader = open_events(
        format!("http://{addr}/channels/repo/agents/{b}/events"),
        None,
    )
    .await;
    let first = reader.next(Duration::from_secs(5)).await.unwrap();
    let second = reader.next(Duration::from_secs(5)).await.unwrap();

    assert_eq!(first.data["id"].as_i64(), Some(short));
    assert_eq!(first.data["body"], "short");
    assert_eq!(first.data["truncated"], false);
    assert_eq!(second.data["id"].as_i64(), Some(long));
    assert_eq!(second.data["body"], "\u{e9}".repeat(400));
    assert_eq!(second.data["truncated"], true);
    assert_eq!(unread_ids(&store, &b), vec![short, long]);
}

/// The ids of `agent`'s unread mail in `repo`, oldest first.
fn unread_ids(store: &Store, agent: &str) -> Vec<i64> {
    store
        .unread_messages("repo", agent, None, 50)
        .unwrap()
        .iter()
        .map(|m| m.summary.id)
        .collect()
}

/// Polls until `agent`'s unread ids in `repo` equal `expected`, for up to 5
/// seconds, and returns the last list seen.
async fn wait_for_unread(store: &Store, agent: &str, expected: &[i64]) -> Vec<i64> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let unread = unread_ids(store, agent);
        if unread == expected || Instant::now() > deadline {
            return unread;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Posts `body` to the delivered route at `url` with `host` as the `Host`
/// header, and returns the status and the parsed JSON reply (null when the
/// reply is not JSON).
async fn post_delivered(url: &str, host: &str, body: Value) -> (reqwest::StatusCode, Value) {
    let resp = Client::new()
        .post(url)
        .header("host", host)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// Case: the delivered route marks read only the ids the agent received whose
/// body fits the watch line, and answers with the count. A truncated message,
/// one the agent sent and another agent's message stay unread. It answers 404
/// for an unknown agent, 403 for a foreign `Host` and 400 for a bad channel
/// name. Fixture: agents `a`, `b` and `c`; to `b` a short and a `long_body`
/// message, from `b` one to `a`, and one to `c`.
#[tokio::test]
async fn delivered_route_should_mark_only_received_messages_that_fit_the_line() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let c = store.register_agent("repo", "c", None, None).unwrap().name;
    let short = send(&store, &a, Recipients::named(vec![b.clone()]), "short");
    let long = send(&store, &a, Recipients::named(vec![b.clone()]), &long_body());
    let from_b = send(&store, &b, Recipients::named(vec![a.clone()]), "mine");
    let for_c = send(&store, &a, Recipients::named(vec![c.clone()]), "theirs");
    let base = format!("http://{addr}/channels/repo/agents");
    let ids = json!({"ids": [short, long, from_b, for_c]});

    let (status, reply) =
        post_delivered(&format!("{base}/{b}/delivered"), "127.0.0.1", ids.clone()).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(reply, json!({"marked": 1}));
    assert_eq!(unread_ids(&store, &b), vec![long]);
    assert_eq!(unread_ids(&store, &a), vec![from_b]);
    assert_eq!(unread_ids(&store, &c), vec![for_c]);

    let (status, _) = post_delivered(
        &format!("{base}/ghost--x/delivered"),
        "127.0.0.1",
        ids.clone(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
    let (status, _) = post_delivered(
        &format!("{base}/{c}/delivered"),
        "evil.example",
        ids.clone(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    assert_eq!(unread_ids(&store, &c), vec![for_c]);
    let (status, _) = post_delivered(
        &format!("http://{addr}/channels/bad%20name/agents/{c}/delivered"),
        "127.0.0.1",
        ids,
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
}

/// Case: the line is one compact JSON object with exactly the documented
/// fields in order, and `to` lists agent names, `["all"]` for a broadcast and
/// `human` when the developer is a recipient. Fixture: a direct message to
/// `b`, a broadcast, and a reply to `b` and the human with `reply_expected`
/// off, all replayed on `b`'s stream.
#[tokio::test]
async fn events_line_should_carry_recipients_body_and_reply_flag() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let direct = send(&store, &a, Recipients::named(vec![b.clone()]), "direct");
    let broadcast = send(&store, &a, Recipients::all(), "everyone");
    let reply = store
        .send_message(
            "repo",
            &NewMessage {
                in_reply_to: Some(direct),
                reply_expected: false,
                importance: Importance::Urgent,
                ..NewMessage::new(
                    Sender::Agent(a.clone()),
                    Recipients::from_names([b.as_str(), "human"]),
                    "fyi",
                    "no answer needed",
                )
            },
        )
        .unwrap()
        .id;

    let mut reader = open_events(
        format!("http://{addr}/channels/repo/agents/{b}/events"),
        None,
    )
    .await;
    let mut got = Vec::new();
    for _ in 0..3 {
        got.push(
            reader
                .next(Duration::from_secs(5))
                .await
                .unwrap()
                .data
                .to_string(),
        );
    }

    assert_eq!(
        got,
        vec![
            json!({"id": direct, "from": a, "to": [b], "subject": "direct",
                   "importance": "normal", "in_reply_to": null, "reply_expected": true,
                   "body": "direct", "truncated": false})
            .to_string(),
            json!({"id": broadcast, "from": a, "to": ["all"], "subject": "everyone",
                   "importance": "normal", "in_reply_to": null, "reply_expected": true,
                   "body": "everyone", "truncated": false})
            .to_string(),
            json!({"id": reply, "from": a, "to": [b, "human"], "subject": "fyi",
                   "importance": "urgent", "in_reply_to": direct, "reply_expected": false,
                   "body": "no answer needed", "truncated": false})
            .to_string(),
        ]
    );
}

/// Case: `Last-Event-ID` and `?after=` both make the replay start after the
/// given id, and a `Last-Event-ID` that is not a message id is a 400.
/// Fixture: three truncated, so still unread, messages to `b`.
#[tokio::test]
async fn events_route_should_resume_after_the_last_event_id() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let ids: Vec<i64> = (0..3)
        .map(|_| send(&store, &a, Recipients::named(vec![b.clone()]), &long_body()))
        .collect();
    let url = format!("http://{addr}/channels/repo/agents/{b}/events");

    let mut by_header = open_events(url.clone(), Some(ids[0])).await;
    let frame = by_header.next(Duration::from_secs(5)).await.unwrap();
    assert_eq!(frame.data["id"].as_i64(), Some(ids[1]));

    let mut by_query = open_events(format!("{url}?after={}", ids[1]), None).await;
    let frame = by_query.next(Duration::from_secs(5)).await.unwrap();
    assert_eq!(frame.data["id"].as_i64(), Some(ids[2]));

    let bad = Client::new()
        .get(&url)
        .header("last-event-id", "nope")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);
}

/// A `Write` sink that forwards every write to a channel, so a test can wait
/// for output while `stream_lines` is still running.
struct ChannelWriter(tokio::sync::mpsc::UnboundedSender<String>);

impl std::io::Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.send(String::from_utf8_lossy(buf).to_string());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The final stdout line `watch` writes for a failure, as `ChannelWriter` sees it.
fn error_line(message: &str) -> String {
    format!("{}\n", json!({ "error": message }))
}

/// Short `watch` timings so reconnect tests run in well under a second per
/// retry: 50 ms between attempts, a 1 s connect timeout, 2 s of silence
/// counted as a drop, 1 s open before a stream counts as working, and
/// `give_up_after` as given.
fn short_timings(give_up_after: Duration) -> Timings {
    Timings {
        connect_timeout: Duration::from_secs(1),
        idle_timeout: Duration::from_secs(2),
        retry_delays: vec![Duration::from_millis(50)],
        healthy_after: Duration::from_secs(1),
        give_up_after,
        exit_after: None,
    }
}

/// Runs `stream_lines` for the agent URL `url` in a task with `timings` and returns the
/// channel its output lines arrive on and the task. The error is flattened to
/// a string because it is not `Send`.
fn spawn_watch(
    url: String,
    timings: Timings,
) -> (
    tokio::sync::mpsc::UnboundedReceiver<String>,
    tokio::task::JoinHandle<Result<(), String>>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let task = tokio::spawn(async move {
        stream_lines(&url, &timings, &mut ChannelWriter(tx))
            .await
            .map_err(|e| e.to_string())
    });
    (rx, task)
}

/// The next line `watch` printed, parsed as JSON; panics after 5 s.
async fn next_line(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a line within 5s")
        .expect("the watch is still running");
    serde_json::from_str(line.trim()).unwrap()
}

/// Case: `watch` prints the unread mail first, then a message sent after it
/// connected, one line each. Fixture: an old message to `b` before the watch
/// starts and an urgent one after its first line.
#[tokio::test]
async fn watch_prints_unread_mail_then_new_mail() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let old = send(&store, &a, Recipients::named(vec![b.clone()]), "old");

    let url = format!("http://{addr}/channels/repo/agents/{b}");
    let (mut rx, watcher) = spawn_watch(url, Timings::default());
    assert_eq!(next_line(&mut rx).await["id"].as_i64(), Some(old));

    let new = store
        .send_message(
            "repo",
            &NewMessage {
                importance: Importance::Urgent,
                ..NewMessage::new(Sender::Agent(a), Recipients::named(vec![b]), "new", "")
            },
        )
        .unwrap()
        .id;
    let line = next_line(&mut rx).await;
    assert_eq!(line["id"].as_i64(), Some(new));
    assert_eq!(line["importance"], "urgent");
    watcher.abort();
}

/// Case: with `exit_after` set, `watch` prints the unread mail, confirms it,
/// and returns `Ok` once the deadline passes, with no error line, so the
/// message is read and the agent no longer counts as watching. Fixture: one
/// message to `b` and a one-second deadline.
#[tokio::test]
async fn watch_should_exit_at_its_deadline_after_confirming_what_it_printed() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let id = send(&store, &a, Recipients::named(vec![b.clone()]), "hello");
    let timings = Timings {
        exit_after: Some(Duration::from_secs(1)),
        ..Timings::default()
    };
    let started = Instant::now();

    let (mut rx, watcher) = spawn_watch(format!("http://{addr}/channels/repo/agents/{b}"), timings);
    assert_eq!(next_line(&mut rx).await["id"].as_i64(), Some(id));
    let ended = tokio::time::timeout(Duration::from_secs(5), watcher)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(ended, Ok(()));
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(rx.try_recv().is_err(), "an extra line was printed");
    assert!(unread_ids(&store, &b).is_empty());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !store.watching("repo").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

/// Case: the deadline also ends a watch that is retrying an unreachable
/// server, with `Ok` and no error line, well before `give_up_after`.
/// Fixture: a port nothing listens on, a 60 s give-up and a 500 ms deadline.
#[tokio::test]
async fn watch_should_exit_at_its_deadline_while_the_server_is_down() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let timings = Timings {
        exit_after: Some(Duration::from_millis(500)),
        ..short_timings(Duration::from_secs(60))
    };

    let (mut rx, watcher) = spawn_watch(format!("http://{addr}/channels/repo/agents/a"), timings);
    let ended = tokio::time::timeout(Duration::from_secs(5), watcher)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(ended, Ok(()));
    assert!(rx.try_recv().is_err(), "a line was printed");
}

/// Case: `watch` prints the backlog line as the server sent it and does not
/// confirm it, so the messages it stands for stay unread, while the replayed
/// ones are confirmed and new mail still arrives. Fixture: 25 unread
/// messages to `b`, then one more after the backlog line.
#[tokio::test]
async fn watch_should_print_the_backlog_line_and_leave_the_backlog_unread() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let ids = send_many(&store, &a, &b, 25);

    let url = format!("http://{addr}/channels/repo/agents/{b}");
    let (mut rx, watcher) = spawn_watch(url, Timings::default());
    for id in &ids[..http::MAX_REPLAY] {
        assert_eq!(next_line(&mut rx).await["id"].as_i64(), Some(*id));
    }
    let backlog = next_line(&mut rx).await;
    let unread = wait_for_unread(&store, &b, &ids[http::MAX_REPLAY..]).await;
    let new = send(&store, &a, Recipients::named(vec![b.clone()]), "new");
    let live = next_line(&mut rx).await;
    watcher.abort();

    assert_eq!(backlog, json!({"backlog": 5}));
    assert_eq!(unread, ids[http::MAX_REPLAY..]);
    assert_eq!(live["id"].as_i64(), Some(new));
}

/// Case: read state means "printed by a watch". A message a stream sent but
/// nobody confirmed stays unread and a fresh watch prints it again; once that
/// watch has printed and confirmed it, it is read and a later stream does not
/// replay it. Fixture: one message to `b`, first read off a raw events stream
/// that never confirms, then through `watch`.
#[tokio::test]
async fn watch_should_print_again_mail_that_was_never_confirmed() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();
    let (a, b) = two_agents(&store);
    let id = send(&store, &a, Recipients::named(vec![b.clone()]), "hello");
    let agent_url = format!("http://{addr}/channels/repo/agents/{b}");

    let mut unconfirmed = open_events(format!("{agent_url}/events"), None).await;
    assert_eq!(
        unconfirmed.next(Duration::from_secs(5)).await.unwrap().data["id"].as_i64(),
        Some(id)
    );
    drop(unconfirmed);
    assert_eq!(unread_ids(&store, &b), vec![id]);

    let (mut rx, watcher) = spawn_watch(agent_url.clone(), Timings::default());
    assert_eq!(next_line(&mut rx).await["id"].as_i64(), Some(id));
    assert_eq!(wait_for_unread(&store, &b, &[]).await, Vec::<i64>::new());
    watcher.abort();

    let mut later = open_events(format!("{agent_url}/events"), None).await;
    assert!(
        later.next(QUIET).await.is_none(),
        "a confirmed message was replayed"
    );
}

/// A server on its own thread and runtime, so a test can stop it the way a
/// process exit would: dropping the runtime closes the listener and every open
/// connection, which aborting `http::serve`'s task does not.
struct ThreadServer {
    /// The bound address.
    addr: std::net::SocketAddr,
    /// Tells the server thread to return, which drops its runtime.
    stop: tokio::sync::oneshot::Sender<()>,
    /// The server thread.
    thread: std::thread::JoinHandle<()>,
}

impl ThreadServer {
    /// Starts `http::serve` for `store` on `port` (0 for any free port).
    /// Binding is retried for up to 2 seconds, since a port just freed by
    /// `stop` can take a moment to become available again.
    fn start(store: Arc<Store>, port: u16) -> ThreadServer {
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let mut tries = 0;
                let (addr, _server) = loop {
                    match http::serve(store.clone(), port).await {
                        Ok(bound) => break bound,
                        Err(e) if tries < 40 => {
                            tries += 1;
                            eprintln!("bind 127.0.0.1:{port} failed ({e}); retrying");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        Err(e) => panic!("cannot bind 127.0.0.1:{port}: {e}"),
                    }
                };
                addr_tx.send(addr).unwrap();
                let _ = stop_rx.await;
            });
        });
        let addr = addr_rx.recv().unwrap();
        ThreadServer { addr, stop, thread }
    }

    /// Stops the server and waits until its connections are closed.
    fn stop(self) {
        let _ = self.stop.send(());
        self.thread.join().unwrap();
    }
}

/// Case: `watch` survives a server restart on the same port. It reconnects
/// from the highest id it printed, so mail sent while the server was down
/// arrives, and a truncated message that is still unread is not printed
/// again. Fixture: a `ThreadServer`; one message replayed, a truncated one
/// live, one sent while the server is down, one after it is back.
#[tokio::test]
async fn watch_should_reconnect_after_a_server_restart_without_losing_or_repeating_mail() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (a, b) = two_agents(&store);
    let to_b = || Recipients::named(vec![b.clone()]);
    let server = ThreadServer::start(store.clone(), 0);
    let addr = server.addr;
    let first = send(&store, &a, to_b(), "first");

    let url = format!("http://{addr}/channels/repo/agents/{b}");
    let (mut rx, watcher) = spawn_watch(url, short_timings(Duration::from_secs(10)));
    assert_eq!(next_line(&mut rx).await["id"].as_i64(), Some(first));
    let truncated = send(&store, &a, to_b(), &long_body());
    assert_eq!(next_line(&mut rx).await["id"].as_i64(), Some(truncated));

    server.stop();
    let while_down = send(&store, &a, to_b(), "while down");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let server = ThreadServer::start(store.clone(), addr.port());

    assert_eq!(next_line(&mut rx).await["id"].as_i64(), Some(while_down));
    let after = send(&store, &a, to_b(), "after");
    assert_eq!(next_line(&mut rx).await["id"].as_i64(), Some(after));
    let extra = tokio::time::timeout(QUIET, rx.recv()).await;
    assert!(extra.is_err(), "unexpected line: {extra:?}");
    watcher.abort();
    server.stop();
}

/// Case: when the server stays unreachable for `give_up_after`, `watch` stops
/// retrying and ends with a "cannot reach" error that names the URL once,
/// also written as the final stdout line. Fixture: a server started on an
/// ephemeral port and aborted, so the port is free, and a 300 ms limit.
#[tokio::test]
async fn watch_should_give_up_when_the_server_stays_down() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, server) = http::serve(store, 0).await.unwrap();
    server.abort();
    let _ = server.await;
    let url = format!("http://{addr}/channels/repo/agents/a");
    let events_url = format!("{url}/events");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let give_up = Duration::from_millis(300);
    let started = Instant::now();

    let err = stream_lines(&url, &short_timings(give_up), &mut ChannelWriter(tx))
        .await
        .unwrap_err();

    assert!(started.elapsed() >= give_up, "{:?}", started.elapsed());
    assert!(err.to_string().contains("cannot reach"), "{err}");
    assert_eq!(err.to_string().matches(&events_url).count(), 1, "{err}");
    assert_eq!(rx.recv().await, Some(error_line(&err.to_string())));
}

/// Case: a 404 from the events route ends the watch at once with a "not
/// registered" error, also written as the final stdout line. Fixture: the
/// real server and an agent name nobody registered.
#[tokio::test]
async fn watch_reports_an_agent_that_is_not_registered() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();
    let url = format!("http://{addr}/channels/repo/agents/ghost");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    let err = stream_lines(&url, &Timings::default(), &mut ChannelWriter(tx))
        .await
        .unwrap_err();

    assert!(err.to_string().contains("not registered"), "{err}");
    assert_eq!(rx.recv().await, Some(error_line(&err.to_string())));
}

/// One canned answer of `FakeServer` to a GET.
struct FakeReply {
    /// The raw HTTP response written to the socket.
    response: Cow<'static, str>,
    /// Whether the socket stays open after the response, for a stream that
    /// goes quiet; otherwise it is closed at once.
    keep_open: bool,
    /// When set, the socket stays open and an SSE keep-alive comment is
    /// written to it at this interval.
    keep_alive_every: Option<Duration>,
}

/// What `FakeServer` received: the text of each request, GETs and POSTs
/// apart, in arrival order.
struct FakeRequests {
    /// The GET requests (stream connections).
    gets: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// The POST requests (delivery confirmations), body included, each with
    /// whether it was answered 200 (`true`) or 500.
    posts: tokio::sync::mpsc::UnboundedReceiver<(String, bool)>,
}

/// Reads one HTTP request from `socket`: the head, then as many body bytes as
/// `content-length` names.
async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut request = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let n = socket.read(&mut chunk).await.unwrap();
        request.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&request).to_string();
        let Some(head_end) = text.find("\r\n\r\n") else {
            if n == 0 {
                return text;
            }
            continue;
        };
        let length = text[..head_end]
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        if request.len() >= head_end + 4 + length || n == 0 {
            return text;
        }
    }
}

/// A bare TCP listener that plays a misbehaving server. Each GET gets the next
/// of `replies`, the last one repeating. Each POST gets `{"marked":0}` while
/// `confirm_ok` is true and a 500 while it is false, then a closed
/// connection. Sockets kept open stay open until the test ends.
async fn fake_server(
    replies: Vec<FakeReply>,
    confirm_ok: Arc<AtomicBool>,
) -> (std::net::SocketAddr, FakeRequests) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (get_tx, gets) = tokio::sync::mpsc::unbounded_channel();
    let (post_tx, posts) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut open = Vec::new();
        let mut next = 0;
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            if request.starts_with("POST") {
                let ok = confirm_ok.load(Ordering::SeqCst);
                let _ = post_tx.send((request, ok));
                let reply: &[u8] = if ok {
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                      content-length: 12\r\nconnection: close\r\n\r\n{\"marked\":0}"
                } else {
                    b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\
                      connection: close\r\n\r\n"
                };
                let _ = socket.write_all(reply).await;
                continue;
            }
            let _ = get_tx.send(request);
            let reply = &replies[next.min(replies.len() - 1)];
            next += 1;
            let _ = socket.write_all(reply.response.as_bytes()).await;
            if let Some(every) = reply.keep_alive_every {
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(every).await;
                        if socket.write_all(b": keep-alive\n\n").await.is_err() {
                            return;
                        }
                    }
                });
            } else if reply.keep_open {
                open.push(socket);
            }
        }
    });
    (addr, FakeRequests { gets, posts })
}

/// A flag for `fake_server` that answers every confirmation with 200.
fn confirm_ok() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(true))
}

/// The ids in the JSON body of a confirmation request.
fn posted_ids(request: &str) -> Vec<i64> {
    let body = &request[request.find("\r\n\r\n").unwrap() + 4..];
    serde_json::from_str::<Value>(body).unwrap()["ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_i64().unwrap())
        .collect()
}

/// The response head of a 200 SSE stream that stays open.
const SSE_HEAD: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";

/// Case: a confirmation that failed is sent again on the next chunk even when
/// that chunk is only a keep-alive, without a reconnect. Fixture: a
/// `fake_server` stream with one event `id: 5` and a keep-alive every 100 ms,
/// whose confirmations fail until the first one has been seen.
#[tokio::test]
async fn watch_should_retry_a_failed_confirmation_on_a_keep_alive() {
    let ok = Arc::new(AtomicBool::new(false));
    let (addr, mut requests) = fake_server(
        vec![FakeReply {
            response: Cow::Owned(format!("{SSE_HEAD}id: 5\ndata: {{\"id\":5}}\n\n")),
            keep_open: true,
            keep_alive_every: Some(Duration::from_millis(100)),
        }],
        ok.clone(),
    )
    .await;
    let (mut rx, watcher) = spawn_watch(
        format!("http://{addr}/channels/repo/agents/a"),
        short_timings(Duration::from_secs(10)),
    );

    assert_eq!(next_line(&mut rx).await, json!({"id": 5}));
    let (first, first_ok) = requests.posts.recv().await.unwrap();
    assert!(!first_ok);
    assert_eq!(posted_ids(&first), vec![5]);
    ok.store(true, Ordering::SeqCst);
    let (retry, retry_ok) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let post = requests.posts.recv().await.unwrap();
            if post.1 {
                return post;
            }
        }
    })
    .await
    .expect("a retried confirmation within 5s");
    assert!(retry_ok);
    assert_eq!(posted_ids(&retry), vec![5]);
    requests.gets.recv().await.unwrap();
    assert!(requests.gets.try_recv().is_err(), "the watch reconnected");
    watcher.abort();
}

/// Case: a backlog of unconfirmed ids larger than the delivered route accepts
/// in one request goes out in batches of at most `MAX_DELIVERED_IDS`, so the
/// confirmations succeed once the server is back. Fixture: a `fake_server`
/// stream with 1200 events and a keep-alive every 100 ms, whose
/// confirmations fail until all 1200 lines are printed.
#[tokio::test]
async fn watch_should_confirm_a_large_backlog_in_batches() {
    let ok = Arc::new(AtomicBool::new(false));
    let events: String = (1..=1200)
        .map(|id| format!("id: {id}\ndata: {{\"id\":{id}}}\n\n"))
        .collect();
    let (addr, mut requests) = fake_server(
        vec![FakeReply {
            response: Cow::Owned(format!("{SSE_HEAD}{events}")),
            keep_open: true,
            keep_alive_every: Some(Duration::from_millis(100)),
        }],
        ok.clone(),
    )
    .await;
    let (mut rx, watcher) = spawn_watch(
        format!("http://{addr}/channels/repo/agents/a"),
        short_timings(Duration::from_secs(10)),
    );
    for id in 1..=1200 {
        assert_eq!(next_line(&mut rx).await["id"].as_i64(), Some(id));
    }

    ok.store(true, Ordering::SeqCst);
    let mut confirmed = std::collections::BTreeSet::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while confirmed.len() < 1200 && Instant::now() < deadline {
        let Ok(Some((request, accepted))) =
            tokio::time::timeout_at(deadline, requests.posts.recv()).await
        else {
            break;
        };
        let ids = posted_ids(&request);
        assert!(
            ids.len() <= MAX_DELIVERED_IDS,
            "{} ids in one request",
            ids.len()
        );
        if accepted {
            confirmed.extend(ids);
        }
    }
    assert_eq!(confirmed, (1..=1200).collect());
    // Requests still queued from before the flag flipped are checked too.
    while let Ok((request, _)) = requests.posts.try_recv() {
        assert!(posted_ids(&request).len() <= MAX_DELIVERED_IDS);
    }
    watcher.abort();
}

/// A 200 SSE response with no body that closes at once: a server that
/// accepts the stream and then drops it.
const EMPTY_STREAM: FakeReply = FakeReply {
    response: Cow::Borrowed(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
               content-length: 0\r\nconnection: close\r\n\r\n",
    ),
    keep_open: false,
    keep_alive_every: None,
};

/// Case: a stream that sends nothing, not even a keep-alive, for
/// `idle_timeout` counts as dropped: `watch` reconnects and sends the highest
/// id it printed as `Last-Event-ID`. It also confirms the printed id. Fixture:
/// a `fake_server` whose first stream sends one event with `id: 5` and goes
/// quiet, and whose second answer is 404 so the watch ends.
#[tokio::test]
async fn watch_should_reconnect_with_last_event_id_when_the_stream_goes_quiet() {
    let (addr, mut requests) = fake_server(
        vec![
            FakeReply {
                response: Cow::Borrowed(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
                       id: 5\ndata: {\"id\":5}\n\n",
                ),
                keep_open: true,
                keep_alive_every: None,
            },
            FakeReply {
                response: Cow::Borrowed(
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                ),
                keep_open: false,
                keep_alive_every: None,
            },
        ],
        confirm_ok(),
    )
    .await;
    let timings = Timings {
        idle_timeout: Duration::from_millis(300),
        ..short_timings(Duration::from_secs(10))
    };
    let (mut rx, watcher) = spawn_watch(format!("http://{addr}/channels/repo/agents/a"), timings);

    assert_eq!(next_line(&mut rx).await, json!({"id": 5}));
    let last = next_line(&mut rx).await;
    assert!(
        last["error"].as_str().unwrap().contains("not registered"),
        "{last}"
    );
    assert!(watcher.await.unwrap().is_err());
    requests.gets.recv().await.unwrap();
    let second = requests.gets.recv().await.unwrap().to_ascii_lowercase();
    assert!(second.contains("last-event-id: 5\r\n"), "{second}");
    let (confirm, _) = requests.posts.recv().await.unwrap();
    assert!(
        confirm.starts_with("POST /channels/repo/agents/a/delivered "),
        "{confirm}"
    );
    assert!(confirm.ends_with("{\"ids\":[5]}"), "{confirm}");
}

/// Case: a server that closes the stream after an event is reconnected to,
/// not treated as the end. When every later stream closes at once with
/// nothing on it, the backoff and give-up clock are not reset, so the watch
/// gives up. Fixture: a `fake_server` that sends one event with
/// `connection: close`, then `EMPTY_STREAM` forever, and a 300 ms limit.
#[tokio::test]
async fn watch_should_reconnect_when_the_server_closes_the_stream() {
    let (addr, _requests) = fake_server(
        vec![
            FakeReply {
                response: Cow::Borrowed(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                       connection: close\r\n\r\ndata: {\"id\":1}\n\n",
                ),
                keep_open: false,
                keep_alive_every: None,
            },
            EMPTY_STREAM,
        ],
        confirm_ok(),
    )
    .await;
    let (mut rx, watcher) = spawn_watch(
        format!("http://{addr}/channels/repo/agents/a"),
        short_timings(Duration::from_millis(300)),
    );

    assert_eq!(next_line(&mut rx).await, json!({"id": 1}));
    let last = next_line(&mut rx).await;
    let error = last["error"].as_str().unwrap();
    assert!(error.contains("closed the event stream"), "{last}");
    assert!(error.contains("retried for"), "{last}");
    assert!(watcher.await.unwrap().is_err());
}

/// Case: a server that answers 200 and closes every stream at once, without
/// an event, does not keep the watch retrying forever: such a stream does not
/// count as a working connection, so the watch gives up on schedule.
/// Fixture: a `fake_server` that always answers `EMPTY_STREAM`, and a 300 ms
/// limit.
#[tokio::test]
async fn watch_should_give_up_when_every_stream_closes_at_once() {
    let (addr, _requests) = fake_server(vec![EMPTY_STREAM], confirm_ok()).await;
    let (mut rx, watcher) = spawn_watch(
        format!("http://{addr}/channels/repo/agents/a"),
        short_timings(Duration::from_millis(300)),
    );

    let last = next_line(&mut rx).await;
    assert!(
        last["error"]
            .as_str()
            .unwrap()
            .contains("closed the event stream"),
        "{last}"
    );
    assert!(watcher.await.unwrap().is_err());
}

/// Case: a connection that drops mid-chunk is reconnected to after the
/// complete event before it was printed. Fixture: a `fake_server` that sends
/// one chunked event, then a chunk that promises 100 bytes and delivers three
/// before closing, then `EMPTY_STREAM` forever, and a 300 ms limit.
#[tokio::test]
async fn watch_should_reconnect_when_the_connection_drops_mid_chunk() {
    let (addr, mut requests) = fake_server(
        vec![
            FakeReply {
                response: Cow::Borrowed(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                       transfer-encoding: chunked\r\n\r\n10\r\ndata: {\"id\":1}\n\n\r\n64\r\nabc",
                ),
                keep_open: false,
                keep_alive_every: None,
            },
            EMPTY_STREAM,
        ],
        confirm_ok(),
    )
    .await;
    let (mut rx, watcher) = spawn_watch(
        format!("http://{addr}/channels/repo/agents/a"),
        short_timings(Duration::from_millis(300)),
    );

    assert_eq!(next_line(&mut rx).await, json!({"id": 1}));
    assert!(next_line(&mut rx).await["error"].is_string());
    assert!(watcher.await.unwrap().is_err());
    requests.gets.recv().await.unwrap();
    assert!(requests.gets.recv().await.is_some(), "no reconnect");
}

/// Case: the MCP route answers 400 for a channel name outside the pattern, and
/// creates no channel. Fixture: an `initialize` POST to `/channels/bad%20name/mcp`.
#[tokio::test]
async fn mcp_route_rejects_an_invalid_channel_name() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store.clone(), 0).await.unwrap();

    let response = Client::new()
        .post(format!("http://{addr}/channels/bad%20name/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"}
                }
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(response.text().await.unwrap().contains("channel name"));
    assert!(store.list_channels().unwrap().is_empty());
}

/// Case: the events route answers 400 for a channel name outside the pattern.
/// Fixture: a GET to `/channels/bad%20name/agents/a/events`.
#[tokio::test]
async fn events_route_rejects_an_invalid_channel_name() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();

    let response = Client::new()
        .get(format!("http://{addr}/channels/bad%20name/agents/a/events"))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
}

/// Case: `/healthz` answers with the server's name, its version and the path
/// of the database it serves, which is what `serve` probes when its port is
/// taken. Fixture: a store on `mailroom.db` in a temporary directory.
#[tokio::test]
async fn healthz_should_report_the_name_version_and_database_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mailroom.db");
    let store = Arc::new(Store::open(&path).unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();

    let response = Client::new()
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(
        body,
        json!({
            "name": "agent-mailroom",
            "version": env!("CARGO_PKG_VERSION"),
            "database": path.to_str().unwrap(),
        })
    );
}

/// Case: `/healthz` answers 403 to a `Host` that is not loopback, like every
/// other route. Fixture: a GET with `Host: evil.example`.
#[tokio::test]
async fn healthz_should_reject_a_foreign_host_header() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();

    let response = Client::new()
        .get(format!("http://{addr}/healthz"))
        .header("host", "evil.example")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
}

/// The size of a request body one byte over the MCP route's limit.
const OVER_LIMIT: usize = http::MAX_REQUEST_BYTES + 1;

/// The request line and headers of a POST to the MCP route of `repo`, with
/// `framing` (a `Content-Length` or `Transfer-Encoding` header) last and the
/// blank line that ends the head.
fn mcp_post_head(framing: &str) -> String {
    format!(
        "POST /channels/repo/mcp HTTP/1.1\r\nhost: 127.0.0.1\r\n\
         accept: application/json, text/event-stream\r\n\
         content-type: application/json\r\n{framing}\r\n\r\n"
    )
}

/// Writes `request` to `addr` over a raw TCP socket and returns the status
/// code of the response. A raw socket is used because the request may stop
/// partway through its body: an HTTP client that is still sending when the
/// server answers early and closes can see a connection reset instead of the
/// answer. Panics if no status line arrives within 2 seconds.
async fn raw_status(addr: std::net::SocketAddr, request: &[u8]) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    socket.write_all(request).await.unwrap();
    let mut response = Vec::new();
    let mut buffer = [0; 1024];
    while !response.windows(2).any(|w| w == b"\r\n") {
        let read = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buffer))
            .await
            .expect("a response within 2s")
            .unwrap();
        assert!(read > 0, "the connection closed without a response");
        response.extend_from_slice(&buffer[..read]);
    }
    let status_line = String::from_utf8_lossy(&response);
    status_line.split(' ').nth(1).unwrap().parse().unwrap()
}

/// Case: the MCP route answers 413 to a declared `Content-Length` over
/// 1 MiB without waiting for the body. Fixture: a raw request whose head
/// promises 1 MiB + 1 bytes and which sends no body at all.
#[tokio::test]
async fn mcp_route_should_reject_a_declared_length_over_one_mib() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();
    let head = mcp_post_head(&format!("content-length: {OVER_LIMIT}"));

    let status = raw_status(addr, head.as_bytes()).await;

    assert_eq!(status, 413);
}

/// Case: the MCP route answers 413 to a chunked body once it passes 1 MiB,
/// since such a body has no length to check up front. Fixture: a raw request
/// with one chunk of 1 MiB + 1 spaces, sent whole but never terminated.
#[tokio::test]
async fn mcp_route_should_reject_a_chunked_body_over_one_mib() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();
    let mut request = mcp_post_head("transfer-encoding: chunked").into_bytes();
    request.extend_from_slice(format!("{OVER_LIMIT:x}\r\n").as_bytes());
    request.resize(request.len() + OVER_LIMIT, b' ');

    let status = raw_status(addr, &request).await;

    assert_eq!(status, 413);
}

/// Case: cancelling the shutdown token ends an open events stream with a
/// clean end of body, not an error, so `watch` sees a closed stream and
/// reconnects; the server task then returns although an MCP session is still
/// open. Fixture: `http::serve_until` with a fresh token, an MCP session in
/// `repo` and an events stream for a registered agent.
#[tokio::test]
async fn shutdown_should_end_events_streams_cleanly_and_stop_the_server() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (_, b) = two_agents(&store);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let (addr, server) = http::serve_until(store, 0, shutdown.clone()).await.unwrap();
    let _session = Mcp::connect(format!("http://{addr}/channels/repo/mcp")).await;
    let response = Client::new()
        .get(format!("http://{addr}/channels/repo/agents/{b}/events"))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    let mut body = response.bytes_stream();

    shutdown.cancel();

    let end = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(chunk) = body.next().await {
            chunk?;
        }
        Ok::<(), reqwest::Error>(())
    })
    .await;
    assert!(matches!(end, Ok(Ok(()))), "{end:?}");
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("the server stops within 2s")
        .unwrap();
}

/// Case: a path no route matches is a plain 404. The MCP route's
/// middleware is attached with `route_layer`, so it does not run on the
/// fallback, where its missing path parameter would turn into a 500.
/// Fixture: GETs to `/nope` and `/channels/repo/other`.
#[tokio::test]
async fn unknown_paths_should_be_not_found() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let (addr, _server) = http::serve(store, 0).await.unwrap();

    for path in ["/nope", "/channels/repo/other"] {
        let response = Client::new()
            .get(format!("http://{addr}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND, "{path}");
    }
}
