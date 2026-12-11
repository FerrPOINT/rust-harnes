//! URL validation, content-type classification, and charset resolution for the
//! local HTTP(S) fetch provider — the pure, network-free half
//! (`web-fetch-http/src/policy.ts`).
//!
//! Charset divergence from TS: a JS `TextDecoder` supports every WHATWG
//! encoding label; this port decodes UTF-8 only (with the same malformed-
//! declaration recovery) and reports other declarations as
//! [`WebError::UnsupportedCharset`].

use crate::error::WebError;

/// Maximum accepted request URL length enforced by the fetch provider
/// (`WEB_FETCH_MAX_URL_LENGTH`).
pub const WEB_FETCH_MAX_URL_LENGTH: usize = 2048;

/// The body kinds this provider decodes (`FetchableKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchableKind {
    /// `text/html` or `application/xhtml+xml`.
    Html,
    /// Other `text/*` plus the structured text types.
    Text,
}

/// Parse a request URL and enforce network-independent transport restrictions
/// (`parseFetchUrl`): HTTP(S) only and no embedded credentials.
pub fn parse_fetch_url(input: &str) -> Result<reqwest::Url, WebError> {
    let url = reqwest::Url::parse(input).map_err(|_| WebError::InvalidUrl(input.to_string()))?;
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(WebError::UnsupportedScheme {
            scheme: format!("{scheme}:"),
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(WebError::CredentialsInUrl);
    }
    Ok(url)
}

/// Validate a request URL against the provider's complete pre-network policy
/// (`validateFetchUrl`): bounded length plus the restrictions of
/// [`parse_fetch_url`].
pub fn validate_fetch_url(input: &str) -> Result<reqwest::Url, WebError> {
    if input.len() > WEB_FETCH_MAX_URL_LENGTH {
        return Err(WebError::UrlTooLong {
            max: WEB_FETCH_MAX_URL_LENGTH,
        });
    }
    parse_fetch_url(input)
}

/// Two URLs are same-origin when scheme, host, and port match
/// (`isSameOrigin`). Like the TS `URL` ports, the `url` crate normalizes a
/// scheme's default port away, so explicit and implicit defaults compare equal.
pub fn is_same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port() == b.port()
}

/// Classify a response `Content-Type` into a decodable body kind, or `None`
/// for an unsupported (e.g. binary) type (`classifyContentType`).
pub fn classify_content_type(content_type: Option<&str>) -> Option<FetchableKind> {
    let header = content_type.unwrap_or("");
    let mime = header
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime == "text/html" || mime == "application/xhtml+xml" {
        return Some(FetchableKind::Html);
    }
    if mime.starts_with("text/")
        || mime == "application/json"
        || mime == "application/xml"
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
    {
        return Some(FetchableKind::Text);
    }
    None
}

/// The outcome of resolving a `charset` declaration (`decoderForCharset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charset {
    /// UTF-8 decoding with lossy replacement (the non-fatal TS default).
    Utf8Lossy,
    /// Fatal UTF-8 decoding: the malformed-declaration recovery of TS
    /// (`decoderForCharset`), which errors on invalid input unless the byte
    /// cap truncated the body.
    Utf8Fatal,
}

/// Resolve the declared charset, defaulting to UTF-8 when absent
/// (`decoderForCharset`). A malformed comma- or whitespace-joined declaration
/// containing a UTF-8 label uses the fatal decoder; other unsupported
/// declarations fail loudly.
pub fn charset_for(content_type: Option<&str>) -> Result<Charset, WebError> {
    let Some(declared) = parse_charset(content_type) else {
        return Ok(Charset::Utf8Lossy);
    };
    if is_utf8_label(&declared) {
        return Ok(Charset::Utf8Lossy);
    }
    if declared
        .split(|ch: char| ch.is_ascii_whitespace() || ch == ',')
        .any(is_utf8_label)
    {
        return Ok(Charset::Utf8Fatal);
    }
    Err(WebError::UnsupportedCharset { charset: declared })
}

/// Extract the lower-cased `charset` parameter from a response `Content-Type`
/// (`parseCharset`).
fn parse_charset(content_type: Option<&str>) -> Option<String> {
    let header = content_type?;
    let mut parts = header.split(';');
    let _mime = parts.next();
    for parameter in parts {
        let parameter = parameter.trim();
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("charset") {
            let value = value.trim().trim_matches('"').to_ascii_lowercase();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// Whether a label names UTF-8 (the WHATWG aliases this port accepts).
fn is_utf8_label(label: &str) -> bool {
    matches!(label, "utf-8" | "utf8" | "unicode-1-1-utf-8")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_matches_the_ts_vocabulary() {
        assert_eq!(
            classify_content_type(Some("text/html")),
            Some(FetchableKind::Html)
        );
        assert_eq!(
            classify_content_type(Some("application/xhtml+xml")),
            Some(FetchableKind::Html)
        );
        assert_eq!(
            classify_content_type(Some("text/plain; charset=utf-8")),
            Some(FetchableKind::Text)
        );
        assert_eq!(
            classify_content_type(Some("application/json")),
            Some(FetchableKind::Text)
        );
        assert_eq!(
            classify_content_type(Some("application/feed+json")),
            Some(FetchableKind::Text)
        );
        assert_eq!(classify_content_type(Some("image/png")), None);
        assert_eq!(classify_content_type(None), None);
    }

    #[test]
    fn charset_resolution_matches_the_ts_rules() {
        assert!(matches!(charset_for(None), Ok(Charset::Utf8Lossy)));
        assert!(matches!(
            charset_for(Some("text/plain; charset=UTF-8")),
            Ok(Charset::Utf8Lossy)
        ));
        assert!(matches!(
            charset_for(Some("text/plain; charset=\"utf-8, utf-8\"")),
            Ok(Charset::Utf8Fatal)
        ));
        assert!(matches!(
            charset_for(Some("text/plain; charset=windows-1251")),
            Err(WebError::UnsupportedCharset { .. })
        ));
    }

    #[test]
    fn url_policy_rejects_non_http_and_credentials() {
        assert!(matches!(
            parse_fetch_url("ftp://example.test/file"),
            Err(WebError::UnsupportedScheme { .. })
        ));
        assert!(matches!(
            parse_fetch_url("http://user:pw@example.test/"),
            Err(WebError::CredentialsInUrl)
        ));
        assert!(matches!(
            parse_fetch_url("not a url"),
            Err(WebError::InvalidUrl(_))
        ));
        assert!(validate_fetch_url("http://example.test/").is_ok());
    }
}
