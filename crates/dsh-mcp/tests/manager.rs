//! Manager lifecycle and registry integration: connect registers the
//! namespace, the pipeline executes through it, disconnect removes exactly
//! it, and unknown servers are typed errors.

mod common;

use async_trait::async_trait;
use dsh_mcp::{MCP_TOOL_ERROR, McpError, McpManager, ServerConfig, StreamableHttpConfig};
use dsh_protocol::ids::ToolCallId;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Tool, ToolFailure, ToolPipeline, ToolRegistry, ToolRunContext};
use serde_json::{Map, Value, json};

use common::{FixtureOptions, start_http_fixture};

fn http_config(server_name: &str, url: &str) -> ServerConfig {
    ServerConfig::StreamableHttp(StreamableHttpConfig {
        server_name: server_name.to_string(),
        url: url.to_string(),
        headers: Default::default(),
        tool_call_timeout_ms: 5_000,
        startup_timeout_ms: Some(5_000),
        close_timeout_ms: 1_000,
        max_instruction_bytes: 32_768,
    })
}

/// A non-MCP tool used to squat on a namespace in the conflict test.
struct ForeignTool {
    name: String,
    parameters: Map<String, Value>,
}

#[async_trait]
impl Tool for ForeignTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "foreign tool"
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(
        &self,
        _args: &Value,
        _ctx: &ToolRunContext<'_>,
    ) -> Result<Value, ToolFailure> {
        Ok(json!("foreign"))
    }

    fn render(&self, _args: &Value, _value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: "foreign".to_string(),
        }]
    }
}

#[tokio::test]
async fn connect_registers_tools_and_the_pipeline_executes_them() {
    let fixture = start_http_fixture(FixtureOptions::default()).await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    let names = manager
        .connect(http_config("srv", &fixture.url))
        .await
        .expect("connect");
    assert_eq!(names, ["mcp__srv__ping"]);
    assert!(registry.get("mcp__srv__ping", None).expect("get").is_some());

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline
        .run(dsh_tools::ToolExecutionInput::new(
            ToolCallId::new("call-1"),
            "mcp__srv__ping",
            json!({}),
        ))
        .await;
    assert!(!result.is_error());
    assert_eq!(
        result.content(),
        &[ContentBlock::Text {
            text: "pong".to_string()
        }]
    );
    assert_eq!(
        result.value(),
        Some(&json!({"content": [{"type": "text", "text": "pong"}]}))
    );

    manager.health("srv").await.expect("health");
    let status = manager.status("srv").await.expect("status");
    assert_eq!(
        status.server_info.map(|info| info.name),
        Some("http-fixture".to_string())
    );
    assert_eq!(status.tool_names, ["mcp__srv__ping"]);

    manager.disconnect("srv").await.expect("disconnect");
    fixture.close().await;
}

#[tokio::test]
async fn tool_error_carries_the_mcp_identity() {
    let fixture = start_http_fixture(FixtureOptions::default()).await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    manager
        .connect(http_config("srv", &fixture.url))
        .await
        .expect("connect");
    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline
        .run(dsh_tools::ToolExecutionInput::new(
            ToolCallId::new("call-2"),
            "mcp__srv__ping",
            json!({"fail": true}),
        ))
        .await;
    assert!(result.is_error());
    let info = result.error_info().expect("classified error");
    assert_eq!(info.name, "McpToolError");
    assert_eq!(info.code, MCP_TOOL_ERROR);
    assert_eq!(
        result.content(),
        &[ContentBlock::Text {
            text: "Error: MCP fixture rejected the call".to_string()
        }]
    );
    manager.disconnect("srv").await.expect("disconnect");
    fixture.close().await;
}

#[tokio::test]
async fn unknown_server_is_a_typed_error_everywhere() {
    let manager = McpManager::new(ToolRegistry::new(), None);
    for outcome in [
        manager.call_tool("nope", "ping", json!({})).await.err(),
        manager.health("nope").await.err(),
        manager.disconnect("nope").await.err(),
        manager.status("nope").await.err(),
    ] {
        assert!(
            matches!(outcome, Some(McpError::UnknownServer { .. })),
            "expected UnknownServer, got {outcome:?}"
        );
    }
}

#[tokio::test]
async fn duplicate_server_name_is_rejected() {
    let fixture = start_http_fixture(FixtureOptions::default()).await;
    let manager = McpManager::new(ToolRegistry::new(), None);
    manager
        .connect(http_config("srv", &fixture.url))
        .await
        .expect("connect");
    match manager.connect(http_config("srv", &fixture.url)).await {
        Err(McpError::DuplicateServerName { name }) => assert_eq!(name, "srv"),
        other => panic!("expected DuplicateServerName, got {other:?}"),
    }
    manager.disconnect("srv").await.expect("disconnect");
    fixture.close().await;
}

#[tokio::test]
async fn disconnect_unregisters_exactly_the_namespace() {
    let fixture = start_http_fixture(FixtureOptions::default()).await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    manager
        .connect(http_config("srv", &fixture.url))
        .await
        .expect("connect");
    manager
        .connect(http_config("other", &fixture.url))
        .await
        .expect("connect other");
    manager.disconnect("srv").await.expect("disconnect");
    assert!(registry.get("mcp__srv__ping", None).expect("get").is_none());
    assert!(
        registry
            .get("mcp__other__ping", None)
            .expect("get")
            .is_some()
    );
    match manager.disconnect("srv").await {
        Err(McpError::UnknownServer { .. }) => {}
        other => panic!("expected UnknownServer, got {other:?}"),
    }
    manager.disconnect_all().await;
    fixture.close().await;
}

#[tokio::test]
async fn namespace_conflict_rolls_back_the_whole_generation() {
    let fixture = start_http_fixture(FixtureOptions::default()).await;
    let registry = ToolRegistry::new();
    let foreign = registry
        .register(
            None,
            std::sync::Arc::new(ForeignTool {
                name: "mcp__srv__ping".to_string(),
                parameters: Map::new(),
            }),
        )
        .expect("register foreign");
    let manager = McpManager::new(registry.clone(), None);
    match manager.connect(http_config("srv", &fixture.url)).await {
        Err(McpError::ToolRegistrationFailed { server, .. }) => assert_eq!(server, "srv"),
        other => panic!("expected ToolRegistrationFailed, got {other:?}"),
    }
    // The foreign registration survives untouched; no MCP tool squatted.
    assert!(manager.server_names().await.is_empty());
    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline
        .run(dsh_tools::ToolExecutionInput::new(
            ToolCallId::new("call-3"),
            "mcp__srv__ping",
            json!({}),
        ))
        .await;
    assert!(!result.is_error());
    drop(foreign);
    manager.disconnect_all().await;
    fixture.close().await;
}

#[tokio::test]
async fn connect_all_connects_the_validated_list() {
    let fixture = start_http_fixture(FixtureOptions::default()).await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    manager
        .connect_all(vec![
            http_config("configured", &fixture.url),
            http_config("linear", &fixture.url),
        ])
        .await
        .expect("connect_all");
    let mut names = manager.server_names().await;
    names.sort();
    assert_eq!(names, ["configured", "linear"]);
    assert!(
        registry
            .get("mcp__configured__ping", None)
            .expect("get")
            .is_some()
    );
    assert!(
        registry
            .get("mcp__linear__ping", None)
            .expect("get")
            .is_some()
    );
    manager.disconnect_all().await;
    fixture.close().await;
}
