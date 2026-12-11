//! Typed failures of the web tools and providers.
//!
//! [`WebError`] carries the open-string `WEB_*` code vocabulary of
//! `@deepseek-ai/dsh-web` (`packages/web/web/src/types.ts`): consumers must
//! tolerate provider-specific codes, and tool execution exposes the code in
//! the structured `tool/result` error identity `{name: "WebError", code}`.
//! Invalid model arguments become the `ToolArgsError`/`INVALID_ARGS` identity
//! of `packages/core/tools`, shared with the other tool crates.

use dsh_protocol::events::ToolError as ToolErrorInfo;
use dsh_tools::ToolFailure;

/// Error name recorded for web failures (`WebError`).
pub const WEB_ERROR_NAME: &str = "WebError";
/// Error name recorded for invalid model arguments (`ToolArgsError`).
pub const ARGS_ERROR_NAME: &str = "ToolArgsError";
/// Code of `ToolArgsError` (`INVALID_ARGS`).
pub const INVALID_ARGS: &str = "INVALID_ARGS";

// Shared seam codes (`packages/web/web`).
/// Code of a provider-side failure after dispatch began.
pub const WEB_PROVIDER_ERROR: &str = "WEB_PROVIDER_ERROR";
/// Code when an operation has no credential to send.
pub const WEB_PROVIDER_CREDENTIAL_MISSING: &str = "WEB_PROVIDER_CREDENTIAL_MISSING";
/// Code when a credential's settings do not resolve.
pub const WEB_PROVIDER_MISCONFIGURED: &str = "WEB_PROVIDER_MISCONFIGURED";
/// Code when no usable provider is registered.
pub const WEB_PROVIDER_UNAVAILABLE: &str = "WEB_PROVIDER_UNAVAILABLE";
/// Code when several usable providers need an explicit choice.
pub const WEB_PROVIDER_AMBIGUOUS: &str = "WEB_PROVIDER_AMBIGUOUS";
/// Code when the configured provider id is not registered.
pub const WEB_PROVIDER_CONFIGURED_MISSING: &str = "WEB_PROVIDER_CONFIGURED_MISSING";
/// Code when the configured provider is registered but unavailable.
pub const WEB_PROVIDER_CONFIGURED_UNAVAILABLE: &str = "WEB_PROVIDER_CONFIGURED_UNAVAILABLE";
/// Code of a duplicate provider registration.
pub const WEB_DUPLICATE_PROVIDER: &str = "WEB_DUPLICATE_PROVIDER";
/// Code of caller cancellation (`WEB_ABORTED`).
pub const WEB_ABORTED: &str = "WEB_ABORTED";

// Local fetch provider codes (`packages/web/web-fetch-http`).
/// Code of an invalid or over-long request URL.
pub const WEB_INVALID_URL: &str = "WEB_INVALID_URL";
/// Code of a URL the policy forbids (embedded credentials).
pub const WEB_BLOCKED_URL: &str = "WEB_BLOCKED_URL";
/// Code of a refused redirect (cross-origin or past the hop cap).
pub const WEB_REDIRECT_BLOCKED: &str = "WEB_REDIRECT_BLOCKED";
/// Code when the declared response size exceeds the byte cap.
pub const WEB_FETCH_TOO_LARGE: &str = "WEB_FETCH_TOO_LARGE";
/// Code of the provider's own fetch deadline.
pub const WEB_FETCH_TIMEOUT: &str = "WEB_FETCH_TIMEOUT";
/// Code of an unsupported content type or charset declaration.
pub const WEB_UNSUPPORTED_CONTENT_TYPE: &str = "WEB_UNSUPPORTED_CONTENT_TYPE";

// Transport failure taxonomy (`web-fetch-http/src/transport-failure.ts`).
/// Code of an unclassified transport failure.
pub const WEB_FETCH_NETWORK_ERROR: &str = "WEB_FETCH_NETWORK_ERROR";
/// Code when the host name cannot be resolved.
pub const WEB_FETCH_DNS_FAILED: &str = "WEB_FETCH_DNS_FAILED";
/// Code when the server refused the connection.
pub const WEB_FETCH_CONNECTION_REFUSED: &str = "WEB_FETCH_CONNECTION_REFUSED";
/// Code when the connection attempt timed out.
pub const WEB_FETCH_CONNECTION_TIMEOUT: &str = "WEB_FETCH_CONNECTION_TIMEOUT";
/// Code when the server certificate cannot be verified.
pub const WEB_FETCH_CERTIFICATE_INVALID: &str = "WEB_FETCH_CERTIFICATE_INVALID";
/// Code when an established connection broke mid-exchange.
pub const WEB_FETCH_CONNECTION_INTERRUPTED: &str = "WEB_FETCH_CONNECTION_INTERRUPTED";
/// Code when the network or host is unreachable.
pub const WEB_FETCH_NETWORK_UNREACHABLE: &str = "WEB_FETCH_NETWORK_UNREACHABLE";

/// A web failure with its stable `WEB_*` code (`WebError`).
#[derive(Debug, thiserror::Error)]
pub enum WebError {
    /// No registered provider passes the local usability check.
    #[error("no usable web provider is registered")]
    ProviderUnavailable,
    /// Several usable providers exist and none is configured.
    #[error("multiple usable web providers are registered ({ids}); configure one explicitly")]
    ProviderAmbiguous {
        /// Comma-separated usable provider ids.
        ids: String,
    },
    /// The configured provider id names no registration.
    #[error("configured web provider {id:?} is not registered")]
    ConfiguredMissing {
        /// The configured provider id.
        id: String,
    },
    /// The configured provider fails its own usability check.
    #[error("configured web provider {id:?} is registered but unavailable")]
    ConfiguredUnavailable {
        /// The configured provider id.
        id: String,
    },
    /// A provider id is registered twice for the same capability.
    #[error("a web provider with id {id:?} is already registered")]
    DuplicateProvider {
        /// The duplicated provider id.
        id: String,
    },
    /// An operation has no credential to send (`WEB_PROVIDER_CREDENTIAL_MISSING`).
    #[error("{0}")]
    CredentialMissing(String),
    /// A credential's settings do not resolve (`WEB_PROVIDER_MISCONFIGURED`).
    #[error("{0}")]
    ProviderMisconfigured(String),
    /// Caller cancellation (`WEB_ABORTED`).
    #[error("{0}")]
    Aborted(String),
    /// A provider failure after dispatch began (`WEB_PROVIDER_ERROR`).
    #[error("{0}")]
    ProviderError(String),
    /// The request URL cannot be parsed (`WEB_INVALID_URL`).
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    /// The URL scheme is not `http` or `https` (`WEB_INVALID_URL`).
    #[error("unsupported URL scheme {scheme:?} (only http and https are allowed)")]
    UnsupportedScheme {
        /// The offending scheme, including its trailing colon (TS format).
        scheme: String,
    },
    /// The URL embeds credentials (`WEB_BLOCKED_URL`).
    #[error("credentials in URLs are not allowed")]
    CredentialsInUrl,
    /// The request URL exceeds the length cap (`WEB_INVALID_URL`).
    #[error("URL exceeds the maximum length of {max}")]
    UrlTooLong {
        /// The enforced maximum length.
        max: usize,
    },
    /// A redirect crosses origins (`WEB_REDIRECT_BLOCKED`).
    #[error(
        "cross-origin redirect to {origin} is not followed automatically; retry against that URL directly"
    )]
    CrossOriginRedirect {
        /// The target origin.
        origin: String,
    },
    /// The redirect hop cap is exhausted (`WEB_REDIRECT_BLOCKED`).
    #[error("exceeded the maximum of {max} redirects")]
    TooManyRedirects {
        /// The enforced hop cap.
        max: usize,
    },
    /// The declared response size exceeds the byte cap (`WEB_FETCH_TOO_LARGE`).
    #[error("response exceeds the maximum of {max} bytes")]
    TooLarge {
        /// The enforced byte cap.
        max: u64,
    },
    /// The provider's own fetch deadline fired (`WEB_FETCH_TIMEOUT`).
    #[error("web fetch timed out")]
    FetchTimeout,
    /// The response declares an unsupported content type (`WEB_UNSUPPORTED_CONTENT_TYPE`).
    #[error("unsupported content type {content_type:?}")]
    UnsupportedContentType {
        /// The raw `Content-Type` header, or `unknown` when absent.
        content_type: String,
    },
    /// The response declares an unsupported charset (`WEB_UNSUPPORTED_CONTENT_TYPE`).
    #[error("unsupported charset {charset:?}")]
    UnsupportedCharset {
        /// The declared charset.
        charset: String,
    },
    /// Fatal UTF-8 decoding failed (`WEB_UNSUPPORTED_CONTENT_TYPE`, TS message).
    #[error("response body is not valid UTF-8 for the malformed charset declaration")]
    InvalidUtf8,
    /// A classified transport failure (`web fetch failed: ...`).
    #[error("web fetch failed: {0}")]
    TransportFailure(Box<TransportFailure>),
}

/// A classified transport failure (`classifyTransportFailure`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportFailure {
    /// Stable `WEB_*` code of the failure class.
    pub code: &'static str,
    /// Model-visible summary of the failure class.
    pub summary: String,
    /// Bounded technical detail (the Rust runtime's error text).
    pub detail: String,
}

impl std::fmt::Display for TransportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.summary, self.detail)
    }
}

impl WebError {
    /// The stable machine-routable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ProviderUnavailable => WEB_PROVIDER_UNAVAILABLE,
            Self::ProviderAmbiguous { .. } => WEB_PROVIDER_AMBIGUOUS,
            Self::ConfiguredMissing { .. } => WEB_PROVIDER_CONFIGURED_MISSING,
            Self::ConfiguredUnavailable { .. } => WEB_PROVIDER_CONFIGURED_UNAVAILABLE,
            Self::DuplicateProvider { .. } => WEB_DUPLICATE_PROVIDER,
            Self::CredentialMissing(_) => WEB_PROVIDER_CREDENTIAL_MISSING,
            Self::ProviderMisconfigured(_) => WEB_PROVIDER_MISCONFIGURED,
            Self::Aborted(_) => WEB_ABORTED,
            Self::ProviderError(_) => WEB_PROVIDER_ERROR,
            Self::InvalidUrl(_) | Self::UnsupportedScheme { .. } | Self::UrlTooLong { .. } => {
                WEB_INVALID_URL
            }
            Self::CredentialsInUrl => WEB_BLOCKED_URL,
            Self::CrossOriginRedirect { .. } | Self::TooManyRedirects { .. } => {
                WEB_REDIRECT_BLOCKED
            }
            Self::TooLarge { .. } => WEB_FETCH_TOO_LARGE,
            Self::FetchTimeout => WEB_FETCH_TIMEOUT,
            Self::UnsupportedContentType { .. }
            | Self::UnsupportedCharset { .. }
            | Self::InvalidUtf8 => WEB_UNSUPPORTED_CONTENT_TYPE,
            Self::TransportFailure(failure) => failure.code,
        }
    }

    /// The classified failure identity carried by a failed tool result.
    pub fn to_tool_failure(self) -> ToolFailure {
        let code = self.code();
        ToolFailure::with_info(
            self.to_string(),
            ToolErrorInfo {
                name: WEB_ERROR_NAME.to_string(),
                code: code.to_string(),
                reason: None,
            },
        )
    }
}

impl From<WebError> for ToolFailure {
    fn from(error: WebError) -> Self {
        error.to_tool_failure()
    }
}

/// `ToolArgsError`: violations of the parameter schema and of the value
/// constraints the schema cannot express, as one `invalid arguments: ...`
/// failure (TS `packages/core/tools/src/schema.ts`).
pub fn args_error(violations: Vec<String>) -> ToolFailure {
    ToolFailure::with_info(
        format!("invalid arguments: {}", violations.join("; ")),
        ToolErrorInfo {
            name: ARGS_ERROR_NAME.to_string(),
            code: INVALID_ARGS.to_string(),
            reason: None,
        },
    )
}
