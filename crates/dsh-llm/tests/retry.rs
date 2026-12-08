//! Tests of the provider-owned retry policy (`retry-policy.ts`, `llm-retry`).

use std::time::Duration;

use dsh_llm::error::{DEFAULT_RETRYABLE_CODES, codes};
use dsh_llm::retry::{
    BackoffConfig, MAX_TIMER_DELAY_MS, ResolvedBackoff, ResolvedRetryPolicy, RetryDecision,
    RetryPolicyConfig, resolve_retry_policy,
};
use dsh_protocol::llm::LlmFailure;

fn failure(code: &str) -> LlmFailure {
    LlmFailure {
        message: "failure".to_string(),
        code: code.to_string(),
        status: None,
        provider_retry_after_ms: None,
        request_id: None,
        offload_images: None,
    }
}

fn default_policy() -> ResolvedRetryPolicy {
    resolve_retry_policy(None, "cfg").expect("default policy resolves")
}

fn normal_policy(
    max_retries: Option<f64>,
    retryable_codes: Option<Vec<String>>,
    backoff: Option<BackoffConfig>,
) -> ResolvedRetryPolicy {
    resolve_retry_policy(
        Some(&RetryPolicyConfig::Normal {
            max_retries,
            retryable_codes,
            backoff,
        }),
        "cfg.retryPolicy",
    )
    .expect("policy resolves")
}

fn assert_ms(delay: Duration, expected_ms: f64) {
    assert!(
        (delay.as_secs_f64() * 1000.0 - expected_ms).abs() < 0.001,
        "expected {expected_ms} ms, got {delay:?}"
    );
}

#[test]
fn resolve_defaults() {
    let policy = default_policy();
    let expected_codes: Vec<String> = DEFAULT_RETRYABLE_CODES
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        policy,
        ResolvedRetryPolicy::Normal {
            max_retries: 5,
            retryable_codes: expected_codes,
            backoff: ResolvedBackoff {
                initial_delay_ms: 500.0,
                max_delay_ms: 10_000.0,
                jitter_ratio: 0.1,
            },
        }
    );
    assert_eq!(policy.max_retries(), Some(5));
    // Golden policy key of the default policy, byte-compatible with the TS
    // `retryPolicyKey` recorded in golden sessions.
    assert_eq!(
        policy.policy_key(),
        "[\"normal\",5,[\"EMPTY_RESPONSE\",\"INVALID_TOOL_ARGUMENTS\",\"RATE_LIMIT\",\"SERVER\",\"TIMEOUT\",\"TRANSPORT\"],500,10000,0.1]"
    );
}

#[test]
fn resolve_reports_validation_paths() {
    let cases: Vec<(RetryPolicyConfig, &str)> = vec![
        (
            RetryPolicyConfig::Normal {
                max_retries: Some(1.5),
                retryable_codes: None,
                backoff: None,
            },
            "cfg.retryPolicy.maxRetries must be a non-negative safe integer",
        ),
        (
            RetryPolicyConfig::Normal {
                max_retries: Some(-1.0),
                retryable_codes: None,
                backoff: None,
            },
            "cfg.retryPolicy.maxRetries must be a non-negative safe integer",
        ),
        (
            RetryPolicyConfig::Normal {
                max_retries: None,
                retryable_codes: Some(vec![]),
                backoff: None,
            },
            "cfg.retryPolicy.retryableCodes must not be empty",
        ),
        (
            RetryPolicyConfig::Normal {
                max_retries: None,
                retryable_codes: Some(vec![String::new()]),
                backoff: None,
            },
            "cfg.retryPolicy.retryableCodes must contain only non-empty strings",
        ),
        (
            RetryPolicyConfig::Normal {
                max_retries: None,
                retryable_codes: Some(vec!["A".to_string(), "A".to_string()]),
                backoff: None,
            },
            "cfg.retryPolicy.retryableCodes must not contain duplicates",
        ),
        (
            RetryPolicyConfig::Normal {
                max_retries: None,
                retryable_codes: None,
                backoff: Some(BackoffConfig {
                    initial_delay_ms: Some(0.0),
                    max_delay_ms: None,
                    jitter_ratio: None,
                }),
            },
            "cfg.retryPolicy.backoff.initialDelayMs must be a positive finite number no greater than 2147483647",
        ),
        (
            RetryPolicyConfig::Normal {
                max_retries: None,
                retryable_codes: None,
                backoff: Some(BackoffConfig {
                    initial_delay_ms: None,
                    max_delay_ms: Some(MAX_TIMER_DELAY_MS + 1.0),
                    jitter_ratio: None,
                }),
            },
            "cfg.retryPolicy.backoff.maxDelayMs must be a positive finite number no greater than 2147483647",
        ),
        (
            RetryPolicyConfig::Normal {
                max_retries: None,
                retryable_codes: None,
                backoff: Some(BackoffConfig {
                    initial_delay_ms: Some(2000.0),
                    max_delay_ms: Some(1000.0),
                    jitter_ratio: None,
                }),
            },
            "cfg.retryPolicy.backoff.initialDelayMs must be less than or equal to maxDelayMs",
        ),
        (
            RetryPolicyConfig::Normal {
                max_retries: None,
                retryable_codes: None,
                backoff: Some(BackoffConfig {
                    initial_delay_ms: None,
                    max_delay_ms: None,
                    jitter_ratio: Some(1.5),
                }),
            },
            "cfg.retryPolicy.backoff.jitterRatio must be between 0 and 1",
        ),
    ];
    for (config, expected) in cases {
        let error = resolve_retry_policy(Some(&config), "cfg.retryPolicy")
            .expect_err("invalid policy must fail");
        assert_eq!(error.code(), codes::INVALID_CONFIG);
        assert_eq!(error.message(), expected);
    }
}

#[test]
fn resolve_always_mode_ignores_normal_only_fields() {
    let policy = resolve_retry_policy(
        Some(&RetryPolicyConfig::Always {
            backoff: Some(BackoffConfig {
                initial_delay_ms: Some(100.0),
                max_delay_ms: Some(200.0),
                jitter_ratio: Some(0.0),
            }),
        }),
        "cfg.retryPolicy",
    )
    .expect("always policy resolves");
    assert_eq!(policy.max_retries(), None);
    assert_eq!(
        policy.backoff(),
        &ResolvedBackoff {
            initial_delay_ms: 100.0,
            max_delay_ms: 200.0,
            jitter_ratio: 0.0,
        }
    );
    assert_eq!(policy.policy_key(), "[\"always\",100,200,0]");
}

#[test]
fn policy_key_golden_for_custom_normal_policy() {
    let policy = normal_policy(
        Some(2.0),
        None,
        Some(BackoffConfig {
            initial_delay_ms: Some(1.0),
            max_delay_ms: Some(1.0),
            jitter_ratio: Some(0.0),
        }),
    );
    assert_eq!(
        policy.policy_key(),
        "[\"normal\",2,[\"EMPTY_RESPONSE\",\"INVALID_TOOL_ARGUMENTS\",\"RATE_LIMIT\",\"SERVER\",\"TIMEOUT\",\"TRANSPORT\"],1,1,0]"
    );
}

#[test]
fn config_serialization_uses_tagged_mode() {
    let config = RetryPolicyConfig::Normal {
        max_retries: None,
        retryable_codes: None,
        backoff: None,
    };
    assert_eq!(
        serde_json::to_value(&config).expect("serialize"),
        serde_json::json!({"mode": "normal"})
    );
    let parsed: RetryPolicyConfig =
        serde_json::from_value(serde_json::json!({"mode": "normal", "maxRetries": 2}))
            .expect("deserialize");
    assert_eq!(
        parsed,
        RetryPolicyConfig::Normal {
            max_retries: Some(2.0),
            retryable_codes: None,
            backoff: None,
        }
    );
    let error = serde_json::from_value::<RetryPolicyConfig>(serde_json::json!({"mode": "weird"}))
        .expect_err("unknown mode must fail");
    assert!(error.to_string().contains("\"normal\" or \"always\""));
    let error = serde_json::from_value::<RetryPolicyConfig>(
        serde_json::json!({"mode": "normal", "bogus": 1}),
    )
    .expect_err("unknown key must fail");
    assert!(error.to_string().contains("unknown field"));
}

#[test]
fn decide_matrix_normal_policy() {
    let policy = default_policy();
    // Non-retryable code passes.
    assert_eq!(
        policy.decide(&failure(codes::AUTH), 0, 0.5),
        RetryDecision::Pass
    );
    // Retryable code retries while attempts remain.
    assert_eq!(
        policy.decide(&failure(codes::RATE_LIMIT), 0, 0.5),
        RetryDecision::Retry {
            retry: 1,
            delay: Duration::from_secs_f64(0.5),
        }
    );
    // The retry cap ends the series.
    assert_eq!(
        policy.decide(&failure(codes::SERVER), 5, 0.5),
        RetryDecision::Pass
    );
}

#[test]
fn decide_honors_provider_retry_after_within_the_cap() {
    let policy = default_policy();
    let mut failure = failure(codes::RATE_LIMIT);
    failure.provider_retry_after_ms = Some(2000.0);
    assert_eq!(
        policy.decide(&failure, 0, 0.5),
        RetryDecision::Retry {
            retry: 1,
            delay: Duration::from_secs(2),
        }
    );
}

#[test]
fn decide_declines_provider_delay_above_the_cap_in_normal_mode() {
    let policy = default_policy();
    let mut failure = failure(codes::RATE_LIMIT);
    failure.provider_retry_after_ms = Some(20_000.0);
    assert_eq!(policy.decide(&failure, 0, 0.5), RetryDecision::Pass);
}

#[test]
fn decide_falls_back_to_local_delay_above_the_cap_in_always_mode() {
    let policy = resolve_retry_policy(Some(&RetryPolicyConfig::Always { backoff: None }), "cfg")
        .expect("always resolves");
    let mut failure = failure(codes::AUTH);
    failure.provider_retry_after_ms = Some(20_000.0);
    assert_eq!(
        policy.decide(&failure, 0, 1.0),
        RetryDecision::Retry {
            retry: 1,
            delay: Duration::from_secs_f64(0.55),
        }
    );
}

#[test]
fn decide_always_mode_retries_every_failure() {
    let policy = resolve_retry_policy(Some(&RetryPolicyConfig::Always { backoff: None }), "cfg")
        .expect("always resolves");
    for retry in [0, 5, 100] {
        assert!(matches!(
            policy.decide(&failure(codes::AUTH), retry, 0.5),
            RetryDecision::Retry { .. }
        ));
    }
}

#[test]
fn local_delay_applies_symmetric_jitter() {
    let policy = default_policy();
    assert_ms(policy.local_delay(1, 0.0), 450.0);
    assert_ms(policy.local_delay(1, 0.5), 500.0);
    assert_ms(policy.local_delay(1, 1.0), 550.0);
    assert_ms(policy.local_delay(2, 0.5), 1000.0);
    // The exponential part is capped by maxDelayMs.
    assert_ms(policy.local_delay(40, 1.0), 10_000.0);
    assert_ms(policy.local_delay(40, 0.0), 9000.0);
}
