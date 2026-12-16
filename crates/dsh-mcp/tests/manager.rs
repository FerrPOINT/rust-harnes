//! Manager lifecycle and registry integration: connect registers the
//! namespace, the pipeline executes through it, disconnect removes exactly
//! it, and unknown servers are typed errors.

mod common;

use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

use async_trait::async_trait;
use dsh_mcp::{
    MCP_TOOL_ERROR, MCP_UNSUPPORTED_TASK_EXECUTION, McpError, McpManager, ServerConfig,
    StreamableHttpConfig,
};
use dsh_protocol::ids::ToolCallId;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Tool, ToolFailure, ToolPipeline, ToolRegistry, ToolRunContext};
use serde_json::{Map, Value, json};

use common::{
    FixtureOptions, NotificationFixture, NotificationReply, NotificationRequest, start_http_fixture,
};

fn http_config(server_name: &str, url: &str) -> ServerConfig {
    ServerConfig::StreamableHttp(StreamableHttpConfig {
        server_name: server_name.to_string(),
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

#[tokio::test]
async fn direct_manager_calls_validate_and_preserve_structured_values() {
    let fixture = start_http_fixture(FixtureOptions {
        output_schema: Some(
            json!({"type":"object","required":["count"],"properties":{"count":{"type":"integer"}}}),
        ),
        ..Default::default()
    })
    .await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    manager
        .connect(http_config("srv", &fixture.url))
        .await
        .unwrap();

    let value = json!({"count":42});
    let args = json!({"structured":value});
    let result = manager
        .call_tool("srv", "ping", args.clone())
        .await
        .unwrap();
    assert_eq!(result.structured_content.as_ref(), Some(&value));
    let result = ToolPipeline::new(&registry)
        .run(dsh_tools::ToolExecutionInput::new(
            ToolCallId::new("structured"),
            "mcp__srv__ping",
            args,
        ))
        .await;
    assert_eq!(result.value().unwrap()["structuredContent"], value);

    let error = manager
        .call_tool("srv", "ping", json!({"structured":{"count":"wrong"}}))
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::InvalidResult { .. }));
    assert_eq!(error.code(), "MCP_INVALID_RESULT");
    let failed = manager
        .call_tool("srv", "ping", json!({"fail":true}))
        .await
        .unwrap();
    assert_eq!(failed.is_error, Some(true));

    manager.disconnect_all().await;
    fixture.close().await;
}

#[tokio::test]
async fn task_required_tools_are_rejected_locally_and_other_policies_allow_ordinary_calls() {
    for (task_support, required) in [
        ("required", true),
        ("optional", false),
        ("forbidden", false),
    ] {
        let fixture = start_http_fixture(FixtureOptions {
            task_support: Some(task_support),
            ..Default::default()
        })
        .await;
        let registry = ToolRegistry::new();
        let manager = McpManager::new(registry.clone(), None);
        manager
            .connect(http_config("srv", &fixture.url))
            .await
            .unwrap();
        let result = manager.call_tool("srv", "ping", json!({})).await;
        let pipeline = ToolPipeline::new(&registry)
            .run(dsh_tools::ToolExecutionInput::new(
                ToolCallId::new(task_support),
                "mcp__srv__ping",
                json!({}),
            ))
            .await;
        if required {
            let error = result.unwrap_err();
            assert!(matches!(error, McpError::UnsupportedTaskExecution { .. }));
            assert_eq!(error.code(), MCP_UNSUPPORTED_TASK_EXECUTION);
            let error = pipeline.error_info().unwrap();
            assert_eq!(error.name, "McpToolError");
            assert_eq!(error.code, MCP_UNSUPPORTED_TASK_EXECUTION);
            assert!(common::lock(&fixture.calls).is_empty());
        } else {
            assert!(result.is_ok());
            assert!(pipeline.value().is_some());
            assert_eq!(*common::lock(&fixture.calls), ["ping", "ping"]);
        }
        manager.disconnect_all().await;
        fixture.close().await;
    }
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
    assert!(registry.get("read_mcp_resource", None).unwrap().is_none());
    fixture.close().await;
}

#[tokio::test]
async fn on_demand_tools_admit_only_the_loading_agent_and_the_next_step() {
    use dsh_tools::{ToolExecutionInput, ToolStep};

    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        ..Default::default()
    })
    .await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    let agent = registry.new_scope(None).unwrap();
    let child = registry.new_scope(Some(agent)).unwrap();
    let peer = registry.new_scope(None).unwrap();
    let loader = "mcp__demo__load_tools";
    let ping = "mcp__demo__ping";
    let mut config = http_config("demo", &fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        http.tool_loading = dsh_mcp::ToolLoading::OnDemand;
        http.reconnect.initial_delay_ms = 25;
    }
    assert_eq!(manager.connect(config).await.unwrap(), [loader]);
    let pipeline = ToolPipeline::new(&registry);
    let input = |scope, name, args| {
        let mut input = ToolExecutionInput::new(ToolCallId::new(name), name, args);
        input.agent = Some(scope);
        input
    };
    let invalid = pipeline
        .run(input(agent, loader, json!({"tools":["ping","absent"]})))
        .await;
    assert_eq!(invalid.error_info().unwrap().code, "INVALID_ARGS");
    let original = Arc::new(ToolStep::capture(&registry, agent).unwrap());
    assert!(original.declared(ping).is_none());
    let mut load = input(agent, loader, json!({"tools":["ping","ping"]}));
    load.tool_step = Some(original.clone());
    let loaded = pipeline.run(load).await;
    assert_eq!(loaded.value(), Some(&json!("Loaded: mcp__demo__ping.")));
    let mut same_step = input(agent, ping, json!({}));
    same_step.tool_step = Some(original);
    assert_eq!(
        pipeline.run(same_step).await.error_info().unwrap().code,
        "UNKNOWN_TOOL"
    );
    for different in [child, peer] {
        let denied = pipeline.run(input(different, ping, json!({}))).await;
        assert_eq!(denied.error_info().unwrap().code, "UNKNOWN_TOOL");
        assert!(
            ToolStep::capture(&registry, different)
                .unwrap()
                .declared(ping)
                .is_none()
        );
    }
    assert!(registry.get(ping, None).unwrap().is_none());
    assert_eq!(
        pipeline
            .run(input(agent, loader, json!({"tools":["ping"]})))
            .await
            .value(),
        Some(&json!("Already loaded: mcp__demo__ping."))
    );
    assert!(!pipeline.run(input(agent, ping, json!({}))).await.is_error());
    assert_eq!(
        pipeline
            .run(input(peer, loader, json!({"tools":["ping"]})))
            .await
            .value(),
        Some(&json!("Loaded: mcp__demo__ping."))
    );
    manager.release_agent(agent).await;
    assert!(registry.get(ping, Some(agent)).unwrap().is_none());
    fixture.expire_sessions();
    assert!(!pipeline.run(input(peer, ping, json!({}))).await.is_error());
    assert_eq!(fixture.initialized(), 2);
    manager.disconnect_all().await;
    assert!(registry.get(ping, Some(peer)).unwrap().is_none());
    assert_eq!(*common::lock(&fixture.calls), ["ping", "ping"]);
    fixture.close().await;
}

#[tokio::test]
async fn stateful_http_retries_only_refused_calls_on_the_exact_replacement() {
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        ..Default::default()
    })
    .await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    let mut config = http_config("srv", &fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        http.reconnect.initial_delay_ms = 25;
    }
    manager.connect(config).await.expect("connect");
    fixture.expire_sessions();

    let pipeline = ToolPipeline::new(&registry);
    let (a, b) = tokio::join!(
        pipeline.run(dsh_tools::ToolExecutionInput::new(
            ToolCallId::new("first"),
            "mcp__srv__ping",
            json!({}),
        )),
        pipeline.run(dsh_tools::ToolExecutionInput::new(
            ToolCallId::new("second"),
            "mcp__srv__ping",
            json!({}),
        )),
    );
    for result in [a, b] {
        assert!(!result.is_error(), "{result:?}");
    }
    assert_eq!(fixture.initialized(), 2);
    assert_eq!(*common::lock(&fixture.calls), ["ping", "ping"]);

    let lost = pipeline
        .run(dsh_tools::ToolExecutionInput::new(
            ToolCallId::new("lost-response"),
            "mcp__srv__ping",
            json!({"drop_response":true}),
        ))
        .await;
    assert!(lost.is_error());
    assert_eq!(*common::lock(&fixture.calls), ["ping", "ping", "ping"]);
    manager.disconnect_all().await;
    fixture.close().await;
}

#[tokio::test]
async fn changed_tool_on_reconnect_cannot_replay_the_old_invocation() {
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        change_tool_on_reconnect: true,
        ..Default::default()
    })
    .await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    let mut config = http_config("srv", &fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        http.reconnect.initial_delay_ms = 20;
    }
    manager.connect(config).await.expect("connect");
    fixture.expire_sessions();
    let pipeline = ToolPipeline::new(&registry);
    let call =
        |id| dsh_tools::ToolExecutionInput::new(ToolCallId::new(id), "mcp__srv__ping", json!({}));
    let old = pipeline.run(call("old")).await;
    assert!(old.is_error());
    assert!(common::lock(&fixture.calls).is_empty());
    assert_eq!(
        registry
            .get("mcp__srv__ping", None)
            .unwrap()
            .unwrap()
            .description(),
        "Revised tool."
    );
    assert!(!pipeline.run(call("new")).await.is_error());
    assert_eq!(*common::lock(&fixture.calls), ["ping"]);
    manager.disconnect_all().await;
    fixture.close().await;
}

#[tokio::test]
async fn reconnect_budget_is_shared_and_exhaustion_withdraws_tools() {
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        reject_reconnects: true,
        ..Default::default()
    })
    .await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    let mut config = http_config("srv", &fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        http.reconnect.initial_delay_ms = 10;
        http.reconnect.max_attempts = 2;
    }
    manager.connect(config).await.expect("connect");
    fixture.expire_sessions();
    assert!(matches!(
        manager.health("srv").await,
        Err(McpError::SessionExpired { .. })
    ));
    tokio::time::timeout(Duration::from_secs(3), async {
        while registry.get("mcp__srv__ping", None).unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("catalog withdrawn");
    assert_eq!(fixture.initialized(), 3);
    assert!(common::lock(&fixture.calls).is_empty());
    manager.disconnect_all().await;
    fixture.close().await;
}

#[tokio::test]
async fn notification_stream_resumes_from_its_completed_cursor_and_repairs_catalog() {
    let release = Arc::new(tokio::sync::Notify::new());
    let notifications = Arc::new(NotificationFixture::new([
        NotificationReply::Events {
            body: "id: accepted-1\r\n\r\nid: incomplete-2\r\ndata: {",
            change_catalog: false,
            release: Some(release.clone()),
        },
        NotificationReply::NotFound,
        NotificationReply::Events {
            body: "id:\r\n\r\n: no replay available\r\n\r\n",
            change_catalog: true,
            release: None,
        },
    ]));
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        notifications: Some(notifications.clone()),
        ..Default::default()
    })
    .await;
    let registry = ToolRegistry::new();
    let manager = McpManager::new(registry.clone(), None);
    let mut config = http_config("srv", &fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        http.reconnect.initial_delay_ms = 10;
    }
    manager.connect(config).await.expect("connect");
    assert_eq!(
        registry
            .get("mcp__srv__ping", None)
            .unwrap()
            .unwrap()
            .description(),
        "Replies pong."
    );
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        while common::lock(&notifications.requests).len() < 4 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("notification stream reopened");
    manager.refresh_tools().await.expect("refresh after gap");
    assert_eq!(
        registry
            .get("mcp__srv__ping", None)
            .unwrap()
            .unwrap()
            .description(),
        "Revised tool."
    );
    assert_eq!(fixture.initialized(), 1);
    assert_eq!(notifications.probes.load(Ordering::Acquire), 1);
    let request = |cursor: Option<&str>| NotificationRequest {
        session: Some("fixture-session-1".into()),
        version: Some(dsh_mcp::PROTOCOL_VERSION.into()),
        cursor: cursor.map(str::to_owned),
    };
    assert_eq!(
        *common::lock(&notifications.requests),
        [
            request(None),
            request(Some("accepted-1")),
            request(Some("accepted-1")),
            request(None),
        ]
    );
    assert!(common::lock(&fixture.calls).is_empty());
    manager.disconnect_all().await;
    fixture.close().await;
}

#[tokio::test]
async fn refused_notification_stream_with_an_expired_session_opens_a_new_generation() {
    let release = Arc::new(tokio::sync::Notify::new());
    let notifications = Arc::new(NotificationFixture::new([
        NotificationReply::Events {
            body: "id: old-generation\r\n\r\n",
            change_catalog: false,
            release: Some(release.clone()),
        },
        NotificationReply::ExpireSession,
    ]));
    let fixture = start_http_fixture(FixtureOptions {
        sessions: true,
        notifications: Some(notifications.clone()),
        ..Default::default()
    })
    .await;
    let manager = McpManager::new(ToolRegistry::new(), None);
    let mut config = http_config("srv", &fixture.url);
    if let ServerConfig::StreamableHttp(http) = &mut config {
        http.reconnect.initial_delay_ms = 10;
    }
    manager.connect(config).await.expect("connect");
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        while common::lock(&notifications.requests).len() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("replacement generation");
    assert_eq!(fixture.initialized(), 2);
    assert_eq!(notifications.probes.load(Ordering::Acquire), 1);
    {
        let requests = common::lock(&notifications.requests);
        assert_eq!(requests[1].session.as_deref(), Some("fixture-session-1"));
        assert_eq!(requests[1].cursor.as_deref(), Some("old-generation"));
        assert_eq!(requests[2].session.as_deref(), Some("fixture-session-2"));
        assert!(requests[2].cursor.is_none());
    }
    assert!(common::lock(&fixture.calls).is_empty());
    manager.disconnect_all().await;
    fixture.close().await;
}

#[tokio::test]
async fn scoped_resource_tools_preserve_programmatic_values_and_redact_model_history() {
    let fixture = start_http_fixture(FixtureOptions {
        resources: true,
        ..Default::default()
    })
    .await;
    let registry = ToolRegistry::new();
    let owner = registry.new_scope(None).expect("owner scope");
    let child = registry.new_scope(Some(owner)).expect("child scope");
    let unrelated = registry.new_scope(None).expect("unrelated scope");
    let manager = McpManager::new(registry.clone(), Some(owner));
    manager
        .connect(http_config("catalog", &fixture.url))
        .await
        .expect("catalog");
    assert!(
        registry
            .get("read_mcp_resource", Some(unrelated))
            .unwrap()
            .is_none()
    );
    let pipeline = ToolPipeline::new(&registry);
    let mut read = dsh_tools::ToolExecutionInput::new(
        ToolCallId::new("resource-read"),
        "read_mcp_resource",
        json!({"server":"catalog","uri":"memo://binary"}),
    );
    read.agent = Some(child);
    let result = pipeline.run(read).await;
    assert!(!result.is_error());
    assert_eq!(
        result.value(),
        Some(&json!({"contents":[{"uri":"memo://binary","blob":"c2Vzc2lvbg=="}]}))
    );
    let [ContentBlock::Text { text }] = result.content() else {
        panic!("expected resource text");
    };
    assert!(
        text.contains("[binary resource: 12 base64 characters; available to programmatic callers]")
    );
    assert!(!text.contains("c2Vzc2lvbg=="));
    let mut unknown = dsh_tools::ToolExecutionInput::new(
        ToolCallId::new("resource-wrong-scope"),
        "read_mcp_resource",
        json!({"server":"unbound","uri":"memo://binary"}),
    );
    unknown.agent = Some(child);
    let result = pipeline.run(unknown).await;
    assert_eq!(result.error_info().unwrap().code, "INVALID_ARGS");
    manager.disconnect_all().await;
    assert!(
        registry
            .get("read_mcp_resource", Some(child))
            .unwrap()
            .is_none()
    );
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
    assert!(registry.get("read_mcp_resource", None).unwrap().is_some());
    match manager.disconnect("srv").await {
        Err(McpError::UnknownServer { .. }) => {}
        other => panic!("expected UnknownServer, got {other:?}"),
    }
    manager.disconnect_all().await;
    assert!(registry.get("read_mcp_resource", None).unwrap().is_none());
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
