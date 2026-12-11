//! Streamable HTTP client behaviour against the in-process fixture (a port of
//! the TS `http-fixture.ts` scenarios): happy path over JSON and SSE framing,
//! sessions, server errors, an unreachable endpoint, and timeouts.

mod common;

use dsh_mcp::{McpClient, McpError, ServerConfig, StreamableHttpConfig};
use serde_json::json;

use common::{FixtureOptions, start_http_fixture};

fn http_config(url: &str) -> ServerConfig {
    ServerConfig::StreamableHttp(StreamableHttpConfig {
        server_name: "srv".to_string(),
        url: url.to_string(),
        headers: Default::default(),
        tool_call_timeout_ms: 5_000,
        startup_timeout_ms: Some(5_000),
        close_timeout_ms: 1_000,
        max_instruction_bytes: 32_768,
    })
}

async fn assert_happy_path(options: FixtureOptions) {
    let fixture = start_http_fixture(options).await;
    let client = McpClient::connect(&http_config(&fixture.url))
        .await
        .expect("connect");
    {
        let handshake = client.handshake();
        let handshake = handshake.as_ref().expect("handshake");
        assert_eq!(handshake.server_info.name, "http-fixture");
        assert_eq!(handshake.protocol_version, dsh_mcp::PROTOCOL_VERSION);
    }
    assert!(client.supports_tools());
    let tools = client.list_tools().await.expect("tools/list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "ping");
    assert_eq!(tools[0].description.as_deref(), Some("Replies pong."));
    let result = client.call_tool("ping", json!({})).await.expect("ping");
    assert_eq!(result.is_error, None);
    assert_eq!(
        json!(result.content),
        json!([{"type": "text", "text": "pong"}])
    );
    client.ping().await.expect("ping()");
    client.close().await.expect("close");
    fixture.close().await;
}

#[tokio::test]
async fn happy_path_json() {
    assert_happy_path(FixtureOptions::default()).await;
}

#[tokio::test]
async fn happy_path_sse() {
    assert_happy_path(FixtureOptions {
        sse: true,
        ..Default::default()
    })
    .await;
}

#[tokio::test]
async fn happy_path_stateful_sessions() {
    assert_happy_path(FixtureOptions {
        sessions: true,
        ..Default::default()
    })
    .await;
}

#[tokio::test]
async fn is_error_result_is_reported_not_thrown() {
    let fixture = start_http_fixture(FixtureOptions {
        reject_tool_calls: true,
        ..Default::default()
    })
    .await;
    let client = McpClient::connect(&http_config(&fixture.url))
        .await
        .expect("connect");
    let result = client.call_tool("ping", json!({})).await.expect("call");
    assert_eq!(result.is_error, Some(true));
    client.close().await.expect("close");
    fixture.close().await;
}

#[tokio::test]
async fn unknown_tool_is_a_json_rpc_error() {
    let fixture = start_http_fixture(FixtureOptions::default()).await;
    let client = McpClient::connect(&http_config(&fixture.url))
        .await
        .expect("connect");
    match client.call_tool("nope", json!({})).await {
        Err(McpError::Rpc { code, .. }) => assert_eq!(code, -32602),
        other => panic!("expected Rpc error, got {other:?}"),
    }
    client.close().await.expect("close");
    fixture.close().await;
}

#[tokio::test]
async fn unreachable_server_is_typed_unavailable() {
    // A port nobody listens on.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve port");
    let port = listener.local_addr().expect("port").port();
    drop(listener);
    let url = format!("http://127.0.0.1:{port}/mcp");
    match McpClient::connect(&http_config(&url)).await {
        Err(McpError::Unavailable { server, .. }) => assert_eq!(server, "srv"),
        Ok(_) => panic!("expected Unavailable, got a client"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn slow_tool_call_trips_the_call_timeout() {
    let fixture = start_http_fixture(FixtureOptions::default()).await;
    let mut config = http_config(&fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        http.tool_call_timeout_ms = 150;
    }
    let client = McpClient::connect(&config).await.expect("connect");
    match client.call_tool("ping", json!({"sleep_ms": 2000})).await {
        Err(McpError::Timeout {
            operation,
            timeout_ms,
            ..
        }) => {
            assert_eq!(operation, "tool \"ping\"");
            assert_eq!(timeout_ms, 150);
        }
        Ok(_) => panic!("expected Timeout, got a result"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }
    client.close().await.expect("close");
    fixture.close().await;
}

#[tokio::test]
async fn slow_handshake_trips_the_startup_timeout() {
    let fixture = start_http_fixture(FixtureOptions {
        delay: Some(std::time::Duration::from_secs(2)),
        ..Default::default()
    })
    .await;
    let mut config = http_config(&fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        http.startup_timeout_ms = Some(150);
    }
    match McpClient::connect(&config).await {
        Err(McpError::Timeout { timeout_ms, .. }) => assert_eq!(timeout_ms, 150),
        Ok(_) => panic!("expected Timeout, got a result"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }
    fixture.close().await;
}

#[tokio::test]
async fn expired_session_surfaces_the_http_status() {
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        ..Default::default()
    })
    .await;
    let client = McpClient::connect(&http_config(&fixture.url))
        .await
        .expect("connect");
    fixture.expire_sessions();
    match client.call_tool("ping", json!({})).await {
        Err(McpError::Http { status, .. }) => assert_eq!(status, 404),
        Ok(_) => panic!("expected Http 404, got a result"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }
    client.close().await.expect("close");
    fixture.close().await;
}
