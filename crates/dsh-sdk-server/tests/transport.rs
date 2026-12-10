//! Line-transport unit tests: frame classification, response correlation,
//! failure propagation, and shutdown close (`JsonRpcLineTransport` parity).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dsh_sdk_server::error::SdkError;
use dsh_sdk_server::transport::{JsonRpcPeer, PeerError, RequestHandler};
use serde_json::{Value, json};
use tokio::sync::mpsc;

const TIMEOUT: Duration = Duration::from_secs(10);

fn echo_handler() -> RequestHandler {
    Arc::new(|method, params| {
        Box::pin(async move {
            if method == "ping" {
                return Ok(json!({ "echo": params }));
            }
            Err(SdkError::UnknownMethod(method))
        })
    })
}

async fn recv_frame(frames: &mut mpsc::UnboundedReceiver<String>) -> Value {
    let text = tokio::time::timeout(TIMEOUT, frames.recv())
        .await
        .expect("frame arrives")
        .expect("frame channel open");
    serde_json::from_str(&text).expect("frame parses")
}

#[tokio::test]
async fn request_produces_a_success_frame() {
    let (peer, mut frames) = JsonRpcPeer::new(echo_handler());
    peer.process_incoming(r#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{"a":1}}"#);
    let frame = recv_frame(&mut frames).await;
    assert_eq!(
        frame,
        json!({"jsonrpc": "2.0", "id": 7, "result": {"echo": {"a": 1}}})
    );
}

#[tokio::test]
async fn string_ids_stay_strings() {
    let (peer, mut frames) = JsonRpcPeer::new(echo_handler());
    peer.process_incoming(r#"{"jsonrpc":"2.0","id":"abc-1","method":"ping"}"#);
    let frame = recv_frame(&mut frames).await;
    assert_eq!(frame["id"], json!("abc-1"));
}

#[tokio::test]
async fn handler_failure_becomes_an_internal_error_frame() {
    let (peer, mut frames) = JsonRpcPeer::new(echo_handler());
    peer.process_incoming(r#"{"jsonrpc":"2.0","id":3,"method":"bogus/method"}"#);
    let frame = recv_frame(&mut frames).await;
    assert_eq!(
        frame,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": {
                "code": -32603,
                "message": "unknown DeepSeek Harness SDK runtime method: bogus/method",
            },
        })
    );
}

#[tokio::test]
async fn notifications_and_malformed_lines_are_dropped() {
    let calls = Arc::new(AtomicUsize::new(0));
    let handler: RequestHandler = {
        let calls = Arc::clone(&calls);
        Arc::new(move |_method, _params| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Value::Null) })
        })
    };
    let (peer, mut frames) = JsonRpcPeer::new(handler);
    peer.process_incoming(r#"{"jsonrpc":"2.0","method":"session.event","params":{}}"#);
    peer.process_incoming("this is not json");
    peer.process_incoming(r#"["a","batch","is","ignored"]"#);
    peer.process_incoming("");
    // Notifications never reach the handler and never produce frames.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(frames.try_recv().is_err());
}

#[tokio::test]
async fn outbound_requests_correlate_responses_by_id() {
    let (peer, mut frames) = JsonRpcPeer::new(echo_handler());
    let request = tokio::spawn({
        let peer = peer.clone();
        async move {
            peer.request("approval/request", json!({ "toolName": "bash" }))
                .await
        }
    });
    let frame = recv_frame(&mut frames).await;
    assert_eq!(frame["method"], json!("approval/request"));
    let id = frame["id"].as_str().expect("string id").to_string();
    assert!(
        id.starts_with("req_"),
        "request ids carry the req_ prefix: {id}"
    );
    peer.process_incoming(&format!(
        r#"{{"jsonrpc":"2.0","id":"{id}","result":{{"outcome":"allowed-once"}}}}"#
    ));
    let result = tokio::time::timeout(TIMEOUT, request)
        .await
        .expect("request joins")
        .expect("request task")
        .expect("request succeeds");
    assert_eq!(result, json!({ "outcome": "allowed-once" }));
}

#[tokio::test]
async fn error_responses_surface_as_peer_errors() {
    let (peer, mut frames) = JsonRpcPeer::new(echo_handler());
    let request = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("approval/request", json!({})).await }
    });
    let frame = recv_frame(&mut frames).await;
    let id = frame["id"].as_str().expect("string id");
    peer.process_incoming(&format!(
        r#"{{"jsonrpc":"2.0","id":"{id}","error":{{"code":-32603,"message":"client says no"}}}}"#
    ));
    let error = tokio::time::timeout(TIMEOUT, request)
        .await
        .expect("request joins")
        .expect("request task")
        .expect_err("request fails");
    assert_eq!(
        error,
        PeerError::Response {
            code: Some(-32603),
            message: "client says no".to_string(),
            data: None,
        }
    );
}

#[tokio::test]
async fn responses_without_a_pending_request_are_ignored() {
    let (peer, _frames) = JsonRpcPeer::new(echo_handler());
    peer.process_incoming(r#"{"jsonrpc":"2.0","id":"req_unknown","result":{}}"#);
    assert!(!peer.is_closed());
}

#[tokio::test]
async fn close_fails_pending_and_future_requests() {
    let (peer, mut frames) = JsonRpcPeer::new(echo_handler());
    let request = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("approval/request", json!({})).await }
    });
    let frame = recv_frame(&mut frames).await;
    assert!(frame["id"].as_str().is_some());
    peer.close();
    let error = tokio::time::timeout(TIMEOUT, request)
        .await
        .expect("request joins")
        .expect("request task")
        .expect_err("pending request fails");
    assert_eq!(error, PeerError::Closed);
    let error = peer
        .request("approval/request", json!({}))
        .await
        .expect_err("closed peer rejects new requests");
    assert_eq!(error, PeerError::Closed);
}

#[tokio::test]
async fn shutdown_answers_then_closes_the_transport() {
    let (peer, mut frames) = JsonRpcPeer::new(echo_handler());
    peer.process_incoming(r#"{"jsonrpc":"2.0","id":9,"method":"shutdown"}"#);
    // The handler has no "shutdown" route here; what matters is the ordering:
    // the response frame is queued before the transport closes.
    let frame = recv_frame(&mut frames).await;
    assert_eq!(frame["id"], json!(9));
    tokio::time::timeout(TIMEOUT, peer.closed())
        .await
        .expect("the transport closes");
    assert!(peer.is_closed());
}

#[tokio::test]
async fn input_closed_fails_pending_requests_but_keeps_writes_open() {
    let (peer, mut frames) = JsonRpcPeer::new(echo_handler());
    let request = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("approval/request", json!({})).await }
    });
    let _frame = recv_frame(&mut frames).await;
    peer.input_closed();
    let error = tokio::time::timeout(TIMEOUT, request)
        .await
        .expect("request joins")
        .expect("request task")
        .expect_err("pending request fails");
    assert_eq!(error, PeerError::InputClosed);
    // Outbound frames still flow (the server may finish in-flight answers).
    peer.process_incoming(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
    let frame = recv_frame(&mut frames).await;
    assert_eq!(frame["id"], json!(1));
}
