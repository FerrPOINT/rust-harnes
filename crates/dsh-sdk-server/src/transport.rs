//! Newline-delimited JSON-RPC 2.0 peer — the port of `JsonRpcLineTransport`
//! (`packages/sdk/protocol/src/transport.ts`).
//!
//! Frame classification: `id` + `method` is a request, `id` alone is a
//! response, `method` alone is a notification (dropped: the server installs
//! no notification handler). Malformed lines are ignored — no `-32700`/
//! `-32600` frame is ever emitted. Handler failures become `-32603` error
//! responses carrying the error text.
//!
//! Outbound frames leave through one unbounded channel drained by a single
//! writer task, so writes from concurrent request tasks and notification
//! observers stay serialized.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use dsh_protocol::jsonrpc::{
    INTERNAL_ERROR, JsonRpcError, JsonRpcFailure, JsonRpcId, JsonRpcNotification, JsonRpcRequest,
    JsonRpcSuccess, JsonRpcVersion,
};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::error::SdkError;

/// Boxed future of a request handler (`dsh-events` alias, same shape).
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// The installed request handler: method and normalized params object in,
/// result value or handler failure out.
pub type RequestHandler = Arc<
    dyn Fn(String, Map<String, Value>) -> BoxFuture<'static, Result<Value, SdkError>> + Send + Sync,
>;

/// Failure of an outbound request (`JsonRpcResponseError` and the terminal
/// transport failures).
#[derive(Debug, Clone, PartialEq, Error)]
pub enum PeerError {
    /// The transport was closed (local `close` or teardown).
    #[error("JSON-RPC transport closed")]
    Closed,
    /// The input side ended; pending requests will never be answered.
    #[error("JSON-RPC input closed")]
    InputClosed,
    /// The outgoing frame could not be serialized or queued.
    #[error("JSON-RPC request failed to reach the transport: {0}")]
    Write(String),
    /// The peer answered with an error frame.
    #[error("{message}")]
    Response {
        /// The wire error code, when the peer sent one.
        code: Option<i64>,
        /// The wire error message.
        message: String,
        /// The structured error payload, verbatim.
        data: Option<Value>,
    },
}

struct PeerInner {
    out: Mutex<Option<mpsc::UnboundedSender<String>>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value, PeerError>>>>,
    failure: Mutex<Option<PeerError>>,
    handler: RequestHandler,
    closed: watch::Sender<bool>,
}

/// One JSON-RPC endpoint: request/response correlation, notification sends,
/// and inbound frame classification. Cheap to clone.
pub struct JsonRpcPeer {
    inner: Arc<PeerInner>,
}

struct PendingRequest<'a> {
    peer: &'a JsonRpcPeer,
    id: &'a str,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        lock(&self.peer.inner.pending).remove(self.id);
    }
}

impl Clone for JsonRpcPeer {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

fn lock<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Normalize a JSON-RPC `params` value to a plain object (arrays and scalars
/// collapse to `{}`, as `objectParams` does in TS).
fn object_params(params: Option<&Value>) -> Map<String, Value> {
    match params {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

/// The pending-map key of one id: strings stay verbatim, numbers stringify.
fn id_key(id: &JsonRpcId) -> String {
    match id {
        JsonRpcId::Number(number) => number.to_string(),
        JsonRpcId::String(text) => text.clone(),
    }
}

impl JsonRpcPeer {
    /// A peer with the given request handler; the receiver yields serialized
    /// outbound frames (without the line terminator) for the transport's
    /// writer task.
    pub fn new(handler: RequestHandler) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (closed, _) = watch::channel(false);
        let peer = Self {
            inner: Arc::new(PeerInner {
                out: Mutex::new(Some(tx)),
                pending: Mutex::new(HashMap::new()),
                failure: Mutex::new(None),
                handler,
                closed,
            }),
        };
        (peer, rx)
    }

    fn failure(&self) -> Option<PeerError> {
        lock(&self.inner.failure).clone()
    }

    fn send_serialized<T: serde::Serialize>(&self, frame: &T) -> Result<(), PeerError> {
        let text =
            serde_json::to_string(frame).map_err(|error| PeerError::Write(error.to_string()))?;
        let sender = lock(&self.inner.out).clone();
        match sender {
            Some(tx) => tx.send(text).map_err(|_| PeerError::Closed),
            None => Err(PeerError::Closed),
        }
    }

    /// Send a request and await its response (`request`). The id shape is
    /// `req_<uuid without dashes>`, as in TS.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, PeerError> {
        if let Some(failure) = self.failure() {
            return Err(failure);
        }
        let id = format!("req_{}", uuid::Uuid::new_v4().simple());
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.pending).insert(id.clone(), tx);
        let _pending = PendingRequest {
            peer: self,
            id: &id,
        };
        let frame = JsonRpcRequest {
            jsonrpc: JsonRpcVersion::Expected,
            id: JsonRpcId::String(id.clone()),
            method: method.to_string(),
            params: Some(params),
        };
        self.send_serialized(&frame)?;
        rx.await.unwrap_or(Err(PeerError::Closed))
    }

    /// Send a notification (`notify`); a closed transport drops it silently.
    pub fn notify(&self, method: &str, params: Option<Value>) {
        let frame = JsonRpcNotification {
            jsonrpc: JsonRpcVersion::Expected,
            method: method.to_string(),
            params,
        };
        if let Err(error) = self.send_serialized(&frame) {
            tracing::trace!("notification {method} dropped: {error}");
        }
    }

    /// Classify and dispatch one inbound frame (one input line, or one
    /// WebSocket text message).
    pub fn process_incoming(&self, text: &str) {
        let line = text.trim();
        if line.is_empty() {
            return;
        }
        // Only JSON syntax errors end here; malformed peer lines are ignored.
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let Some(frame) = message.as_object() else {
            return;
        };
        // A fractional id number fits neither JsonRpcId arm; TS would treat it
        // as a response. Such frames are dropped here (no live sender uses
        // fractional ids).
        let id = frame
            .get("id")
            .and_then(|value| serde_json::from_value::<JsonRpcId>(value.clone()).ok());
        let method = frame
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string);
        match (id, method) {
            (Some(id), Some(method)) => {
                self.handle_request_frame(id, method, object_params(frame.get("params")));
            }
            (Some(id), None) => self.handle_response_frame(id, frame),
            (None, Some(_)) | (None, None) => {}
        }
    }

    fn handle_request_frame(&self, id: JsonRpcId, method: String, params: Map<String, Value>) {
        let peer = self.clone();
        tokio::spawn(async move {
            let is_shutdown = method == "shutdown";
            let result = (peer.inner.handler)(method, params).await;
            let written = match result {
                Ok(value) => peer.send_serialized(&JsonRpcSuccess {
                    jsonrpc: JsonRpcVersion::Expected,
                    id,
                    result: value,
                }),
                Err(error) => peer.send_serialized(&JsonRpcFailure {
                    jsonrpc: JsonRpcVersion::Expected,
                    id,
                    error: JsonRpcError {
                        code: INTERNAL_ERROR,
                        message: error.to_string(),
                        data: None,
                    },
                }),
            };
            if let Err(error) = written {
                tracing::warn!("JSON-RPC response could not be written: {error}");
            }
            // The shutdown response is queued before the channel closes, so
            // the writer still drains it (FIFO) before the transport ends.
            if is_shutdown {
                peer.close();
            }
        });
    }

    fn handle_response_frame(&self, id: JsonRpcId, frame: &Map<String, Value>) {
        let waiter = lock(&self.inner.pending).remove(&id_key(&id));
        let Some(waiter) = waiter else {
            return;
        };
        if let Some(error) = frame.get("error").and_then(Value::as_object) {
            let _ = waiter.send(Err(PeerError::Response {
                code: error.get("code").and_then(Value::as_i64),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("JSON-RPC error")
                    .to_string(),
                data: error.get("data").cloned(),
            }));
            return;
        }
        let _ = waiter.send(Ok(frame.get("result").cloned().unwrap_or(Value::Null)));
    }

    /// Reject every pending waiter with `error` (first failure sticks for
    /// later requests) and signal closure watchers.
    fn fail_all(&self, error: PeerError) {
        lock(&self.inner.failure).get_or_insert_with(|| error.clone());
        let pending = std::mem::take(&mut *lock(&self.inner.pending));
        for (_, waiter) in pending {
            let _ = waiter.send(Err(error.clone()));
        }
        // send_replace stores unconditionally: a `closed()` watcher created
        // after the close still observes the terminal state (watch's `send`
        // drops the value when no receiver exists yet).
        self.inner.closed.send_replace(true);
    }

    /// Detach the transport: pending and future outbound requests fail, the
    /// writer channel closes (queued frames still drain), watchers wake.
    pub fn close(&self) {
        self.fail_all(PeerError::Closed);
        lock(&self.inner.out).take();
    }

    /// The input side ended (`onInputEnd`): pending requests fail; outbound
    /// writes remain possible until [`Self::close`].
    pub fn input_closed(&self) {
        self.fail_all(PeerError::InputClosed);
    }

    /// Resolves once the transport closed.
    pub async fn closed(&self) {
        let mut watcher = self.inner.closed.subscribe();
        while !*watcher.borrow() {
            if watcher.changed().await.is_err() {
                return;
            }
        }
    }

    /// Whether the transport observed a terminal failure or a close.
    pub fn is_closed(&self) -> bool {
        *self.inner.closed.borrow()
    }

    /// Whether this peer shares state with `other` (attachment identity).
    pub fn same(&self, other: &JsonRpcPeer) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

/// Drain serialized frames to a byte sink, one line per frame (`write`).
pub fn spawn_line_writer<W>(
    writer: W,
    mut frames: mpsc::UnboundedReceiver<String>,
) -> JoinHandle<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut writer = writer;
        while let Some(frame) = frames.recv().await {
            let mut line = frame.into_bytes();
            line.push(b'\n');
            if let Err(error) = writer.write_all(&line).await {
                tracing::warn!("JSON-RPC frame write failed: {error}");
                return;
            }
            if let Err(error) = writer.flush().await {
                tracing::warn!("JSON-RPC flush failed: {error}");
                return;
            }
        }
    })
}
