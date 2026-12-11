//! Shared credential resolution and redirect-rejecting transport of the
//! DeepSeek Search and Fetch API providers
//! (`web-deepseek-api/src/transport.ts`).
//!
//! Redirect policy (canonical rule of `packages/web/AGENTS.md`): a credential-
//! bearing provider request fails before following any redirect response, so
//! credentials and request data are never forwarded to another origin.

use std::time::Duration;

use serde_json::Value;

use crate::error::WebError;

/// Credential reference of the official DeepSeek API key (TS `DEEPSEEK_API_KEY`).
pub const DEFAULT_API_KEY_ENV: &str = "DEEPSEEK_API_KEY";

/// Default Search and Fetch API base, including its `/v1/tools` prefix;
/// `/search` and `/fetch` are appended (`DEEPSEEK_WEB_API_BASE_URL`).
pub const DEEPSEEK_WEB_API_BASE_URL: &str = "https://api.deepseek.com/v1/tools";

/// The `User-Agent` of the credentialed providers (TS `USER_AGENT`).
const USER_AGENT: &str = "deepseek-harness/0.0.1";

/// Plugin configuration namespace named by endpoint recovery guidance.
const PLUGIN: &str = "web-deepseek-api";

/// Configuration of a capability's own endpoint and credential reference.
///
/// Settings are snapshotted per construction; the credential value itself is
/// read from the named environment variable at each call, so rotating the
/// variable never requires remounting the provider. A literal `api_key` takes
/// precedence over the reference; prefer the reference so no secret enters
/// configuration files (the TS guidance for literal keys).
#[derive(Debug, Clone)]
pub struct DeepSeekApiConfig {
    /// Own API base including its path prefix; the capability path is appended.
    pub base_url: String,
    /// Credential reference (environment variable name) of the API key.
    pub api_key_env: String,
    /// Literal API key, applied before the environment reference.
    pub api_key: Option<String>,
    /// Own request deadline (stands in for the TS tool-call timeout policy,
    /// which the Rust pipeline does not enforce yet).
    pub request_timeout: Duration,
}

impl Default for DeepSeekApiConfig {
    fn default() -> Self {
        Self {
            base_url: DEEPSEEK_WEB_API_BASE_URL.to_string(),
            api_key_env: DEFAULT_API_KEY_ENV.to_string(),
            api_key: None,
            request_timeout: Duration::from_millis(30_000),
        }
    }
}

impl DeepSeekApiConfig {
    /// Configuration-time validation: the own base must be a credential-free
    /// HTTP(S) URL (a base that does not parse, or embeds credentials, leaves
    /// no source — TS reports the provider unavailable; this port fails loud
    /// at construction instead of silently selecting nothing).
    pub fn validate(&self) -> Result<(), WebError> {
        crate::policy::parse_fetch_url(&self.base_url).map_err(|error| {
            WebError::ProviderMisconfigured(format!(
                "web-deepseek-api: the own base URL {} does not resolve: {error}",
                self.base_url
            ))
        })?;
        if self.api_key_env.is_empty() {
            return Err(WebError::ProviderMisconfigured(
                "web-deepseek-api: apiKeyEnv must be a non-empty credential reference".to_string(),
            ));
        }
        if self.request_timeout.is_zero() {
            return Err(WebError::ProviderMisconfigured(
                "web-deepseek-api: requestTimeoutMs must be a positive finite number".to_string(),
            ));
        }
        Ok(())
    }

    /// The endpoint of this capability (`base` without trailing slashes + path).
    pub fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), path)
    }

    /// Build the redirect-rejecting client of one credentialed provider.
    pub fn build_client(&self) -> Result<reqwest::Client, WebError> {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.request_timeout)
            .user_agent(USER_AGENT)
            .build()
            .map_err(|error| {
                WebError::ProviderMisconfigured(format!(
                    "web-deepseek-api: failed to build the HTTP client: {error}"
                ))
            })
    }

    /// Read the credential value at call time: the literal key when
    /// configured, else the environment variable the reference names.
    ///
    /// # Errors
    /// [`WebError::CredentialMissing`] when neither is set (TS `missingMessage`
    /// of the `api-key` billing rule).
    pub fn credential(&self, subject: &str) -> Result<String, WebError> {
        if let Some(key) = &self.api_key
            && !key.is_empty()
        {
            return Ok(key.clone());
        }
        let value = std::env::var(&self.api_key_env).unwrap_or_default();
        if !value.is_empty() {
            return Ok(value);
        }
        let reference = serde_json::to_string(&self.api_key_env).map_err(|error| {
            WebError::ProviderMisconfigured(format!(
                "web-deepseek-api: the credential reference does not serialize: {error}"
            ))
        })?;
        Err(WebError::CredentialMissing(format!(
            "DeepSeek {subject} API bills only the DeepSeek API key, and no key is configured for \
             {reference}. Guide the user to add the DeepSeek API key on the Models page or export \
             {reference} in the launching environment, or to set {PLUGIN}.{subject_lower}Billing \
             to \"account\" or \"auto\" on the Web search and fetch settings page.",
            subject_lower = subject.to_ascii_lowercase(),
        )))
    }
}

/// Dispatch one credentialed operation (`dispatchDeepSeekWeb`): authorize,
/// POST the JSON body, reject redirects, translate failures with endpoint
/// recovery guidance, and decode the response.
///
/// Request failures never move to another credential source; there is exactly
/// one source (the configured API key reference) in this port.
pub async fn dispatch_deepseek_web<T>(
    config: &DeepSeekApiConfig,
    client: &reqwest::Client,
    subject: &'static str,
    path: &str,
    body: &Value,
    decode: impl FnOnce(Value) -> Result<T, WebError>,
) -> Result<T, WebError> {
    let key = config.credential(subject)?;
    let endpoint = config.endpoint(path);
    let response = client
        .post(&endpoint)
        .bearer_auth(&key)
        .json(body)
        .send()
        .await
        .map_err(|error| {
            let message = if error.is_timeout() {
                "DeepSeek web request timed out".to_string()
            } else {
                format!("DeepSeek web request failed: {error}")
            };
            endpoint_error(subject, &endpoint, message)
        })?;

    // A credential-bearing request never follows redirects (packages/web
    // AGENTS.md): the redirect target is never contacted.
    if response.status().is_redirection() {
        return Err(endpoint_error(
            subject,
            &endpoint,
            format!(
                "DeepSeek web request failed: the endpoint answered with a redirect (HTTP {}), \
                 which credentialed requests do not follow",
                response.status().as_u16()
            ),
        ));
    }

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let mut message = format!("DeepSeek API error (HTTP {status})");
        // A malformed/non-JSON error body can only cost a richer provider
        // message, never the real error.
        if let Ok(parsed) = response.json::<Value>().await
            && let Some(detail) = error_detail(&parsed)
        {
            message.push_str(&format!(": {detail}"));
        }
        return Err(endpoint_error(subject, &endpoint, message));
    }

    let payload = response.json::<Value>().await.map_err(|error| {
        endpoint_error(
            subject,
            &endpoint,
            format!("DeepSeek returned an unprocessable response body: {error}"),
        )
    })?;
    // A decoder failure (malformed upstream JSON) is reported with endpoint
    // recovery guidance, as in `dispatchDeepSeekWeb`.
    decode(payload).map_err(|error| endpoint_error(subject, &endpoint, error.to_string()))
}

/// Extract the detail of a DeepSeek error payload: `error` as a string,
/// `error.message`, or top-level `message` (TS `dispatchDeepSeekWeb`).
fn error_detail(parsed: &Value) -> Option<String> {
    let record = parsed.as_object()?;
    let detail = match record.get("error") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Object(error)) => error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => record
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
    }?;
    if detail.is_empty() {
        None
    } else {
        Some(detail)
    }
}

/// Add endpoint recovery instructions to failures that occur after request
/// dispatch begins (`searchEndpointError` with `custom` guidance: this port's
/// providers always address their own configured endpoint).
pub fn endpoint_error(subject: &str, endpoint: &str, message: String) -> WebError {
    let prefix = subject.to_ascii_lowercase();
    let base_url_field = format!("{PLUGIN}.{prefix}BaseURL");
    let api_key_env_field = format!("{PLUGIN}.{prefix}ApiKeyEnv");
    let endpoint_json = match serde_json::to_string(endpoint) {
        Ok(json) => json,
        Err(_) => format!("{endpoint:?}"),
    };
    WebError::ProviderError(format!(
        "{message}\n\nThe web request used endpoint {endpoint_json}. {subject} sends the API key \
         under {api_key_env_field} to {base_url_field}. If that endpoint is not intended, guide \
         the user to correct {base_url_field} and {api_key_env_field}, or to remove both so \
         {subject} uses the DeepSeek credential of the conversation. Only the user should choose \
         or change the endpoint."
    ))
}

/// Malformed upstream JSON, without embedding response content
/// (`invalidResponse`).
pub fn invalid_response() -> WebError {
    WebError::ProviderError("DeepSeek returned an invalid response body".to_string())
}
