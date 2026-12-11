//! Shared test fixtures: an in-process Streamable HTTP MCP server (a Rust
//! port of `packages/mcp/mcp-client/tests/http-fixture.ts`), a stdio MCP
//! server driven through the test binary itself, and the golden-corpus
//! locator convention (SKIP with a reason when the checkout is absent).
#![allow(dead_code)]

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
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
}

/// A running HTTP fixture and the calls it observed.
pub struct HttpFixture {
    /// The MCP endpoint URL (`http://127.0.0.1:<port>/mcp`).
    pub url: String,
    /// `tools/call` tool names the server received.
    pub calls: Arc<Mutex<Vec<String>>>,
    sessions: Arc<Mutex<HashSet<String>>>,
    join: JoinHandle<()>,
}

impl HttpFixture {
    /// Forget every issued session id (session-expiry tests).
    pub fn expire_sessions(&self) {
        lock(&self.sessions).clear();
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
    let join = {
        let calls = Arc::clone(&calls);
        let sessions = Arc::clone(&sessions);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let calls = Arc::clone(&calls);
                let sessions = Arc::clone(&sessions);
                let options = options.clone();
                tokio::spawn(async move {
                    let _ = serve_connection(stream, &options, &calls, &sessions).await;
                });
            }
        })
    };
    HttpFixture {
        url: format!("http://127.0.0.1:{port}/mcp"),
        calls,
        sessions,
        join,
    }
}

/// One request–response exchange; the connection closes afterwards.
async fn serve_connection(
    mut stream: tokio::net::TcpStream,
    options: &FixtureOptions,
    calls: &Mutex<Vec<String>>,
    sessions: &Mutex<HashSet<String>>,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.split();
    let mut reader = TokioBufReader::new(reader);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await?;
    let mut content_length = 0usize;
    let mut session_id: Option<String> = None;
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
    let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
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
    let response = route(
        &request_method,
        &message,
        session_id,
        options,
        calls,
        sessions,
    );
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
) -> Answer {
    if request_method == "DELETE" {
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
            let result = result(json!({
                "protocolVersion": dsh_mcp::PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "http-fixture", "version": "1.0.0"},
            }));
            if options.sessions {
                let issued = format!("fixture-session-{}", lock(sessions).len() + 1);
                lock(sessions).insert(issued.clone());
                Answer::WithSession(issued, result)
            } else {
                Answer::Rpc(result)
            }
        }
        "ping" => Answer::Rpc(result(json!({}))),
        "tools/list" => Answer::Rpc(result(json!({
            "tools": [{
                "name": "ping",
                "description": "Replies pong.",
                "inputSchema": ping_tool_schema(),
            }],
        }))),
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
            Answer::Rpc(result(json!({
                "content": [{"type": "text", "text": "pong"}],
            })))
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
    for line in BufReader::new(stdin.lock()).lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = message.get("method").and_then(Value::as_str);
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let result = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        let response = match method {
            Some("initialize") => result(json!({
                "protocolVersion": dsh_mcp::PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "stdio-fixture", "version": "1.0.0"},
            })),
            Some("ping") => result(json!({})),
            Some("tools/list") => result(json!({
                "tools": [{
                    "name": "ping",
                    "description": "Replies pong.",
                    "inputSchema": ping_tool_schema(),
                }],
            })),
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
