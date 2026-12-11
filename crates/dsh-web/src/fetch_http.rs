//! Bounded HTTP(S) retrieval for the web seam (`web-fetch-http/src/provider.ts`):
//! validates URLs, follows only same-origin redirects, enforces time and size
//! limits, classifies and decodes text, and leaves presentation to the tool
//! layer. Requests carry no browser cookies or ambient credentials.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::StatusCode;
use reqwest::header::{
    ACCEPT, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue, LOCATION, USER_AGENT,
};

use crate::error::{
    TransportFailure, WEB_FETCH_CERTIFICATE_INVALID, WEB_FETCH_CONNECTION_INTERRUPTED,
    WEB_FETCH_CONNECTION_REFUSED, WEB_FETCH_CONNECTION_TIMEOUT, WEB_FETCH_DNS_FAILED,
    WEB_FETCH_NETWORK_ERROR, WEB_FETCH_NETWORK_UNREACHABLE, WebError,
};
use crate::policy::{
    Charset, FetchableKind, charset_for, classify_content_type, is_same_origin, validate_fetch_url,
};
use crate::seam::{WebFetchBody, WebFetchProvider, WebFetchRequest, WebFetchResult};

/// Stable id this provider registers under (`LOCAL_FETCH_PROVIDER_ID`).
pub const LOCAL_FETCH_PROVIDER_ID: &str = "http";

/// Default `User-Agent`: an explicit product agent, never a browser disguise
/// (`DEFAULT_USER_AGENT`).
pub const DEFAULT_USER_AGENT: &str = "deepseek-harness/0.0.1 (+https://github.com/deepseek-ai)";

/// The `Accept` header of the TS provider.
const ACCEPT_HEADER: &str = "text/html,application/xhtml+xml,text/*;q=0.9,application/json;q=0.8";

/// Characters of the technical detail kept in a transport failure message
/// (`MAX_DETAIL_CHARS`).
const MAX_DETAIL_CHARS: usize = 500;

/// Resolved provider limits (`HttpFetchLimits`).
#[derive(Debug, Clone)]
pub struct HttpFetchLimits {
    /// Maximum response body size in bytes (read is aborted past this).
    pub max_response_bytes: u64,
    /// Maximum decoded body length in characters (truncated past this).
    pub max_body_chars: usize,
    /// Fetch timeout (the provider's own deadline).
    pub timeout: Duration,
    /// Maximum number of (same-origin) redirect hops to follow.
    pub max_redirects: usize,
    /// `User-Agent` header sent on every request.
    pub user_agent: String,
}

impl Default for HttpFetchLimits {
    /// The TS plugin defaults: 5 MiB body, 100,000 decoded characters,
    /// 30 seconds, 5 redirect hops, the product user agent.
    fn default() -> Self {
        Self {
            max_response_bytes: 5_000_000,
            max_body_chars: 100_000,
            timeout: Duration::from_millis(30_000),
            max_redirects: 5,
            user_agent: DEFAULT_USER_AGENT.to_string(),
        }
    }
}

impl HttpFetchLimits {
    /// Configuration-time validation (`assertPositiveFinite` /
    /// `assertNonNegativeInteger`): misconfiguration fails loud.
    pub fn validate(&self) -> Result<(), WebError> {
        let positive = |name: &str, value: u64| {
            if value == 0 {
                return Err(WebError::ProviderMisconfigured(format!(
                    "web-fetch-http: {name} must be a positive finite number"
                )));
            }
            Ok(())
        };
        positive("maxResponseBytes", self.max_response_bytes)?;
        positive("maxBodyChars", self.max_body_chars as u64)?;
        positive("timeoutMs", self.timeout.as_millis() as u64)?;
        Ok(())
    }
}

/// The anonymous HTTP(S) fetch provider (`HttpFetchProvider`).
pub struct HttpFetchProvider {
    limits: HttpFetchLimits,
    client: reqwest::Client,
}

impl HttpFetchProvider {
    /// Build the provider with its own redirect-rejecting client
    /// (`redirect: 'manual'` of TS; redirects are followed by the provider loop).
    pub fn new(limits: HttpFetchLimits) -> Result<Self, WebError> {
        limits.validate()?;
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, header_value(&limits.user_agent, "userAgent")?);
        headers.insert(ACCEPT, header_value(ACCEPT_HEADER, "accept")?);
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(limits.timeout)
            .default_headers(headers)
            .build()
            .map_err(|error| {
                WebError::ProviderMisconfigured(format!(
                    "web-fetch-http: failed to build the HTTP client: {error}"
                ))
            })?;
        Ok(Self { limits, client })
    }
}

/// A header value, or a loud configuration error when the configured value is
/// not printable ASCII.
fn header_value(value: &str, name: &str) -> Result<HeaderValue, WebError> {
    HeaderValue::from_str(value).map_err(|_| {
        WebError::ProviderMisconfigured(format!(
            "web-fetch-http: {name} must be a printable ASCII header value"
        ))
    })
}

#[async_trait]
impl WebFetchProvider for HttpFetchProvider {
    fn id(&self) -> &str {
        LOCAL_FETCH_PROVIDER_ID
    }

    /// No credentials to check — an anonymous fetcher is always usable.
    fn available(&self) -> bool {
        true
    }

    async fn fetch(&self, request: &WebFetchRequest) -> Result<WebFetchResult, WebError> {
        let mut current_url = validate_fetch_url(&request.url)?;
        let mut redirects_followed = 0usize;
        loop {
            let response = self
                .client
                .get(current_url.clone())
                .send()
                .await
                .map_err(classify_reqwest_failure)?;
            if is_redirect_status(response.status()) {
                if redirects_followed >= self.limits.max_redirects {
                    return Err(WebError::TooManyRedirects {
                        max: self.limits.max_redirects,
                    });
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        WebError::ProviderError(format!(
                            "redirect response (HTTP {}) without a Location header",
                            response.status().as_u16()
                        ))
                    })?;
                // A redirect must not be a back door to a credentialed,
                // non-http(s), or over-long URL.
                let target = current_url
                    .join(&location)
                    .map_err(|_| {
                        WebError::ProviderError(format!("invalid redirect Location {location:?}"))
                    })
                    .and_then(|url| validate_fetch_url(url.as_str()))?;
                if !is_same_origin(&target, &current_url) {
                    let origin = target.origin().ascii_serialization();
                    return Err(WebError::CrossOriginRedirect { origin });
                }
                current_url = target;
                redirects_followed += 1;
                continue;
            }
            return self.read_body(response, current_url).await;
        }
    }
}

impl HttpFetchProvider {
    /// Read, byte-cap, classify, and decode the final response body
    /// (`readBody` + `readCapped`).
    async fn read_body(
        &self,
        response: reqwest::Response,
        final_url: reqwest::Url,
    ) -> Result<WebFetchResult, WebError> {
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let Some(kind) = classify_content_type(content_type.as_deref()) else {
            return Err(WebError::UnsupportedContentType {
                content_type: content_type.unwrap_or_else(|| "unknown".to_string()),
            });
        };
        let charset = charset_for(content_type.as_deref())?;

        // A declared length over the cap rejects immediately; a stream that
        // grows past the cap is cut short instead.
        let declared = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        if let Some(length) = declared
            && length > self.limits.max_response_bytes
        {
            return Err(WebError::TooLarge {
                max: self.limits.max_response_bytes,
            });
        }

        let mut bytes = Vec::new();
        let mut truncated_by_bytes = false;
        let mut stream = response;
        loop {
            let chunk = stream.chunk().await.map_err(classify_reqwest_failure)?;
            let Some(chunk) = chunk else { break };
            let remaining = (self.limits.max_response_bytes as usize).saturating_sub(bytes.len());
            if chunk.len() > remaining {
                bytes.extend_from_slice(&chunk[..remaining]);
                truncated_by_bytes = true;
                break;
            }
            bytes.extend_from_slice(&chunk);
        }

        // Only a real byte-cap truncation permits an incomplete UTF-8 suffix
        // under the fatal decoder; the non-fatal decoder replaces lossily.
        let decoded = match charset {
            Charset::Utf8Lossy => String::from_utf8_lossy(&bytes).into_owned(),
            Charset::Utf8Fatal => {
                if truncated_by_bytes {
                    String::from_utf8_lossy(&bytes).into_owned()
                } else {
                    String::from_utf8(bytes).map_err(|_| WebError::InvalidUtf8)?
                }
            }
        };
        let truncated_by_chars = decoded.chars().count() > self.limits.max_body_chars;
        let content = if truncated_by_chars {
            decoded.chars().take(self.limits.max_body_chars).collect()
        } else {
            decoded
        };
        let body = match kind {
            FetchableKind::Html => WebFetchBody::Html { content },
            FetchableKind::Text => WebFetchBody::Text { content },
        };
        Ok(WebFetchResult {
            url: final_url.to_string(),
            status_code: response_status(&stream),
            body,
            truncated: truncated_by_bytes || truncated_by_chars,
        })
    }
}

/// The status of the consumed response (kept on the value after draining).
fn response_status(response: &reqwest::Response) -> u16 {
    response.status().as_u16()
}

/// HTTP redirect status codes that carry a `Location` (`isRedirectStatus`).
fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

/// Translate a reqwest failure into the transport-failure taxonomy
/// (`translateAbortOrNetwork` + `classifyTransportFailure`).
///
/// Divergence: undici exposes system `errno` codes (`ECONNRESET`, …); reqwest
/// exposes the tokio/hyper error chain, so this port classifies from the error
/// kind (`is_timeout`) and the chain's messages. The stable `WEB_*` codes and
/// the model-visible summaries are preserved; the `(SYSCODE)` marker and the
/// detail text are runtime-specific.
fn classify_reqwest_failure(error: reqwest::Error) -> WebError {
    if error.is_timeout() {
        return WebError::FetchTimeout;
    }
    let detail = bounded_detail(&error);
    let haystack = error_chain_text(&error).to_ascii_lowercase();
    let classify = |code: &'static str, summary: &'static str| {
        WebError::TransportFailure(Box::new(TransportFailure {
            code,
            summary: summary.to_string(),
            detail: detail.clone(),
        }))
    };
    if haystack.contains("dns") || haystack.contains("no such host") {
        return classify(WEB_FETCH_DNS_FAILED, "could not resolve the host name");
    }
    if haystack.contains("certificate") || haystack.contains("tls") {
        return classify(
            WEB_FETCH_CERTIFICATE_INVALID,
            "the server certificate could not be verified",
        );
    }
    if haystack.contains("connection refused") || haystack.contains("refused") {
        return classify(
            WEB_FETCH_CONNECTION_REFUSED,
            "the server refused the connection",
        );
    }
    if haystack.contains("timed out") || haystack.contains("timeout") {
        return classify(WEB_FETCH_CONNECTION_TIMEOUT, "the connection timed out");
    }
    if haystack.contains("unreachable") {
        return classify(
            WEB_FETCH_NETWORK_UNREACHABLE,
            "the network or host is unreachable",
        );
    }
    if haystack.contains("closed")
        || haystack.contains("reset")
        || haystack.contains("broken pipe")
        || haystack.contains("incomplete")
    {
        return classify(
            WEB_FETCH_CONNECTION_INTERRUPTED,
            "the connection was interrupted",
        );
    }
    classify(WEB_FETCH_NETWORK_ERROR, "the network request failed")
}

/// The joined text of the error chain, most specific last included.
fn error_chain_text(error: &reqwest::Error) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = std::error::Error::source(&error);
    while let Some(inner) = source {
        parts.push(inner.to_string());
        source = inner.source();
    }
    parts.join("; ")
}

/// The bounded technical detail of a failure (`bounded` over `messageOf`).
fn bounded_detail(error: &reqwest::Error) -> String {
    // Prefer the innermost message (the system-level detail), falling back to
    // the outermost reqwest text.
    let mut innermost = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        innermost = inner.to_string();
        source = inner.source();
    }
    if innermost.chars().count() > MAX_DETAIL_CHARS {
        let mut truncated: String = innermost.chars().take(MAX_DETAIL_CHARS).collect();
        truncated.push('…');
        truncated
    } else {
        innermost
    }
}
