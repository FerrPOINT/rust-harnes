//! Normalize HTTP and in-band Messages errors into provider-neutral failures
//! (`packages/llm/llm-deepseek/src/transport.ts`).

use std::sync::LazyLock;

use regex::Regex;
use reqwest::header::HeaderMap;
use serde_json::Value;

use crate::error::{LlmError, codes, is_context_window_exceeded_error, is_quota_exceeded_error};

/// The `retry-after` numeric form (`/^\d+(?:\.\d+)?$/u`, ASCII digits).
static RETRY_AFTER_NUMERIC: LazyLock<Regex> =
    LazyLock::new(|| compile_regex(r"^[0-9]+(?:\.[0-9]+)?$"));

/// Compiles a static classifier pattern; a compile failure is a build-time
/// invariant violation and fails loud at first use.
pub(super) fn compile_regex(pattern: &str) -> Regex {
    match Regex::new(pattern) {
        Ok(regex) => regex,
        Err(error) => panic!("static classifier regex must compile: {error}"),
    }
}

/// Reads only the provider error fields used by bounded recovery
/// (`providerErrorDetail`): code, type, and message text joined with spaces,
/// without unrelated response fields.
pub fn provider_error_detail(raw: &Value) -> String {
    let Some(error) = raw.get("error").and_then(Value::as_object) else {
        return String::new();
    };
    ["code", "type", "message"]
        .iter()
        .filter_map(|key| error.get(*key).and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Provider-requested wait, in milliseconds, for an HTTP retry
/// (`retryAfterMs`): a positive delay for a numeric or HTTP-date
/// `Retry-After`.
pub fn retry_after_ms(headers: &HeaderMap) -> Option<f64> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    let delay = if RETRY_AFTER_NUMERIC.is_match(value) {
        value.parse::<f64>().ok()? * 1000.0
    } else {
        parse_http_date(value)? - chrono::Utc::now().timestamp_millis() as f64
    };
    (delay.is_finite() && delay > 0.0).then_some(delay)
}

/// Parses an HTTP-date (IMF-fixdate, as `Date.parse` accepts).
fn parse_http_date(value: &str) -> Option<f64> {
    let parsed = chrono::DateTime::parse_from_rfc2822(value)
        .or_else(|_| chrono::DateTime::parse_from_rfc2822(&value.replace(" GMT", " +0000")))
        .ok()?;
    Some(parsed.timestamp_millis() as f64)
}

/// The provider-issued request id of a rejected response, when present.
pub fn provider_request_id(headers: &HeaderMap) -> Option<String> {
    ["request-id", "x-request-id", "x-deepseek-request-id"]
        .iter()
        .find_map(|name| headers.get(*name))
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string)
}

/// Classifies a provider error without trusting arbitrary response fields
/// (`providerError`).
///
/// `raw` is the decoded response or in-band error event (when decodable);
/// `status` is the HTTP status when the error preceded streaming.
pub fn provider_error(
    raw: Option<&Value>,
    status: Option<u16>,
    retry_after_ms: Option<f64>,
    request_id: Option<String>,
) -> LlmError {
    let error = raw
        .and_then(|value| value.get("error"))
        .and_then(Value::as_object);
    let field = |key: &str| {
        error
            .and_then(|error| error.get(key))
            .and_then(Value::as_str)
    };
    let message = field("message")
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            format!(
                "DeepSeek Messages request failed ({})",
                status
                    .map(|status| status.to_string())
                    .unwrap_or_else(|| "stream error".to_string())
            )
        });
    let error_type = field("type").unwrap_or("");
    let detail = format!("{} {} {}", error_type, field("code").unwrap_or(""), message);
    let code = if matches!(status, Some(401 | 403))
        || matches!(error_type, "authentication_error" | "permission_error")
    {
        codes::AUTH.to_string()
    } else if is_quota_exceeded_error(&detail) || status == Some(402) {
        codes::QUOTA.to_string()
    } else if status == Some(429) || error_type == "rate_limit_error" {
        codes::RATE_LIMIT.to_string()
    } else if is_context_window_exceeded_error(&detail) {
        codes::CONTEXT_WINDOW_EXCEEDED.to_string()
    } else if matches!(status, Some(400 | 413)) || error_type == "invalid_request_error" {
        codes::INVALID_REQUEST.to_string()
    } else if status.is_some_and(|status| status >= 500)
        || matches!(error_type, "api_error" | "overloaded_error")
    {
        codes::SERVER.to_string()
    } else {
        match status {
            None => codes::SERVER.to_string(),
            Some(status) => format!("HTTP_{status}"),
        }
    };
    let mut failure = LlmError::new(message, code);
    if let Some(status) = status {
        failure = failure.with_status(i64::from(status));
    }
    if let Some(request_id) = request_id {
        failure = failure.with_request_id(request_id);
    }
    if let Some(delay) = retry_after_ms {
        failure = failure.with_provider_retry_after_ms(delay);
    }
    failure
}
