//! Typed LLM failure (`LlmError`) and the provider-neutral failure-code
//! vocabulary (`packages/llm/llm/src/error.ts`).
//!
//! Every thrown or in-band adapter failure normalizes to one serializable
//! [`dsh_protocol::llm::LlmFailure`] payload; policy (retry, routing) reads
//! only [`LlmError::code`], never the message text.

use std::sync::LazyLock;

use dsh_protocol::ids::ProviderRequestId;
use dsh_protocol::llm::LlmFailure;
use regex::Regex;

/// Compiles a static classifier pattern; a compile failure is a build-time
/// invariant violation and fails loud at first use.
fn compile_regex(pattern: &str) -> Regex {
    match Regex::new(pattern) {
        Ok(regex) => regex,
        Err(error) => panic!("static classifier regex must compile: {error}"),
    }
}

/// Provider-neutral failure codes raised by the built-in providers and the LLM
/// runtime (`LLM_FAILURE_CODES`). The vocabulary is open: adapters may also
/// raise `HTTP_<status>` codes, so codes are `&str` constants, not an enum.
pub mod codes {
    /// Caller cancellation aborted the request.
    pub const ABORTED: &str = "ABORTED";
    /// Account quota or balance is exhausted (terminal).
    pub const ACCOUNT_QUOTA: &str = "ACCOUNT_QUOTA";
    /// Authentication failed or was rejected.
    pub const AUTH: &str = "AUTH";
    /// The provider refused the content under its safety review.
    pub const CONTENT_REFUSED: &str = "CONTENT_REFUSED";
    /// The request exceeds the model context window.
    pub const CONTEXT_WINDOW_EXCEEDED: &str = "CONTEXT_WINDOW_EXCEEDED";
    /// History could not be reduced to the destination model's budget.
    pub const MODEL_SWITCH_COMPACTION_FAILED: &str = "MODEL_SWITCH_COMPACTION_FAILED";
    /// The route needs older input image occurrences omitted before retry.
    pub const IMAGE_OFFLOAD_REQUIRED: &str = "IMAGE_OFFLOAD_REQUIRED";
    /// A completed response carried no content blocks at all.
    pub const EMPTY_RESPONSE: &str = "EMPTY_RESPONSE";
    /// The provider rejected a Files API operation.
    pub const FILES_API: &str = "FILES_API";
    /// Configuration is invalid; fails loud at load/resolve time.
    pub const INVALID_CONFIG: &str = "INVALID_CONFIG";
    /// A supplied credential is malformed (distinct from a missing one).
    pub const INVALID_CREDENTIAL: &str = "INVALID_CREDENTIAL";
    /// Stored replay metadata is unusable by the reading adapter.
    pub const INVALID_REPLAY_STATE: &str = "INVALID_REPLAY_STATE";
    /// The assembled request cannot be represented or is internally invalid.
    pub const INVALID_REQUEST: &str = "INVALID_REQUEST";
    /// A successful provider response did not contain the expected object.
    pub const INVALID_RESPONSE: &str = "INVALID_RESPONSE";
    /// A prepared call was reused, mismatched, or routed to another adapter.
    pub const INVALID_PREPARED_CALL: &str = "INVALID_PREPARED_CALL";
    /// Completed tool-call arguments are not one JSON object.
    pub const INVALID_TOOL_ARGUMENTS: &str = "INVALID_TOOL_ARGUMENTS";
    /// The provider response violates the wire protocol.
    pub const MALFORMED_RESPONSE: &str = "MALFORMED_RESPONSE";
    /// No credential is configured for the route.
    pub const MISSING_CREDENTIAL: &str = "MISSING_CREDENTIAL";
    /// No adapter owns the requested provider route.
    pub const NO_ADAPTER: &str = "NO_ADAPTER";
    /// Account quota exhausted (provider-neutral).
    pub const QUOTA: &str = "QUOTA";
    /// Request-rate limit; the provider may ask for a delay.
    pub const RATE_LIMIT: &str = "RATE_LIMIT";
    /// Provider-side 5xx or overload failure.
    pub const SERVER: &str = "SERVER";
    /// The stream ended before its terminal event.
    pub const STREAM_CLOSED: &str = "STREAM_CLOSED";
    /// The provider stalled past the configured idle budget.
    pub const TIMEOUT: &str = "TIMEOUT";
    /// Network/transport failure below the HTTP layer.
    pub const TRANSPORT: &str = "TRANSPORT";
    /// Unclassified failure.
    pub const UNKNOWN: &str = "UNKNOWN";
    /// The response carries content the adapter cannot represent.
    pub const UNSUPPORTED_CONTENT: &str = "UNSUPPORTED_CONTENT";
    /// The requested reasoning effort is not selectable for the route.
    pub const UNSUPPORTED_REASONING_EFFORT: &str = "UNSUPPORTED_REASONING_EFFORT";
}

/// Codes offered as choices for a provider retry policy's `retryable_codes`
/// (`RETRY_CODE_CHOICES`, in definition order).
pub const RETRY_CODE_CHOICES: [&str; 8] = [
    codes::EMPTY_RESPONSE,
    codes::INVALID_TOOL_ARGUMENTS,
    codes::MALFORMED_RESPONSE,
    codes::QUOTA,
    codes::RATE_LIMIT,
    codes::SERVER,
    codes::STREAM_CLOSED,
    codes::TIMEOUT,
];

/// Failure codes retried by the default normal policy
/// (`DEFAULT_RETRYABLE_CODES`); note `TRANSPORT` closes the list even though it
/// is not a policy choice in the TS vocabulary table.
pub const DEFAULT_RETRYABLE_CODES: [&str; 6] = [
    codes::EMPTY_RESPONSE,
    codes::INVALID_TOOL_ARGUMENTS,
    codes::RATE_LIMIT,
    codes::SERVER,
    codes::TIMEOUT,
    codes::TRANSPORT,
];

/// One typed LLM failure. Serializable facts live on the struct; the optional
/// `source` carries the transport cause for diagnostics (never serialized).
/// Fields are boxed so `Result<_, LlmError>` stays cheap to return.
#[derive(Debug)]
pub struct LlmError(Box<LlmErrorFields>);

#[derive(Debug)]
struct LlmErrorFields {
    message: String,
    code: String,
    status: Option<i64>,
    provider_retry_after_ms: Option<f64>,
    request_id: Option<ProviderRequestId>,
    offload_images: Option<i64>,
    source: Option<Box<dyn std::error::Error + Send + Sync + 'static>>,
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for LlmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0
            .source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

impl LlmError {
    /// A failure with a message and a provider-neutral code.
    pub fn new(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self(Box::new(LlmErrorFields {
            message: message.into(),
            code: code.into(),
            status: None,
            provider_retry_after_ms: None,
            request_id: None,
            offload_images: None,
            source: None,
        }))
    }

    /// Rebuilds the error from its serializable payload (`LlmError.fromFailure`).
    pub fn from_failure(failure: LlmFailure) -> Self {
        Self(Box::new(LlmErrorFields {
            message: failure.message,
            code: failure.code,
            status: failure.status,
            provider_retry_after_ms: failure.provider_retry_after_ms,
            request_id: failure.request_id,
            offload_images: failure.offload_images,
            source: None,
        }))
    }

    /// Attaches the HTTP status the failure came from.
    pub fn with_status(mut self, status: i64) -> Self {
        self.0.status = Some(status);
        self
    }

    /// Attaches a provider-requested retry delay in milliseconds.
    pub fn with_provider_retry_after_ms(mut self, delay_ms: f64) -> Self {
        self.0.provider_retry_after_ms = Some(delay_ms);
        self
    }

    /// Attaches the provider-issued request id.
    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.0.request_id = Some(ProviderRequestId::new(request_id));
        self
    }

    pub(crate) fn with_image_offload(mut self, count: i64) -> Self {
        self.0.offload_images = Some(count);
        self
    }

    /// Attaches the underlying transport cause.
    pub fn with_source(mut self, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        self.0.source = Some(Box::new(source));
        self
    }

    /// Human-readable failure message.
    pub fn message(&self) -> &str {
        &self.0.message
    }

    /// Stable provider-neutral machine-routing code.
    pub fn code(&self) -> &str {
        &self.0.code
    }

    /// HTTP status, when the failure came from an HTTP response.
    pub fn status(&self) -> Option<i64> {
        self.0.status
    }

    /// Provider-requested retry delay in milliseconds, when valid and present.
    pub fn provider_retry_after_ms(&self) -> Option<f64> {
        self.0.provider_retry_after_ms
    }

    /// Provider-issued request id, when known.
    pub fn request_id(&self) -> Option<&ProviderRequestId> {
        self.0.request_id.as_ref()
    }

    /// The serializable provider-neutral payload (`LlmError.failure`).
    pub fn failure(&self) -> LlmFailure {
        LlmFailure {
            message: self.0.message.clone(),
            code: self.0.code.clone(),
            status: self.0.status,
            provider_retry_after_ms: self.0.provider_retry_after_ms,
            request_id: self.0.request_id.clone(),
            offload_images: self.0.offload_images,
        }
    }
}

// Structured codes and plain phrases that explicitly name a context bound
// being exceeded (`STRUCTURED_CONTEXT_OVERFLOW` & helpers in error.ts).
static STRUCTURED_CONTEXT_OVERFLOW: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(
        r"(?i)(?:^|[^a-z0-9])context[\s_-](?:length|window)[\s_-](?:exceed(?:ed|s)?|overflow(?:ed)?|limit[\s_-]exceeded)(?:$|[^a-z0-9])",
    )
});
static MAX_CONTEXT_LENGTH: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(
        r"(?i)\b(?:maximum|max)(?:\s+(?:allowed|supported))?\s+context\s+(?:length|window)\b",
    )
});
static TOO_LARGE_FOR_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(
        r"(?i)\b(?:request|prompt|input|messages?)\s+(?:is\s+|are\s+)?too\s+(?:large|long)\s+for\s+(?:(?:this|the)\s+)?(?:model(?:'s)?\s+)?context(?:\s+window)?\b",
    )
});
static TOO_LONG_FOR_MODEL: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(
        r"(?i)\b(?:input|prompt|request)\s+(?:is\s+)?too\s+(?:long|large)\s+for\s+(?:this|the)\s+model\b",
    )
});
static EXCEEDS_MODEL_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(
        r"(?i)\b(?:input|prompt|request|messages?)\b.{0,40}\b(?:exceed(?:s|ed)?|overflows?|is\s+larger\s+than)\b.{0,40}\b(?:the\s+)?(?:model(?:'s)?\s+)?context(?:\s+(?:length|window))?\b",
    )
});

/// Recognizes the context-overflow wording used by OpenAI-compatible providers
/// and library adapters (`isContextWindowExceededError`).
///
/// `detail` is the provider error code, type, and message text joined into one
/// string, so thrown and in-band delivery styles share one classifier.
pub fn is_context_window_exceeded_error(detail: &str) -> bool {
    STRUCTURED_CONTEXT_OVERFLOW.is_match(detail)
        || MAX_CONTEXT_LENGTH.is_match(detail)
        || TOO_LARGE_FOR_CONTEXT.is_match(detail)
        || TOO_LONG_FOR_MODEL.is_match(detail)
        || EXCEEDS_MODEL_CONTEXT.is_match(detail)
}

static INSUFFICIENT_QUOTA: LazyLock<Regex> =
    LazyLock::new(|| compile_regex(r"(?i)\binsufficient[\s_-]+(?:quota|balance|credits?)\b"));
static QUOTA_EXCEEDED: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(r"(?i)\b(?:quota|usage[\s_-]+limit)[\s_-]+(?:exceeded|exhausted|reached)\b")
});
static EXCEED_CURRENT_QUOTA: LazyLock<Regex> = LazyLock::new(|| {
    compile_regex(r"(?i)\bexceed(?:ed|s)?[\s_-]+(?:(?:your|the)[\s_-]+)?(?:current[\s_-]+)?quota\b")
});
static BALANCE_EXHAUSTED: LazyLock<Regex> =
    LazyLock::new(|| compile_regex(r"(?i)\b(?:balance|credits?)[\s_-]+(?:exhausted|depleted)\b"));
static OUT_OF_CREDITS: LazyLock<Regex> =
    LazyLock::new(|| compile_regex(r"(?i)\bout[\s_-]+of[\s_-]+(?:credits?|budget)\b"));

/// Recognizes provider wording that identifies an exhausted account quota
/// rather than a transient request-rate limit (`isQuotaExceededError`).
pub fn is_quota_exceeded_error(detail: &str) -> bool {
    INSUFFICIENT_QUOTA.is_match(detail)
        || QUOTA_EXCEEDED.is_match(detail)
        || EXCEED_CURRENT_QUOTA.is_match(detail)
        || BALANCE_EXHAUSTED.is_match(detail)
        || OUT_OF_CREDITS.is_match(detail)
}
