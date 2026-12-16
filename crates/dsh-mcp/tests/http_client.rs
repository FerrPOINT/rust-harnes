//! Streamable HTTP client behaviour against the in-process fixture (a port of
//! the TS `http-fixture.ts` scenarios): happy path over JSON and SSE framing,
//! sessions, server errors, an unreachable endpoint, and timeouts.

mod common;

use dsh_config::Credentials;
use dsh_mcp::{McpClient, McpError, ServerConfig, StreamableHttpConfig};
use dsh_mcp::{ProbeOptions, ProbeStage, probe};
use dsh_tools::CancelToken;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

use common::{FixtureOptions, NegotiationFixture, lock, start_http_fixture};

fn http_config(url: &str) -> ServerConfig {
    ServerConfig::StreamableHttp(StreamableHttpConfig {
        server_name: "srv".to_string(),
        url: url.to_string(),
        headers: Default::default(),
        oauth: None,
        tool_call_timeout_ms: 5_000,
        startup_timeout_ms: Some(5_000),
        close_timeout_ms: 1_000,
        max_instruction_bytes: 32_768,
        reconnect: Default::default(),
        tool_loading: Default::default(),
        catalog_description_max_length: 160,
        expand_templates: false,
        protocol_version: Default::default(),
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
        assert_eq!(handshake.server_info.as_ref().unwrap().name, "http-fixture");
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
async fn initialize_offers_latest_revision_and_uses_the_peers_supported_selection() {
    let negotiation = Arc::new(NegotiationFixture {
        selected: "2025-06-18",
        requests: Default::default(),
    });
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        negotiation: Some(Arc::clone(&negotiation)),
        ..Default::default()
    })
    .await;
    let client = McpClient::connect(&http_config(&fixture.url))
        .await
        .unwrap();
    assert_eq!(
        client.handshake().as_ref().unwrap().protocol_version,
        "2025-06-18"
    );
    client.list_tools().await.unwrap();
    client.close().await.unwrap();
    {
        let requests = lock(&negotiation.requests);
        assert_eq!(
            requests
                .iter()
                .map(|request| request.method.as_str())
                .collect::<Vec<_>>(),
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "DELETE"
            ]
        );
        assert_eq!(requests[0].offered.as_deref(), Some("2025-11-25"));
        assert_eq!(requests[0].header, None);
        for request in &requests[1..] {
            assert_eq!(request.header.as_deref(), Some("2025-06-18"));
        }
    }
    assert_eq!(fixture.session_count(), 0);
    fixture.close().await;
}

#[tokio::test]
async fn rejected_revision_closes_issued_session_without_initializing_it() {
    let negotiation = Arc::new(NegotiationFixture {
        selected: "2026-07-28",
        requests: Default::default(),
    });
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        negotiation: Some(Arc::clone(&negotiation)),
        ..Default::default()
    })
    .await;
    let result = McpClient::connect(&http_config(&fixture.url)).await;
    assert!(matches!(
        result,
        Err(McpError::Protocol { operation, reason, .. })
            if operation == "initialize" && reason.contains("unsupported MCP protocol version")
    ));
    {
        let requests = lock(&negotiation.requests);
        assert_eq!(
            requests
                .iter()
                .map(|request| request.method.as_str())
                .collect::<Vec<_>>(),
            ["initialize", "DELETE"]
        );
        assert!(requests.iter().all(|request| request.header.is_none()));
    }
    assert_eq!(fixture.session_count(), 0);
    fixture.close().await;
}

#[tokio::test]
async fn close_uses_the_configured_deadline_when_a_stateful_server_stalls() {
    use std::time::Duration;

    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        close_delay: Some(Duration::from_secs(3)),
        ..Default::default()
    })
    .await;
    let mut config = http_config(&fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        http.close_timeout_ms = 100;
    }
    let client = McpClient::connect(&config).await.expect("connect");
    tokio::time::timeout(Duration::from_secs(1), client.close())
        .await
        .expect("close did not wait for the full server delay")
        .expect("best-effort close");
    fixture.close().await;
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
async fn expired_stateful_session_is_distinguished_from_an_http_error() {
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
        Err(McpError::SessionExpired { .. }) => {}
        other => panic!("expected explicit session refusal, got {other:?}"),
    }
    client.close().await.expect("close");
    fixture.close().await;
}

#[tokio::test]
async fn probe_pages_and_closes_only_its_own_http_session() {
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        tool_pages: vec![vec!["ping"], vec!["status", "search"]],
        ..Default::default()
    })
    .await;
    let config = http_config(&fixture.url);
    let live = McpClient::connect(&config).await.unwrap();
    let credentials = Arc::new(Credentials::inherited());
    let cancel = CancelToken::new();
    for (options, names, truncated) in [
        (
            ProbeOptions::default(),
            vec!["ping", "status", "search"],
            false,
        ),
        (
            ProbeOptions {
                max_pages: 1,
                ..Default::default()
            },
            vec!["ping"],
            true,
        ),
        (
            ProbeOptions {
                max_tool_names: 2,
                ..Default::default()
            },
            vec!["ping", "status"],
            true,
        ),
        (
            ProbeOptions {
                max_tool_names: 3,
                ..Default::default()
            },
            vec!["ping", "status", "search"],
            false,
        ),
    ] {
        let report = probe(&config, credentials.clone(), options, &cancel)
            .await
            .unwrap();
        assert!(report.ok && report.close_confirmed);
        assert!(report.cleanup_error.is_none());
        let output = serde_json::to_value(report).unwrap();
        assert_eq!(output["serverInfo"]["name"], "http-fixture");
        assert_eq!(output["toolNames"], json!(names));
        assert_eq!(output["truncated"], truncated);
        assert!(output.get("stage").is_none());
        assert_eq!(fixture.session_count(), 1);
        assert!(common::lock(&fixture.calls).is_empty());
    }
    live.ping().await.unwrap();
    live.close().await.unwrap();
    assert_eq!(fixture.session_count(), 0);
    fixture.close().await;
}

#[tokio::test]
async fn probe_closes_a_session_after_listing_timeout_and_abort() {
    let list_started = Arc::new(tokio::sync::Notify::new());
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        list_delay: Some(Duration::from_secs(3)),
        list_started: Some(list_started.clone()),
        ..Default::default()
    })
    .await;
    let mut config = http_config(&fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        // A probe owns its whole request budget, independent of mount startup.
        http.startup_timeout_ms = Some(1);
    }
    let credentials = Arc::new(Credentials::inherited());
    let cancel = CancelToken::new();
    let budget = ProbeOptions {
        timeout: Duration::from_secs(1),
        ..Default::default()
    };
    let (timeout, ()) = tokio::join!(
        probe(&config, credentials.clone(), budget, &cancel),
        async {
            tokio::time::timeout(Duration::from_secs(2), list_started.notified())
                .await
                .unwrap();
        },
    );
    let timeout = timeout.unwrap();
    assert!(!timeout.ok && timeout.close_confirmed);
    assert_eq!(timeout.stage, Some(ProbeStage::List));
    assert!(timeout.message.unwrap().contains("timed out"));
    assert_eq!(fixture.session_count(), 0);

    let (aborted, ()) = tokio::join!(
        probe(
            &config,
            credentials.clone(),
            ProbeOptions::default(),
            &cancel
        ),
        async {
            tokio::time::timeout(Duration::from_secs(2), list_started.notified())
                .await
                .unwrap();
            cancel.cancel();
        },
    );
    let aborted = aborted.unwrap();
    assert!(!aborted.ok && aborted.close_confirmed);
    assert_eq!(aborted.stage, Some(ProbeStage::List));
    assert_eq!(aborted.message.as_deref(), Some("probe aborted"));
    assert_eq!(fixture.session_count(), 0);

    let already_cancelled = probe(&config, credentials, ProbeOptions::default(), &cancel)
        .await
        .unwrap();
    assert_eq!(already_cancelled.stage, Some(ProbeStage::Connect));
    assert!(already_cancelled.close_confirmed);
    assert_eq!(fixture.initialized(), 2);
    fixture.close().await;
}

#[tokio::test]
async fn probe_reports_a_remote_cleanup_failure_independently() {
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        close_failure: Some(503),
        ..Default::default()
    })
    .await;
    let report = probe(
        &http_config(&fixture.url),
        Arc::new(Credentials::inherited()),
        ProbeOptions::default(),
        &CancelToken::new(),
    )
    .await
    .unwrap();
    assert!(report.ok && report.close_confirmed);
    assert_eq!(
        report.cleanup_error.as_deref(),
        Some("MCP session DELETE returned HTTP 503")
    );
    assert_eq!(fixture.session_count(), 1);
    fixture.close().await;
}
