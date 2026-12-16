//! Shared test fixtures: an in-process Streamable HTTP MCP server (a Rust
//! port of `packages/mcp/mcp-client/tests/http-fixture.ts`), a stdio MCP
//! server driven through the test binary itself, and the golden-corpus
//! locator convention (SKIP with a reason when the checkout is absent).
#![allow(dead_code)]

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Environment variable pointing at the TS harness `snapshots/` tree.
pub const SNAPSHOTS_ROOT_ENV: &str = "DSH_SNAPSHOTS_ROOT";

/// A test skipped because the recorded-sessions checkout is unavailable.
pub struct Skip {
    pub reason: String,
}

/// Locate the TS snapshot corpus: `DSH_SNAPSHOTS_ROOT`, or a
/// `deepseek-harness` checkout next to the rust-harnes workspace.
pub fn snapshots_root() -> Result<PathBuf, Skip> {
    let root = std::env::var_os(SNAPSHOTS_ROOT_ENV)
        .map(PathBuf::from)
        .or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .map(|workspace| workspace.join("deepseek-harness").join("snapshots"))
        });
    match root {
        Some(root) if root.is_dir() => Ok(root),
        Some(root) => Err(Skip {
            reason: format!("{} is not a snapshot corpus", root.display()),
        }),
        None => Err(Skip {
            reason: format!(
                "no snapshot checkout: set {SNAPSHOTS_ROOT_ENV} or place a deepseek-harness \
                 checkout next to the rust-harnes workspace"
            ),
        }),
    }
}

// ---- HTTP fixture ----

/// Options of the HTTP fixture (a subset of the TS `startHttpMcpFixture`).
#[derive(Debug, Clone, Default)]
pub struct FixtureOptions {
    /// Answer requests with `text/event-stream` instead of a JSON document.
    pub sse: bool,
    /// Issue `Mcp-Session-Id` on `initialize` and require it afterwards.
    pub sessions: bool,
    /// Answer every `tools/call` with an `isError` result.
    pub reject_tool_calls: bool,
    /// Delay every response (timeout tests).
    pub delay: Option<Duration>,
    /// Delay only the response to a session DELETE.
    pub close_delay: Option<Duration>,
    /// Return a failure from the session DELETE without removing the session.
    pub close_failure: Option<u16>,
    /// Delay only tool listings.
    pub list_delay: Option<Duration>,
    /// Signal the caller as soon as the fixture receives a tool listing request.
    pub list_started: Option<Arc<tokio::sync::Notify>>,
    /// Names on each scripted page, when the default single ping tool is not needed.
    pub tool_pages: Vec<Vec<&'static str>>,
    /// Schema to advertise with the ping tool's structured result.
    pub output_schema: Option<Value>,
    /// Task policy to advertise on the ping tool.
    pub task_support: Option<&'static str>,
    /// Override the selected protocol version and record the lifecycle traffic.
    pub negotiation: Option<Arc<NegotiationFixture>>,
    /// Advertise a fixture resource catalog.
    pub resources: bool,
    /// Advertise a different schema on replacement connections.
    pub change_tool_on_reconnect: bool,
    /// Simulate a server that accepts the initial handshake and rejects later ones.
    pub reject_reconnects: bool,
    /// Script for standalone notification requests.
    pub notifications: Option<Arc<NotificationFixture>>,
}

#[derive(Debug)]
pub struct NegotiationFixture {
    pub selected: &'static str,
    pub requests: Mutex<Vec<NegotiationRequest>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct NegotiationRequest {
    pub method: String,
    pub header: Option<String>,
    pub offered: Option<String>,
}

#[derive(Debug)]
pub enum NotificationReply {
    Events {
        body: &'static str,
        change_catalog: bool,
        release: Option<Arc<tokio::sync::Notify>>,
    },
    NotFound,
    ExpireSession,
}

#[derive(Debug, PartialEq, Eq)]
pub struct NotificationRequest {
    pub session: Option<String>,
    pub version: Option<String>,
    pub cursor: Option<String>,
}

#[derive(Debug, Default)]
pub struct NotificationFixture {
    replies: Mutex<VecDeque<NotificationReply>>,
    pub requests: Mutex<Vec<NotificationRequest>>,
    pub probes: AtomicUsize,
    changed: AtomicBool,
}

impl NotificationFixture {
    pub fn new(replies: impl IntoIterator<Item = NotificationReply>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
            ..Default::default()
        }
    }

    fn reply(&self, request: NotificationRequest, sessions: &Mutex<HashSet<String>>) -> Answer {
        let reply = match lock(&self.replies).pop_front() {
            Some(NotificationReply::Events {
                body,
                change_catalog,
                release,
            }) => {
                if change_catalog {
                    self.changed.store(true, Ordering::Release);
                }
                Answer::Events(body, release)
            }
            Some(NotificationReply::NotFound) => Answer::HttpError(404, json!({})),
            Some(NotificationReply::ExpireSession) => {
                if let Some(session) = &request.session {
                    lock(sessions).remove(session);
                }
                Answer::HttpError(404, json!({}))
            }
            None => Answer::HttpError(405, json!({})),
        };
        lock(&self.requests).push(request);
        reply
    }
}

/// A running HTTP fixture and the calls it observed.
pub struct HttpFixture {
    /// The MCP endpoint URL (`http://127.0.0.1:<port>/mcp`).
    pub url: String,
    /// `tools/call` tool names the server received.
    pub calls: Arc<Mutex<Vec<String>>>,
    sessions: Arc<Mutex<HashSet<String>>>,
    initialized: Arc<AtomicUsize>,
    join: JoinHandle<()>,
}

impl HttpFixture {
    /// Forget every issued session id (session-expiry tests).
    pub fn expire_sessions(&self) {
        lock(&self.sessions).clear();
    }

    pub fn initialized(&self) -> usize {
        self.initialized.load(Ordering::Acquire)
    }

    pub fn session_count(&self) -> usize {
        lock(&self.sessions).len()
    }

    /// Stop the fixture.
    pub async fn close(self) {
        self.join.abort();
    }
}

/// The ping tool exactly as the golden corpus records it (the TS SDK adds the
/// `$schema` field to the listed input schema).
pub fn ping_tool_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {},
    })
}

/// Start the fixture on a loopback port.
pub async fn start_http_fixture(options: FixtureOptions) -> HttpFixture {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind fixture");
    let port = match listener.local_addr().expect("fixture address") {
        SocketAddr::V4(address) => address.port(),
        SocketAddr::V6(address) => address.port(),
    };
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sessions: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let initialized = Arc::new(AtomicUsize::new(0));
    let join = {
        let calls = Arc::clone(&calls);
        let sessions = Arc::clone(&sessions);
        let initialized = Arc::clone(&initialized);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let calls = Arc::clone(&calls);
                let sessions = Arc::clone(&sessions);
                let initialized = Arc::clone(&initialized);
                let options = options.clone();
                tokio::spawn(async move {
                    let _ =
                        serve_connection(stream, &options, &calls, &sessions, &initialized).await;
                });
            }
        })
    };
    HttpFixture {
        url: format!("http://127.0.0.1:{port}/mcp"),
        calls,
        sessions,
        initialized,
        join,
    }
}

/// One request–response exchange; the connection closes afterwards.
async fn serve_connection(
    mut stream: tokio::net::TcpStream,
    options: &FixtureOptions,
    calls: &Mutex<Vec<String>>,
    sessions: &Mutex<HashSet<String>>,
    initialized: &AtomicUsize,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.split();
    let mut reader = TokioBufReader::new(reader);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await?;
    let mut content_length = 0usize;
    let mut session_id: Option<String> = None;
    let mut protocol_version = None;
    let mut cursor = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            } else if name == "mcp-session-id" {
                session_id = Some(value.to_string());
            } else if name == "mcp-protocol-version" {
                protocol_version = Some(value.to_owned());
            } else if name == "last-event-id" {
                cursor = Some(value.to_owned());
            }
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).await?;
    if let Some(delay) = options.delay {
        tokio::time::sleep(delay).await;
    }
    let request_method = request_line
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string();
    if request_method == "DELETE"
        && let Some(delay) = options.close_delay
    {
        tokio::time::sleep(delay).await;
    }
    let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if let Some(negotiation) = &options.negotiation {
        lock(&negotiation.requests).push(NegotiationRequest {
            method: message["method"]
                .as_str()
                .unwrap_or(&request_method)
                .to_owned(),
            header: protocol_version.clone(),
            offered: message["params"]["protocolVersion"]
                .as_str()
                .map(str::to_owned),
        });
    }
    if message["method"] == "tools/list" {
        if let Some(started) = &options.list_started {
            started.notify_one();
        }
        if let Some(delay) = options.list_delay {
            tokio::time::sleep(delay).await;
        }
    }
    // A `tools/call` argument `sleep_ms` delays just this response.
    if message.get("method").and_then(Value::as_str) == Some("tools/call")
        && let Some(ms) = message
            .get("params")
            .and_then(|params| params.get("arguments"))
            .and_then(|arguments| arguments.get("sleep_ms"))
            .and_then(Value::as_u64)
    {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    if let Some(notifications) = &options.notifications
        && message["method"] == "ping"
    {
        notifications.probes.fetch_add(1, Ordering::Release);
    }
    let response = if request_method == "GET"
        && let Some(notifications) = &options.notifications
    {
        notifications.reply(
            NotificationRequest {
                session: session_id,
                version: protocol_version,
                cursor,
            },
            sessions,
        )
    } else {
        route(
            &request_method,
            &message,
            session_id,
            options,
            calls,
            sessions,
            initialized,
        )
    };
    if matches!(&response, Answer::Rpc(_))
        && message["method"] == "tools/call"
        && message["params"]["arguments"]["drop_response"] == true
    {
        return Ok(());
    }
    if let Answer::Events(_, Some(release)) = &response {
        release.notified().await;
    }
    let (status, headers, body) = respond(response, options.sse);
    let mut head = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("content-length: {}\r\n\r\n", body.len()));
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

/// The routed answer before framing.
enum Answer {
    /// A JSON-RPC response message (200).
    Rpc(Value),
    /// A notification acknowledgement (202, no body).
    Accepted,
    /// An HTTP error with a JSON-RPC error body (session rejection).
    HttpError(u16, Value),
    /// Session id to attach to the 200 response.
    WithSession(String, Value),
    /// A finite SSE response for a standalone GET.
    Events(&'static str, Option<Arc<tokio::sync::Notify>>),
    /// Empty 200 (DELETE).
    Empty,
}

fn route(
    request_method: &str,
    message: &Value,
    session_id: Option<String>,
    options: &FixtureOptions,
    calls: &Mutex<Vec<String>>,
    sessions: &Mutex<HashSet<String>>,
    initialized: &AtomicUsize,
) -> Answer {
    if request_method == "DELETE" {
        if let Some(status) = options.close_failure {
            return Answer::HttpError(status, json!({"error":"fixture cleanup failed"}));
        }
        if let Some(session_id) = session_id {
            lock(sessions).remove(&session_id);
        }
        return Answer::Empty;
    }
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").cloned();
    // Session enforcement: anything but `initialize` needs a known id.
    if options.sessions && method != Some("initialize") {
        let error = |message_text: &str| json!({"jsonrpc": "2.0", "error": {"code": -32000, "message": message_text}, "id": null});
        match &session_id {
            None => return Answer::HttpError(400, error("Bad Request: Server not initialized")),
            Some(id) if !lock(sessions).contains(id) => {
                return Answer::HttpError(404, error("Session not found"));
            }
            _ => {}
        }
    }
    let Some(method) = method else {
        return Answer::HttpError(400, json!({"error": "not a JSON-RPC message"}));
    };
    let Some(id) = id else {
        // A notification: acknowledge without a body.
        return Answer::Accepted;
    };
    let result = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
    let rpc_error = |code: i64, text: &str| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}});
    match method {
        "initialize" => {
            let generation = initialized.fetch_add(1, Ordering::AcqRel) + 1;
            if options.reject_reconnects && generation > 1 {
                return Answer::HttpError(503, json!({"error":"fixture temporarily unavailable"}));
            }
            let mut capabilities = json!({"tools": {}});
            if options.notifications.is_some() {
                capabilities["tools"]["listChanged"] = json!(true);
            }
            if options.resources {
                capabilities["resources"] = json!({});
            }
            let result = result(json!({
                "protocolVersion": options.negotiation.as_ref().map_or(
                    dsh_mcp::PROTOCOL_VERSION,
                    |negotiation| negotiation.selected,
                ),
                "capabilities": capabilities,
                "serverInfo": {"name": "http-fixture", "version": "1.0.0"},
            }));
            if options.sessions {
                let issued = format!("fixture-session-{generation}");
                lock(sessions).insert(issued.clone());
                Answer::WithSession(issued, result)
            } else {
                Answer::Rpc(result)
            }
        }
        "ping" => Answer::Rpc(result(json!({}))),
        "resources/list" if options.resources => Answer::Rpc(result(json!({
            "resources":[{"name":"fixture","uri":"memo://binary"}],
            "nextCursor":"page-2"
        }))),
        "resources/read" if options.resources => Answer::Rpc(result(json!({
            "contents":[{"uri": message["params"]["uri"], "blob":"c2Vzc2lvbg=="}]
        }))),
        "tools/list" if !options.tool_pages.is_empty() => {
            let index = message["params"]["cursor"]
                .as_str()
                .and_then(|cursor| cursor.parse::<usize>().ok())
                .unwrap_or(0);
            let Some(names) = options.tool_pages.get(index) else {
                return Answer::Rpc(rpc_error(-32602, "invalid listing cursor"));
            };
            let mut page = json!({"tools": names.iter().map(|name| json!({"name":name,"inputSchema":ping_tool_schema()})).collect::<Vec<_>>()});
            if index + 1 < options.tool_pages.len() {
                page["nextCursor"] = json!((index + 1).to_string());
            }
            Answer::Rpc(result(page))
        }
        "tools/list" => {
            let mut tool = json!({
                "name": "ping",
                "description": if options.change_tool_on_reconnect
                    && initialized.load(Ordering::Acquire) > 1
                    || options.notifications.as_ref().is_some_and(|script| script.changed.load(Ordering::Acquire))
                    { "Revised tool." } else { "Replies pong." },
                "inputSchema": ping_tool_schema(),
            });
            if let Some(schema) = &options.output_schema {
                tool["outputSchema"] = schema.clone();
            }
            if let Some(task_support) = options.task_support {
                tool["execution"] = json!({"taskSupport":task_support});
            }
            Answer::Rpc(result(json!({"tools":[tool]})))
        }
        "tools/call" => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            lock(calls).push(name.clone());
            if name != "ping" {
                return Answer::Rpc(rpc_error(-32602, "unknown tool"));
            }
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            if options.reject_tool_calls || arguments.get("fail") == Some(&Value::Bool(true)) {
                return Answer::Rpc(result(json!({
                    "isError": true,
                    "content": [{"type": "text", "text": "MCP fixture rejected the call"}],
                })));
            }
            let mut content = json!({
                "content": [{"type": "text", "text": "pong"}],
            });
            if let Some(structured) = arguments.get("structured") {
                content["structuredContent"] = structured.clone();
            }
            Answer::Rpc(result(content))
        }
        _ => Answer::Rpc(rpc_error(-32601, "method not found")),
    }
}

/// Frame the routed answer as status, headers, and body.
fn respond(answer: Answer, sse: bool) -> (String, Vec<(String, String)>, Vec<u8>) {
    let json_headers = || vec![("content-type".to_string(), "application/json".to_string())];
    let rpc_body = |message: Value| {
        if sse {
            let body = format!("event: message\r\ndata: {message}\r\n\r\n");
            (
                vec![("content-type".to_string(), "text/event-stream".to_string())],
                body.into_bytes(),
            )
        } else {
            (json_headers(), message.to_string().into_bytes())
        }
    };
    match answer {
        Answer::Rpc(message) => {
            let (headers, body) = rpc_body(message);
            ("200 OK".to_string(), headers, body)
        }
        Answer::WithSession(session, message) => {
            let (mut headers, body) = rpc_body(message);
            headers.push(("mcp-session-id".to_string(), session));
            ("200 OK".to_string(), headers, body)
        }
        Answer::Accepted => ("202 Accepted".to_string(), Vec::new(), Vec::new()),
        Answer::Events(body, _) => (
            "200 OK".to_string(),
            vec![("content-type".to_string(), "text/event-stream".to_string())],
            body.as_bytes().to_vec(),
        ),
        Answer::HttpError(status, body) => (
            format!("{status} Error"),
            json_headers(),
            body.to_string().into_bytes(),
        ),
        Answer::Empty => ("200 OK".to_string(), Vec::new(), Vec::new()),
    }
}

// ---- stdio fixture ----

/// Environment variable switching the test binary into the stdio fixture.
pub const STDIO_FIXTURE_ENV: &str = "DSH_MCP_STDIO_FIXTURE";

/// Whether this process runs as the stdio fixture server.
pub fn is_stdio_fixture() -> bool {
    std::env::var_os(STDIO_FIXTURE_ENV).is_some()
}

/// Command spawning the stdio fixture: this test binary re-run as the server.
pub fn stdio_fixture_command() -> (String, Vec<String>) {
    let exe = std::env::current_exe().expect("test binary path");
    (
        exe.to_string_lossy().to_string(),
        vec![
            "stdio_fixture_server".to_string(),
            "--exact".to_string(),
            "--nocapture".to_string(),
        ],
    )
}

/// Blocking newline-delimited JSON-RPC server on stdin/stdout. Runs inside
/// the spawned test binary; never invoked on the harness's own pass.
pub fn stdio_fixture_main() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let dynamic = std::env::var_os("DSH_MCP_DYNAMIC_TOOLS").is_some();
    let stateless = std::env::var(STDIO_FIXTURE_ENV).as_deref() == Ok("stateless");
    let ignore_acknowledgement = std::env::var_os("DSH_MCP_IGNORE_ACKNOWLEDGEMENT").is_some();
    let collide_loader = std::env::var_os("DSH_MCP_COLLIDE_LOADER").is_some();
    let mut revision = String::new();
    let mut subscription = None;
    let mut pending_tool = None;
    let ledger = std::env::var_os("DSH_MCP_RECONNECT_LEDGER").map(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("fixture ledger")
    });
    if let Some(mut ledger) = ledger.as_ref() {
        writeln!(ledger, "started").expect("started");
    }
    for line in BufReader::new(stdin.lock()).lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = message.get("method").and_then(Value::as_str);
        if stateless && method == Some("notifications/cancelled") {
            let id = message["params"]["requestId"].as_u64().unwrap();
            let cancelled = if subscription == Some(id) {
                subscription = None;
                "cancelled listen"
            } else {
                assert_eq!(pending_tool.take(), Some(id));
                "cancelled tool"
            };
            if let Some(mut ledger) = ledger.as_ref() {
                writeln!(ledger, "{cancelled}").expect("cancelled");
            }
            continue;
        }
        if stateless {
            let metadata = &message["params"]["_meta"];
            assert_ne!(method, Some("initialize"));
            assert_ne!(method, Some("notifications/initialized"));
            assert_eq!(
                metadata["io.modelcontextprotocol/protocolVersion"],
                "2026-07-28"
            );
            assert_eq!(
                metadata["io.modelcontextprotocol/clientCapabilities"],
                json!({})
            );
            assert_eq!(
                metadata["io.modelcontextprotocol/clientInfo"]["name"],
                "dsh-mcp-client"
            );
        }
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let result = |mut result: Value| {
            if stateless {
                result["resultType"] = json!("complete");
            }
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        };
        let response = match method {
            Some("server/discover") if stateless => result(json!({
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {"listChanged":dynamic}},
                "instructions":"Stateless fixture.",
            })),
            Some("subscriptions/listen") if stateless && dynamic => {
                subscription = id.as_u64();
                assert_eq!(message["params"]["notifications"]["toolsListChanged"], true);
                if !ignore_acknowledgement {
                    let ack = json!({
                        "jsonrpc":"2.0", "method":"notifications/subscriptions/acknowledged",
                        "params":{
                            "_meta":{"io.modelcontextprotocol/subscriptionId":id},
                            "notifications":{"toolsListChanged":true},
                        },
                    });
                    writeln!(stdout, "{ack}").expect("acknowledge subscription");
                    stdout.flush().expect("flush acknowledgement");
                }
                if let Some(mut ledger) = ledger.as_ref() {
                    writeln!(ledger, "listening").expect("listen");
                }
                continue;
            }
            Some("initialize") => result(json!({
                "protocolVersion": dsh_mcp::PROTOCOL_VERSION,
                "capabilities": {"tools": if dynamic { json!({"listChanged":true}) } else { json!({}) }},
                "serverInfo": {"name": "stdio-fixture", "version": "1.0.0"},
            })),
            Some("ping") => result(json!({})),
            Some("tools/list") => {
                let mut tools = vec![json!({
                    "name": "ping",
                    "description": "Replies pong.",
                    "inputSchema": ping_tool_schema(),
                })];
                if collide_loader {
                    tools.push(json!({"name":"load_tools", "inputSchema":ping_tool_schema()}));
                }
                if dynamic {
                    if revision != "next" {
                        tools.push(json!({"name":"retiring", "inputSchema":ping_tool_schema()}));
                    }
                    tools.push(json!({
                        "name":"edited",
                        "description":if revision == "next" { "Updated definition." } else { "Initial definition." },
                        "inputSchema":ping_tool_schema(),
                    }));
                    if revision == "next" || revision == "invalid" {
                        let name = if revision == "next" { "added" } else { "ping" };
                        tools.push(json!({"name":name, "inputSchema":ping_tool_schema()}));
                    }
                }
                result(json!({"tools":tools}))
            }
            Some("tools/call") => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                if name != "ping" {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32602, "message": "unknown tool"},
                    })
                } else {
                    if stateless && arguments["wait_for_cancel"] == true {
                        pending_tool = id.as_u64();
                        continue;
                    }
                    if let Some(mut ledger) = ledger.as_ref()
                        && arguments["drop_response"] == true
                    {
                        writeln!(ledger, "accepted before exit").expect("accepted");
                        std::process::exit(0);
                    }
                    if dynamic && let Some(next) = arguments["revision"].as_str() {
                        revision = next.to_owned();
                        let mut notification = json!({
                            "jsonrpc":"2.0", "method":"notifications/tools/list_changed"
                        });
                        if let Some(subscription) = subscription {
                            let id = if arguments["foreign_notice"] == true {
                                subscription + 100_000
                            } else {
                                subscription
                            };
                            notification["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] =
                                json!(id);
                        }
                        if writeln!(stdout, "{notification}").is_err() {
                            break;
                        }
                    }
                    if let Some(ms) = arguments.get("sleep_ms").and_then(Value::as_u64) {
                        std::thread::sleep(Duration::from_millis(ms));
                    }
                    if arguments.get("fail") == Some(&Value::Bool(true)) {
                        result(json!({
                            "isError": true,
                            "content": [{"type": "text", "text": "stdio fixture rejected the call"}],
                        }))
                    } else {
                        result(json!({"content": [{"type": "text", "text": "pong"}]}))
                    }
                }
            }
            Some(_) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not found"},
            }),
            None => continue,
        };
        let mut text = response.to_string();
        text.push('\n');
        if stdout.write_all(text.as_bytes()).is_err() {
            break;
        }
        let _ = stdout.flush();
    }
}
