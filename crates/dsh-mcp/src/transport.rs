//! Transports: child-process stdio and Streamable HTTP.
//!
//! Port of `packages/mcp/mcp-client/src/transport.ts` (both transports) with
//! the protocol framing the TS MCP SDK performs internally: newline-delimited
//! JSON-RPC 2.0 on stdio; `POST` of one JSON-RPC message answered as
//! `application/json` or `text/event-stream` on Streamable HTTP, with the
//! `Mcp-Session-Id` / `MCP-Protocol-Version` headers tracked across requests.
//! The standalone GET event stream and OAuth of the TS transport are not
//! ported (see the crate README).

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::config::ServerConfig;
use crate::protocol::JSONRPC_VERSION;

/// Transport-local failure; [`crate::client::McpClient`] maps it onto the
/// typed [`crate::McpError`] with the server and operation names attached.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TransportError {
    /// Process spawn or pipe I/O failed.
    #[error("I/O during {operation}: {source}")]
    Io {
        /// The transport step that failed.
        operation: &'static str,
        /// The OS error.
        source: std::io::Error,
    },
    /// The HTTP layer failed (connect, TLS, body).
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// The endpoint answered a non-2xx status.
    #[error("HTTP {status}: {body}")]
    HttpStatus {
        /// HTTP status code.
        status: u16,
        /// Response body excerpt.
        body: String,
    },
    /// The server answered with a JSON-RPC error.
    #[error("JSON-RPC error {code}: {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// JSON-RPC error message.
        message: String,
    },
    /// The request exceeded its deadline.
    #[error("request timed out after {} ms", timeout.as_millis())]
    Timeout {
        /// The elapsed budget.
        timeout: Duration,
    },
    /// The connection is closed.
    #[error("connection closed")]
    Closed,
    /// The peer violated the framing or answered out of contract.
    #[error("protocol violation: {0}")]
    Protocol(String),
}

/// One connection to an MCP server.
#[async_trait]
pub(crate) trait McpTransport: Send + Sync {
    /// Send one request and await its response, bounded by `timeout`.
    async fn request(
        &self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, TransportError>;

    /// Send one notification (no response is expected).
    async fn notify(&self, method: &str, params: Value) -> Result<(), TransportError>;

    /// Record the negotiated protocol revision (Streamable HTTP sends it as
    /// `MCP-Protocol-Version` on every later request; stdio ignores it).
    fn set_protocol_version(&self, _version: &str) {}

    /// Close the transport: terminate the child or end the HTTP session.
    /// Idempotent.
    async fn close(&self) -> Result<(), TransportError>;
}

/// Build the transport a configuration selects (unstarted for stdio — the
/// child is spawned here, the handshake belongs to the client).
pub(crate) fn create_transport(
    config: &ServerConfig,
) -> Result<Box<dyn McpTransport>, TransportError> {
    match config {
        ServerConfig::Stdio(stdio) => {
            let mut command = Command::new(&stdio.command);
            command
                .args(&stdio.args)
                .env_clear()
                .envs(&stdio.env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if let Some(cwd) = &stdio.cwd {
                command.current_dir(cwd);
            }
            let mut child = command.spawn().map_err(|source| TransportError::Io {
                operation: "spawn",
                source,
            })?;
            let stdout = child.stdout.take().ok_or_else(|| {
                TransportError::Protocol("stdio child has no piped stdout".to_string())
            })?;
            let stderr = child.stderr.take().ok_or_else(|| {
                TransportError::Protocol("stdio child has no piped stderr".to_string())
            })?;
            let stdin = child.stdin.take().ok_or_else(|| {
                TransportError::Protocol("stdio child has no piped stdin".to_string())
            })?;
            let shared = Arc::new(StdioShared {
                stdin: tokio::sync::Mutex::new(Some(stdin)),
                pending: StdMutex::new(HashMap::new()),
                closed: AtomicBool::new(false),
            });
            let reader = tokio::spawn(read_stdout(stdout, Arc::clone(&shared)));
            let stderr_task = tokio::spawn(drain_stderr(stderr));
            Ok(Box::new(StdioTransport {
                shared,
                child: tokio::sync::Mutex::new(child),
                reader,
                stderr_task,
                close_timeout: config.close_timeout(),
            }))
        }
        ServerConfig::StreamableHttp(http) => {
            let mut headers = reqwest::header::HeaderMap::new();
            for (name, value) in &http.headers {
                let name =
                    reqwest::header::HeaderName::try_from(name.as_str()).map_err(|error| {
                        TransportError::Protocol(format!("invalid header name {name:?}: {error}"))
                    })?;
                let value =
                    reqwest::header::HeaderValue::try_from(value.as_str()).map_err(|error| {
                        TransportError::Protocol(format!("invalid value of header {name}: {error}"))
                    })?;
                headers.insert(name, value);
            }
            let url = reqwest::Url::parse(&http.url)
                .map_err(|error| TransportError::Protocol(format!("invalid URL: {error}")))?;
            Ok(Box::new(HttpTransport {
                http: reqwest::Client::new(),
                url,
                headers,
                session_id: StdMutex::new(None),
                protocol_version: StdMutex::new(None),
                closed: AtomicBool::new(false),
            }))
        }
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Build the one-line JSON-RPC frame.
fn frame(id: Option<u64>, method: &str, params: Value) -> String {
    let mut message = json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": method,
        "params": params,
    });
    if let Some(id) = id {
        message["id"] = json!(id);
    }
    let mut line = message.to_string();
    line.push('\n');
    line
}

/// Interpret one JSON-RPC response message.
fn response_result(message: Value) -> Result<Value, TransportError> {
    if let Some(error) = message.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error")
            .to_string();
        return Err(TransportError::Rpc {
            code,
            message: text,
        });
    }
    match message.get("result") {
        Some(result) => Ok(result.clone()),
        None => Err(TransportError::Protocol(
            "response carries neither result nor error".to_string(),
        )),
    }
}

// ---- stdio ----

/// State shared between the stdio transport and its reader task.
struct StdioShared {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    pending: StdMutex<HashMap<u64, oneshot::Sender<Result<Value, TransportError>>>>,
    closed: AtomicBool,
}

impl StdioShared {
    /// Fail every request still awaiting an answer with `Closed`.
    fn fail_pending(&self) {
        let pending = std::mem::take(&mut *lock(&self.pending));
        for (_, sender) in pending {
            let _ = sender.send(Err(TransportError::Closed));
        }
    }
}

/// Stdio transport: newline-delimited JSON-RPC over the child's pipes.
struct StdioTransport {
    shared: Arc<StdioShared>,
    child: tokio::sync::Mutex<Child>,
    reader: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
    close_timeout: Duration,
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn request(
        &self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let (sender, receiver) = oneshot::channel();
        lock(&self.shared.pending).insert(id, sender);
        let written = write_line(&self.shared, frame(Some(id), method, params)).await;
        if let Err(error) = written {
            lock(&self.shared.pending).remove(&id);
            return Err(error);
        }
        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(result)) => result,
            // The sender dropped without answering: the reader observed EOF.
            Ok(Err(_)) => Err(TransportError::Closed),
            Err(_) => {
                lock(&self.shared.pending).remove(&id);
                Err(TransportError::Timeout { timeout })
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), TransportError> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        write_line(&self.shared, frame(None, method, params)).await
    }

    async fn close(&self) -> Result<(), TransportError> {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(mut stdin) = self.shared.stdin.lock().await.take() {
            let _ = stdin.shutdown().await;
        }
        self.shared.fail_pending();
        self.reader.abort();
        self.stderr_task.abort();
        let mut child = self.child.lock().await;
        match tokio::time::timeout(self.close_timeout, child.wait()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(source)) => Err(TransportError::Io {
                operation: "wait",
                source,
            }),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                Ok(())
            }
        }
    }
}

/// Write one frame to the child's stdin.
async fn write_line(shared: &StdioShared, line: String) -> Result<(), TransportError> {
    let mut stdin = shared.stdin.lock().await;
    let Some(stdin) = stdin.as_mut() else {
        return Err(TransportError::Closed);
    };
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|source| TransportError::Io {
            operation: "write",
            source,
        })?;
    AsyncWriteExt::flush(stdin)
        .await
        .map_err(|source| TransportError::Io {
            operation: "write",
            source,
        })
}

/// Read response and request frames from the child's stdout until EOF.
async fn read_stdout(stdout: tokio::process::ChildStdout, shared: Arc<StdioShared>) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        handle_stdio_line(&shared, &line).await;
    }
    shared.closed.store(true, Ordering::SeqCst);
    shared.fail_pending();
}

/// Dispatch one decoded line: responses resolve pending requests; server
/// requests (unsupported capability families) are refused with `-32601`;
/// notifications are logged and dropped.
async fn handle_stdio_line(shared: &Arc<StdioShared>, line: &str) {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        tracing::debug!("mcp stdio: ignoring malformed line from server");
        return;
    };
    let id = message.get("id").and_then(Value::as_u64);
    if message.get("method").is_some() {
        if let Some(id) = id {
            let refusal = json!({
                "jsonrpc": JSONRPC_VERSION,
                "id": id,
                "error": {
                    "code": -32601,
                    "message": "dsh-mcp client supports no server-to-client methods",
                },
            });
            let mut text = refusal.to_string();
            text.push('\n');
            let _ = write_line(shared, text).await;
        }
        return;
    }
    if let Some(id) = id {
        let sender = lock(&shared.pending).remove(&id);
        if let Some(sender) = sender {
            let _ = sender.send(response_result(message));
        }
    }
}

/// Log the child's stderr; MCP stdio servers may write diagnostics there.
async fn drain_stderr(stderr: tokio::process::ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::debug!(target: "dsh_mcp", "mcp stdio server stderr: {line}");
    }
}

// ---- Streamable HTTP ----

/// Streamable HTTP transport: one POST per JSON-RPC message, the response
/// either a single JSON document or an SSE stream carrying it.
struct HttpTransport {
    http: reqwest::Client,
    url: reqwest::Url,
    headers: reqwest::header::HeaderMap,
    session_id: StdMutex<Option<String>>,
    protocol_version: StdMutex<Option<String>>,
    closed: AtomicBool,
}

/// Header carrying the server-issued session id.
const SESSION_ID_HEADER: &str = "mcp-session-id";
/// Header reporting the negotiated protocol revision.
const PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";

#[async_trait]
impl McpTransport for HttpTransport {
    async fn request(
        &self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        let message = json!({
            "jsonrpc": JSONRPC_VERSION,
            "id": id,
            "method": method,
            "params": params,
        });
        let response = self.post(message, timeout).await?;
        match response {
            Some(message) => response_result(message),
            None => Err(TransportError::Protocol(
                "the endpoint answered a request with no response body".to_string(),
            )),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), TransportError> {
        let message = json!({
            "jsonrpc": JSONRPC_VERSION,
            "method": method,
            "params": params,
        });
        self.post(message, Duration::from_secs(30)).await?;
        Ok(())
    }

    fn set_protocol_version(&self, version: &str) {
        *lock(&self.protocol_version) = Some(version.to_string());
    }

    /// End the session with a best-effort DELETE; servers without session
    /// support answer 405, which is not a failure.
    async fn close(&self) -> Result<(), TransportError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let session_id = lock(&self.session_id).clone();
        if let Some(session_id) = session_id {
            let response = self
                .http
                .delete(self.url.clone())
                .header(SESSION_ID_HEADER, session_id)
                .send()
                .await;
            if let Err(error) = response {
                tracing::debug!("mcp http: session DELETE failed: {error}");
            }
        }
        Ok(())
    }
}

impl HttpTransport {
    /// POST one JSON-RPC message; returns the response message for requests
    /// and `None` for notifications (HTTP 202).
    async fn post(
        &self,
        message: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let is_request = message.get("id").is_some();
        let mut request = self
            .http
            .post(self.url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .timeout(timeout)
            .body(message.to_string());
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        if let Some(session_id) = lock(&self.session_id).clone() {
            request = request.header(SESSION_ID_HEADER, session_id);
        }
        if let Some(version) = lock(&self.protocol_version).clone() {
            request = request.header(PROTOCOL_VERSION_HEADER, version);
        }
        let response = request.send().await?;
        if let Some(session_id) = response
            .headers()
            .get(SESSION_ID_HEADER)
            .and_then(|value| value.to_str().ok())
        {
            *lock(&self.session_id) = Some(session_id.to_string());
        }
        let status = response.status();
        if status == reqwest::StatusCode::ACCEPTED {
            if is_request {
                return Err(TransportError::Protocol(
                    "the endpoint answered a request with 202 Accepted".to_string(),
                ));
            }
            return Ok(None);
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let body: String = body.chars().take(512).collect();
            return Err(TransportError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        if content_type.starts_with("text/event-stream") {
            return read_sse_response(response, message.get("id").and_then(Value::as_u64)).await;
        }
        let body = response.text().await?;
        if body.trim().is_empty() {
            return Ok(None);
        }
        let message: Value = serde_json::from_str(&body).map_err(|error| {
            TransportError::Protocol(format!("response is not a JSON-RPC message: {error}"))
        })?;
        Ok(Some(message))
    }
}

/// Read an SSE response stream until the event carrying the answer to
/// `want_id`; server notifications on the stream are ignored.
async fn read_sse_response(
    mut response: reqwest::Response,
    want_id: Option<u64>,
) -> Result<Option<Value>, TransportError> {
    let mut buffer = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(newline) = buffer.find('\n') {
            let line: String = buffer.drain(..=newline).collect();
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if !data_lines.is_empty() {
                    let data = data_lines.join("\n");
                    data_lines.clear();
                    if let Some(message) = sse_message(&data, want_id)? {
                        return Ok(Some(message));
                    }
                }
                continue;
            }
            if let Some(data) = line.strip_prefix("data:") {
                data_lines.push(data.strip_prefix(' ').unwrap_or(data).to_string());
            }
            // `event:`/`id:`/`retry:` and comment lines carry no payload here.
        }
    }
    if !data_lines.is_empty()
        && let Some(message) = sse_message(&data_lines.join("\n"), want_id)?
    {
        return Ok(Some(message));
    }
    Err(TransportError::Protocol(
        "the event stream ended without a response message".to_string(),
    ))
}

/// Decode one SSE event payload; `Some` only for the awaited response.
fn sse_message(data: &str, want_id: Option<u64>) -> Result<Option<Value>, TransportError> {
    let message: Value = serde_json::from_str(data).map_err(|error| {
        TransportError::Protocol(format!("SSE event data is not a JSON-RPC message: {error}"))
    })?;
    match want_id {
        Some(want) if message.get("id").and_then(Value::as_u64) == Some(want) => Ok(Some(message)),
        Some(_) => Ok(None),
        None => Ok(Some(message)),
    }
}
