//! The streaming core of the DeepSeek provider: one cancellable read loop over
//! a byte source, shared by the reqwest transport and by tests
//! (`DeepSeekAdapter.generate`'s consumption half).

use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use dsh_protocol::llm::StreamChunk;

use crate::deepseek::sse::{SseParser, decode_frame};
use crate::deepseek::translate::StreamTranslator;
use crate::error::{LlmError, codes};

/// A source of response bytes; the reqwest transport implements it over
/// `Response::chunk`, tests over a channel.
#[async_trait]
pub trait ByteSource: Send {
    /// The next byte chunk; `None` ends the stream. A transport failure is a
    /// `Some(Err(_))` item.
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, LlmError>>;
}

/// Byte source over a reqwest streaming response; dropping it closes the
/// socket.
pub(crate) struct ResponseByteSource {
    response: reqwest::Response,
}

impl ResponseByteSource {
    pub(crate) fn new(response: reqwest::Response) -> Self {
        Self { response }
    }
}

#[async_trait]
impl ByteSource for ResponseByteSource {
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, LlmError>> {
        match self.response.chunk().await {
            Ok(Some(bytes)) => Some(Ok(bytes.to_vec())),
            Ok(None) => None,
            Err(error) => Some(Err(transport_failed(error))),
        }
    }
}

/// Byte source over a channel, for tests (`None` items end the stream, as does
/// closing the channel).
pub struct ChannelBytes(pub mpsc::Receiver<Option<Result<Vec<u8>, LlmError>>>);

#[async_trait]
impl ByteSource for ChannelBytes {
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, LlmError>> {
        self.0.recv().await.flatten()
    }
}

/// The request-aborted terminal failure.
pub(crate) fn aborted() -> LlmError {
    LlmError::new("DeepSeek Messages request aborted", codes::ABORTED)
}

/// The idle-timeout terminal failure.
pub(crate) fn idle_timeout() -> LlmError {
    LlmError::new("DeepSeek Messages stream idle timeout", codes::TIMEOUT)
}

/// The transport terminal failure, keeping the reqwest cause.
pub(crate) fn transport_failed(error: reqwest::Error) -> LlmError {
    LlmError::new("DeepSeek Messages transport failed", codes::TRANSPORT).with_source(error)
}

/// How one awaited read settled.
pub(crate) enum Wait<T> {
    /// The read resolved.
    Value(T),
    /// The per-read idle budget elapsed.
    Timeout,
    /// The call's cancellation token fired.
    Cancelled,
}

/// Waits one read with the idle watchdog and cancellation fused (the TS
/// `idleWatchdog` + abort-signal pair).
pub(crate) async fn wait<F, T>(idle: Duration, cancel: &CancellationToken, read: F) -> Wait<T>
where
    F: std::future::IntoFuture<Output = T>,
{
    tokio::select! {
        () = cancel.cancelled() => Wait::Cancelled,
        result = tokio::time::timeout(idle, read) => match result {
            Err(_elapsed) => Wait::Timeout,
            Ok(value) => Wait::Value(value),
        },
    }
}

/// Sends one item; returns false when the receiver is gone.
pub(crate) async fn send_item(
    tx: &mpsc::Sender<Result<StreamChunk, LlmError>>,
    item: Result<StreamChunk, LlmError>,
) -> bool {
    tx.send(item).await.is_ok()
}

/// Sends one terminal failure.
pub(crate) async fn send_error(tx: &mpsc::Sender<Result<StreamChunk, LlmError>>, error: LlmError) {
    let _ = tx.send(Err(error)).await;
}

/// Runs the SSE consumption loop: bytes → frames → events → stream items. A
/// terminal `Err` item ends the loop; so do source end, cancellation, and the
/// idle timeout.
pub async fn run_stream(
    source: &mut (impl ByteSource + ?Sized),
    mut translator: StreamTranslator,
    idle: Duration,
    cancel: &CancellationToken,
    tx: &mpsc::Sender<Result<StreamChunk, LlmError>>,
) {
    let mut parser = SseParser::new();
    loop {
        let chunk = match wait(idle, cancel, source.next_chunk()).await {
            Wait::Cancelled => {
                send_error(tx, aborted()).await;
                return;
            }
            Wait::Timeout => {
                send_error(tx, idle_timeout()).await;
                return;
            }
            Wait::Value(chunk) => chunk,
        };
        let bytes = match chunk {
            None => {
                for item in translator.finish() {
                    if !send_item(tx, item).await {
                        return;
                    }
                }
                return;
            }
            Some(Err(error)) => {
                send_error(tx, error).await;
                return;
            }
            Some(Ok(bytes)) => bytes,
        };
        for frame in parser.push(&bytes) {
            let event = match decode_frame(&frame) {
                Ok(event) => event,
                Err(error) => {
                    send_error(tx, error).await;
                    return;
                }
            };
            for item in translator.push(&event) {
                let terminal = item.is_err();
                if !send_item(tx, item).await || terminal {
                    return;
                }
            }
        }
    }
}
