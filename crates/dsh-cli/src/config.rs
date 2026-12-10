//! The validated TOML profile configuration.
//!
//! Replaces the TS `cordis.yml` plugin composition: the Rust core composes
//! statically, so one config file carries exactly the knobs the composed
//! runtime reads — the provider route, the retry policy, and the filesystem
//! locations. Unknown fields are rejected (`deny_unknown_fields`), and every
//! value is validated at load; a bad configuration fails before any session
//! or network work starts.
//!
//! Credentials never live in this file: the API key is read from the
//! `DEEPSEEK_API_KEY` environment variable (the provider itself also accepts
//! `DEEPSEEK_BASE_URL` as the endpoint fallback).

use std::path::{Path, PathBuf};

use serde::Deserialize;

use dsh_llm::deepseek::{DeepSeekConfig, ReasoningEffort};
use dsh_llm::retry::{BackoffConfig, RetryPolicyConfig};

use crate::error::CliError;

/// The config file a flagless invocation reads when it exists in the working
/// directory.
pub const DEFAULT_CONFIG_FILE: &str = "dsh-rs.toml";

/// The default model route (the first entry of the official catalog).
pub const DEFAULT_MODEL: &str = "deepseek-flash";

/// The default session store root, relative to the working directory.
pub const DEFAULT_SESSIONS_DIR: &str = ".dsh-rs/sessions";

/// The top-level config schema (`dsh-rs.toml`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CliConfig {
    /// The DeepSeek provider route.
    pub provider: ProviderSection,
    /// Session persistence and working-directory locations.
    pub session: SessionSection,
}

/// The `[provider]` section. The API key is not a field: it comes from the
/// `DEEPSEEK_API_KEY` environment variable only.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderSection {
    /// Messages API root; falls back to `$DEEPSEEK_BASE_URL`, then the public
    /// API.
    pub base_url: Option<String>,
    /// Model id (default `deepseek-flash`).
    pub model: Option<String>,
    /// Default thinking effort (`off`/`low`/`high`/`max`).
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Per-request output-token cap; a positive safe integer.
    pub max_tokens: Option<f64>,
    /// Provider-owned request retry policy.
    pub retry: Option<RetrySection>,
}

/// The `[provider.retry]` section: the retry policy the provider applies to
/// transient model-request failures.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetrySection {
    /// `normal` retries configured transient codes up to `max_retries`;
    /// `always` retries every failure until success or cancellation.
    pub mode: RetryMode,
    /// Maximum eligible retries after the first request (`normal` mode;
    /// default 5).
    pub max_retries: Option<f64>,
    /// Stable failure codes eligible for retry (`normal` mode; default the
    /// provider's transient set).
    pub retryable_codes: Option<Vec<String>>,
    /// Initial exponential-backoff delay in milliseconds (default 500).
    pub initial_delay_ms: Option<f64>,
    /// Maximum backoff delay in milliseconds (default 10000).
    pub max_delay_ms: Option<f64>,
    /// Symmetric jitter multiplier range around one (default 0.1).
    pub jitter_ratio: Option<f64>,
}

/// Retry policy mode (`RetryPolicyConfig.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetryMode {
    /// Retry transient failures up to a finite count.
    Normal,
    /// Retry every failure until success or cancellation.
    Always,
}

/// The `[session]` section.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionSection {
    /// Working directory recorded in the session header and reported to the
    /// model (default: the process working directory).
    pub working_directory: Option<PathBuf>,
    /// Session store root (default: `<working_directory>/.dsh-rs/sessions`).
    pub sessions_dir: Option<PathBuf>,
}

/// A fully validated configuration, ready for the profile runs.
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    /// The provider configuration (validated by `DeepSeekConfig::resolve`).
    pub deepseek: DeepSeekConfig,
    /// The selected model id.
    pub model: String,
    /// The configured thinking effort, when set.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// The configured output-token cap, when set.
    pub max_tokens: Option<i64>,
    /// The working directory (absolute, existing).
    pub working_directory: PathBuf,
    /// The session store root (absolute).
    pub sessions_dir: PathBuf,
}

impl RetrySection {
    /// The equivalent provider retry policy.
    fn to_policy(&self) -> RetryPolicyConfig {
        let backoff = (self.initial_delay_ms.is_some()
            || self.max_delay_ms.is_some()
            || self.jitter_ratio.is_some())
        .then_some(BackoffConfig {
            initial_delay_ms: self.initial_delay_ms,
            max_delay_ms: self.max_delay_ms,
            jitter_ratio: self.jitter_ratio,
        });
        match self.mode {
            RetryMode::Normal => RetryPolicyConfig::Normal {
                max_retries: self.max_retries,
                retryable_codes: self.retryable_codes.clone(),
                backoff,
            },
            RetryMode::Always => RetryPolicyConfig::Always { backoff },
        }
    }
}

/// Load and validate the configuration: the explicit `--config` path (a
/// missing explicit file is an error), else `./dsh-rs.toml` when it exists,
/// else the documented defaults.
pub fn load(path: Option<&Path>) -> Result<ResolvedConfig, CliError> {
    let (config, origin) = match path {
        Some(path) => {
            let raw = std::fs::read_to_string(path).map_err(|source| CliError::ConfigIo {
                path: path.to_path_buf(),
                source,
            })?;
            let config: CliConfig =
                toml::from_str(&raw).map_err(|source| CliError::ConfigParse {
                    path: path.to_path_buf(),
                    source,
                })?;
            (config, path.display().to_string())
        }
        None => {
            let default = Path::new(DEFAULT_CONFIG_FILE);
            if default.exists() {
                let raw =
                    std::fs::read_to_string(default).map_err(|source| CliError::ConfigIo {
                        path: default.to_path_buf(),
                        source,
                    })?;
                let config: CliConfig =
                    toml::from_str(&raw).map_err(|source| CliError::ConfigParse {
                        path: default.to_path_buf(),
                        source,
                    })?;
                (config, DEFAULT_CONFIG_FILE.to_string())
            } else {
                (CliConfig::default(), "<defaults>".to_string())
            }
        }
    };
    resolve(&config, &origin)
}

/// Validate one parsed config into runtime-ready values.
fn resolve(config: &CliConfig, origin: &str) -> Result<ResolvedConfig, CliError> {
    let invalid = |message: String| CliError::config_invalid(origin.to_string(), message);
    let model = config
        .provider
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    if model.trim().is_empty() {
        return Err(invalid(
            "provider.model must be a non-empty model id".to_string(),
        ));
    }
    let working_directory = match &config.session.working_directory {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().map_err(|error| {
            invalid(format!(
                "session.working_directory is unset and the process working directory is \
                 unavailable: {error}"
            ))
        })?,
    };
    let working_directory = std::fs::canonicalize(&working_directory).map_err(|error| {
        invalid(format!(
            "session.working_directory {}: {error}",
            working_directory.display()
        ))
    })?;
    if !working_directory.is_dir() {
        return Err(invalid(format!(
            "session.working_directory {} is not a directory",
            working_directory.display()
        )));
    }
    let sessions_dir = match &config.session.sessions_dir {
        Some(dir) => {
            if dir.is_absolute() {
                dir.clone()
            } else {
                working_directory.join(dir)
            }
        }
        None => working_directory.join(DEFAULT_SESSIONS_DIR),
    };
    let deepseek = DeepSeekConfig {
        base_url: config.provider.base_url.clone(),
        api_key: None,
        thinking: None,
        reasoning_effort: config.provider.reasoning_effort,
        max_tokens: config.provider.max_tokens,
        default_context_window: None,
        models: None,
        stream_idle_timeout_ms: None,
        retry_policy: config.provider.retry.as_ref().map(RetrySection::to_policy),
    };
    // The one explicit resolve step re-judges every bound (base URL shape,
    // token caps, retry policy); its message names the offending field.
    deepseek
        .resolve()
        .map_err(|error| invalid(error.message().to_string()))?;
    let max_tokens = config.provider.max_tokens.map(|max| max as i64);
    Ok(ResolvedConfig {
        deepseek,
        model,
        reasoning_effort: config.provider.reasoning_effort,
        max_tokens,
        working_directory,
        sessions_dir,
    })
}

/// Fail loud when no DeepSeek credential is available: the provider would
/// otherwise only report `MISSING_CREDENTIAL` at request time, after the
/// session setup already ran.
pub fn require_api_key() -> Result<(), CliError> {
    match std::env::var(crate::error::API_KEY_ENV) {
        Ok(key) if !key.is_empty() => Ok(()),
        _ => Err(CliError::MissingCredential),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_resolves_to_defaults() {
        let config: CliConfig = toml::from_str("").expect("empty config parses");
        let resolved = resolve(&config, "<test>").expect("defaults resolve");
        assert_eq!(resolved.model, DEFAULT_MODEL);
        assert!(resolved.working_directory.is_absolute());
        assert_eq!(
            resolved.sessions_dir,
            resolved.working_directory.join(DEFAULT_SESSIONS_DIR)
        );
        assert!(resolved.max_tokens.is_none());
    }

    #[test]
    fn unknown_top_level_field_is_rejected() {
        let error = toml::from_str::<CliConfig>("bogus = 1").expect_err("unknown field fails");
        assert!(
            error.message().contains("unknown field"),
            "unexpected message: {error}"
        );
    }

    #[test]
    fn unknown_provider_field_is_rejected() {
        let error = toml::from_str::<CliConfig>("[provider]\nmodel = \"m\"\napi_key = \"x\"\n")
            .expect_err("api_key is not a config field");
        assert!(
            error.message().contains("unknown field"),
            "unexpected message: {error}"
        );
    }

    #[test]
    fn full_config_resolves() {
        let raw = r#"
[provider]
base_url = "http://127.0.0.1:8787/anthropic"
model = "deepseek-v4-pro"
reasoning_effort = "low"
max_tokens = 4096

[provider.retry]
mode = "normal"
max_retries = 2
initial_delay_ms = 1
max_delay_ms = 5
jitter_ratio = 0

[session]
working_directory = "."
sessions_dir = "store"
"#;
        let config: CliConfig = toml::from_str(raw).expect("config parses");
        let resolved = resolve(&config, "<test>").expect("config resolves");
        assert_eq!(resolved.model, "deepseek-v4-pro");
        assert_eq!(resolved.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(resolved.max_tokens, Some(4096));
        assert_eq!(
            resolved.sessions_dir,
            resolved.working_directory.join("store")
        );
        let options = resolved.deepseek.resolve().expect("provider resolves");
        assert_eq!(options.base_url, "http://127.0.0.1:8787/anthropic");
    }

    #[test]
    fn invalid_base_url_fails_loud() {
        let config: CliConfig =
            toml::from_str("[provider]\nbase_url = \"not a url\"\n").expect("config parses");
        let error = resolve(&config, "<test>").expect_err("base_url validation fails");
        assert!(
            matches!(error, CliError::ConfigInvalid { .. }),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn invalid_retry_fails_loud() {
        let config: CliConfig =
            toml::from_str("[provider.retry]\nmode = \"normal\"\nmax_retries = -1\n")
                .expect("config parses");
        let error = resolve(&config, "<test>").expect_err("retry validation fails");
        assert!(
            matches!(error, CliError::ConfigInvalid { .. }),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn unknown_retry_field_is_rejected() {
        let error =
            toml::from_str::<CliConfig>("[provider.retry]\nmode = \"normal\"\nretries = 3\n")
                .expect_err("unknown retry field fails");
        assert!(
            error.message().contains("unknown field"),
            "unexpected message: {error}"
        );
    }

    #[test]
    fn missing_working_directory_fails_loud() {
        let config: CliConfig =
            toml::from_str("[session]\nworking_directory = \"/definitely/not/a/real/dir\"\n")
                .expect("config parses");
        let error = resolve(&config, "<test>").expect_err("missing directory fails");
        assert!(
            matches!(error, CliError::ConfigInvalid { .. }),
            "unexpected error: {error}"
        );
    }
}
