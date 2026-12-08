//! Tests of the provider seam: `prepare_call` materialization/validation and
//! prepared-call ownership, without network I/O (`LlmProvider` contract).

use dsh_llm::deepseek::DeepSeekProvider;
use dsh_llm::error::codes;
use dsh_llm::provider::LlmRequest;
use dsh_llm::{DeepSeekConfig, LlmProvider};
use dsh_protocol::ids::ReasoningEffortId;
use dsh_protocol::llm::LlmCallConfig;
use tokio_util::sync::CancellationToken;

fn config() -> DeepSeekConfig {
    DeepSeekConfig {
        base_url: Some("https://api.deepseek.com/anthropic".to_string()),
        api_key: Some("sk-test".to_string()),
        ..DeepSeekConfig::default()
    }
}

fn provider() -> DeepSeekProvider {
    DeepSeekProvider::new(config()).expect("provider builds")
}

fn call_config(provider_id: &str, model: &str) -> LlmCallConfig {
    LlmCallConfig {
        provider: provider_id.to_string(),
        model: model.to_string(),
        reasoning_effort: None,
        temperature: None,
        max_tokens: None,
        stop: None,
    }
}

#[tokio::test]
async fn prepare_call_materializes_adapter_defaults() {
    let provider = provider();
    let prepared = provider
        .prepare_call(
            &call_config("deepseek-official", "deepseek-flash"),
            CancellationToken::new(),
        )
        .await
        .expect("prepare succeeds");
    let config = prepared.config();
    assert_eq!(config.max_tokens, Some(256_000));
    assert_eq!(
        config.reasoning_effort.as_ref().map(|id| id.as_str()),
        Some("high")
    );
    assert_eq!(
        prepared.adapter_defaults(),
        &dsh_protocol::llm::LlmCallConfigAdapterDefaults {
            reasoning_effort: Some(true),
            max_tokens: Some(true),
        }
    );
    // The catalog declares the exact context window of the official models.
    assert_eq!(prepared.context_window(), Some(1_048_576));
}

#[tokio::test]
async fn prepare_call_falls_back_for_unknown_models() {
    let provider = provider();
    let prepared = provider
        .prepare_call(
            &call_config("deepseek-official", "custom-model"),
            CancellationToken::new(),
        )
        .await
        .expect("prepare succeeds");
    assert_eq!(prepared.context_window(), Some(1_000_000));
}

#[tokio::test]
async fn prepare_call_keeps_explicit_controls() {
    let provider = provider();
    let mut config = call_config("deepseek-official", "deepseek-flash");
    config.max_tokens = Some(100);
    config.reasoning_effort = Some(ReasoningEffortId::new("max"));
    let prepared = provider
        .prepare_call(&config, CancellationToken::new())
        .await
        .expect("prepare succeeds");
    assert_eq!(prepared.config().max_tokens, Some(100));
    assert_eq!(
        prepared
            .config()
            .reasoning_effort
            .as_ref()
            .map(|id| id.as_str()),
        Some("max")
    );
    assert_eq!(
        prepared.adapter_defaults(),
        &dsh_protocol::llm::LlmCallConfigAdapterDefaults {
            reasoning_effort: None,
            max_tokens: None,
        }
    );
}

#[tokio::test]
async fn prepare_call_rejects_unknown_provider_route() {
    let provider = provider();
    let error = provider
        .prepare_call(
            &call_config("other-provider", "deepseek-flash"),
            CancellationToken::new(),
        )
        .await
        .expect_err("foreign route must fail");
    assert_eq!(error.code(), codes::NO_ADAPTER);
    assert_eq!(
        error.message(),
        "no adapter registered for provider \"other-provider\""
    );
}

#[tokio::test]
async fn prepare_call_honors_cancellation() {
    let provider = provider();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = provider
        .prepare_call(&call_config("deepseek-official", "deepseek-flash"), cancel)
        .await
        .expect_err("cancelled prepare must fail");
    assert_eq!(error.code(), codes::ABORTED);
}

#[tokio::test]
async fn prepare_call_rejects_unsupported_effort() {
    let provider = provider();
    let mut config = call_config("deepseek-official", "deepseek-flash");
    config.reasoning_effort = Some(ReasoningEffortId::new("turbo"));
    let error = provider
        .prepare_call(&config, CancellationToken::new())
        .await
        .expect_err("unknown effort must fail");
    assert_eq!(error.code(), codes::UNSUPPORTED_REASONING_EFFORT);
    assert_eq!(
        error.message(),
        "DeepSeek Messages does not support reasoning effort turbo"
    );
}

#[tokio::test]
async fn prepare_call_under_disabled_thinking() {
    let provider = DeepSeekProvider::new(DeepSeekConfig {
        thinking: Some(dsh_llm::deepseek::ThinkingPolicy::Disabled),
        ..config()
    })
    .expect("provider builds");
    // The default effort becomes "off".
    let prepared = provider
        .prepare_call(
            &call_config("deepseek-official", "deepseek-flash"),
            CancellationToken::new(),
        )
        .await
        .expect("prepare succeeds");
    assert_eq!(
        prepared
            .config()
            .reasoning_effort
            .as_ref()
            .map(|id| id.as_str()),
        Some("off")
    );
    // Explicit non-off efforts are rejected before any I/O.
    let mut config = call_config("deepseek-official", "deepseek-flash");
    config.reasoning_effort = Some(ReasoningEffortId::new("low"));
    let error = provider
        .prepare_call(&config, CancellationToken::new())
        .await
        .expect_err("non-off effort must fail");
    assert_eq!(error.code(), codes::UNSUPPORTED_REASONING_EFFORT);
}

#[tokio::test]
async fn stream_rejects_a_foreign_prepared_call() {
    let owner = provider();
    let foreign = provider();
    let prepared = owner
        .prepare_call(
            &call_config("deepseek-official", "deepseek-flash"),
            CancellationToken::new(),
        )
        .await
        .expect("prepare succeeds");
    let mut stream = foreign.stream(prepared, LlmRequest::default(), CancellationToken::new());
    let error = stream
        .next()
        .await
        .expect("one terminal item")
        .expect_err("foreign prepared call must fail");
    assert_eq!(error.code(), codes::INVALID_PREPARED_CALL);
    assert_eq!(
        error.message(),
        "a prepared LLM call can only be streamed by the provider that prepared it"
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn stream_fails_loud_without_a_credential() {
    let provider = DeepSeekProvider::new(DeepSeekConfig {
        api_key: Some(String::new()),
        ..config()
    })
    .expect("provider builds");
    let prepared = provider
        .prepare_call(
            &call_config("deepseek-official", "deepseek-flash"),
            CancellationToken::new(),
        )
        .await
        .expect("prepare succeeds");
    let mut stream = provider.stream(prepared, LlmRequest::default(), CancellationToken::new());
    let error = stream
        .next()
        .await
        .expect("one terminal item")
        .expect_err("missing credential must fail");
    assert_eq!(error.code(), codes::MISSING_CREDENTIAL);
    assert_eq!(
        error.message(),
        "llm-deepseek: no credential for provider route \"deepseek-official\""
    );
    assert!(stream.next().await.is_none());
}
