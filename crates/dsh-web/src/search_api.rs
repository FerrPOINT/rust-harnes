//! DeepSeek Search API provider (`web-deepseek-api/src/search.ts`): one direct
//! request per search, without an auxiliary model request.
//!
//! Not ported (see the crate README): the account sign-in credential (this port
//! sends the API key only), `ori_question` (no session access from the
//! provider seam), and the `web/deepseek-search-llm-request` request recording.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::deepseek::{DeepSeekApiConfig, dispatch_deepseek_web, invalid_response};
use crate::error::WebError;
use crate::seam::{WebSearchProvider, WebSearchRequest, WebSearchResult, WebSearchSource};

/// Stable id the Search API provider registers under
/// (`DEEPSEEK_SEARCH_API_PROVIDER_ID`).
pub const DEEPSEEK_SEARCH_API_PROVIDER_ID: &str = "deepseek-search-api";

/// Default Search API result count, the service's own default
/// (`DEEPSEEK_DEFAULT_COUNT`).
pub const DEEPSEEK_DEFAULT_COUNT: usize = 10;

/// Default Search requests started per second, the service's account-wide
/// 5 QPS limit (`DEEPSEEK_SEARCH_REQUESTS_PER_SECOND`).
pub const DEEPSEEK_SEARCH_REQUESTS_PER_SECOND: u32 = 5;

/// Authentication, endpoint, and result settings of the Search API provider.
#[derive(Debug, Clone)]
pub struct DeepSeekSearchApiConfig {
    /// Endpoint, credential reference, and request deadline.
    pub api: DeepSeekApiConfig,
    /// Results requested per search, from 1 through 50; a smaller request
    /// bound wins.
    pub count: usize,
    /// Most Search requests this provider starts in any one-second window.
    pub requests_per_second: u32,
}

impl Default for DeepSeekSearchApiConfig {
    fn default() -> Self {
        Self {
            api: DeepSeekApiConfig::default(),
            count: DEEPSEEK_DEFAULT_COUNT,
            requests_per_second: DEEPSEEK_SEARCH_REQUESTS_PER_SECOND,
        }
    }
}

impl DeepSeekSearchApiConfig {
    /// An own-endpoint configuration (TS `searchBaseURL` + `searchApiKeyEnv`).
    pub fn with_base_url(base_url: impl Into<String>, api_key_env: impl Into<String>) -> Self {
        Self {
            api: DeepSeekApiConfig {
                base_url: base_url.into(),
                api_key_env: api_key_env.into(),
                ..DeepSeekApiConfig::default()
            },
            ..Self::default()
        }
    }

    /// Configuration-time validation (`assertPositiveInteger` analogues plus
    /// the endpoint checks of [`DeepSeekApiConfig::validate`]).
    pub fn validate(&self) -> Result<(), WebError> {
        self.api.validate()?;
        if self.count == 0 || self.count > 50 {
            return Err(WebError::ProviderMisconfigured(
                "web-deepseek-api: count must be between 1 and 50".to_string(),
            ));
        }
        if self.requests_per_second == 0 {
            return Err(WebError::ProviderMisconfigured(
                "web-deepseek-api: searchRequestsPerSecond must be a positive integer".to_string(),
            ));
        }
        Ok(())
    }
}

/// Search through the DeepSeek Search API (`DeepSeekSearchApiProvider`).
pub struct DeepSeekSearchApiProvider {
    config: DeepSeekSearchApiConfig,
    client: reqwest::Client,
    /// Monotonic start times of requests inside the current window.
    starts: Arc<Mutex<Vec<Instant>>>,
}

impl DeepSeekSearchApiProvider {
    /// Build the provider; misconfiguration fails loud.
    pub fn new(config: DeepSeekSearchApiConfig) -> Result<Self, WebError> {
        config.validate()?;
        let client = config.api.build_client()?;
        Ok(Self {
            config,
            client,
            starts: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// The official-endpoint provider reading `DEEPSEEK_API_KEY`.
    pub fn official() -> Result<Self, WebError> {
        Self::new(DeepSeekSearchApiConfig::default())
    }

    /// Wait until fewer than the limit requests started within the last second
    /// (`waitForRequestSlot`).
    async fn wait_for_request_slot(&self) {
        loop {
            let wait_for = {
                let mut starts = lock(&self.starts);
                let now = Instant::now();
                starts.retain(|start| now.duration_since(*start) < Duration::from_millis(1000));
                if starts.len() < self.config.requests_per_second as usize {
                    starts.push(now);
                    return;
                }
                // TS waits until `oldest + 1001` ms — the window inclusive of
                // its first millisecond.
                starts[0] + Duration::from_millis(1001) - now
            };
            tokio::time::sleep(wait_for).await;
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[async_trait]
impl WebSearchProvider for DeepSeekSearchApiProvider {
    fn id(&self) -> &str {
        DEEPSEEK_SEARCH_API_PROVIDER_ID
    }

    /// The API-key credential source always exists (`hasDeepSeekWebCredential`);
    /// a missing key is reported by `search()` as `WEB_PROVIDER_CREDENTIAL_MISSING`.
    fn available(&self) -> bool {
        true
    }

    async fn search(&self, request: &WebSearchRequest) -> Result<WebSearchResult, WebError> {
        let count = self
            .config
            .count
            .min(request.max_results.unwrap_or(self.config.count));
        self.wait_for_request_slot().await;
        dispatch_deepseek_web(
            &self.config.api,
            &self.client,
            "Search",
            "/search",
            &json!({
                "query": request.query,
                "count": count,
                "need_content": false,
            }),
            map_search_response,
        )
        .await
    }
}

/// Validate a Search API response and project its sources into the web seam
/// (`mapSearchResponse`).
pub fn map_search_response(response: Value) -> Result<WebSearchResult, WebError> {
    let record = response.as_object().ok_or_else(invalid_response)?;
    let results = record
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(invalid_response)?;
    let mut sources = Vec::with_capacity(results.len());
    for item in results {
        let entry = item.as_object().ok_or_else(invalid_response)?;
        let url = entry
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(invalid_response)?;
        if url.is_empty() {
            return Err(invalid_response());
        }
        let title = entry
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(invalid_response)?;
        let snippet = entry
            .get("snippet")
            .and_then(Value::as_str)
            .ok_or_else(invalid_response)?;
        let summary = match entry.get("summary") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return Err(invalid_response()),
        };
        let date = match entry.get("date") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return Err(invalid_response()),
        };
        sources.push(WebSearchSource {
            url: url.to_string(),
            title: present(title),
            snippet: present(snippet),
            summary: summary.and_then(present_owned),
            published_at: date.and_then(present_owned),
        });
    }
    Ok(WebSearchResult {
        content: None,
        sources,
        truncated: false,
    })
}

/// A non-empty string, or `None` (TS omits empty optional display fields).
fn present(text: &str) -> Option<String> {
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// Owned variant of [`present`].
fn present_owned(text: String) -> Option<String> {
    if text.is_empty() { None } else { Some(text) }
}
