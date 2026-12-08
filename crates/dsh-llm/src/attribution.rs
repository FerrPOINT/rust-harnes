//! App attribution: the non-secret product identity every provider request
//! sends as `User-Agent` (`packages/llm/llm/src/attribution.ts`).

use std::sync::LazyLock;

use regex::Regex;

use crate::error::{LlmError, codes};

/// RFC 9110 §10.1.5 `product = token ["/" product-version]`.
static PRODUCT: LazyLock<Regex> = LazyLock::new(|| {
    match Regex::new(r"^[!#$%&'*+.^_`|~0-9A-Za-z-]+(?:/[!#$%&'*+.^_`|~0-9A-Za-z-]+)?$") {
        Ok(regex) => regex,
        Err(error) => panic!("static product-token regex must compile: {error}"),
    }
});

/// Static public application identity sent to LLM providers.
///
/// Every field is a public product fact, safe on every request: no secrets,
/// local paths, session ids, prompt text, or per-user identifiers belong here,
/// and nothing per-request may influence the values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIdentity {
    /// `User-Agent` product token (lowercase, hyphenated).
    pub product: String,
    /// Product version; sourced from package metadata, never hand-copied.
    pub version: String,
    /// Repository home URL of the app, used as the `User-Agent` comment.
    pub url: String,
    /// RFC 9110 product token appended after the comment, such as
    /// `dsh-profile/web`.
    pub suffix: Option<String>,
}

impl AppIdentity {
    /// The harness's own identity: the default every adapter sends. Its
    /// `suffix` reads `DSH_USER_AGENT_SUFFIX`; omission cannot suppress
    /// attribution.
    pub fn harness() -> Self {
        Self {
            product: "deepseek-harness".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            url: "https://github.com/deepseek-ai/deepseek-harness".to_string(),
            suffix: None,
        }
    }

    /// The standard `User-Agent` value: `product/version (+url)`, then
    /// ` suffix` when present (`userAgent`).
    pub fn user_agent(&self) -> String {
        let base = format!("{}/{} (+{})", self.product, self.version, self.url);
        match &self.suffix {
            Some(suffix) => format!("{base} {suffix}"),
            None => base,
        }
    }
}

/// Reads the launching application's `User-Agent` suffix. It is a process
/// environment value rather than config because attribution runs without a
/// plugin context. An unset or empty value contributes no suffix; a value that
/// is not an RFC 9110 product token fails loud.
pub fn launch_suffix() -> Result<Option<String>, LlmError> {
    match std::env::var("DSH_USER_AGENT_SUFFIX") {
        Ok(value) if !value.is_empty() => {
            if !PRODUCT.is_match(&value) {
                return Err(LlmError::new(
                    format!(
                        "DSH_USER_AGENT_SUFFIX must be an RFC 9110 product token; got {value:?}"
                    ),
                    codes::INVALID_CONFIG,
                ));
            }
            Ok(Some(value))
        }
        _ => Ok(None),
    }
}

/// The attribution headers an adapter must send on every provider request
/// (`attributionHeaders`). Currently just `user-agent`.
pub fn attribution_headers(identity: &AppIdentity) -> [(&'static str, String); 1] {
    [("user-agent", identity.user_agent())]
}
