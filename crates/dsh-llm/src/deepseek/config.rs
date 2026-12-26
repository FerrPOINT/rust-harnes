//! Plugin configuration and the one explicit resolve step producing validated
//! protocol settings (`packages/llm/llm-deepseek/src/config.ts`,
//! `defaults.ts`, `models.ts`).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{LlmError, codes};
use crate::retry::{
    MAX_TIMER_DELAY_MS, ResolvedRetryPolicy, RetryPolicyConfig, resolve_retry_policy,
};

/// Public API default; a custom endpoint comes from `base_url` or the
/// `DEEPSEEK_BASE_URL` environment variable (`PUBLIC_BASE_URL`).
pub const PUBLIC_BASE_URL: &str = "https://api.deepseek.com/anthropic";

/// Default combined request/response context capacity (`DEFAULT_CONTEXT_WINDOW`).
pub const DEFAULT_CONTEXT_WINDOW: i64 = 1_000_000;

/// Default per-request output-token cap (`DEFAULT_MAX_TOKENS`).
pub const DEFAULT_MAX_TOKENS: i64 = 256_000;

/// Default maximum idle interval while one stream read is outstanding
/// (`DEFAULT_STREAM_IDLE_TIMEOUT_MS`).
pub const DEFAULT_STREAM_IDLE_TIMEOUT_MS: f64 = 300_000.0;
const DEFAULT_FILES_API_TIMEOUT_MS: f64 = 60_000.0;
const DEFAULT_FILE_EXPIRY_SECONDS: u32 = 7 * 24 * 60 * 60;
const DEFAULT_FILE_REFRESH_MARGIN_SECONDS: u32 = 60 * 60;
const DEFAULT_FILE_QUOTA_CLEANUP_BATCH: u16 = 100;

/// Environment variable naming this provider's endpoint.
pub const BASE_URL_ENV: &str = "DEEPSEEK_BASE_URL";

/// Environment variable read when `api_key` is absent.
pub const API_KEY_ENV: &str = "DEEPSEEK_API_KEY";

/// Context window of both official models, as the official `/models` listing
/// declares it.
const OFFICIAL_CONTEXT_WINDOW: i64 = 1_048_576;

/// Deployment thinking policy; `Disabled` limits every conversation request to
/// `off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThinkingPolicy {
    /// Thinking may be requested.
    #[serde(rename = "enabled")]
    Enabled,
    /// Thinking is disabled for every request.
    #[serde(rename = "disabled")]
    Disabled,
}

/// Default thinking effort (`off` disables thinking per request).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReasoningEffort {
    /// Thinking off.
    #[serde(rename = "off")]
    Off,
    /// Low effort.
    #[serde(rename = "low")]
    Low,
    /// High effort (the default).
    #[serde(rename = "high")]
    High,
    /// Max effort.
    #[serde(rename = "max")]
    Max,
}

impl ReasoningEffort {
    /// The wire id of this effort.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::High => "high",
            Self::Max => "max",
        }
    }
}

/// Accepted request modality of a catalog model (`ModelModality`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelModality {
    /// Text input.
    #[serde(rename = "text")]
    Text,
    /// Image input.
    #[serde(rename = "image")]
    Image,
}

/// How the endpoint reads system prompt updates (`SystemPromptUpdate`);
/// currently only `in-history` exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemPromptUpdate {
    /// The endpoint reads the latest `system` message at any position of the
    /// conversation as the complete effective system prompt.
    #[serde(rename = "in-history")]
    InHistory,
}

/// How the endpoint reads mid-conversation tool changes (`ToolUpdate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolUpdate {
    /// The endpoint reads addition and removal notices in conversation order.
    #[serde(rename = "in-history")]
    InHistory,
    /// The endpoint activates a `defer_loading` tool from a later
    /// `tool_addition` block.
    #[serde(rename = "addition-only")]
    AdditionOnly,
}

/// One optional model entry advertised by the adapter (`DeepSeekCatalogModel`,
/// without the deferred image-projection fields).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CatalogModel {
    /// Wire model id accepted by the configured endpoint.
    pub id: String,
    /// Selector label; defaults to `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional selector detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Known combined request/response context capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    /// Per-request output cap for this model; omission falls back to the
    /// profile's `max_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    /// Accepted request modalities; omission is text-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<ModelModality>>,
    /// System-prompt update capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_update: Option<SystemPromptUpdate>,
    /// Mid-conversation tool-change capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_update: Option<ToolUpdate>,
}

/// Advisory official model entries; deployments may replace the catalog
/// (`DEFAULT_MODELS`).
pub fn default_models() -> Vec<CatalogModel> {
    vec![
        CatalogModel {
            id: "deepseek-flash".to_string(),
            name: Some("DeepSeek-V4.1-Flash".to_string()),
            description: None,
            context_window: Some(OFFICIAL_CONTEXT_WINDOW),
            max_tokens: None,
            input_modalities: Some(vec![ModelModality::Text, ModelModality::Image]),
            system_prompt_update: Some(SystemPromptUpdate::InHistory),
            tool_update: Some(ToolUpdate::AdditionOnly),
        },
        CatalogModel {
            id: "deepseek-v4-pro".to_string(),
            name: Some("DeepSeek-V4-Pro".to_string()),
            description: Some(
                "Stronger agentic coding, knowledge, and difficult reasoning; suited to complex or quality-critical tasks at higher cost."
                    .to_string(),
            ),
            context_window: Some(OFFICIAL_CONTEXT_WINDOW),
            max_tokens: None,
            input_modalities: None,
            system_prompt_update: None,
            tool_update: None,
        },
    ]
}

/// Shared Messages request configuration. Omitted fields resolve to defaults;
/// an absent `api_key` falls back to `$DEEPSEEK_API_KEY` and is reported as
/// `MISSING_CREDENTIAL` at request time when neither supplies one.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeepSeekConfig {
    /// Endpoint base; falls back to `$DEEPSEEK_BASE_URL`, then the public API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// API key credential; falls back to `$DEEPSEEK_API_KEY`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Deployment thinking policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingPolicy>,
    /// Default thinking effort (default `high`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Default per-request output cap (default 256,000); a model's own cap and
    /// explicit request values win.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<f64>,
    /// Positive context capacity used when the selected model has no exact
    /// value (default 1,000,000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_context_window: Option<f64>,
    /// Advisory models shown by consumers; defaults to the official catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<CatalogModel>>,
    /// Maximum provider idle time while one stream read is outstanding, in
    /// milliseconds (default five minutes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_ms: Option<f64>,
    /// Bounds for image requests in each Messages representation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<ImageBudgetConfig>,
    /// Deadline to resolve each image through the Files API.
    pub files_api_timeout_ms: Option<f64>,
    /// Provider lifetime requested for uploaded image variants.
    pub file_expires_after_seconds: Option<u32>,
    /// Refresh a cached file id this long before its expected expiry.
    pub file_refresh_margin_seconds: Option<u32>,
    /// Maximum profile-owned images to reclaim after a storage quota failure.
    pub file_quota_cleanup_batch: Option<u16>,
    /// Provider-owned model-request retry policy; omission uses normal mode
    /// with five retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_policy: Option<RetryPolicyConfig>,
    /// Optional canonical session-log contribution to model requests.
    pub session_log: SessionLogConfig,
}

/// Settings for the DeepSeek model request's independent journal contribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionLogConfig {
    /// The official Messages route enables upload by default. A custom route
    /// requires an explicit opt-in.
    pub enabled: Option<bool>,
    /// Maximum UTF-8 bytes in the complete dsh_session_log field.
    pub max_bytes: Option<usize>,
}

/// DeepSeek Messages image limits, in bytes and retained occurrences.
/// An occurrence contributes separately even if it shares a stored object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageBudgetConfig {
    /// Maximum raw image bytes in the file-reference representation.
    pub max_request_files_bytes: u64,
    /// Maximum encoded image bytes in the inline base64 representation.
    pub max_inline_request_image_bytes: u64,
    /// Maximum image occurrences per model request.
    pub max_images_per_request: u64,
    /// Raw byte step used when selecting the oldest occurrences to omit.
    pub image_offload_byte_quantum: u64,
    /// Base64 byte step used when selecting the oldest occurrences to omit.
    pub inline_image_offload_byte_quantum: u64,
    /// Occurrence step used when the count exceeds the limit.
    pub image_offload_count_quantum: u64,
}

impl Default for ImageBudgetConfig {
    fn default() -> Self {
        Self {
            max_request_files_bytes: 128 * 1024 * 1024,
            max_inline_request_image_bytes: 20 * 1024 * 1024,
            max_images_per_request: 600,
            image_offload_byte_quantum: 64 * 1024 * 1024,
            inline_image_offload_byte_quantum: 10 * 1024 * 1024,
            image_offload_count_quantum: 20,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageBudget {
    pub max_bytes: u64,
    pub max_images: u64,
    pub byte_quantum: u64,
    pub count_quantum: u64,
}

impl ImageBudgetConfig {
    fn validate(self) -> Result<Self, LlmError> {
        const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
        for (limit, quantum, max, step) in [
            (
                "max_request_files_bytes",
                "image_offload_byte_quantum",
                self.max_request_files_bytes,
                self.image_offload_byte_quantum,
            ),
            (
                "max_inline_request_image_bytes",
                "inline_image_offload_byte_quantum",
                self.max_inline_request_image_bytes,
                self.inline_image_offload_byte_quantum,
            ),
            (
                "max_images_per_request",
                "image_offload_count_quantum",
                self.max_images_per_request,
                self.image_offload_count_quantum,
            ),
        ] {
            if max == 0 || max > MAX_SAFE_INTEGER {
                return Err(invalid_config(format!(
                    "llm-deepseek: images.{limit} must be a positive safe integer"
                )));
            }
            if step == 0 || step > max {
                return Err(invalid_config(format!(
                    "llm-deepseek: images.{quantum} must be positive and must not exceed images.{limit}"
                )));
            }
        }
        Ok(self)
    }

    pub(crate) fn raw(self) -> ImageBudget {
        ImageBudget {
            max_bytes: self.max_request_files_bytes,
            max_images: self.max_images_per_request,
            byte_quantum: self.image_offload_byte_quantum,
            count_quantum: self.image_offload_count_quantum,
        }
    }

    pub(crate) fn inline(self) -> ImageBudget {
        ImageBudget {
            max_bytes: self.max_inline_request_image_bytes,
            byte_quantum: self.inline_image_offload_byte_quantum,
            ..self.raw()
        }
    }
}

const DEFAULT_SESSION_LOG_BYTES: usize = 8 * 1024 * 1024;

/// Request defaults applied to every call (`RequestDefaults`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RequestDefaults {
    /// Deployment thinking policy.
    pub thinking: Option<ThinkingPolicy>,
    /// Default thinking effort.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Validated connection facts captured for one provider instance.
#[derive(Debug, Clone, PartialEq)]
pub struct DeepSeekOptions {
    /// Messages API root; custom paths remain unchanged.
    pub base_url: String,
    /// API key credential; `None` fails requests with `MISSING_CREDENTIAL`.
    pub api_key: Option<String>,
    /// Request defaults (thinking mode, effort).
    pub defaults: RequestDefaults,
    /// Default per-request output cap; explicit request values win.
    pub max_tokens: i64,
    /// Positive context capacity used when the selected model has no exact
    /// value.
    pub default_context_window: i64,
    /// Advisory models; requests remain unrestricted.
    pub models: Vec<CatalogModel>,
    /// Maximum provider idle time while one stream read is outstanding.
    pub stream_idle_timeout: Duration,
    pub(crate) images: ImageBudgetConfig,
    pub(crate) files: FilesPolicy,
    pub(crate) session_log_max_bytes: Option<usize>,
    /// Provider-owned model-request retry policy, already resolved.
    pub retry_policy: ResolvedRetryPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FilesPolicy {
    pub timeout: Duration,
    pub expiry_seconds: u32,
    pub refresh_margin_seconds: u32,
    pub quota_cleanup_batch: u16,
}

fn invalid_config(message: String) -> LlmError {
    LlmError::new(message, codes::INVALID_CONFIG)
}

/// Resolves and validates the advisory model catalog (`resolveModels`).
fn resolve_models(models: Option<&[CatalogModel]>) -> Result<Vec<CatalogModel>, LlmError> {
    let default;
    let models = match models {
        Some(models) => models,
        None => {
            default = default_models();
            &default
        }
    };
    let mut seen = std::collections::HashSet::new();
    let mut resolved = Vec::with_capacity(models.len());
    for model in models {
        if model.id.is_empty() {
            return Err(invalid_config(
                "llm-deepseek: catalog model ids must be non-empty".to_string(),
            ));
        }
        if model.name.as_deref() == Some("") {
            return Err(invalid_config(format!(
                "llm-deepseek: catalog model \"{}\" has an empty name",
                model.id
            )));
        }
        if let Some(context_window) = model.context_window
            && context_window <= 0
        {
            return Err(invalid_config(format!(
                "llm-deepseek: catalog model \"{}\" contextWindow must be a positive integer",
                model.id
            )));
        }
        if let Some(max_tokens) = model.max_tokens
            && max_tokens <= 0
        {
            return Err(invalid_config(format!(
                "llm-deepseek: catalog model \"{}\" maxTokens must be a positive integer",
                model.id
            )));
        }
        let input_modalities = model
            .input_modalities
            .clone()
            .unwrap_or_else(|| vec![ModelModality::Text]);
        if input_modalities.is_empty() {
            return Err(invalid_config(format!(
                "llm-deepseek: catalog model \"{}\" inputModalities must not be empty",
                model.id
            )));
        }
        let unique: std::collections::HashSet<_> = input_modalities.iter().collect();
        if unique.len() != input_modalities.len() {
            return Err(invalid_config(format!(
                "llm-deepseek: catalog model \"{}\" inputModalities must not contain duplicates",
                model.id
            )));
        }
        if !seen.insert(model.id.clone()) {
            return Err(invalid_config(format!(
                "llm-deepseek: duplicate catalog model \"{}\"",
                model.id
            )));
        }
        resolved.push(CatalogModel {
            input_modalities: Some(input_modalities),
            ..model.clone()
        });
    }
    Ok(resolved)
}

impl DeepSeekConfig {
    /// The one explicit resolve step from raw config to validated protocol
    /// settings (`resolveAdapterOptions`). Programmatic construction bypasses
    /// serde normalization, so every default and bound is re-judged here.
    pub fn resolve(&self) -> Result<DeepSeekOptions, LlmError> {
        if self.thinking == Some(ThinkingPolicy::Disabled)
            && self.reasoning_effort.is_some()
            && self.reasoning_effort != Some(ReasoningEffort::Off)
        {
            return Err(invalid_config(
                "llm-deepseek: only reasoningEffort \"off\" can be configured when thinking is disabled"
                    .to_string(),
            ));
        }
        let default_context_window = self
            .default_context_window
            .unwrap_or(DEFAULT_CONTEXT_WINDOW as f64);
        if default_context_window.fract() != 0.0 || default_context_window <= 0.0 {
            return Err(invalid_config(
                "llm-deepseek: defaultContextWindow must be a positive integer".to_string(),
            ));
        }
        let max_tokens = self.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS as f64);
        if max_tokens.fract() != 0.0 || max_tokens <= 0.0 || max_tokens > 9.007_199_254_740_991e15 {
            return Err(invalid_config(
                "llm-deepseek: maxTokens must be a positive safe integer".to_string(),
            ));
        }
        let stream_idle_timeout_ms = self
            .stream_idle_timeout_ms
            .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_MS);
        if !stream_idle_timeout_ms.is_finite()
            || stream_idle_timeout_ms <= 0.0
            || stream_idle_timeout_ms > MAX_TIMER_DELAY_MS
        {
            return Err(invalid_config(format!(
                "llm-deepseek: streamIdleTimeoutMs must be a positive finite number no greater than {MAX_TIMER_DELAY_MS}"
            )));
        }
        let base_url = self
            .base_url
            .clone()
            .or_else(|| std::env::var(BASE_URL_ENV).ok())
            .unwrap_or_else(|| PUBLIC_BASE_URL.to_string());
        let parsed = reqwest::Url::parse(&base_url).map_err(|error| {
            invalid_config(format!(
                "llm-deepseek: Messages baseURL is not a valid URL: {error}"
            ))
        })?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(invalid_config(
                "llm-deepseek: Messages baseURL must be an HTTP(S) root without credentials, query, or fragment"
                    .to_string(),
            ));
        }
        let max_bytes = self
            .session_log
            .max_bytes
            .unwrap_or(DEFAULT_SESSION_LOG_BYTES);
        if max_bytes == 0 {
            return Err(invalid_config(
                "llm-deepseek: sessionLog.maxBytes must be positive".into(),
            ));
        }
        let official = parsed.scheme() == "https"
            && parsed.host_str() == Some("api.deepseek.com")
            && parsed.port_or_known_default() == Some(443)
            && matches!(
                parsed.path().trim_end_matches('/'),
                "/anthropic" | "/anthropic/v1"
            );
        let enabled = self.session_log.enabled.unwrap_or(official);
        if enabled && parsed.scheme() == "http" && !is_loopback(&parsed) {
            return Err(invalid_config(
                "llm-deepseek: session log upload requires HTTPS or a loopback endpoint".into(),
            ));
        }
        // An empty credential is a missing one, matching the TS env handling.
        let api_key = self
            .api_key
            .clone()
            .or_else(|| std::env::var(API_KEY_ENV).ok())
            .filter(|key| !key.is_empty());
        Ok(DeepSeekOptions {
            base_url,
            api_key,
            defaults: RequestDefaults {
                thinking: self.thinking,
                reasoning_effort: self.reasoning_effort,
            },
            max_tokens: max_tokens as i64,
            default_context_window: default_context_window as i64,
            models: resolve_models(self.models.as_deref())?,
            stream_idle_timeout: Duration::from_secs_f64(stream_idle_timeout_ms / 1000.0),
            images: self.images.unwrap_or_default().validate()?,
            files: self.resolve_files()?,
            session_log_max_bytes: enabled.then_some(max_bytes),
            retry_policy: resolve_retry_policy(
                self.retry_policy.as_ref(),
                "llm-deepseek: retryPolicy",
            )?,
        })
    }

    fn resolve_files(&self) -> Result<FilesPolicy, LlmError> {
        let timeout = self
            .files_api_timeout_ms
            .unwrap_or(DEFAULT_FILES_API_TIMEOUT_MS);
        if !timeout.is_finite() || timeout <= 0.0 || timeout > MAX_TIMER_DELAY_MS {
            return Err(invalid_config(format!(
                "llm-deepseek: filesApiTimeoutMs must be a positive finite number no greater than {MAX_TIMER_DELAY_MS}"
            )));
        }
        let expiry_seconds = self
            .file_expires_after_seconds
            .unwrap_or(DEFAULT_FILE_EXPIRY_SECONDS);
        if !(3_600..=2_592_000).contains(&expiry_seconds) {
            return Err(invalid_config(
                "llm-deepseek: fileExpiresAfterSeconds must be between 3600 and 2592000".into(),
            ));
        }
        let refresh_margin_seconds = self
            .file_refresh_margin_seconds
            .unwrap_or(DEFAULT_FILE_REFRESH_MARGIN_SECONDS);
        if refresh_margin_seconds >= expiry_seconds {
            return Err(invalid_config(
                "llm-deepseek: fileRefreshMarginSeconds must be less than fileExpiresAfterSeconds"
                    .into(),
            ));
        }
        let quota_cleanup_batch = self
            .file_quota_cleanup_batch
            .unwrap_or(DEFAULT_FILE_QUOTA_CLEANUP_BATCH);
        if !(1..=1_000).contains(&quota_cleanup_batch) {
            return Err(invalid_config(
                "llm-deepseek: fileQuotaCleanupBatch must be between 1 and 1000".into(),
            ));
        }
        Ok(FilesPolicy {
            timeout: Duration::from_secs_f64(timeout / 1000.0),
            expiry_seconds,
            refresh_margin_seconds,
            quota_cleanup_batch,
        })
    }
}

pub(super) fn is_loopback(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
}

/// Resolves the API root without duplicating an explicit provider version path
/// (`messagesApiRoot`).
pub fn messages_api_root(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let versioned = reqwest::Url::parse(base)
        .map(|url| url.path().ends_with("/v1"))
        .unwrap_or(false);
    if versioned {
        base.to_string()
    } else {
        format!("{base}/v1")
    }
}

/// Required opt-in for mid-conversation `tool_addition` and `tool_removal`
/// blocks (`MESSAGES_TOOL_CHANGES_BETA`).
pub const MESSAGES_TOOL_CHANGES_BETA: &str = "mid-conversation-tool-changes-2026-07-01";
pub(crate) const MESSAGES_FILES_BETA: &str = "files-api-2025-04-14";

#[cfg(test)]
mod session_log_tests {
    use super::*;

    #[test]
    fn deepseek_session_log_resolves_the_actual_endpoint_and_explicit_policy() {
        for (endpoint, enabled, expected) in [
            (
                "https://api.deepseek.com/anthropic/v1/",
                None,
                Some(DEFAULT_SESSION_LOG_BYTES),
            ),
            ("https://api.deepseek.com/anthropic", Some(false), None),
            ("https://api.deepseek.com:8443/anthropic", None, None),
            (
                "https://api.deepseek.com.evil.example/anthropic",
                None,
                None,
            ),
            (
                "http://127.0.0.1:8080/anthropic",
                Some(true),
                Some(DEFAULT_SESSION_LOG_BYTES),
            ),
        ] {
            let config = DeepSeekConfig {
                base_url: Some(endpoint.into()),
                session_log: SessionLogConfig {
                    enabled,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert_eq!(
                config.resolve().unwrap().session_log_max_bytes,
                expected,
                "{endpoint}"
            );
        }
        let config = DeepSeekConfig {
            base_url: Some("http://non-loopback.example/anthropic".into()),
            session_log: SessionLogConfig {
                enabled: Some(true),
                max_bytes: None,
            },
            ..Default::default()
        };
        assert_eq!(config.resolve().unwrap_err().code(), codes::INVALID_CONFIG);
    }
}
