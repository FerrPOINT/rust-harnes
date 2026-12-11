//! Stdio client behaviour against the fixture server re-running this test
//! binary (`DSH_MCP_STDIO_FIXTURE`): happy path, server errors, spawn
//! failure, timeouts, and post-close calls.

mod common;

use dsh_mcp::{McpClient, McpError, ServerConfig, StdioConfig};
use serde_json::json;

use common::{is_stdio_fixture, stdio_fixture_command, stdio_fixture_main};

/// Entry point of the spawned fixture process; on the harness's own pass this
/// test returns immediately.
#[test]
fn stdio_fixture_server() {
    if is_stdio_fixture() {
        stdio_fixture_main();
    }
}

fn stdio_config() -> ServerConfig {
    let (command, args) = stdio_fixture_command();
    let mut env = std::collections::BTreeMap::new();
    env.insert(common::STDIO_FIXTURE_ENV.to_string(), "1".to_string());
    ServerConfig::Stdio(StdioConfig {
        server_name: "srv".to_string(),
        command,
        args,
        env,
        cwd: None,
        tool_call_timeout_ms: 5_000,
        startup_timeout_ms: Some(10_000),
        close_timeout_ms: 1_000,
        max_instruction_bytes: 32_768,
    })
}

#[tokio::test]
async fn happy_path() {
    let client = McpClient::connect(&stdio_config()).await.expect("connect");
    {
        let handshake = client.handshake();
        let handshake = handshake.as_ref().expect("handshake");
        assert_eq!(handshake.server_info.name, "stdio-fixture");
    }
    let tools = client.list_tools().await.expect("tools/list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "ping");
    let result = client.call_tool("ping", json!({})).await.expect("call");
    assert_eq!(
        json!(result.content),
        json!([{"type": "text", "text": "pong"}])
    );
    client.ping().await.expect("ping()");
    client.close().await.expect("close");
}

#[tokio::test]
async fn is_error_result_is_reported_not_thrown() {
    let client = McpClient::connect(&stdio_config()).await.expect("connect");
    let result = client
        .call_tool("ping", json!({"fail": true}))
        .await
        .expect("call");
    assert_eq!(result.is_error, Some(true));
    client.close().await.expect("close");
}

#[tokio::test]
async fn unknown_tool_is_a_json_rpc_error() {
    let client = McpClient::connect(&stdio_config()).await.expect("connect");
    match client.call_tool("nope", json!({})).await {
        Err(McpError::Rpc { code, .. }) => assert_eq!(code, -32602),
        other => panic!("expected Rpc error, got {other:?}"),
    }
    client.close().await.expect("close");
}

#[tokio::test]
async fn spawn_failure_is_typed_unavailable() {
    let mut config = stdio_config();
    if let ServerConfig::Stdio(stdio) = &mut config {
        stdio.command = "/nonexistent/dsh-mcp-no-such-server".to_string();
    }
    match McpClient::connect(&config).await {
        Err(McpError::Unavailable { .. }) => {}
        Ok(_) => panic!("expected Unavailable, got a client"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn slow_tool_call_trips_the_call_timeout() {
    let mut config = stdio_config();
    if let ServerConfig::Stdio(stdio) = &mut config {
        stdio.tool_call_timeout_ms = 150;
    }
    let client = McpClient::connect(&config).await.expect("connect");
    match client.call_tool("ping", json!({"sleep_ms": 2000})).await {
        Err(McpError::Timeout { timeout_ms, .. }) => assert_eq!(timeout_ms, 150),
        Ok(_) => panic!("expected Timeout, got a result"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }
    client.close().await.expect("close");
}

#[tokio::test]
async fn calls_after_close_report_connection_closed() {
    let client = McpClient::connect(&stdio_config()).await.expect("connect");
    client.close().await.expect("close");
    match client.call_tool("ping", json!({})).await {
        Err(McpError::ConnectionClosed { .. }) => {}
        Ok(_) => panic!("expected ConnectionClosed, got a result"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }
}
