//! Provider-owned request-retry policy: configuration, resolution, and the
//! pure scheduling decision (`packages/llm/llm/src/retry-policy.ts` and the
//! policy half of `packages/llm/llm-retry/src/index.ts`).
//!
//! The durable `llm/retry` / `llm/retry-started` event writes and the loop
//! integration belong to the agent loop; this module owns the validated policy
//! and the deterministic delay arithmetic they share.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{DEFAULT_RETRYABLE_CODES, LlmError, codes};
use dsh_protocol::llm::LlmFailure;

/// `Number.MAX_SAFE_INTEGER`-bounded millisecond cap shared by every timer in
/// the harness (`MAX_TIMER_DELAY_MS`).
pub const MAX_TIMER_DELAY_MS: f64 = 2_147_483_647.0;

const DEFAULT_MAX_RETRIES: u64 = 5;
const DEFAULT_INITIAL_DELAY_MS: f64 = 500.0;
const DEFAULT_MAX_DELAY_MS: f64 = 10_000.0;
const DEFAULT_JITTER_RATIO: f64 = 0.1;

/// Bounded exponential backoff with symmetric jitter (`BackoffConfig`).
/// Omitted fields resolve to the documented defaults.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackoffConfig {
    /// Initial local exponential-backoff delay in milliseconds (default 500).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_delay_ms: Option<f64>,
    /// Maximum locally scheduled or accepted provider delay in milliseconds
    /// (default 10000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_delay_ms: Option<f64>,
    /// Symmetric random multiplier range around one (default 0.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_ratio: Option<f64>,
}

/// Provider-owned model-request retry policy configuration
/// (`RetryPolicyConfig`). Layered settings may retain normal-only fields after
/// switching to `always` mode; the resolver ignores those inactive fields.
/// Unknown keys are rejected, as the TS `validateKeys` does.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all_fields = "camelCase")]
pub enum RetryPolicyConfig {
    /// Retry only configured transient failure codes, up to a finite count.
    #[serde(rename = "normal")]
    Normal {
        /// Maximum eligible retries after the first request (default 5).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_retries: Option<f64>,
        /// Stable failure codes eligible for this policy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retryable_codes: Option<Vec<String>>,
        /// Local exponential-backoff and jitter configuration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backoff: Option<BackoffConfig>,
    },
    /// Retry every model-request failure until success or cancellation.
    #[serde(rename = "always")]
    Always {
        /// Local exponential-backoff and jitter configuration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backoff: Option<BackoffConfig>,
    },
}

/// Deserialization carrier of [`RetryPolicyConfig`]; both modes share one key
/// set (`NORMAL_POLICY_KEYS`/`ALWAYS_POLICY_KEYS`), so unknown keys fail here
/// and the mode check happens below.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetryPolicyConfigWire {
    /// Policy mode.
    mode: String,
    /// Normal-mode retry cap.
    max_retries: Option<f64>,
    /// Normal-mode retryable codes.
    retryable_codes: Option<Vec<String>>,
    /// Backoff configuration.
    backoff: Option<BackoffConfig>,
}

impl<'de> Deserialize<'de> for RetryPolicyConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = RetryPolicyConfigWire::deserialize(deserializer)?;
        match wire.mode.as_str() {
            "normal" => Ok(Self::Normal {
                max_retries: wire.max_retries,
                retryable_codes: wire.retryable_codes,
                backoff: wire.backoff,
            }),
            "always" => Ok(Self::Always {
                backoff: wire.backoff,
            }),
            _ => Err(serde::de::Error::custom(
                "mode must be \"normal\" or \"always\"",
            )),
        }
    }
}

/// Fully resolved backoff shared by both retry modes (`ResolvedRetryBackoff`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedBackoff {
    /// Initial exponential-backoff delay.
    pub initial_delay_ms: f64,
    /// Maximum scheduled or accepted provider delay.
    pub max_delay_ms: f64,
    /// Symmetric jitter multiplier range around one.
    pub jitter_ratio: f64,
}

/// Immutable provider policy captured with its registration
/// (`ResolvedRetryPolicy`).
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedRetryPolicy {
    /// Bounded transient retry policy.
    Normal {
        /// Maximum eligible retries after the first request.
        max_retries: u64,
        /// Stable failure codes eligible for this policy.
        retryable_codes: Vec<String>,
        /// Resolved backoff.
        backoff: ResolvedBackoff,
    },
    /// Unbounded retry policy for every model-request failure.
    Always {
        /// Resolved backoff.
        backoff: ResolvedBackoff,
    },
}

/// What the policy decides for one failed attempt (`{ kind: 'retry' }` or
/// fall-through to the next recovery listener in the TS plugin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RetryDecision {
    /// The policy declines to retry; the failure propagates.
    Pass,
    /// Schedule retry number `retry` (1-based) after `delay`.
    Retry {
        /// 1-based retry attempt number.
        retry: u64,
        /// Delay before the retry.
        delay: Duration,
    },
}

fn invalid_config(message: String) -> LlmError {
    LlmError::new(message, codes::INVALID_CONFIG)
}

fn resolve_backoff(
    config: Option<&BackoffConfig>,
    path: &str,
) -> Result<ResolvedBackoff, LlmError> {
    let initial_delay_ms = config
        .and_then(|c| c.initial_delay_ms)
        .unwrap_or(DEFAULT_INITIAL_DELAY_MS);
    let max_delay_ms = config
        .and_then(|c| c.max_delay_ms)
        .unwrap_or(DEFAULT_MAX_DELAY_MS);
    let jitter_ratio = config
        .and_then(|c| c.jitter_ratio)
        .unwrap_or(DEFAULT_JITTER_RATIO);

    if !initial_delay_ms.is_finite()
        || initial_delay_ms <= 0.0
        || initial_delay_ms > MAX_TIMER_DELAY_MS
    {
        return Err(invalid_config(format!(
            "{path}.initialDelayMs must be a positive finite number no greater than {MAX_TIMER_DELAY_MS}"
        )));
    }
    if !max_delay_ms.is_finite() || max_delay_ms <= 0.0 || max_delay_ms > MAX_TIMER_DELAY_MS {
        return Err(invalid_config(format!(
            "{path}.maxDelayMs must be a positive finite number no greater than {MAX_TIMER_DELAY_MS}"
        )));
    }
    if initial_delay_ms > max_delay_ms {
        return Err(invalid_config(format!(
            "{path}.initialDelayMs must be less than or equal to maxDelayMs"
        )));
    }
    if !jitter_ratio.is_finite() || !(0.0..=1.0).contains(&jitter_ratio) {
        return Err(invalid_config(format!(
            "{path}.jitterRatio must be between 0 and 1"
        )));
    }
    Ok(ResolvedBackoff {
        initial_delay_ms,
        max_delay_ms,
        jitter_ratio,
    })
}

/// Validates, defaults, and detaches one provider-owned retry policy
/// (`resolveRetryPolicy`). Omission selects the normal defaults.
///
/// `path` names the owning provider config in diagnostics.
pub fn resolve_retry_policy(
    config: Option<&RetryPolicyConfig>,
    path: &str,
) -> Result<ResolvedRetryPolicy, LlmError> {
    let Some(config) = config else {
        return Ok(ResolvedRetryPolicy::Normal {
            max_retries: DEFAULT_MAX_RETRIES,
            retryable_codes: DEFAULT_RETRYABLE_CODES
                .iter()
                .map(ToString::to_string)
                .collect(),
            backoff: resolve_backoff(None, &format!("{path}.backoff"))?,
        });
    };
    match config {
        RetryPolicyConfig::Normal {
            max_retries,
            retryable_codes,
            backoff,
        } => {
            let max_retries = max_retries.unwrap_or(DEFAULT_MAX_RETRIES as f64);
            if max_retries.fract() != 0.0
                || !(0.0..=9.007_199_254_740_991e15).contains(&max_retries)
            {
                return Err(invalid_config(format!(
                    "{path}.maxRetries must be a non-negative safe integer"
                )));
            }
            let retryable_codes = retryable_codes.clone().unwrap_or_else(|| {
                DEFAULT_RETRYABLE_CODES
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            });
            if retryable_codes.is_empty() {
                return Err(invalid_config(format!(
                    "{path}.retryableCodes must not be empty"
                )));
            }
            if retryable_codes.iter().any(|code| code.is_empty()) {
                return Err(invalid_config(format!(
                    "{path}.retryableCodes must contain only non-empty strings"
                )));
            }
            let unique: std::collections::BTreeSet<&String> = retryable_codes.iter().collect();
            if unique.len() != retryable_codes.len() {
                return Err(invalid_config(format!(
                    "{path}.retryableCodes must not contain duplicates"
                )));
            }
            Ok(ResolvedRetryPolicy::Normal {
                max_retries: max_retries as u64,
                retryable_codes,
                backoff: resolve_backoff(backoff.as_ref(), &format!("{path}.backoff"))?,
            })
        }
        RetryPolicyConfig::Always { backoff } => Ok(ResolvedRetryPolicy::Always {
            backoff: resolve_backoff(backoff.as_ref(), &format!("{path}.backoff"))?,
        }),
    }
}

/// Formats one number the way `JSON.stringify` renders it, keeping the
/// `policy_key` strings byte-compatible with the TS policy keys recorded in
/// golden sessions. Policy values are small finite magnitudes, so integer
/// values print without a fraction and everything else uses Rust's shortest
/// round-trip form, which matches JS in this range.
fn js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// Quotes one string the way `JSON.stringify` renders it (short escapes for
/// the named control characters, `\u00xx` for the rest).
fn json_string(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

impl ResolvedRetryPolicy {
    /// Resolved backoff of either mode.
    pub fn backoff(&self) -> &ResolvedBackoff {
        match self {
            Self::Normal { backoff, .. } | Self::Always { backoff } => backoff,
        }
    }

    /// Maximum eligible retries; unbounded in `always` mode.
    pub fn max_retries(&self) -> Option<u64> {
        match self {
            Self::Normal { max_retries, .. } => Some(*max_retries),
            Self::Always { .. } => None,
        }
    }

    /// The policy identity recorded in `llm/retry` events (`retryPolicyKey`):
    /// normal mode sorts its codes; always mode carries only backoff fields.
    pub fn policy_key(&self) -> String {
        let backoff = self.backoff();
        let tail = format!(
            ",{},{},{}]",
            js_number(backoff.initial_delay_ms),
            js_number(backoff.max_delay_ms),
            js_number(backoff.jitter_ratio)
        );
        match self {
            Self::Always { .. } => format!("[\"always\"{tail}"),
            Self::Normal {
                max_retries,
                retryable_codes,
                ..
            } => {
                let mut codes = retryable_codes.clone();
                codes.sort();
                let codes = codes
                    .iter()
                    .map(|code| json_string(code))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("[\"normal\",{max_retries},[{codes}]{tail}")
            }
        }
    }

    /// Bounded exponential backoff with symmetric jitter (`localDelay`).
    ///
    /// `retry` is the 1-based retry number; `random` is a sample in the
    /// inclusive zero-to-one range, injected so tests stay deterministic.
    pub fn local_delay(&self, retry: u64, random: f64) -> Duration {
        let backoff = self.backoff();
        let exponent = (retry.saturating_sub(1)).min(1024) as u32;
        let exponential =
            (backoff.initial_delay_ms * 2f64.powi(exponent as i32)).min(backoff.max_delay_ms);
        let jitter = 1.0 - backoff.jitter_ratio + 2.0 * backoff.jitter_ratio * random;
        Duration::from_secs_f64((exponential * jitter).min(backoff.max_delay_ms) / 1000.0)
    }

    /// The policy decision for one failed attempt (the scheduling half of the
    /// `llm-retry` recovery listener).
    ///
    /// `previous_retries` is the number of retries this provider/policy series
    /// already scheduled (the durable retry projection). A positive finite
    /// `provider_retry_after_ms` within the policy cap is honored verbatim; a
    /// provider delay above the cap declines in normal mode and falls back to
    /// the local backoff in always mode.
    pub fn decide(
        &self,
        failure: &LlmFailure,
        previous_retries: u64,
        random: f64,
    ) -> RetryDecision {
        if let Self::Normal {
            max_retries,
            retryable_codes,
            ..
        } = self
        {
            if !retryable_codes.iter().any(|code| code == &failure.code) {
                return RetryDecision::Pass;
            }
            if previous_retries >= *max_retries {
                return RetryDecision::Pass;
            }
        }
        let retry = previous_retries + 1;
        let backoff = self.backoff();
        let delay = match failure.provider_retry_after_ms {
            Some(ms) if ms.is_finite() && ms > 0.0 => {
                if ms > backoff.max_delay_ms {
                    match self {
                        Self::Normal { .. } => return RetryDecision::Pass,
                        Self::Always { .. } => self.local_delay(retry, random),
                    }
                } else {
                    Duration::from_secs_f64(ms / 1000.0)
                }
            }
            _ => self.local_delay(retry, random),
        };
        RetryDecision::Retry { retry, delay }
    }
}
