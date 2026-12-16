//! Config validation: misconfiguration fails loud with typed errors before
//! any connection is attempted.

mod common;

use dsh_mcp::{McpError, McpManager, ServerConfig};
use dsh_tools::ToolRegistry;

fn parse(json: &str) -> Result<ServerConfig, serde_json::Error> {
    serde_json::from_str(json)
}

#[test]
fn stdio_config_from_json_with_defaults() {
    let config =
        parse(r#"{"transport": "stdio", "serverName": "fs", "command": "mcp-fs"}"#).expect("parse");
    config.validate().expect("valid");
    assert_eq!(config.server_name(), "fs");
    assert_eq!(
        config.tool_call_timeout().as_millis(),
        dsh_mcp::DEFAULT_TOOL_CALL_TIMEOUT_MS as u128
    );
    assert_eq!(
        config.close_timeout().as_millis(),
        dsh_mcp::DEFAULT_CLOSE_TIMEOUT_MS as u128
    );
    assert_eq!(config.startup_timeout(), None);
    assert_eq!(
        config.max_instruction_bytes(),
        dsh_mcp::DEFAULT_MAX_INSTRUCTION_BYTES
    );
}

#[test]
fn http_config_from_json_with_headers() {
    let config = parse(
        r#"{
            "transport": "streamable-http",
            "serverName": "linear",
            "url": "http://127.0.0.1:9000/mcp",
            "headers": {"Authorization": "Bearer test"},
            "toolCallTimeoutMs": 1500,
            "startupTimeoutMs": 2000
        }"#,
    )
    .expect("parse");
    config.validate().expect("valid");
    assert_eq!(config.tool_call_timeout().as_millis(), 1500);
    assert_eq!(config.startup_timeout().map(|t| t.as_millis()), Some(2000));
}

#[test]
fn invalid_server_names_are_rejected() {
    for name in ["", "with space", "slash/name", &"x".repeat(33), "точка"] {
        let config = ServerConfig::Stdio(dsh_mcp::StdioConfig {
            server_name: name.to_string(),
            command: "cmd".to_string(),
            args: Vec::new(),
            env: Default::default(),
            cwd: None,
            tool_call_timeout_ms: 1000,
            startup_timeout_ms: None,
            close_timeout_ms: 1000,
            max_instruction_bytes: 1024,
            reconnect: Default::default(),
            tool_loading: Default::default(),
            catalog_description_max_length: 160,
            expand_templates: false,
            protocol_version: Default::default(),
        });
        assert!(
            matches!(config.validate(), Err(McpError::InvalidServerName { .. })),
            "name {name:?} must be rejected"
        );
    }
}

#[test]
fn stdio_empty_command_is_rejected() {
    let config =
        parse(r#"{"transport": "stdio", "serverName": "fs", "command": ""}"#).expect("parse");
    match config.validate() {
        Err(McpError::InvalidConfig { field, .. }) => assert_eq!(field, "command"),
        other => panic!("expected InvalidConfig(command), got {other:?}"),
    }
}

#[test]
fn http_bad_url_and_scheme_are_rejected() {
    for url in ["not a url", "ftp://example.com/mcp"] {
        let config = parse(&format!(
            r#"{{"transport": "streamable-http", "serverName": "s", "url": "{url}"}}"#
        ))
        .expect("parse");
        match config.validate() {
            Err(McpError::InvalidConfig { field, .. }) => assert_eq!(field, "url"),
            other => panic!("expected InvalidConfig(url) for {url:?}, got {other:?}"),
        }
    }
}

#[test]
fn zero_timeouts_are_rejected() {
    let config = parse(
        r#"{"transport": "stdio", "serverName": "fs", "command": "cmd", "toolCallTimeoutMs": 0}"#,
    )
    .expect("parse");
    match config.validate() {
        Err(McpError::InvalidConfig { field, .. }) => assert_eq!(field, "toolCallTimeoutMs"),
        other => panic!("expected InvalidConfig(toolCallTimeoutMs), got {other:?}"),
    }
}

#[tokio::test]
async fn duplicate_names_in_a_list_fail_before_any_connection() {
    let manager = McpManager::new(ToolRegistry::new(), None);
    let configs = vec![
        parse(r#"{"transport": "stdio", "serverName": "dup", "command": "a"}"#).expect("parse"),
        parse(r#"{"transport": "stdio", "serverName": "dup", "command": "b"}"#).expect("parse"),
    ];
    match manager.connect_all(configs).await {
        Err(McpError::DuplicateServerName { name }) => assert_eq!(name, "dup"),
        other => panic!("expected DuplicateServerName, got {other:?}"),
    }
    assert!(manager.server_names().await.is_empty());
}
