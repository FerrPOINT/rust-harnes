//! Load-time validation and routed-model policy resolution
//! (`@deepseek-ai/dsh-compaction-basic` `config.ts`).
//!
//! `BasicCompactionConfig` is the untrusted configuration (serde rejects
//! unknown keys at parse, `resolve_config` validates values); the resolved
//! vocabulary is validated once and every later failure names the exact
//! provider/model target, mirroring `TargetPressureConfigError`.

use serde::{Deserialize, Serialize};

use crate::error::CompactionError;

/// Default request-pressure fraction for every routed model.
pub const DEFAULT_THRESHOLD_RATIO: f64 = 0.8;

/// Default verbatim-tail fraction for every routed model.
pub const DEFAULT_RETAIN_RATIO: f64 = 0.16;

/// Default pressure headroom beyond the routed output reservation.
pub const DEFAULT_HEADROOM_TOKENS: u64 = 65_536;

/// Default extra compaction attempts while pressure remains above threshold.
pub const DEFAULT_COMPACTION_RETRIES: u64 = 1;

/// Default retries after a confirmed context-window overflow.
pub const DEFAULT_MAX_OVERFLOW_RETRIES: u64 = 1;

/// Policy fields shared by the default policy and exact model overrides
/// (`CompactionPolicyConfig`). Every field is optional; resolution supplies
/// the defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompactionPolicyConfig {
    /// Window fraction for pressure; capped at the window minus reserved
    /// output and `headroomTokens`. Defaults to `0.8`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_ratio: Option<f64>,
    /// Additional pressure headroom beyond the routed output reservation.
    /// Defaults to `65536`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom_tokens: Option<u64>,
    /// Recent context retained as a fraction of the window minus reserved
    /// output tokens. Defaults to `0.16`; mutually exclusive with
    /// `retainTokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_ratio: Option<f64>,
    /// Absolute recent-context budget; mutually exclusive with `retainRatio`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_tokens: Option<u64>,
    /// Summary provider; set together with `summarizationModel`, or inherit
    /// the conversation target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization_provider: Option<String>,
    /// Summary model; set together with `summarizationProvider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization_model: Option<String>,
    /// Provider generation cap for summarization. Defaults to the resolved
    /// `headroomTokens`; an explicit cap must be positive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Extra attempts after the first compaction when pressure remains above
    /// threshold. Defaults to `1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_retries: Option<u64>,
    /// Maximum retries after a canonical context overflow; `0` disables
    /// recovery. Defaults to `1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_overflow_retries: Option<u64>,
}

/// Exact provider/model override merged over the default compaction policy
/// (`ModelCompactPolicyConfig`).
///
/// The policy fields are inlined rather than flattened: serde cannot combine
/// `flatten` with `deny_unknown_fields`, and stale keys must fail loud.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelCompactPolicyConfig {
    /// Registered provider route to match.
    pub provider: String,
    /// Exact routed model id to match within `provider`.
    pub model: String,
    /// See [`CompactionPolicyConfig::threshold_ratio`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_ratio: Option<f64>,
    /// See [`CompactionPolicyConfig::headroom_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom_tokens: Option<u64>,
    /// See [`CompactionPolicyConfig::retain_ratio`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_ratio: Option<f64>,
    /// See [`CompactionPolicyConfig::retain_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_tokens: Option<u64>,
    /// See [`CompactionPolicyConfig::summarization_provider`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization_provider: Option<String>,
    /// See [`CompactionPolicyConfig::summarization_model`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization_model: Option<String>,
    /// See [`CompactionPolicyConfig::max_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// See [`CompactionPolicyConfig::compaction_retries`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_retries: Option<u64>,
    /// See [`CompactionPolicyConfig::max_overflow_retries`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_overflow_retries: Option<u64>,
}

impl ModelCompactPolicyConfig {
    /// The partial policy fields without the match target.
    pub fn policy(&self) -> CompactionPolicyConfig {
        CompactionPolicyConfig {
            threshold_ratio: self.threshold_ratio,
            headroom_tokens: self.headroom_tokens,
            retain_ratio: self.retain_ratio,
            retain_tokens: self.retain_tokens,
            summarization_provider: self.summarization_provider.clone(),
            summarization_model: self.summarization_model.clone(),
            max_tokens: self.max_tokens,
            compaction_retries: self.compaction_retries,
            max_overflow_retries: self.max_overflow_retries,
        }
    }
}

/// Basic compaction configuration with an optional exact-target policy table
/// (`BasicCompactionConfig`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BasicCompactionConfig {
    /// See [`CompactionPolicyConfig::threshold_ratio`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_ratio: Option<f64>,
    /// See [`CompactionPolicyConfig::headroom_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom_tokens: Option<u64>,
    /// See [`CompactionPolicyConfig::retain_ratio`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_ratio: Option<f64>,
    /// See [`CompactionPolicyConfig::retain_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_tokens: Option<u64>,
    /// See [`CompactionPolicyConfig::summarization_provider`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization_provider: Option<String>,
    /// See [`CompactionPolicyConfig::summarization_model`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization_model: Option<String>,
    /// See [`CompactionPolicyConfig::max_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// See [`CompactionPolicyConfig::compaction_retries`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_retries: Option<u64>,
    /// See [`CompactionPolicyConfig::max_overflow_retries`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_overflow_retries: Option<u64>,
    /// Exact provider/model overrides; duplicate targets fail resolution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_policies: Vec<ModelCompactPolicyConfig>,
    /// Enable automatic step-boundary pressure and overflow-recovery triggers.
    /// Defaults to `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<bool>,
}

impl BasicCompactionConfig {
    /// The service-wide default policy fields.
    pub fn policy(&self) -> CompactionPolicyConfig {
        CompactionPolicyConfig {
            threshold_ratio: self.threshold_ratio,
            headroom_tokens: self.headroom_tokens,
            retain_ratio: self.retain_ratio,
            retain_tokens: self.retain_tokens,
            summarization_provider: self.summarization_provider.clone(),
            summarization_model: self.summarization_model.clone(),
            max_tokens: self.max_tokens,
            compaction_retries: self.compaction_retries,
            max_overflow_retries: self.max_overflow_retries,
        }
    }
}

/// Exactly one validated retention form (`ResolvedRetention`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResolvedRetention {
    /// Retain a fraction of the message budget.
    Ratio(f64),
    /// Retain an absolute token budget.
    Tokens(u64),
}

/// Validated policy fields shared before and after exact-target matching.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedPolicyFields {
    /// Pressure fraction of the context window.
    pub threshold_ratio: f64,
    /// Pressure headroom beyond the routed output reservation.
    pub headroom_tokens: u64,
    /// Summary provider; empty together with `summarization_model` to inherit
    /// the conversation target.
    pub summarization_provider: String,
    /// Summary model; empty together with `summarization_provider`.
    pub summarization_model: String,
    /// Summary output cap.
    pub max_tokens: u64,
    /// Extra compaction attempts above threshold.
    pub compaction_retries: u64,
    /// Maximum context-overflow recovery retries.
    pub max_overflow_retries: u64,
}

/// Validated config whose target-specific defaults remain unresolved
/// (`ResolvedConfig`).
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedConfig {
    /// Resolved default policy fields.
    pub fields: ResolvedPolicyFields,
    /// Default retention form.
    pub retention: ResolvedRetention,
    /// Validated exact-target overrides (still partial).
    pub model_policies: Vec<ModelCompactPolicyConfig>,
    /// Whether automatic triggers are enabled.
    pub auto: bool,
}

/// Fully merged policy for one routed conversation target, before capacity
/// scaling (`ResolvedTargetPolicy`).
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTargetPolicy {
    /// Exact provider route this policy serves.
    pub provider: String,
    /// Exact routed model id this policy serves.
    pub model: String,
    /// Merged policy fields.
    pub fields: ResolvedPolicyFields,
    /// Merged retention form.
    pub retention: ResolvedRetention,
}

/// One routed model's concrete pressure and retention budget
/// (`ResolvedCompactSpec`).
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedCompactSpec {
    /// The policy this budget was scaled from.
    pub policy: ResolvedTargetPolicy,
    /// Adapter-declared full window; the budgets below exclude reserved
    /// output tokens.
    pub context_window: u64,
    /// Estimated total at or above which compaction triggers.
    pub threshold_tokens: u64,
    /// Recent-tail budget retained verbatim by range selection.
    pub retain_tokens: u64,
}

/// The exact provider/model route a policy or spec serves.
pub fn target_key(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

/// Resolve and validate service defaults plus exact-target partial overrides
/// (`resolveConfig`). Misconfiguration fails loud with the failing field path.
pub fn resolve_config(config: &BasicCompactionConfig) -> Result<ResolvedConfig, CompactionError> {
    const NAME: &str = "BasicCompactionConfig";
    let default_policy = config.policy();
    validate_policy(&default_policy, NAME)?;

    let headroom_tokens = default_policy
        .headroom_tokens
        .unwrap_or(DEFAULT_HEADROOM_TOKENS);
    let max_tokens = default_policy.max_tokens.unwrap_or(headroom_tokens);
    assert_positive(
        max_tokens,
        "BasicCompactionConfig.maxTokens (explicit or from headroomTokens)",
    )?;
    let threshold_ratio = default_policy
        .threshold_ratio
        .unwrap_or(DEFAULT_THRESHOLD_RATIO);
    let retention = resolve_retention(
        &default_policy,
        ResolvedRetention::Ratio(DEFAULT_RETAIN_RATIO),
    );
    validate_ratio_retention(threshold_ratio, retention, NAME)?;

    let mut model_policies = config.model_policies.clone();
    let mut seen: Vec<(String, String)> = Vec::new();
    for (index, policy) in model_policies.iter_mut().enumerate() {
        let name = format!("BasicCompactionConfig: modelPolicies[{index}]");
        assert_non_empty(&policy.provider, &format!("{name}.provider"))?;
        assert_non_empty(&policy.model, &format!("{name}.model"))?;
        validate_policy(&policy.policy(), &name)?;
        let key = (policy.provider.clone(), policy.model.clone());
        if seen.contains(&key) {
            return Err(CompactionError::Config(format!(
                "BasicCompactionConfig: duplicate model policy for {}",
                target_key(&policy.provider, &policy.model)
            )));
        }
        seen.push(key);
        if policy.max_tokens.is_none()
            && default_policy.max_tokens.is_none()
            && let Some(headroom) = policy.headroom_tokens
        {
            policy.max_tokens = Some(headroom);
        }
        assert_positive(
            policy.max_tokens.unwrap_or(max_tokens),
            &format!("{name}.maxTokens (explicit or from headroomTokens)"),
        )?;
        validate_ratio_retention(
            policy.threshold_ratio.unwrap_or(threshold_ratio),
            resolve_retention(&policy.policy(), retention),
            &name,
        )?;
    }

    Ok(ResolvedConfig {
        fields: ResolvedPolicyFields {
            threshold_ratio,
            headroom_tokens,
            summarization_provider: default_policy.summarization_provider.unwrap_or_default(),
            summarization_model: default_policy.summarization_model.unwrap_or_default(),
            max_tokens,
            compaction_retries: default_policy
                .compaction_retries
                .unwrap_or(DEFAULT_COMPACTION_RETRIES),
            max_overflow_retries: default_policy
                .max_overflow_retries
                .unwrap_or(DEFAULT_MAX_OVERFLOW_RETRIES),
        },
        retention,
        model_policies,
        auto: config.auto.unwrap_or(true),
    })
}

/// Merge the exact provider/model override over the validated default policy
/// (`resolveTargetPolicy`).
pub fn resolve_target_policy(
    config: &ResolvedConfig,
    provider: &str,
    model: &str,
) -> ResolvedTargetPolicy {
    let target = config
        .model_policies
        .iter()
        .find(|policy| policy.provider == provider && policy.model == model);
    let fields = &config.fields;
    let pick = target.map(ModelCompactPolicyConfig::policy);
    let pick = pick.as_ref();
    ResolvedTargetPolicy {
        provider: provider.to_owned(),
        model: model.to_owned(),
        fields: ResolvedPolicyFields {
            threshold_ratio: pick
                .and_then(|p| p.threshold_ratio)
                .unwrap_or(fields.threshold_ratio),
            headroom_tokens: pick
                .and_then(|p| p.headroom_tokens)
                .unwrap_or(fields.headroom_tokens),
            summarization_provider: pick
                .and_then(|p| p.summarization_provider.clone())
                .unwrap_or_else(|| fields.summarization_provider.clone()),
            summarization_model: pick
                .and_then(|p| p.summarization_model.clone())
                .unwrap_or_else(|| fields.summarization_model.clone()),
            max_tokens: pick.and_then(|p| p.max_tokens).unwrap_or(fields.max_tokens),
            compaction_retries: pick
                .and_then(|p| p.compaction_retries)
                .unwrap_or(fields.compaction_retries),
            max_overflow_retries: pick
                .and_then(|p| p.max_overflow_retries)
                .unwrap_or(fields.max_overflow_retries),
        },
        retention: match pick {
            Some(policy) => resolve_retention(policy, config.retention),
            None => config.retention,
        },
    }
}

/// Scale one routed policy into concrete token budgets for its model capacity
/// (`resolveCompactSpec`).
///
/// Pressure is capped by both the window fraction and the capacity remaining
/// after the routed output reservation plus compaction headroom. Retention
/// scales the message budget before headroom is deducted.
///
/// # Errors
///
/// Fails loud with the exact target key when the window is not positive, the
/// reservation or headroom exhausts the window, or the retained budget
/// reaches the threshold.
pub fn resolve_compact_spec(
    policy: &ResolvedTargetPolicy,
    context_window: u64,
    reserved_completion_tokens: u64,
) -> Result<ResolvedCompactSpec, CompactionError> {
    let key = target_key(&policy.provider, &policy.model);
    if context_window == 0 {
        return Err(CompactionError::Config(format!(
            "BasicCompactionConfig: contextWindow ({context_window}) must be a positive integer"
        )));
    }
    let message_budget = context_window.saturating_sub(reserved_completion_tokens);
    if message_budget == 0 {
        return Err(CompactionError::Config(format!(
            "compaction-basic: {key} reserves {reserved_completion_tokens} completion tokens of \
             its {context_window}-token context window, leaving no message budget; configure the \
             adapter model's contextWindow above the effective request maxTokens"
        )));
    }
    let headroom = policy.fields.headroom_tokens;
    let pressure_budget = message_budget.saturating_sub(headroom);
    if pressure_budget == 0 {
        return Err(CompactionError::Config(format!(
            "compaction-basic: {key} reserves {reserved_completion_tokens} completion tokens and \
             {headroom} headroom tokens of its {context_window}-token context window, leaving no \
             pressure budget; reduce the effective request maxTokens or compaction \
             headroomTokens, or configure a larger adapter model contextWindow"
        )));
    }
    let threshold_tokens = (context_window as f64 * policy.fields.threshold_ratio)
        .min(pressure_budget as f64)
        .floor() as u64;
    let retain_tokens = match policy.retention {
        ResolvedRetention::Tokens(tokens) => tokens,
        ResolvedRetention::Ratio(ratio) => (message_budget as f64 * ratio).floor() as u64,
    };
    if retain_tokens >= threshold_tokens {
        return Err(CompactionError::Config(format!(
            "BasicCompactionConfig: {key} retainTokens ({retain_tokens}) must be less than \
             threshold tokens {threshold_tokens}"
        )));
    }
    Ok(ResolvedCompactSpec {
        policy: policy.clone(),
        context_window,
        threshold_tokens,
        retain_tokens,
    })
}

/// Whether the measured total crosses the pressure threshold
/// (`measurement.totalTokens >= spec.thresholdTokens` in TS).
pub fn needs_compaction(spec: &ResolvedCompactSpec, total_tokens: u64) -> bool {
    total_tokens >= spec.threshold_tokens
}

/// Choose an explicit retention form or inherit the already-resolved fallback
/// (`resolveRetention`).
fn resolve_retention(
    config: &CompactionPolicyConfig,
    fallback: ResolvedRetention,
) -> ResolvedRetention {
    if let Some(tokens) = config.retain_tokens {
        return ResolvedRetention::Tokens(tokens);
    }
    if let Some(ratio) = config.retain_ratio {
        return ResolvedRetention::Ratio(ratio);
    }
    fallback
}

/// Reject a capacity-independent retention conflict (`validateRatioRetention`).
fn validate_ratio_retention(
    threshold_ratio: f64,
    retention: ResolvedRetention,
    name: &str,
) -> Result<(), CompactionError> {
    if let ResolvedRetention::Ratio(retain_ratio) = retention
        && retain_ratio >= threshold_ratio
    {
        return Err(CompactionError::Config(format!(
            "{name}: retainRatio ({retain_ratio}) must be less than the resolved thresholdRatio \
             ({threshold_ratio})"
        )));
    }
    Ok(())
}

/// Validate the fields common to defaults and exact-target partial overrides
/// (`validatePolicy`); integer ranges are enforced by the `u64` types.
fn validate_policy(config: &CompactionPolicyConfig, name: &str) -> Result<(), CompactionError> {
    if let Some(ratio) = config.threshold_ratio {
        assert_ratio(ratio, &format!("{name}.thresholdRatio"))?;
    }
    if let Some(ratio) = config.retain_ratio {
        assert_ratio(ratio, &format!("{name}.retainRatio"))?;
    }
    if config.retain_ratio.is_some() && config.retain_tokens.is_some() {
        return Err(CompactionError::Config(format!(
            "{name}: retainRatio and retainTokens are mutually exclusive"
        )));
    }
    if let Some(max_tokens) = config.max_tokens {
        assert_positive(max_tokens, &format!("{name}.maxTokens"))?;
    }
    validate_summarization_pair(config, name)
}

/// Require one scope to omit, clear, or replace the summarization target as a
/// pair (`validateSummarizationPair`).
fn validate_summarization_pair(
    config: &CompactionPolicyConfig,
    name: &str,
) -> Result<(), CompactionError> {
    match (&config.summarization_provider, &config.summarization_model) {
        (None, None) => Ok(()),
        (Some(provider), Some(model)) if provider.is_empty() == model.is_empty() => Ok(()),
        _ => Err(CompactionError::Config(format!(
            "{name}: summarizationProvider and summarizationModel must be set together as an \
             empty or non-empty pair"
        ))),
    }
}

fn assert_non_empty(value: &str, name: &str) -> Result<(), CompactionError> {
    if value.is_empty() {
        return Err(CompactionError::Config(format!(
            "{name} must be a non-empty string"
        )));
    }
    Ok(())
}

fn assert_positive(value: u64, name: &str) -> Result<(), CompactionError> {
    if value == 0 {
        return Err(CompactionError::Config(format!(
            "{name} ({value}) must be a positive integer"
        )));
    }
    Ok(())
}

fn assert_ratio(value: f64, name: &str) -> Result<(), CompactionError> {
    if !value.is_finite() || value <= 0.0 || value > 1.0 {
        return Err(CompactionError::Config(format!(
            "{name} ({value}) must be a number in (0, 1]"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(config: &BasicCompactionConfig) -> ResolvedConfig {
        resolve_config(config).expect("valid config resolves")
    }

    #[test]
    fn uses_low_friction_service_wide_defaults() {
        let config = resolved(&BasicCompactionConfig::default());
        assert_eq!(config.fields.threshold_ratio, 0.8);
        assert_eq!(config.fields.headroom_tokens, 65_536);
        assert_eq!(config.retention, ResolvedRetention::Ratio(0.16));
        assert_eq!(config.fields.summarization_provider, "");
        assert_eq!(config.fields.summarization_model, "");
        assert_eq!(config.fields.max_tokens, 65_536);
        assert_eq!(config.fields.compaction_retries, 1);
        assert_eq!(config.fields.max_overflow_retries, 1);
        assert!(config.model_policies.is_empty());
        assert!(config.auto);
    }

    #[test]
    fn defaults_summary_generation_to_headroom_and_preserves_explicit_caps() {
        let config = resolved(&BasicCompactionConfig {
            headroom_tokens: Some(1_024),
            ..BasicCompactionConfig::default()
        });
        assert_eq!(config.fields.max_tokens, 1_024);

        let config = resolved(&BasicCompactionConfig {
            headroom_tokens: Some(1_024),
            max_tokens: Some(2_048),
            ..BasicCompactionConfig::default()
        });
        assert_eq!(config.fields.max_tokens, 2_048);
    }

    #[test]
    fn rejects_a_zero_summary_cap_inherited_from_headroom() {
        let error = resolve_config(&BasicCompactionConfig {
            headroom_tokens: Some(0),
            ..BasicCompactionConfig::default()
        })
        .expect_err("zero headroom without an explicit cap fails");
        assert!(error.to_string().contains("positive integer"), "{error}");
    }

    #[test]
    fn rejects_invalid_values_and_conflicting_retention() {
        let bad = [
            BasicCompactionConfig {
                threshold_ratio: Some(0.0),
                ..BasicCompactionConfig::default()
            },
            BasicCompactionConfig {
                threshold_ratio: Some(1.5),
                ..BasicCompactionConfig::default()
            },
            BasicCompactionConfig {
                retain_ratio: Some(0.1),
                retain_tokens: Some(10),
                ..BasicCompactionConfig::default()
            },
            BasicCompactionConfig {
                retain_ratio: Some(0.8),
                ..BasicCompactionConfig::default()
            },
            BasicCompactionConfig {
                max_tokens: Some(0),
                ..BasicCompactionConfig::default()
            },
            BasicCompactionConfig {
                summarization_provider: Some("p".into()),
                ..BasicCompactionConfig::default()
            },
            BasicCompactionConfig {
                summarization_provider: Some(String::new()),
                summarization_model: Some("m".into()),
                ..BasicCompactionConfig::default()
            },
        ];
        for config in bad {
            assert!(
                resolve_config(&config).is_err(),
                "config must fail: {config:?}"
            );
        }
    }

    #[test]
    fn rejects_unknown_keys_at_parse() {
        let error = serde_json::from_str::<BasicCompactionConfig>(r#"{"threshold": 10}"#)
            .expect_err("unknown key fails");
        assert!(error.to_string().contains("unknown field"), "{error}");
        let error = serde_json::from_str::<ModelCompactPolicyConfig>(
            r#"{"provider":"p","model":"m","headroom":1}"#,
        )
        .expect_err("unknown policy key fails");
        assert!(error.to_string().contains("unknown field"), "{error}");
    }

    #[test]
    fn merges_exact_target_overrides_and_rejects_duplicates() {
        let config = BasicCompactionConfig {
            threshold_ratio: Some(0.8),
            model_policies: vec![ModelCompactPolicyConfig {
                provider: "local".into(),
                model: "small-context".into(),
                threshold_ratio: Some(0.7),
                headroom_tokens: Some(4_096),
                retain_tokens: Some(2_048),
                ..ModelCompactPolicyConfig::default()
            }],
            ..BasicCompactionConfig::default()
        };
        let resolved = resolved(&config);
        // The per-model maxTokens falls back to the per-model headroom.
        let policy = resolve_target_policy(&resolved, "local", "small-context");
        assert_eq!(policy.fields.threshold_ratio, 0.7);
        assert_eq!(policy.fields.headroom_tokens, 4_096);
        assert_eq!(policy.fields.max_tokens, 4_096);
        assert_eq!(policy.retention, ResolvedRetention::Tokens(2_048));
        // Other routes keep the defaults.
        let other = resolve_target_policy(&resolved, "other", "model");
        assert_eq!(other.fields.threshold_ratio, 0.8);
        assert_eq!(other.retention, ResolvedRetention::Ratio(0.16));

        let mut duplicate = config;
        duplicate.model_policies.push(ModelCompactPolicyConfig {
            provider: "local".into(),
            model: "small-context".into(),
            ..ModelCompactPolicyConfig::default()
        });
        let error = resolve_config(&duplicate).expect_err("duplicate target fails");
        assert!(
            error.to_string().contains("duplicate model policy"),
            "{error}"
        );
    }

    #[test]
    fn scales_budgets_per_model_capacity() {
        let resolved = resolved(&BasicCompactionConfig {
            headroom_tokens: Some(10_000),
            ..BasicCompactionConfig::default()
        });
        let policy = resolve_target_policy(&resolved, "p", "m");
        let spec = resolve_compact_spec(&policy, 100_000, 4_000).expect("spec resolves");
        // messageBudget = 96_000; pressureBudget = 86_000; ratio cap = 80_000.
        assert_eq!(spec.threshold_tokens, 80_000);
        // retention = floor(96_000 * 0.16).
        assert_eq!(spec.retain_tokens, 15_360);
        assert!(needs_compaction(&spec, 80_000));
        assert!(!needs_compaction(&spec, 79_999));
    }

    #[test]
    fn caps_pressure_by_remaining_capacity() {
        let resolved = resolved(&BasicCompactionConfig::default());
        let policy = resolve_target_policy(&resolved, "p", "m");
        let spec = resolve_compact_spec(&policy, 100_000, 0).expect("spec resolves");
        // headroom 65_536 caps below the 80_000 ratio threshold.
        assert_eq!(spec.threshold_tokens, 34_464);
    }

    #[test]
    fn fails_loud_when_budgets_do_not_fit() {
        let resolved_config = resolved(&BasicCompactionConfig::default());
        let policy = resolve_target_policy(&resolved_config, "p", "m");
        let error = resolve_compact_spec(&policy, 0, 0).expect_err("zero window");
        assert!(error.to_string().contains("positive integer"), "{error}");
        let error = resolve_compact_spec(&policy, 100_000, 100_000).expect_err("no message budget");
        assert!(
            error.to_string().contains("leaving no message budget"),
            "{error}"
        );
        let error = resolve_compact_spec(&policy, 65_536, 0).expect_err("no pressure budget");
        assert!(
            error.to_string().contains("leaving no pressure budget"),
            "{error}"
        );

        let retained = resolved(&BasicCompactionConfig {
            retain_tokens: Some(90_000),
            ..BasicCompactionConfig::default()
        });
        let policy = resolve_target_policy(&retained, "p", "m");
        let error =
            resolve_compact_spec(&policy, 100_000, 0).expect_err("retention reaches threshold");
        assert!(
            error.to_string().contains("retainTokens (90000)"),
            "{error}"
        );
    }
}
