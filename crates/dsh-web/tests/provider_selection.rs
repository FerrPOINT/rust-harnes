//! Provider selection through the `$DSH_WEB_FETCH_PROVIDER` environment
//! variable (the TS operational override feeding the same seam field). The
//! child test only acts inside a respawned copy of this binary that carries
//! the variable; setting process env would require `unsafe` in edition 2024,
//! so the parent spawns it instead (the dsh-mcp stdio-fixture pattern).

mod common;

use std::sync::Arc;

use serde_json::json;

use dsh_protocol::ids::ToolCallId;
use dsh_tools::{ToolExecutionInput, ToolPipeline, ToolRegistry};
use dsh_web::{
    DeepSeekApiConfig, DeepSeekFetchApiProvider, HttpFetchLimits, HttpFetchProvider,
    WebFetchProvider, WebProviders, WebTools, WebToolsConfig,
};

use common::{Answer, Route, start_fixture};

/// The child test name, run by the respawned binary.
const CHILD: &str = "child_env_selects_fetch_provider";

/// Parent: respawn this test binary with the selection variable set.
#[test]
fn env_variable_selects_the_fetch_provider() {
    let exe = std::env::current_exe().expect("test binary path");
    let status = std::process::Command::new(exe)
        .args([CHILD, "--exact", "--nocapture", "--test-threads=1"])
        .env("DSH_WEB_FETCH_PROVIDER", "deepseek-fetch-api")
        .status()
        .expect("spawn child test binary");
    assert!(status.success(), "child selection test passed");
}

/// Child: with two usable fetch providers, the env variable picks the
/// DeepSeek Fetch API instead of failing as ambiguous. Inert without the
/// variable (ordinary test runs skip it).
#[tokio::test]
async fn child_env_selects_fetch_provider() {
    if std::env::var_os("DSH_WEB_FETCH_PROVIDER").is_none() {
        return;
    }
    let http_fixture = start_fixture(vec![Route {
        method: "GET",
        path: "/page",
        answer: Answer::text(200, "text/plain", "http-body"),
    }])
    .await;
    let api_fixture = start_fixture(vec![Route {
        method: "POST",
        path: "/api/v1/tools/fetch",
        answer: Answer::json(200, json!({"content": "api-body"})),
    }])
    .await;

    let api_config = DeepSeekApiConfig {
        base_url: format!("{}/api/v1/tools", api_fixture.origin),
        api_key: Some("test-key".to_string()),
        ..DeepSeekApiConfig::default()
    };
    let mut providers = WebProviders::new();
    providers
        .register_fetch_provider(Arc::new(
            HttpFetchProvider::new(HttpFetchLimits::default()).expect("http provider"),
        ))
        .expect("http registers");
    providers
        .register_fetch_provider(Arc::new(
            DeepSeekFetchApiProvider::new(api_config).expect("fetch api provider"),
        ) as Arc<dyn WebFetchProvider>)
        .expect("fetch api registers");
    let tools = WebTools::with_providers(WebToolsConfig::default(), providers).expect("tools");
    let registry = ToolRegistry::new();
    let _registrations = tools.register(&registry, None).expect("registrations");

    let url = format!("{}/page", http_fixture.origin);
    let result = ToolPipeline::new(&registry)
        .run(ToolExecutionInput::new(
            ToolCallId::new("call_env"),
            "web_fetch",
            json!({"url": url}),
        ))
        .await;
    assert!(!result.is_error(), "env selection succeeds: {result:?}");
    assert_eq!(
        result.value().expect("value")["body"]["content"],
        json!("api-body"),
        "the env-selected provider served the fetch"
    );
    assert_eq!(
        http_fixture.hit_count("/page"),
        0,
        "the local provider was not selected"
    );
    http_fixture.close().await;
    api_fixture.close().await;
}
