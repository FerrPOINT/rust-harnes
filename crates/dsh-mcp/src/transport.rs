//! Transports: child-process stdio and Streamable HTTP.
//!
//! Port of `packages/mcp/mcp-client/src/transport.ts` (both transports) with
//! the protocol framing the TS MCP SDK performs internally: newline-delimited
//! JSON-RPC 2.0 on stdio; `POST` of one JSON-RPC message answered as
//! `application/json` or `text/event-stream` on Streamable HTTP, with the
//! `Mcp-Session-Id` / `MCP-Protocol-Version` headers tracked across requests.
//! HTTP notifications arrive on POST response streams and on an optional GET
//! stream scoped to the same negotiated session.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use dsh_tools::CancelToken;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::config::{ReconnectConfig, ServerConfig};
use crate::credentials::{CredentialBinding, CredentialRedactor};
use crate::error::McpOAuthError;
use crate::headers::mirrored_header;
use crate::oauth::{OAuthSession, insufficient_scope, rejected, scope_required};
use crate::protocol::{
    HEADER_MISMATCH_ERROR_CODE, JSONRPC_VERSION, PROTOCOL_VERSION_META, ProtocolVersion,
    SUBSCRIPTION_ID_META, method, stateless_params,
};

/// Transport-local failure; [`crate::client::McpClient`] maps it onto the
/// typed [`crate::McpError`] with the server and operation names attached.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TransportError {
    #[error(transparent)]
    OAuth(#[from] McpOAuthError),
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
    /// The peer rejected this POST because its session was no longer valid.
    #[error("MCP session expired")]
    SessionExpired,
    /// The peer rejected this HTTP tool call during header validation.
    #[error("MCP header mismatch: {0}")]
    HeaderMismatch(String),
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

/// Local transport closure is independent of deleting a remote HTTP session.
pub(crate) enum TransportClose {
    Confirmed,
    SessionCleanupFailed(String),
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
        headers: HeaderMap,
    ) -> Result<Value, TransportError>;

    /// Send one notification (no response is expected).
    async fn notify(&self, method: &str, params: Value) -> Result<(), TransportError>;

    /// Record the negotiated protocol revision (Streamable HTTP sends it as
    /// `MCP-Protocol-Version` on every later request; stdio ignores it).
    fn set_protocol_version(&self, _version: &str) {}

    /// Start listening for out-of-band tool updates if the transport needs it.
    fn start_tool_notifications(&self, timeout: Duration, request_ids: Arc<AtomicU64>);

    fn mirrors_tool_headers(&self) -> bool {
        false
    }

    /// Whether this generation needs a new grant before it connects again.
    fn authorization_lost(&self) -> bool {
        false
    }

    /// Close the transport: terminate the child or end the HTTP session.
    /// Idempotent.
    async fn close(&self) -> Result<TransportClose, TransportError>;
}

/// Build the transport a configuration selects (unstarted for stdio — the
/// child is spawned here, the handshake belongs to the client).
pub(crate) fn create_transport(
    config: &ServerConfig,
    tool_revision: Arc<AtomicU64>,
    lost: CancelToken,
    credentials: Arc<CredentialRedactor>,
    binding: &CredentialBinding,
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
                subscription: StdMutex::new(None),
                protocol: config.protocol_version(),
                closed: AtomicBool::new(false),
                tool_revision,
                lost,
            });
            let reader = tokio::spawn(read_stdout(stdout, Arc::clone(&shared)));
            let stderr_task = tokio::spawn(drain_stderr(stderr, credentials));
            Ok(Box::new(StdioTransport {
                shared,
                child: tokio::sync::Mutex::new(child),
                reader,
                stderr_task,
                listener: StdMutex::new(None),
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
                let mut header =
                    reqwest::header::HeaderValue::try_from(value.as_str()).map_err(|error| {
                        TransportError::Protocol(format!("invalid value of header {name}: {error}"))
                    })?;
                if credentials.contains(value) {
                    header.set_sensitive(true);
                }
                headers.insert(name, header);
            }
            let url = reqwest::Url::parse(&http.url)
                .map_err(|error| TransportError::Protocol(format!("invalid URL: {error}")))?;
            let mut client = reqwest::Client::builder();
            if http.expand_templates || http.oauth.is_some() {
                client = client.redirect(reqwest::redirect::Policy::none());
            }
            if http.oauth.is_some() {
                client = client.retry(reqwest::retry::never());
            }
            let client = client.build()?;
            let closed = CancelToken::new();
            let oauth = http
                .oauth
                .as_ref()
                .map(|config| {
                    OAuthSession::new(
                        config,
                        url.as_str(),
                        binding.grant_id(),
                        client.clone(),
                        credentials.clone(),
                        closed.clone(),
                    )
                })
                .transpose()?;
            Ok(Box::new(HttpTransport {
                session: Arc::new(HttpSession {
                    http: client,
                    oauth,
                    authorization_lost: AtomicBool::new(false),
                    url,
                    headers,
                    protocol: config.protocol_version(),
                    session_id: StdMutex::new(None),
                    protocol_version: StdMutex::new(None),
                    closed,
                    lost,
                    tool_revision,
                    credentials,
                }),
                reconnect: config.reconnect(),
                close_timeout: config.close_timeout(),
                listener: StdMutex::new(None),
            }))
        }
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn rpc_message(id: Option<u64>, method: &str, params: Value) -> Value {
    let mut message = json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": method,
        "params": params,
    });
    if let Some(id) = id {
        message["id"] = json!(id);
    }
    message
}

/// Build the one-line JSON-RPC frame.
fn frame(id: Option<u64>, method: &str, params: Value) -> String {
    let mut line = rpc_message(id, method, params).to_string();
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

fn observe_notification(message: &Value, revision: &AtomicU64) -> bool {
    if message["jsonrpc"] == JSONRPC_VERSION
        && message.get("id").is_none()
        && message["method"] == method::TOOLS_LIST_CHANGED
    {
        revision.fetch_add(1, Ordering::Release);
        return true;
    }
    false
}

// ---- stdio ----

/// State shared between the stdio transport and its reader task.
struct StdioShared {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    pending: StdMutex<HashMap<u64, oneshot::Sender<Result<Value, TransportError>>>>,
    subscription: StdMutex<Option<StdioSubscription>>,
    protocol: ProtocolVersion,
    closed: AtomicBool,
    tool_revision: Arc<AtomicU64>,
    lost: CancelToken,
}

struct StdioSubscription {
    id: u64,
    acknowledgement: Option<oneshot::Sender<()>>,
    observes_tools: bool,
}

impl StdioShared {
    /// Fail every request still awaiting an answer with `Closed`.
    fn fail_pending(&self) {
        let pending = std::mem::take(&mut *lock(&self.pending));
        for (_, sender) in pending {
            let _ = sender.send(Err(TransportError::Closed));
        }
    }

    fn retire(&self) {
        self.lost.cancel();
        lock(&self.subscription).take();
        self.fail_pending();
    }

    async fn subscribe_to_tools(
        &self,
        id: u64,
        acknowledged: oneshot::Receiver<()>,
        timeout: Duration,
    ) {
        let started_at = tokio::time::Instant::now();
        let subscribe = frame(
            Some(id),
            method::SUBSCRIPTIONS_LISTEN,
            tool_subscription_params(),
        );
        if !matches!(
            tokio::time::timeout(timeout, write_line(self, subscribe)).await,
            Ok(Ok(()))
        ) {
            self.retire();
            return;
        }
        let remaining = timeout.saturating_sub(started_at.elapsed());
        if tokio::time::timeout(remaining, acknowledged).await.is_ok() {
            return;
        }
        let expired = lock(&self.subscription)
            .take_if(|subscription| subscription.id == id && subscription.acknowledgement.is_some())
            .is_some();
        if expired {
            tracing::debug!("mcp stdio: tool subscription was not acknowledged in time");
            self.cancel_request(id, timeout).await;
        }
    }

    async fn cancel_request(&self, id: u64, timeout: Duration) {
        let cancellation = frame(None, method::CANCELLED, json!({"requestId":id}));
        if !matches!(
            tokio::time::timeout(timeout, write_line(self, cancellation)).await,
            Ok(Ok(()))
        ) {
            self.retire();
        }
    }

    fn observe_subscription(&self, message: &Value) -> bool {
        let mut slot = lock(&self.subscription);
        let Some(subscription) = slot.as_mut() else {
            return false;
        };
        if (message.get("method").is_none()
            && message["id"].as_u64() == Some(subscription.id)
            && (message.get("result").is_some() || message.get("error").is_some()))
            || (message.get("id").is_none()
                && message["method"] == method::CANCELLED
                && message["params"]["requestId"].as_u64() == Some(subscription.id))
        {
            slot.take();
            return true;
        }
        if !subscription_notification(message, subscription.id) {
            return false;
        }
        if subscription.acknowledgement.is_some() {
            if let Some(observes) = tool_subscription_acknowledgement(message, subscription.id)
                && let Some(acknowledgement) = subscription.acknowledgement.take()
            {
                subscription.observes_tools = observes;
                let _ = acknowledgement.send(());
            }
        } else if subscription.observes_tools {
            observe_notification(message, &self.tool_revision);
        }
        true
    }
}

/// Stdio transport: newline-delimited JSON-RPC over the child's pipes.
struct StdioTransport {
    shared: Arc<StdioShared>,
    child: tokio::sync::Mutex<Child>,
    reader: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
    listener: StdMutex<Option<JoinHandle<()>>>,
    close_timeout: Duration,
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        if let Some(listener) = lock(&self.listener).take() {
            listener.abort();
        }
        self.reader.abort();
        self.stderr_task.abort();
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn request(
        &self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
        _headers: HeaderMap,
    ) -> Result<Value, TransportError> {
        if self.shared.closed.load(Ordering::SeqCst) || self.shared.lost.is_cancelled() {
            return Err(TransportError::Closed);
        }
        let (sender, receiver) = oneshot::channel();
        lock(&self.shared.pending).insert(id, sender);
        let written = write_line(&self.shared, frame(Some(id), method, params)).await;
        if let Err(error) = written {
            lock(&self.shared.pending).remove(&id);
            self.shared.lost.cancel();
            return Err(error);
        }
        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(result)) => result,
            // The sender dropped without answering: the reader observed EOF.
            Ok(Err(_)) => Err(TransportError::Closed),
            Err(_) => {
                let pending = lock(&self.shared.pending).remove(&id).is_some();
                if pending && self.shared.protocol == ProtocolVersion::Stateless {
                    self.shared.cancel_request(id, self.close_timeout).await;
                }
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

    fn start_tool_notifications(&self, timeout: Duration, request_ids: Arc<AtomicU64>) {
        let mut listener = lock(&self.listener);
        if self.shared.protocol != ProtocolVersion::Stateless
            || self.shared.closed.load(Ordering::Acquire)
            || listener.is_some()
        {
            return;
        }
        let id = request_ids.fetch_add(1, Ordering::Relaxed);
        let (acknowledgement, acknowledged) = oneshot::channel();
        *lock(&self.shared.subscription) = Some(StdioSubscription {
            id,
            acknowledgement: Some(acknowledgement),
            observes_tools: false,
        });
        let shared = self.shared.clone();
        *listener = Some(tokio::spawn(async move {
            shared.subscribe_to_tools(id, acknowledged, timeout).await;
        }));
    }

    async fn close(&self) -> Result<TransportClose, TransportError> {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return Ok(TransportClose::Confirmed);
        }
        let listener = lock(&self.listener).take();
        if let Some(listener) = listener {
            listener.abort();
            let _ = listener.await;
        }
        if let Some(mut stdin) = self.shared.stdin.lock().await.take() {
            let _ = stdin.shutdown().await;
        }
        self.shared.retire();
        self.reader.abort();
        self.stderr_task.abort();
        let mut child = self.child.lock().await;
        match tokio::time::timeout(self.close_timeout, child.wait()).await {
            Ok(Ok(_)) => Ok(TransportClose::Confirmed),
            Ok(Err(source)) => Err(TransportError::Io {
                operation: "wait",
                source,
            }),
            Err(_) => {
                let _ = child.start_kill();
                child.wait().await.map_err(|source| TransportError::Io {
                    operation: "wait",
                    source,
                })?;
                Ok(TransportClose::Confirmed)
            }
        }
    }
}

/// Write one frame to the child's stdin.
async fn write_line(shared: &StdioShared, line: String) -> Result<(), TransportError> {
    let mut stdin = shared.stdin.lock().await;
    if shared.closed.load(Ordering::Acquire) || shared.lost.is_cancelled() {
        return Err(TransportError::Closed);
    }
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
    shared.retire();
}

/// Dispatch one decoded line: responses resolve pending requests; server
/// requests (unsupported capability families) are refused with `-32601`;
/// tool-list notifications advance the connection's catalog revision.
async fn handle_stdio_line(shared: &Arc<StdioShared>, line: &str) {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        tracing::debug!("mcp stdio: ignoring malformed line from server");
        return;
    };
    let stateless = shared.protocol == ProtocolVersion::Stateless;
    if stateless && (message["jsonrpc"] != JSONRPC_VERSION || shared.observe_subscription(&message))
    {
        return;
    }
    let id = message.get("id").and_then(Value::as_u64);
    if message.get("method").is_some() {
        if stateless {
            return;
        }
        observe_notification(&message, &shared.tool_revision);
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
async fn drain_stderr(stderr: tokio::process::ChildStderr, credentials: Arc<CredentialRedactor>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = credentials.redact(&line);
        tracing::debug!(target: "dsh_mcp", "mcp stdio server stderr: {line}");
    }
}

// ---- Streamable HTTP ----

/// Streamable HTTP transport: one POST per JSON-RPC message, the response
/// either a single JSON document or an SSE stream carrying it.
struct HttpTransport {
    session: Arc<HttpSession>,
    reconnect: ReconnectConfig,
    close_timeout: Duration,
    listener: StdMutex<Option<JoinHandle<()>>>,
}

/// The request state is shared with the listener that the transport owns.
struct HttpSession {
    http: reqwest::Client,
    oauth: Option<Arc<OAuthSession>>,
    authorization_lost: AtomicBool,
    url: reqwest::Url,
    headers: reqwest::header::HeaderMap,
    protocol: ProtocolVersion,
    session_id: StdMutex<Option<String>>,
    protocol_version: StdMutex<Option<String>>,
    closed: CancelToken,
    lost: CancelToken,
    tool_revision: Arc<AtomicU64>,
    credentials: Arc<CredentialRedactor>,
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        if let Some(listener) = lock(&self.listener).take() {
            listener.abort();
        }
    }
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
        headers: HeaderMap,
    ) -> Result<Value, TransportError> {
        let message = rpc_message(Some(id), method, params);
        let response = tokio::select! {
            biased;
            () = self.session.closed.cancelled() => return Err(TransportError::Closed),
            result = tokio::time::timeout(timeout, self.session.post(message, timeout, headers)) => {
                result.map_err(|_| TransportError::Timeout { timeout })??
            },
        };
        match response {
            Some(message) => {
                if self.session.protocol == ProtocolVersion::Stateless
                    && (message["jsonrpc"] != JSONRPC_VERSION || message["id"].as_u64() != Some(id))
                {
                    return Err(TransportError::Protocol(
                        "unmatched JSON-RPC response".into(),
                    ));
                }
                response_result(message)
            }
            None => Err(TransportError::Protocol(
                "the endpoint answered a request with no response body".to_string(),
            )),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), TransportError> {
        let message = rpc_message(None, method, params);
        let timeout = Duration::from_secs(30);
        tokio::time::timeout(
            timeout,
            self.session.post(message, timeout, HeaderMap::new()),
        )
        .await
        .map_err(|_| TransportError::Timeout { timeout })??;
        Ok(())
    }

    fn set_protocol_version(&self, version: &str) {
        *lock(&self.session.protocol_version) = Some(version.to_string());
    }

    fn authorization_lost(&self) -> bool {
        self.session.authorization_lost.load(Ordering::Acquire)
    }

    fn mirrors_tool_headers(&self) -> bool {
        self.session.protocol == ProtocolVersion::Stateless
    }

    fn start_tool_notifications(&self, timeout: Duration, request_ids: Arc<AtomicU64>) {
        let mut listener = lock(&self.listener);
        if self.session.closed.is_cancelled() || listener.is_some() {
            return;
        }
        let session = self.session.clone();
        let reconnect = self.reconnect;
        *listener = Some(tokio::spawn(async move {
            tokio::select! {
                biased;
                () = session.lost.cancelled() => {}
                () = session.listen_for_tool_notifications(timeout, reconnect, &request_ids) => {}
            }
        }));
    }

    /// End the session with a best-effort DELETE; servers without session
    /// support answer 405, which is not a failure.
    async fn close(&self) -> Result<TransportClose, TransportError> {
        if self.session.closed.is_cancelled() {
            return Ok(TransportClose::Confirmed);
        }
        self.session.closed.cancel();
        let listener = lock(&self.listener).take();
        if let Some(listener) = listener {
            listener.abort();
            let _ = listener.await;
        }
        let session = lock(&self.session.session_id).take();
        if session.is_some() {
            let request = self
                .session
                .request_builder(Method::DELETE, session.as_deref());
            let response = self
                .session
                .send(request, Some(self.close_timeout), false)
                .await;
            let cleanup_error = match response {
                Ok(response)
                    if response.status().is_success()
                        || matches!(
                            response.status(),
                            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
                        ) =>
                {
                    None
                }
                Ok(response) => Some(format!(
                    "MCP session DELETE returned HTTP {}",
                    response.status().as_u16()
                )),
                Err(error) => Some(match error {
                    TransportError::Http(error) => error.without_url().to_string(),
                    error => error.to_string(),
                }),
            };
            if let Some(message) = cleanup_error {
                return Ok(TransportClose::SessionCleanupFailed(
                    self.session.credentials.redact(&message),
                ));
            }
        }
        Ok(TransportClose::Confirmed)
    }
}

impl HttpSession {
    fn request_builder(&self, method: Method, session: Option<&str>) -> reqwest::RequestBuilder {
        let mut request = self
            .http
            .request(method, self.url.clone())
            .headers(self.headers.clone());
        if let Some(session_id) = session {
            request = request.header(SESSION_ID_HEADER, session_id);
        }
        if let Some(version) = lock(&self.protocol_version).clone() {
            request = request.header(PROTOCOL_VERSION_HEADER, version);
        }
        request
    }

    fn post_request(
        &self,
        message: &Value,
        session: Option<&str>,
    ) -> Result<reqwest::RequestBuilder, TransportError> {
        let mut request = self
            .request_builder(Method::POST, session)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            );
        if self.protocol == ProtocolVersion::Stateless {
            let operation = message["method"]
                .as_str()
                .ok_or_else(|| TransportError::Protocol("MCP POST is missing a method".into()))?;
            let params = &message["params"];
            let version = params["_meta"][PROTOCOL_VERSION_META]
                .as_str()
                .ok_or_else(|| {
                    TransportError::Protocol("MCP POST is missing its protocol metadata".into())
                })?;
            request = request
                .header(PROTOCOL_VERSION_HEADER, version)
                .header("mcp-method", operation);
            let name = match operation {
                method::TOOLS_CALL => params["name"].as_str(),
                method::RESOURCES_READ => params["uri"].as_str(),
                _ => None,
            };
            if let Some(name) = name {
                let mut header = mirrored_header(name)
                    .map_err(|reason| TransportError::Protocol(reason.into()))?;
                header.set_sensitive(self.credentials.contains(name));
                request = request.header("mcp-name", header);
            }
        }
        Ok(request.body(message.to_string()))
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        deadline: Option<Duration>,
        refresh: bool,
    ) -> Result<reqwest::Response, TransportError> {
        let Some(oauth) = &self.oauth else {
            let request = match deadline {
                Some(timeout) => request.timeout(timeout),
                None => request,
            };
            return Ok(request.send().await?);
        };
        let send = async {
            let token = oauth.token(refresh).await?;
            let retry = refresh.then(|| request.try_clone()).flatten();
            let response = request.bearer_auth(&token).send().await?;
            let response = if response.status() == StatusCode::UNAUTHORIZED
                && let Some(retry) = retry
            {
                drop(response);
                let token = oauth.refresh(token).await?;
                retry.bearer_auth(token).send().await?
            } else {
                response
            };
            if response.status() == StatusCode::UNAUTHORIZED {
                return Err(rejected().into());
            }
            if scope_required(&response) {
                return Err(insufficient_scope().into());
            }
            Ok(response)
        };
        match deadline {
            Some(timeout) => tokio::time::timeout(timeout, send)
                .await
                .map_err(|_| TransportError::Timeout { timeout })?,
            None => send.await,
        }
    }

    /// POST one JSON-RPC message; returns the response message for requests
    /// and `None` for notifications (HTTP 202).
    async fn post(
        &self,
        message: Value,
        timeout: Duration,
        headers: HeaderMap,
    ) -> Result<Option<Value>, TransportError> {
        if self.closed.is_cancelled() {
            return Err(TransportError::Closed);
        }
        let is_request = message.get("id").is_some();
        let session = lock(&self.session_id).clone();
        let request = self
            .post_request(&message, session.as_deref())?
            .headers(headers);
        let response = self
            .send(request, Some(timeout), true)
            .await
            .inspect_err(|error| {
                if matches!(error, TransportError::Http(source) if source.is_connect()) {
                    self.lost.cancel();
                } else if matches!(
                    error,
                    TransportError::OAuth(McpOAuthError::AuthorizationRequired(_))
                ) {
                    self.retire_authorization();
                }
            })?;
        if message["method"] == method::INITIALIZE
            && let Some(session_id) = response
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
            if session.is_some() && session_rejected(status.as_u16(), &body) {
                self.lost.cancel();
                return Err(TransportError::SessionExpired);
            }
            if self.protocol == ProtocolVersion::Stateless
                && let Ok(error) = serde_json::from_str::<Value>(&body)
                && error["jsonrpc"] == JSONRPC_VERSION
                && error.get("error").is_some()
                && (error["id"].is_null() || error.get("id") == message.get("id"))
            {
                if status == StatusCode::BAD_REQUEST
                    && message["method"] == method::TOOLS_CALL
                    && error["id"] == message["id"]
                    && !error["id"].is_null()
                    && error.get("result").is_none()
                    && error["error"]["code"].as_i64() == Some(HEADER_MISMATCH_ERROR_CODE)
                    && let Some(message) = error["error"]["message"].as_str()
                {
                    return Err(TransportError::HeaderMismatch(message.to_owned()));
                }
                return response_result(error).map(Some);
            }
            let body: String = self.credentials.redact(&body).chars().take(512).collect();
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
            let mut stream = SseMessages::new(response);
            let mut cursor = None;
            let request_id = message["id"].as_u64();
            while let Some(message) = stream.next(&mut cursor).await? {
                if observe_notification(&message, &self.tool_revision) {
                    continue;
                }
                if request_id.is_none() || message.get("id").and_then(Value::as_u64) == request_id {
                    return Ok(Some(message));
                }
            }
            return Err(TransportError::Protocol(
                "the event stream ended without a response message".to_string(),
            ));
        }
        let body = response.text().await?;
        if body.trim().is_empty() {
            return Ok(None);
        }
        let reply: Value = serde_json::from_str(&body).map_err(|error| {
            TransportError::Protocol(format!("response is not a JSON-RPC message: {error}"))
        })?;
        Ok(Some(reply))
    }

    async fn listen_for_tool_notifications(
        &self,
        timeout: Duration,
        reconnect: ReconnectConfig,
        request_ids: &AtomicU64,
    ) {
        let initial_delay = Duration::from_millis(reconnect.initial_delay_ms);
        let max_delay = Duration::from_millis(reconnect.max_delay_ms);
        let mut delay = initial_delay;
        let mut remaining = reconnect.max_attempts;
        let mut cursor = None;
        let mut reopening = false;
        loop {
            let mut connected_at = None;
            let result = match self.protocol {
                ProtocolVersion::Initialize => {
                    self.read_session_tool_notifications(
                        timeout,
                        request_ids,
                        &mut cursor,
                        reopening,
                        &mut connected_at,
                    )
                    .await
                }
                ProtocolVersion::Stateless => {
                    self.read_stateless_tool_notifications(
                        timeout,
                        request_ids,
                        reopening,
                        &mut connected_at,
                    )
                    .await
                }
            };
            match result {
                Ok(false) | Err(TransportError::SessionExpired) => return,
                Err(TransportError::OAuth(McpOAuthError::AuthorizationRequired(_))) => {
                    self.retire_authorization();
                    return;
                }
                Err(error) => {
                    let message = match error {
                        TransportError::Http(error) => error.without_url().to_string(),
                        error => error.to_string(),
                    };
                    let message = self.credentials.redact(&message);
                    tracing::debug!("mcp http: tool notification stream interrupted: {message}");
                }
                Ok(true) => {}
            }
            if connected_at.is_some_and(|start: tokio::time::Instant| start.elapsed() >= max_delay)
            {
                remaining = reconnect.max_attempts;
                delay = initial_delay;
            }
            if !reconnect.enabled || remaining == 0 {
                tracing::debug!(
                    "mcp http: tool notification stream has no further reopen attempts"
                );
                return;
            }
            tokio::time::sleep(delay).await;
            remaining -= 1;
            delay = delay.saturating_mul(2).min(max_delay);
            reopening = true;
        }
    }

    fn retire_authorization(&self) {
        self.authorization_lost.store(true, Ordering::Release);
        self.lost.cancel();
    }

    async fn open_notification_stream(
        &self,
        timeout: Duration,
        request_ids: &AtomicU64,
        cursor: Option<&HeaderValue>,
    ) -> Result<Option<reqwest::Response>, TransportError> {
        let session = lock(&self.session_id).clone();
        let mut request = self
            .request_builder(Method::GET, session.as_deref())
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if let Some(cursor) = cursor {
            request = request.header("last-event-id", cursor.clone());
        }
        let response = tokio::time::timeout(timeout, self.send(request, None, true))
            .await
            .map_err(|_| TransportError::Timeout { timeout })??;
        let status = response.status();
        match status {
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::NO_CONTENT => return Ok(None),
            StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND if session.is_some() => {
                // GET refusal alone can mean that the notification endpoint
                // is unavailable. Only a POST refusal retires the session.
                drop(response);
                let id = request_ids.fetch_add(1, Ordering::Relaxed);
                self.post(
                    rpc_message(Some(id), method::PING, json!({})),
                    timeout,
                    HeaderMap::new(),
                )
                .await?;
                return Err(TransportError::Protocol(format!(
                    "opening the notification stream returned HTTP {status}"
                )));
            }
            status if !status.is_success() => {
                return Err(TransportError::Protocol(format!(
                    "opening the notification stream returned HTTP {status}"
                )));
            }
            _ => {}
        }
        if !response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"))
        {
            return Err(TransportError::Protocol(
                "notification stream is not text/event-stream".into(),
            ));
        }
        Ok(Some(response))
    }

    async fn read_session_tool_notifications(
        &self,
        timeout: Duration,
        request_ids: &AtomicU64,
        cursor: &mut Option<HeaderValue>,
        reopening: bool,
        connected_at: &mut Option<tokio::time::Instant>,
    ) -> Result<bool, TransportError> {
        let Some(response) = self
            .open_notification_stream(timeout, request_ids, cursor.as_ref())
            .await?
        else {
            return Ok(false);
        };
        if reopening {
            // Replay is optional. Rediscover the catalog after the gap.
            self.tool_revision.fetch_add(1, Ordering::Release);
        }
        *connected_at = Some(tokio::time::Instant::now());
        let mut stream = SseMessages::new(response);
        while let Some(message) = stream.next(cursor).await? {
            observe_notification(&message, &self.tool_revision);
        }
        Ok(true)
    }

    async fn read_stateless_tool_notifications(
        &self,
        timeout: Duration,
        request_ids: &AtomicU64,
        reopening: bool,
        connected_at: &mut Option<tokio::time::Instant>,
    ) -> Result<bool, TransportError> {
        let id = request_ids.fetch_add(1, Ordering::Relaxed);
        let message = rpc_message(
            Some(id),
            method::SUBSCRIPTIONS_LISTEN,
            tool_subscription_params(),
        );
        let request = self.post_request(&message, None)?;
        let mut cursor = None;
        let (mut stream, observes_tools) = tokio::time::timeout(timeout, async {
            let response = self.send(request, None, true).await?;
            if !response.status().is_success()
                || !response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.starts_with("text/event-stream"))
            {
                return Err(TransportError::Protocol(format!(
                    "opening the MCP subscription did not return an SSE stream (HTTP {})",
                    response.status()
                )));
            }
            let mut stream = SseMessages::new(response);
            let observes_tools = stream
                .next(&mut cursor)
                .await?
                .and_then(|message| tool_subscription_acknowledgement(&message, id))
                .ok_or_else(|| {
                    TransportError::Protocol("missing MCP subscription acknowledgement".into())
                })?;
            Ok((stream, observes_tools))
        })
        .await
        .map_err(|_| TransportError::Timeout { timeout })??;
        if !observes_tools {
            return Ok(false);
        }
        if reopening {
            self.tool_revision.fetch_add(1, Ordering::Release);
        }
        *connected_at = Some(tokio::time::Instant::now());
        while let Some(message) = stream.next(&mut cursor).await? {
            if message["id"].as_u64() == Some(id) {
                response_result(message)?;
                return Ok(false);
            }
            if subscription_notification(&message, id) {
                observe_notification(&message, &self.tool_revision);
            }
        }
        Ok(true)
    }
}

fn tool_subscription_params() -> Value {
    stateless_params(json!({"notifications":{"toolsListChanged":true}}))
}

fn tool_subscription_acknowledgement(message: &Value, id: u64) -> Option<bool> {
    (subscription_notification(message, id)
        && message["method"] == method::SUBSCRIPTION_ACKNOWLEDGED)
        .then(|| message["params"]["notifications"]["toolsListChanged"] == true)
}

fn subscription_notification(message: &Value, id: u64) -> bool {
    message["jsonrpc"] == JSONRPC_VERSION
        && message.get("id").is_none()
        && message["params"]["_meta"][SUBSCRIPTION_ID_META].as_u64() == Some(id)
}

fn session_rejected(status: u16, body: &str) -> bool {
    match status {
        404 => true,
        400 => {
            // Some servers return a 400 for uninitialized or unknown sessions.
            let diagnostic = body.to_ascii_lowercase();
            [
                "session not found",
                "session expired",
                "invalid session",
                "unknown session",
                "no active session",
                "not initialized",
            ]
            .iter()
            .any(|reason| diagnostic.contains(reason))
        }
        _ => false,
    }
}

/// Frame JSON-RPC messages without decoding partial UTF-8 byte sequences.
struct SseMessages {
    response: reqwest::Response,
    buffer: Vec<u8>,
    offset: usize,
    data: Vec<u8>,
    event_id: Option<HeaderValue>,
}

impl SseMessages {
    fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            buffer: Vec::new(),
            offset: 0,
            data: Vec::new(),
            event_id: None,
        }
    }

    async fn next(
        &mut self,
        cursor: &mut Option<HeaderValue>,
    ) -> Result<Option<Value>, TransportError> {
        loop {
            if let Some(newline) = self.buffer[self.offset..]
                .iter()
                .position(|byte| *byte == b'\n')
            {
                let end = self.offset + newline;
                let line = &self.buffer[self.offset..end];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                self.offset = end + 1;
                if line.is_empty() {
                    // A partial event never advances the resume cursor.
                    if let Some(id) = self.event_id.take() {
                        *cursor = (!id.is_empty()).then_some(id);
                    }
                    if !self.data.is_empty() {
                        let result = serde_json::from_slice(&self.data).map_err(|error| {
                            TransportError::Protocol(format!(
                                "SSE event data is not a JSON-RPC message: {error}"
                            ))
                        });
                        self.data.clear();
                        return result.map(Some);
                    }
                } else if let Some(data) = line.strip_prefix(b"data:") {
                    if !self.data.is_empty() {
                        self.data.push(b'\n');
                    }
                    self.data
                        .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
                } else if let Some(id) = line.strip_prefix(b"id:")
                    && let Ok(id) = HeaderValue::from_bytes(id.strip_prefix(b" ").unwrap_or(id))
                {
                    self.event_id = Some(id);
                }
            } else {
                let Some(chunk) = self.response.chunk().await? else {
                    return Ok(None);
                };
                self.buffer.drain(..self.offset);
                self.offset = 0;
                self.buffer.extend_from_slice(&chunk);
            }
        }
    }
}
