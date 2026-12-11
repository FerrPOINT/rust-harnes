//! Golden `tool/result` envelopes of the committed web fixtures, replayed
//! through `WebTools::register` + `ToolPipeline` against loopback fixtures.
//!
//! - `session/web-search-endpoint-guidance`: the endpoint-recovery guidance
//!   and the `{name: "WebError", code: "WEB_PROVIDER_ERROR"}` identity compare
//!   byte for byte (the fixture's port is substituted).
//! - `session/web-fetch-transport-failure`: the structured error identity
//!   compares exactly; the message text compares up to the failure-class
//!   summary, because the detail suffix is runtime-specific (undici errno
//!   codes vs the reqwest/hyper error chain) — see the crate README.

mod common;

use std::sync::Arc;

use serde_json::json;

use dsh_protocol::ids::ToolCallId;
use dsh_tools::{ToolExecutionInput, ToolExecutionResult, ToolPipeline, ToolRegistry};
use dsh_web::{
    DeepSeekSearchApiConfig, DeepSeekSearchApiProvider, HttpFetchLimits, HttpFetchProvider,
    WebProviders, WebTools, WebToolsConfig,
};

use common::{Answer, Route, golden_tool_result, start_fixture};

/// Compare the durable projection of `result` with the golden payload: the
/// message (with the writer-assigned id), the structured error, and the meta.
fn assert_golden_envelope(
    golden: &dsh_protocol::events::ToolResultData,
    result: &ToolExecutionResult,
    call_id: &str,
) {
    assert_eq!(
        golden.error.is_some(),
        result.is_error(),
        "error flag for {call_id}"
    );
    let message = result.to_result_message(&ToolCallId::new(call_id), golden.message.id.clone());
    assert_eq!(
        serde_json::to_value(&golden.message).expect("golden message serializes"),
        serde_json::to_value(&message).expect("message serializes"),
        "message envelope for {call_id}"
    );
    assert_eq!(
        golden.error,
        result.error_info().cloned(),
        "structured error for {call_id}"
    );
    assert_eq!(golden.meta.as_ref(), result.meta(), "meta for {call_id}");
}

/// `fixtures/session/web-search-endpoint-guidance`: a 401 from the configured
/// endpoint is a `WebError`/`WEB_PROVIDER_ERROR` whose text names the
/// endpoint and the recovery settings, byte for byte.
#[tokio::test]
async fn search_endpoint_guidance_matches_the_golden_envelope() {
    let fixture = "session/web-search-endpoint-guidance/session.v4.jsonl";
    let call_id = "call_00_HpBk8vxIEM3XcZeUjkt16806";
    let server = start_fixture(vec![Route {
        method: "POST",
        path: "/api/v1/tools/search",
        answer: Answer::json(401, json!({"error": "invalid snapshot API key"})),
    }])
    .await;

    let mut config = DeepSeekSearchApiConfig::with_base_url(
        format!("{}/api/v1/tools", server.origin),
        "DSH_WEB_TEST_UNSET_CREDENTIAL",
    );
    config.api.api_key = Some("snapshot-key".to_string());
    let mut providers = WebProviders::new();
    providers
        .register_search_provider(Arc::new(
            DeepSeekSearchApiProvider::new(config).expect("provider config"),
        ))
        .expect("search provider registers");
    let tools = WebTools::with_providers(WebToolsConfig::default(), providers).expect("tools");
    let registry = ToolRegistry::new();
    let _registrations = tools.register(&registry, None).expect("registrations");

    let golden = golden_tool_result(
        fixture,
        call_id,
        &[("http://127.0.0.1:43118", &server.origin)],
    );
    let result = ToolPipeline::new(&registry)
        .run(ToolExecutionInput::new(
            ToolCallId::new(call_id),
            "web_search",
            json!({"queries": ["DSH endpoint configuration snapshot"]}),
        ))
        .await;
    assert_golden_envelope(&golden, &result, call_id);
    server.close().await;
}

/// `fixtures/session/web-fetch-transport-failure`: a dropped connection is a
/// `WebError`/`WEB_FETCH_CONNECTION_INTERRUPTED`; the message matches through
/// the failure-class summary, while the detail suffix is runtime-specific.
#[tokio::test]
async fn fetch_transport_failure_matches_the_golden_error_identity() {
    let fixture = "session/web-fetch-transport-failure/session.v4.jsonl";
    let call_id = "call_00_sxjOyfDYN07koiE7jiIa5326";
    let server = start_fixture(vec![Route {
        method: "GET",
        path: "/menu.html",
        answer: Answer::CloseConnection,
    }])
    .await;

    let mut providers = WebProviders::new();
    providers
        .register_fetch_provider(Arc::new(
            HttpFetchProvider::new(HttpFetchLimits::default()).expect("http provider"),
        ))
        .expect("fetch provider registers");
    let tools = WebTools::with_providers(WebToolsConfig::default(), providers).expect("tools");
    let registry = ToolRegistry::new();
    let _registrations = tools.register(&registry, None).expect("registrations");

    let golden = golden_tool_result(
        fixture,
        call_id,
        &[("http://public.test:43117", &server.origin)],
    );
    let result = ToolPipeline::new(&registry)
        .run(ToolExecutionInput::new(
            ToolCallId::new(call_id),
            "web_fetch",
            json!({"url": format!("{}/menu.html", server.origin)}),
        ))
        .await;

    // The structured error identity is the durable contract; compare it and
    // the shared message prefix exactly.
    assert!(result.is_error(), "transport failure is an error");
    assert_eq!(
        golden.error,
        result.error_info().cloned(),
        "WebError/WEB_FETCH_CONNECTION_INTERRUPTED identity"
    );
    assert_eq!(golden.meta.as_ref(), result.meta(), "no meta on failure");
    let golden_text = golden
        .message
        .content
        .iter()
        .find_map(|block| match block {
            dsh_protocol::message::ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .expect("golden text block");
    let summary = "the connection was interrupted";
    let prefix_end = golden_text
        .find(summary)
        .map(|index| index + summary.len())
        .expect("golden text carries the class summary");
    let ours = result.content();
    let ours_text = match &ours[0] {
        dsh_protocol::message::ContentBlock::Text { text } => text.clone(),
        other => panic!("expected a text block, got {other:?}"),
    };
    assert!(
        ours_text.starts_with(&golden_text[..prefix_end]),
        "message matches through the class summary:\ngolden: {golden_text}\nours:   {ours_text}"
    );
    server.close().await;
}
