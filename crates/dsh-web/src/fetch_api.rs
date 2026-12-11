//! DeepSeek Fetch API provider (`web-deepseek-api/src/fetch.ts`): page text
//! through one direct request, without a model request.
//!
//! The API reports neither the target's status nor a final URL, and it fails
//! when the target yields no usable content, so a success is the requested
//! page retrieved with HTTP 200.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::deepseek::{DeepSeekApiConfig, dispatch_deepseek_web, invalid_response};
use crate::error::WebError;
use crate::seam::{WebFetchBody, WebFetchProvider, WebFetchRequest, WebFetchResult};

/// Stable id the Fetch API provider registers under
/// (`DEEPSEEK_FETCH_API_PROVIDER_ID`).
pub const DEEPSEEK_FETCH_API_PROVIDER_ID: &str = "deepseek-fetch-api";

/// Fetch page text through the DeepSeek Fetch API (`DeepSeekFetchApiProvider`).
pub struct DeepSeekFetchApiProvider {
    config: DeepSeekApiConfig,
    client: reqwest::Client,
}

impl DeepSeekFetchApiProvider {
    /// Build the provider; misconfiguration fails loud.
    pub fn new(config: DeepSeekApiConfig) -> Result<Self, WebError> {
        config.validate()?;
        let client = config.build_client()?;
        Ok(Self { config, client })
    }

    /// The official-endpoint provider reading `DEEPSEEK_API_KEY`.
    pub fn official() -> Result<Self, WebError> {
        Self::new(DeepSeekApiConfig::default())
    }
}

#[async_trait]
impl WebFetchProvider for DeepSeekFetchApiProvider {
    fn id(&self) -> &str {
        DEEPSEEK_FETCH_API_PROVIDER_ID
    }

    /// The API-key credential source always exists; a missing key is reported
    /// by `fetch()` as `WEB_PROVIDER_CREDENTIAL_MISSING`.
    fn available(&self) -> bool {
        true
    }

    async fn fetch(&self, request: &WebFetchRequest) -> Result<WebFetchResult, WebError> {
        let url = request.url.clone();
        dispatch_deepseek_web(
            &self.config,
            &self.client,
            "Fetch",
            "/fetch",
            &json!({ "url": request.url }),
            move |payload| {
                let record = payload.as_object().ok_or_else(invalid_response)?;
                let content = record
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid_response)?;
                Ok(WebFetchResult {
                    url,
                    status_code: 200,
                    body: WebFetchBody::Text {
                        content: content.to_string(),
                    },
                    truncated: false,
                })
            },
        )
        .await
    }
}
