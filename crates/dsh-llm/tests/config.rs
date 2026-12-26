//! Tests of DeepSeek config resolution and HTTP/in-band error classification
//! (`config.ts`, `transport.ts`).

use dsh_llm::deepseek::{
    API_KEY_ENV, BASE_URL_ENV, CatalogModel, DeepSeekConfig, DeepSeekProvider, ImageBudgetConfig,
    ModelModality, PUBLIC_BASE_URL, ReasoningEffort, ThinkingPolicy, default_models,
    messages_api_root, provider_error, provider_error_detail, provider_request_id, retry_after_ms,
};
use dsh_llm::error::codes;
use dsh_llm::retry::{ResolvedRetryPolicy, RetryPolicyConfig};
use reqwest::header::HeaderMap;
use serde_json::json;

fn config_with_base(base_url: &str) -> DeepSeekConfig {
    DeepSeekConfig {
        base_url: Some(base_url.to_string()),
        ..DeepSeekConfig::default()
    }
}

fn assert_invalid(config: &DeepSeekConfig, expected: &str) {
    let error = config.resolve().expect_err("invalid config must fail");
    assert_eq!(error.code(), codes::INVALID_CONFIG);
    assert_eq!(error.message(), expected);
}

#[test]
fn image_budget_rejects_empty_limits_and_inconsistent_offload_steps() {
    let defaults = ImageBudgetConfig::default();
    for (images, error) in [
        (
            ImageBudgetConfig {
                max_request_files_bytes: 0,
                ..defaults
            },
            "images.max_request_files_bytes must be a positive safe integer",
        ),
        (
            ImageBudgetConfig {
                inline_image_offload_byte_quantum: 0,
                ..defaults
            },
            "images.inline_image_offload_byte_quantum must be positive and must not exceed images.max_inline_request_image_bytes",
        ),
        (
            ImageBudgetConfig {
                max_images_per_request: 3,
                ..defaults
            },
            "images.image_offload_count_quantum must be positive and must not exceed images.max_images_per_request",
        ),
    ] {
        let config = DeepSeekConfig {
            images: Some(images),
            ..config_with_base("http://127.0.0.1:8000")
        };
        assert_invalid(&config, &format!("llm-deepseek: {error}"));
    }
}

// ---------------------------------------------------------------------------
// messages_api_root
// ---------------------------------------------------------------------------

#[test]
fn api_root_appends_v1_unless_already_versioned() {
    assert_eq!(
        messages_api_root("https://api.deepseek.com/anthropic"),
        "https://api.deepseek.com/anthropic/v1"
    );
    assert_eq!(
        messages_api_root("https://api.deepseek.com/anthropic/"),
        "https://api.deepseek.com/anthropic/v1"
    );
    assert_eq!(messages_api_root("https://x/v1"), "https://x/v1");
    assert_eq!(messages_api_root("https://x/v1/"), "https://x/v1");
    assert_eq!(
        messages_api_root("http://localhost:8080"),
        "http://localhost:8080/v1"
    );
}

// ---------------------------------------------------------------------------
// DeepSeekConfig::resolve
// ---------------------------------------------------------------------------

#[test]
fn resolve_minimal_config_uses_public_defaults() {
    // The env fallback is part of resolve; keep this test deterministic.
    unsafe {
        std::env::remove_var(BASE_URL_ENV);
        std::env::remove_var(API_KEY_ENV);
    }
    let options = DeepSeekConfig::default()
        .resolve()
        .expect("default config resolves");
    assert_eq!(options.base_url, PUBLIC_BASE_URL);
    assert_eq!(options.api_key, None);
    assert_eq!(options.max_tokens, 256_000);
    assert_eq!(options.default_context_window, 1_000_000);
    assert_eq!(options.models.len(), 2);
    assert_eq!(
        options.stream_idle_timeout,
        std::time::Duration::from_secs(300)
    );
    assert!(matches!(
        options.retry_policy,
        ResolvedRetryPolicy::Normal { max_retries: 5, .. }
    ));
}

#[test]
fn resolve_rejects_bad_base_urls() {
    assert_invalid(
        &config_with_base("not a url"),
        "llm-deepseek: Messages baseURL is not a valid URL: relative URL without a base",
    );
    for bad in [
        "https://x/?q=1",
        "https://x/#frag",
        "https://user@x",
        "https://user:pass@x",
        "ftp://x",
    ] {
        assert_invalid(
            &config_with_base(bad),
            "llm-deepseek: Messages baseURL must be an HTTP(S) root without credentials, query, or fragment",
        );
    }
}

#[test]
fn resolve_rejects_effort_with_disabled_thinking() {
    let config = DeepSeekConfig {
        thinking: Some(ThinkingPolicy::Disabled),
        reasoning_effort: Some(ReasoningEffort::High),
        ..config_with_base("https://x")
    };
    assert_invalid(
        &config,
        "llm-deepseek: only reasoningEffort \"off\" can be configured when thinking is disabled",
    );
    // "off" remains valid under disabled thinking.
    let config = DeepSeekConfig {
        thinking: Some(ThinkingPolicy::Disabled),
        reasoning_effort: Some(ReasoningEffort::Off),
        ..config_with_base("https://x")
    };
    config.resolve().expect("off effort is allowed");
}

#[test]
fn resolve_validates_numeric_bounds() {
    assert_invalid(
        &DeepSeekConfig {
            default_context_window: Some(1.5),
            ..config_with_base("https://x")
        },
        "llm-deepseek: defaultContextWindow must be a positive integer",
    );
    assert_invalid(
        &DeepSeekConfig {
            default_context_window: Some(0.0),
            ..config_with_base("https://x")
        },
        "llm-deepseek: defaultContextWindow must be a positive integer",
    );
    assert_invalid(
        &DeepSeekConfig {
            max_tokens: Some(1.5),
            ..config_with_base("https://x")
        },
        "llm-deepseek: maxTokens must be a positive safe integer",
    );
    assert_invalid(
        &DeepSeekConfig {
            max_tokens: Some(0.0),
            ..config_with_base("https://x")
        },
        "llm-deepseek: maxTokens must be a positive safe integer",
    );
    assert_invalid(
        &DeepSeekConfig {
            stream_idle_timeout_ms: Some(0.0),
            ..config_with_base("https://x")
        },
        "llm-deepseek: streamIdleTimeoutMs must be a positive finite number no greater than 2147483647",
    );
    assert_invalid(
        &DeepSeekConfig {
            stream_idle_timeout_ms: Some(f64::INFINITY),
            ..config_with_base("https://x")
        },
        "llm-deepseek: streamIdleTimeoutMs must be a positive finite number no greater than 2147483647",
    );
}

#[test]
fn resolve_validates_files_policy() {
    let mut config = config_with_base("https://x");
    config.files_api_timeout_ms = Some(0.0);
    assert_invalid(
        &config,
        "llm-deepseek: filesApiTimeoutMs must be a positive finite number no greater than 2147483647",
    );
    config.files_api_timeout_ms = Some(500.0);
    config.file_expires_after_seconds = Some(3_599);
    assert_invalid(
        &config,
        "llm-deepseek: fileExpiresAfterSeconds must be between 3600 and 2592000",
    );
    config.file_expires_after_seconds = Some(3_600);
    assert_invalid(
        &config,
        "llm-deepseek: fileRefreshMarginSeconds must be less than fileExpiresAfterSeconds",
    );
    config.file_refresh_margin_seconds = Some(60);
    config.file_quota_cleanup_batch = Some(0);
    assert_invalid(
        &config,
        "llm-deepseek: fileQuotaCleanupBatch must be between 1 and 1000",
    );
    config.file_quota_cleanup_batch = Some(10);
    config.resolve().expect("valid Files policy");
}

fn catalog_model(id: &str) -> CatalogModel {
    CatalogModel {
        id: id.to_string(),
        name: None,
        description: None,
        context_window: None,
        max_tokens: None,
        input_modalities: None,
        system_prompt_update: None,
        tool_update: None,
    }
}

#[test]
fn resolve_validates_the_model_catalog() {
    let base = config_with_base("https://x");
    let cases: Vec<(Vec<CatalogModel>, &str)> = vec![
        (
            vec![catalog_model(""), catalog_model("a")],
            "llm-deepseek: catalog model ids must be non-empty",
        ),
        (
            vec![CatalogModel {
                name: Some(String::new()),
                ..catalog_model("a")
            }],
            "llm-deepseek: catalog model \"a\" has an empty name",
        ),
        (
            vec![CatalogModel {
                context_window: Some(0),
                ..catalog_model("a")
            }],
            "llm-deepseek: catalog model \"a\" contextWindow must be a positive integer",
        ),
        (
            vec![CatalogModel {
                max_tokens: Some(0),
                ..catalog_model("a")
            }],
            "llm-deepseek: catalog model \"a\" maxTokens must be a positive integer",
        ),
        (
            vec![CatalogModel {
                input_modalities: Some(vec![]),
                ..catalog_model("a")
            }],
            "llm-deepseek: catalog model \"a\" inputModalities must not be empty",
        ),
        (
            vec![CatalogModel {
                input_modalities: Some(vec![ModelModality::Text, ModelModality::Text]),
                ..catalog_model("a")
            }],
            "llm-deepseek: catalog model \"a\" inputModalities must not contain duplicates",
        ),
        (
            vec![catalog_model("a"), catalog_model("a")],
            "llm-deepseek: duplicate catalog model \"a\"",
        ),
    ];
    for (models, expected) in cases {
        let config = DeepSeekConfig {
            models: Some(models),
            ..base.clone()
        };
        assert_invalid(&config, expected);
    }
    // Modalities default to text-only.
    let options = DeepSeekConfig {
        models: Some(vec![catalog_model("a")]),
        ..base
    }
    .resolve()
    .expect("catalog resolves");
    assert_eq!(
        options.models[0].input_modalities,
        Some(vec![ModelModality::Text])
    );
}

#[test]
fn resolve_surfaces_retry_policy_errors_with_the_config_path() {
    let config = DeepSeekConfig {
        retry_policy: Some(RetryPolicyConfig::Normal {
            max_retries: Some(-1.0),
            retryable_codes: None,
            backoff: None,
        }),
        ..config_with_base("https://x")
    };
    assert_invalid(
        &config,
        "llm-deepseek: retryPolicy.maxRetries must be a non-negative safe integer",
    );
}

#[test]
fn resolve_treats_an_empty_api_key_as_missing() {
    let options = DeepSeekConfig {
        api_key: Some(String::new()),
        ..config_with_base("https://x")
    }
    .resolve()
    .expect("resolve succeeds");
    assert_eq!(options.api_key, None);
    let options = DeepSeekConfig {
        api_key: Some("sk-real".to_string()),
        ..config_with_base("https://x")
    }
    .resolve()
    .expect("resolve succeeds");
    assert_eq!(options.api_key.as_deref(), Some("sk-real"));
}

#[test]
fn default_catalog_declares_both_official_models() {
    let models = default_models();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "deepseek-flash");
    assert_eq!(models[1].id, "deepseek-v4-pro");
    assert_eq!(models[0].context_window, Some(1_048_576));
    assert_eq!(models[1].context_window, Some(1_048_576));
}

// ---------------------------------------------------------------------------
// retry_after_ms / provider_request_id
// ---------------------------------------------------------------------------

fn headers(entries: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in entries {
        map.insert(
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            value.parse().expect("header value"),
        );
    }
    map
}

#[test]
fn retry_after_numeric_seconds() {
    assert_eq!(
        retry_after_ms(&headers(&[("retry-after", "2")])),
        Some(2000.0)
    );
    assert_eq!(
        retry_after_ms(&headers(&[("retry-after", "2.5")])),
        Some(2500.0)
    );
    assert_eq!(retry_after_ms(&headers(&[("retry-after", "0")])), None);
    assert_eq!(retry_after_ms(&headers(&[("retry-after", "abc")])), None);
    assert_eq!(retry_after_ms(&HeaderMap::new()), None);
}

#[test]
fn retry_after_http_date() {
    let future = retry_after_ms(&headers(&[(
        "retry-after",
        "Fri, 06 Nov 2099 10:00:00 GMT",
    )]));
    assert!(future.is_some_and(|delay| delay > 0.0));
    let past = retry_after_ms(&headers(&[(
        "retry-after",
        "Sun, 06 Nov 1994 10:00:00 GMT",
    )]));
    assert_eq!(past, None);
}

#[test]
fn request_id_header_priority() {
    assert_eq!(
        provider_request_id(&headers(&[("x-request-id", "rid-1")])),
        Some("rid-1".to_string())
    );
    assert_eq!(
        provider_request_id(&headers(&[
            ("request-id", "rid-2"),
            ("x-request-id", "rid-1"),
        ])),
        Some("rid-2".to_string())
    );
    assert_eq!(provider_request_id(&HeaderMap::new()), None);
}

// ---------------------------------------------------------------------------
// provider_error classification
// ---------------------------------------------------------------------------

fn raw_error(error_type: &str, message: &str) -> serde_json::Value {
    json!({"error": {"type": error_type, "message": message}})
}

#[test]
fn provider_error_detail_joins_code_type_and_message() {
    let raw = json!({"error": {"code": "c", "type": "t", "message": "m"}});
    assert_eq!(provider_error_detail(&raw), "c t m");
    assert_eq!(provider_error_detail(&json!({})), "");
}

#[test]
fn provider_error_classifies_http_statuses() {
    let cases: Vec<(Option<u16>, &str)> = vec![
        (Some(401), codes::AUTH),
        (Some(403), codes::AUTH),
        (Some(402), codes::QUOTA),
        (Some(429), codes::RATE_LIMIT),
        (Some(400), codes::INVALID_REQUEST),
        (Some(413), codes::INVALID_REQUEST),
        (Some(500), codes::SERVER),
        (Some(503), codes::SERVER),
    ];
    for (status, code) in cases {
        let error = provider_error(None, status, None, None);
        assert_eq!(error.code(), code, "status {status:?}");
        assert_eq!(error.status(), status.map(i64::from));
    }
    // An unknown status becomes its HTTP_<status> code.
    let error = provider_error(None, Some(418), None, None);
    assert_eq!(error.code(), "HTTP_418");
    // A stream-side failure without status is a server failure.
    let error = provider_error(None, None, None, None);
    assert_eq!(error.code(), codes::SERVER);
    assert_eq!(error.status(), None);
    assert_eq!(
        error.message(),
        "DeepSeek Messages request failed (stream error)"
    );
}

#[test]
fn provider_error_classifies_in_band_types() {
    let cases: Vec<(&str, &str)> = vec![
        ("authentication_error", codes::AUTH),
        ("permission_error", codes::AUTH),
        ("rate_limit_error", codes::RATE_LIMIT),
        ("invalid_request_error", codes::INVALID_REQUEST),
        ("api_error", codes::SERVER),
        ("overloaded_error", codes::SERVER),
    ];
    for (error_type, code) in cases {
        let error = provider_error(Some(&raw_error(error_type, "boom")), None, None, None);
        assert_eq!(error.code(), code, "type {error_type}");
        assert_eq!(error.message(), "boom");
    }
}

#[test]
fn provider_error_recognizes_quota_and_context_wording() {
    let quota = provider_error(
        Some(&raw_error(
            "invalid_request_error",
            "insufficient_quota: balance exhausted",
        )),
        Some(400),
        None,
        None,
    );
    assert_eq!(quota.code(), codes::QUOTA);

    let context = provider_error(
        Some(&raw_error(
            "invalid_request_error",
            "maximum context length exceeded",
        )),
        Some(400),
        None,
        None,
    );
    assert_eq!(context.code(), codes::CONTEXT_WINDOW_EXCEEDED);
}

#[test]
fn provider_error_attaches_retry_after_and_request_id() {
    let error = provider_error(
        Some(&raw_error("rate_limit_error", "slow down")),
        Some(429),
        Some(1500.0),
        Some("rid-9".to_string()),
    );
    assert_eq!(error.code(), codes::RATE_LIMIT);
    assert_eq!(error.provider_retry_after_ms(), Some(1500.0));
    assert_eq!(error.request_id().map(|id| id.as_str()), Some("rid-9"));
    let failure = error.failure();
    assert_eq!(failure.provider_retry_after_ms, Some(1500.0));
    assert_eq!(
        failure.request_id.map(|id| id.to_string()),
        Some("rid-9".to_string())
    );
}

// ---------------------------------------------------------------------------
// Provider construction (no network)
// ---------------------------------------------------------------------------

fn provider_config() -> DeepSeekConfig {
    DeepSeekConfig {
        api_key: Some("sk-test".to_string()),
        ..config_with_base("https://api.deepseek.com/anthropic")
    }
}

#[test]
fn provider_reports_route_info_and_retry_policy() {
    let provider = DeepSeekProvider::new(provider_config()).expect("provider builds");
    assert_eq!(
        provider.options().base_url,
        "https://api.deepseek.com/anthropic"
    );
    let provider = provider.with_route("custom-route", "Custom");
    let info = dsh_llm::LlmProvider::provider_info(&provider);
    assert_eq!(info.id, "custom-route");
    assert_eq!(info.name, "Custom");
    assert!(matches!(
        dsh_llm::LlmProvider::retry_policy(&provider),
        ResolvedRetryPolicy::Normal { .. }
    ));
}
