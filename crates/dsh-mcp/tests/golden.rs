//! Golden coverage of the recorded TS scenario `snapshots/sdk/mcp-manager`:
//! the tool schemas the model saw for the two MCP servers (`mcp__configured__ping`,
//! `mcp__linear__ping`) are reproduced through `McpManager::connect` against
//! the HTTP fixture and `project_tool_schema`. Without the snapshot checkout
//! the test reports SKIP (the dsh-snapshot-parity convention).

mod common;

use dsh_mcp::{McpManager, ServerConfig, StreamableHttpConfig, public_tool_name};
use dsh_tools::{ToolRegistry, project_tool_schema};
use serde_json::Value;

use common::{FixtureOptions, snapshots_root, start_http_fixture};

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

#[test]
fn public_name_normalization_matches_the_ts_contract() {
    assert_eq!(public_tool_name("srv", "ping"), "mcp__srv__ping");
    // Character replacement is lossy: the name is truncated and carries the
    // 12-hex identity hash of `(serverName, rawName)`.
    let replaced = public_tool_name("srv", "weird.tool name");
    assert!(
        replaced.starts_with("mcp__srv__weird_tool_name_"),
        "unexpected {replaced}"
    );
    assert_eq!(replaced.len(), "mcp__srv__weird_tool_name_".len() + 12);
    // Lossy cases keep 64 chars and carry the 12-hex identity hash.
    let long = public_tool_name("srv", &"a".repeat(100));
    assert_eq!(long.len(), 64);
    assert_eq!(long, public_tool_name("srv", &"a".repeat(100)));
    let other = public_tool_name("srv", &"b".repeat(100));
    assert_ne!(long, other, "distinct identities must not collapse");
    // Non-ASCII characters are lossy: the name carries the hash.
    let unicode = public_tool_name("srv", "набор");
    assert!(unicode.starts_with("mcp__srv__"));
    assert!(unicode.len() <= 64);
}

#[tokio::test]
async fn mcp_tool_schemas_match_the_recorded_snapshot() {
    let root = match snapshots_root() {
        Ok(root) => root,
        Err(skip) => {
            eprintln!("SKIP: {}", skip.reason);
            return;
        }
    };
    let expected_path = root.join("sdk/mcp-manager/tool-schemas.expected.json");
    let Ok(expected_text) = std::fs::read_to_string(&expected_path) else {
        eprintln!("SKIP: {} is missing", expected_path.display());
        return;
    };
    let expected: Value = serde_json::from_str(&expected_text).expect("expected JSON");
    let expected_tools: Vec<&Value> = expected["initial"]
        .as_array()
        .expect("initial list")
        .iter()
        .filter(|tool| {
            tool.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.starts_with("mcp__"))
        })
        .collect();
    assert!(
        !expected_tools.is_empty(),
        "the scenario records MCP tool schemas"
    );

    // Both snapshot servers point at the same HTTP fixture (cordis.yml); the
    // fixture lists `ping` with the schema the TS SDK produced.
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
    let actual: std::collections::HashMap<String, Value> = registry
        .get_all(None)
        .expect("list")
        .iter()
        .map(|tool| {
            let schema =
                serde_json::to_value(project_tool_schema(tool.as_ref())).expect("schema JSON");
            (tool.name().to_string(), schema)
        })
        .collect();
    for expected in expected_tools {
        let name = expected["name"].as_str().expect("name");
        assert_eq!(
            actual.get(name),
            Some(expected),
            "tool schema {name} must match the recorded snapshot"
        );
    }
    manager.disconnect_all().await;
    fixture.close().await;
}
