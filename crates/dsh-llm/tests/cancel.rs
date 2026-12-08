//! Tests of the cancellable stream engine: cancellation, idle timeout, and
//! transport failure handling (`engine` over a channel byte source).

use std::time::Duration;

use dsh_llm::LlmError;
use dsh_llm::deepseek::{ChannelBytes, StreamTranslator, run_stream};
use dsh_llm::error::codes;
use dsh_protocol::llm::StreamChunk;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Renders provider events as one SSE byte payload.
fn sse(events: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for event in events {
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message");
        out.push_str("event: ");
        out.push_str(event_type);
        out.push('\n');
        out.push_str("data: ");
        out.push_str(&serde_json::to_string(event).expect("event serializes"));
        out.push_str("\n\n");
    }
    out.into_bytes()
}

fn text_turn_events() -> Vec<Value> {
    vec![
        serde_json::json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "output_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        serde_json::json!({"type": "message_stop"}),
    ]
}

type SourceChannel = mpsc::Receiver<Option<Result<Vec<u8>, LlmError>>>;

fn spawn_stream(
    source_rx: SourceChannel,
    idle: Duration,
    cancel: CancellationToken,
) -> (
    tokio::task::JoinHandle<()>,
    mpsc::Receiver<Result<StreamChunk, LlmError>>,
) {
    let (tx, rx) = mpsc::channel(64);
    let handle = tokio::spawn(async move {
        let mut source = ChannelBytes(source_rx);
        run_stream(&mut source, StreamTranslator::new("m"), idle, &cancel, &tx).await;
    });
    (handle, rx)
}

async fn drain(
    handle: tokio::task::JoinHandle<()>,
    mut rx: mpsc::Receiver<Result<StreamChunk, LlmError>>,
) -> Vec<Result<StreamChunk, LlmError>> {
    let mut items = Vec::new();
    while let Some(item) = rx.recv().await {
        items.push(item);
    }
    handle.await.expect("stream task");
    items
}

#[tokio::test]
async fn full_sse_stream_finishes_without_failures() {
    let (src_tx, src_rx) = mpsc::channel(8);
    src_tx
        .send(Some(Ok(sse(&text_turn_events()))))
        .await
        .expect("send bytes");
    drop(src_tx);
    let (handle, rx) = spawn_stream(src_rx, Duration::from_secs(30), CancellationToken::new());
    let items = drain(handle, rx).await;
    for item in &items {
        assert!(item.is_ok(), "expected no failure, got {item:?}");
    }
    assert!(matches!(
        items.last(),
        Some(Ok(StreamChunk::Finish {
            reason: dsh_protocol::llm::FinishReason::Stop,
            ..
        }))
    ));
}

#[tokio::test]
async fn cancellation_mid_stream_aborts() {
    let (src_tx, src_rx) = mpsc::channel(8);
    let cancel = CancellationToken::new();
    let (handle, rx) = spawn_stream(src_rx, Duration::from_secs(30), cancel.clone());
    src_tx
        .send(Some(Ok(sse(&text_turn_events()[..1]))))
        .await
        .expect("send bytes");
    // Keep the source open; cancel while a read is outstanding, so the
    // cancellation branch wins the fused select deterministically.
    cancel.cancel();
    let items = drain(handle, rx).await;
    drop(src_tx);
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("cancel must fail terminally");
    assert_eq!(error.code(), codes::ABORTED);
    assert_eq!(error.message(), "DeepSeek Messages request aborted");
}

#[tokio::test]
async fn cancellation_before_the_first_read_aborts() {
    let (_src_tx, src_rx) = mpsc::channel(8);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let (handle, rx) = spawn_stream(src_rx, Duration::from_secs(30), cancel);
    let items = drain(handle, rx).await;
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("cancel must fail terminally");
    assert_eq!(error.code(), codes::ABORTED);
}

#[tokio::test]
async fn idle_timeout_fires_without_bytes() {
    let (src_tx, src_rx) = mpsc::channel(8);
    let (handle, rx) = spawn_stream(src_rx, Duration::from_millis(50), CancellationToken::new());
    let items = tokio::time::timeout(Duration::from_secs(10), drain(handle, rx))
        .await
        .expect("idle timeout must fire");
    drop(src_tx);
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("idle must fail terminally");
    assert_eq!(error.code(), codes::TIMEOUT);
    assert_eq!(error.message(), "DeepSeek Messages stream idle timeout");
}

#[tokio::test]
async fn transport_failure_passes_through() {
    let (src_tx, src_rx) = mpsc::channel(8);
    src_tx
        .send(Some(Err(LlmError::new("socket broke", codes::TRANSPORT))))
        .await
        .expect("send failure");
    drop(src_tx);
    let (handle, rx) = spawn_stream(src_rx, Duration::from_secs(30), CancellationToken::new());
    let items = drain(handle, rx).await;
    assert_eq!(items.len(), 1);
    let error = items[0]
        .as_ref()
        .expect_err("transport failure must surface");
    assert_eq!(error.code(), codes::TRANSPORT);
    assert_eq!(error.message(), "socket broke");
}

#[tokio::test]
async fn in_band_error_event_is_terminal() {
    let (src_tx, src_rx) = mpsc::channel(8);
    let bytes = sse(&[serde_json::json!({
        "type": "error",
        "error": {"type": "rate_limit_error", "message": "slow down"}
    })]);
    src_tx.send(Some(Ok(bytes))).await.expect("send bytes");
    drop(src_tx);
    let (handle, rx) = spawn_stream(src_rx, Duration::from_secs(30), CancellationToken::new());
    let items = drain(handle, rx).await;
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("in-band error must surface");
    assert_eq!(error.code(), codes::RATE_LIMIT);
    assert_eq!(error.message(), "slow down");
}

#[tokio::test]
async fn stream_closed_before_message_stop_is_terminal() {
    let (src_tx, src_rx) = mpsc::channel(8);
    src_tx
        .send(Some(Ok(sse(&text_turn_events()[..1]))))
        .await
        .expect("send bytes");
    drop(src_tx);
    let (handle, rx) = spawn_stream(src_rx, Duration::from_secs(30), CancellationToken::new());
    let items = drain(handle, rx).await;
    assert_eq!(items.len(), 1);
    let error = items[0].as_ref().expect_err("early close must fail");
    assert_eq!(error.code(), codes::STREAM_CLOSED);
}
