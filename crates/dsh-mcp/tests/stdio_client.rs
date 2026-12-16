//! Stdio client behaviour against the fixture server re-running this test
//! binary (`DSH_MCP_STDIO_FIXTURE`): happy path, server errors, spawn
//! failure, timeouts, and post-close calls.

mod common;

use dsh_mcp::{McpClient, McpError, ServerConfig, StdioConfig};
use serde_json::json;
use std::sync::Arc;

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
        reconnect: Default::default(),
        tool_loading: Default::default(),
        catalog_description_max_length: 160,
        expand_templates: false,
        protocol_version: Default::default(),
    })
}

fn stateless_stdio_config() -> ServerConfig {
    let mut config = stdio_config();
    if let ServerConfig::Stdio(stdio) = &mut config {
        stdio.protocol_version = dsh_mcp::ProtocolVersion::Stateless;
        stdio
            .env
            .insert(common::STDIO_FIXTURE_ENV.into(), "stateless".into());
    }
    config
}

#[tokio::test]
async fn happy_path() {
    let client = McpClient::connect(&stdio_config()).await.expect("connect");
    {
        let handshake = client.handshake();
        let handshake = handshake.as_ref().expect("handshake");
        assert_eq!(
            handshake.server_info.as_ref().unwrap().name,
            "stdio-fixture"
        );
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
async fn stateless_stdio_discovers_lists_and_invokes_without_initialize() {
    let client = McpClient::connect(&stateless_stdio_config()).await.unwrap();
    {
        let status = client.handshake();
        let status = status.as_ref().unwrap();
        assert_eq!(status.protocol_version, "2026-07-28");
        assert_eq!(status.server_info, None);
        assert_eq!(
            status.instructions.as_deref(),
            Some("### MCP server: srv\n\nStateless fixture.")
        );
    }
    assert_eq!(client.list_tools().await.unwrap()[0].name, "ping");
    let result = client.call_tool("ping", json!({})).await.unwrap();
    assert_eq!(result.content[0]["text"], "pong");
    client.ping().await.unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_stdio_refreshes_only_from_its_subscription_and_resubscribes_after_exit() {
    use dsh_mcp::McpManager;
    use dsh_tools::ToolRegistry;

    let scratch = tempfile::tempdir().unwrap();
    let ledger = scratch.path().join("calls");
    let mut config = stateless_stdio_config();
    if let ServerConfig::Stdio(stdio) = &mut config {
        stdio.reconnect.initial_delay_ms = 20;
        stdio.env.insert("DSH_MCP_DYNAMIC_TOOLS".into(), "1".into());
        stdio.env.insert(
            "DSH_MCP_RECONNECT_LEDGER".into(),
            ledger.to_string_lossy().into_owned(),
        );
    }
    let manager = McpManager::new(ToolRegistry::new(), None);
    manager.connect(config).await.unwrap();
    wait_for_fixture(&ledger, "listening", 1).await;
    let initial = manager.status("srv").await.unwrap().tool_names;
    assert!(initial.iter().any(|name| name == "mcp__srv__retiring"));
    manager
        .call_tool(
            "srv",
            "ping",
            json!({"revision":"next","foreign_notice":true}),
        )
        .await
        .unwrap();
    manager.refresh_tools().await.unwrap();
    assert_eq!(manager.status("srv").await.unwrap().tool_names, initial);

    manager
        .call_tool("srv", "ping", json!({"revision":"next"}))
        .await
        .unwrap();
    manager.refresh_tools().await.unwrap();
    let changed = manager.status("srv").await.unwrap().tool_names;
    assert!(changed.iter().any(|name| name == "mcp__srv__added"));
    assert!(changed.iter().all(|name| name != "mcp__srv__retiring"));

    assert!(matches!(
        manager
            .call_tool("srv", "ping", json!({"drop_response":true}))
            .await,
        Err(McpError::ConnectionClosed { .. })
    ));
    wait_for_fixture(&ledger, "listening", 2).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while manager.health("srv").await.is_err() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(manager.status("srv").await.unwrap().tool_names, initial);
    manager
        .call_tool("srv", "ping", json!({"revision":"next"}))
        .await
        .unwrap();
    manager.refresh_tools().await.unwrap();
    assert_eq!(manager.status("srv").await.unwrap().tool_names, changed);
    assert_eq!(
        std::fs::read_to_string(&ledger)
            .unwrap()
            .matches("accepted before exit")
            .count(),
        1
    );
    manager.disconnect_all().await;
}

#[tokio::test]
async fn stateless_stdio_cancels_the_timed_out_tool_and_unacknowledged_subscription() {
    let scratch = tempfile::tempdir().unwrap();
    let ledger = scratch.path().join("calls");
    let mut config = stateless_stdio_config();
    if let ServerConfig::Stdio(stdio) = &mut config {
        stdio.startup_timeout_ms = Some(1_000);
        stdio.tool_call_timeout_ms = 250;
        stdio.env.insert("DSH_MCP_DYNAMIC_TOOLS".into(), "1".into());
        stdio
            .env
            .insert("DSH_MCP_IGNORE_ACKNOWLEDGEMENT".into(), "1".into());
        stdio.env.insert(
            "DSH_MCP_RECONNECT_LEDGER".into(),
            ledger.to_string_lossy().into_owned(),
        );
    }
    let client = McpClient::connect(&config).await.unwrap();
    wait_for_fixture(&ledger, "listening", 1).await;
    assert!(matches!(
        client
            .call_tool("ping", json!({"wait_for_cancel":true}))
            .await,
        Err(McpError::Timeout {
            timeout_ms: 250,
            ..
        })
    ));
    wait_for_fixture(&ledger, "cancelled tool", 1).await;
    wait_for_fixture(&ledger, "cancelled listen", 1).await;
    client.ping().await.unwrap();
    client.close().await.unwrap();
}

async fn wait_for_fixture(ledger: &std::path::Path, event: &str, count: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            if std::fs::read_to_string(ledger)
                .unwrap_or_default()
                .lines()
                .filter(|line| *line == event)
                .count()
                >= count
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing fixture event {event:?} ({count})"));
}

#[tokio::test]
async fn probe_reaps_the_stdio_fixture_after_listing() {
    let result = dsh_mcp::probe(
        &stdio_config(),
        Arc::new(dsh_config::Credentials::inherited()),
        dsh_mcp::ProbeOptions::default(),
        &dsh_tools::CancelToken::new(),
    )
    .await
    .unwrap();
    assert!(result.ok && result.close_confirmed);
    let catalog = result.catalog.unwrap();
    assert_eq!(catalog.server_info.unwrap().name, "stdio-fixture");
    assert_eq!(catalog.tool_names, ["ping"]);
    assert!(!catalog.truncated);
}

#[tokio::test]
async fn child_exit_restores_the_mount_without_replaying_the_interrupted_tool() {
    use dsh_mcp::McpManager;
    use dsh_tools::ToolRegistry;
    use std::time::Duration;

    let scratch = tempfile::tempdir().expect("scratch");
    let ledger = scratch.path().join("calls");
    let mut config = stdio_config();
    if let ServerConfig::Stdio(stdio) = &mut config {
        stdio.reconnect.initial_delay_ms = 20;
        stdio.env.insert(
            "DSH_MCP_RECONNECT_LEDGER".into(),
            ledger.to_string_lossy().into_owned(),
        );
    }
    let manager = McpManager::new(ToolRegistry::new(), None);
    manager.connect(config).await.expect("initial mount");
    assert!(matches!(
        manager
            .call_tool("srv", "ping", json!({"drop_response":true}))
            .await,
        Err(McpError::ConnectionClosed { .. })
    ));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if manager.health("srv").await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("new generation");
    assert_eq!(
        std::fs::read_to_string(ledger).unwrap(),
        "started\naccepted before exit\nstarted\n"
    );
    assert!(manager.call_tool("srv", "ping", json!({})).await.is_ok());
    manager.disconnect_all().await;
}

#[tokio::test]
async fn notification_swaps_the_catalog_and_keeps_unchanged_step_definitions() {
    use dsh_mcp::McpManager;
    use dsh_protocol::ids::ToolCallId;
    use dsh_tools::{ToolExecutionInput, ToolPipeline, ToolRegistry, ToolStep};

    let mut config = stdio_config();
    if let ServerConfig::Stdio(stdio) = &mut config {
        stdio
            .env
            .insert("DSH_MCP_DYNAMIC_TOOLS".to_owned(), "1".to_owned());
    }
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let manager = McpManager::new(registry.clone(), None);
    manager.connect(config).await.expect("mount");
    let old = Arc::new(ToolStep::capture(&registry, scope).expect("old step"));
    let old_ping = old.declared("mcp__srv__ping").expect("old ping");
    let old_edit = old.declared("mcp__srv__edited").expect("old edit");
    manager
        .call_tool("srv", "ping", json!({"revision":"invalid"}))
        .await
        .expect("announce invalid catalog");
    for _ in 0..2 {
        assert!(matches!(
            manager.refresh_tools().await,
            Err(McpError::Protocol { .. })
        ));
        assert!(Arc::ptr_eq(
            &old_ping,
            &registry
                .get("mcp__srv__ping", Some(scope))
                .unwrap()
                .unwrap()
        ));
    }
    manager
        .call_tool("srv", "ping", json!({"revision":"next"}))
        .await
        .expect("change tools");
    manager.refresh_tools().await.expect("refresh tools");

    let updated = ToolStep::capture(&registry, scope).expect("updated step");
    assert!(Arc::ptr_eq(
        &old_ping,
        &updated.declared("mcp__srv__ping").unwrap()
    ));
    assert!(!Arc::ptr_eq(
        &old_edit,
        &updated.declared("mcp__srv__edited").unwrap()
    ));
    assert_eq!(
        updated.declared("mcp__srv__edited").unwrap().description(),
        "Updated definition."
    );
    assert!(updated.declared("mcp__srv__retiring").is_none());
    assert!(updated.declared("mcp__srv__added").is_some());

    let pipeline = ToolPipeline::new(&registry);
    for (name, success) in [
        ("ping", true),
        ("edited", false),
        ("retiring", false),
        ("added", false),
    ] {
        let mut call = ToolExecutionInput::new(
            ToolCallId::new(name),
            format!("mcp__srv__{name}"),
            json!({}),
        );
        call.agent = Some(scope);
        call.tool_step = Some(old.clone());
        let result = pipeline.run(call).await;
        if success {
            assert!(!result.is_error());
        } else {
            assert_eq!(result.error_info().unwrap().code, "UNKNOWN_TOOL");
        }
    }
    manager.disconnect_all().await;
}

#[tokio::test]
async fn on_demand_catalog_updates_selected_tools_and_withdraws_removed_names() {
    use dsh_mcp::{McpManager, ToolLoading};
    use dsh_protocol::ids::ToolCallId;
    use dsh_tools::{ToolExecutionInput, ToolPipeline, ToolRegistry, ToolStep};

    let mut config = stdio_config();
    if let ServerConfig::Stdio(stdio) = &mut config {
        stdio.env.insert("DSH_MCP_DYNAMIC_TOOLS".into(), "1".into());
        stdio
            .env
            .insert("DSH_MCP_COLLIDE_LOADER".into(), "1".into());
        stdio.tool_loading = ToolLoading::OnDemand;
    }
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let manager = McpManager::new(registry.clone(), None);
    manager.connect(config).await.expect("connect");
    let pipeline = ToolPipeline::new(&registry);
    let mut load = ToolExecutionInput::new(
        ToolCallId::new("load"),
        "mcp__srv__load_tools",
        json!({"tools":["edited","retiring","ping"]}),
    );
    load.agent = Some(scope);
    assert!(!pipeline.run(load).await.is_error());
    let before = Arc::new(ToolStep::capture(&registry, scope).unwrap());
    let old_ping = before.declared("mcp__srv__ping").unwrap();
    let old_edited = before.declared("mcp__srv__edited").unwrap();
    manager
        .call_tool("srv", "ping", json!({"revision":"next"}))
        .await
        .expect("announce change");
    manager
        .refresh_tools()
        .await
        .expect("refresh selected tools");
    let after = ToolStep::capture(&registry, scope).unwrap();
    assert!(Arc::ptr_eq(
        &old_ping,
        &after.declared("mcp__srv__ping").unwrap()
    ));
    assert!(!Arc::ptr_eq(
        &old_edited,
        &after.declared("mcp__srv__edited").unwrap()
    ));
    assert!(after.declared("mcp__srv__retiring").is_none());
    assert!(after.declared("mcp__srv__added").is_none());
    let sections = manager.prompt_sections(after.declarations()).await;
    let catalog = &sections
        .iter()
        .find(|section| section.name == "mcp:srv:tools")
        .unwrap()
        .text;
    assert!(catalog.contains("- added\n- edited: Updated definition.\n- ping: Replies pong."));
    assert!(!catalog.contains("- load_tools"));
    let mut stale =
        ToolExecutionInput::new(ToolCallId::new("stale"), "mcp__srv__edited", json!({}));
    stale.agent = Some(scope);
    stale.tool_step = Some(before);
    assert_eq!(
        pipeline.run(stale).await.error_info().unwrap().code,
        "UNKNOWN_TOOL"
    );
    manager
        .call_tool("srv", "ping", json!({"revision":"initial"}))
        .await
        .expect("restore the offer");
    manager.refresh_tools().await.expect("refresh again");
    assert!(
        registry
            .get("mcp__srv__retiring", Some(scope))
            .unwrap()
            .is_none()
    );
    manager.disconnect_all().await;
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
