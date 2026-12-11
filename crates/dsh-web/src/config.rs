//! The web tools' resolved configuration (`tool-web` `Config` plus the
//! provider configs it composes).

use crate::error::WebError;
use crate::fetch_http::HttpFetchLimits;
use crate::search_api::{DEEPSEEK_SEARCH_API_PROVIDER_ID, DeepSeekSearchApiConfig};
use crate::tool_search::{
    WEB_SEARCH_MAX_QUERIES, WEB_SEARCH_MAX_RESULTS, WEB_SEARCH_SUMMARY_MAX_CHARS,
};

/// Default cap on one `web_fetch` output and on source characters converted
/// synchronously (`DEFAULT_FETCH_MAX_OUTPUT_CHARS`).
pub const DEFAULT_FETCH_MAX_OUTPUT_CHARS: usize = 200_000;

/// The deployment's web tools configuration (all fields defaulted, as the TS
/// schemastery `Config` fills them).
#[derive(Debug, Clone)]
pub struct WebToolsConfig {
    /// Register `web_search`. Defaults to true.
    pub search: bool,
    /// Register `web_fetch`. Defaults to true.
    pub fetch: bool,
    /// Upper bound on sources returned by one `web_search` call. Defaults to 10.
    pub search_max_results: usize,
    /// Upper bound on queries accepted by one `web_search` call. Defaults to 10.
    pub search_max_queries: usize,
    /// Cap on each source summary in `web_search` output. Defaults to 800.
    pub search_summary_max_chars: usize,
    /// Cap on source characters converted and complete `web_fetch` output
    /// characters. Defaults to 200,000.
    pub fetch_max_output_chars: usize,
    /// Limits of the local HTTP(S) fetch provider.
    pub fetch_limits: HttpFetchLimits,
    /// Settings of the DeepSeek Search API provider.
    pub search_api: DeepSeekSearchApiConfig,
    /// Explicit search provider id (the seam's `searchProvider` config;
    /// `$DSH_WEB_SEARCH_PROVIDER` applies when unset).
    pub search_provider: Option<String>,
    /// Explicit fetch provider id (the seam's `fetchProvider` config;
    /// `$DSH_WEB_FETCH_PROVIDER` applies when unset).
    pub fetch_provider: Option<String>,
}

impl Default for WebToolsConfig {
    fn default() -> Self {
        Self {
            search: true,
            fetch: true,
            search_max_results: WEB_SEARCH_MAX_RESULTS,
            search_max_queries: WEB_SEARCH_MAX_QUERIES,
            search_summary_max_chars: WEB_SEARCH_SUMMARY_MAX_CHARS,
            fetch_max_output_chars: DEFAULT_FETCH_MAX_OUTPUT_CHARS,
            fetch_limits: HttpFetchLimits::default(),
            search_api: DeepSeekSearchApiConfig::default(),
            search_provider: Some(DEEPSEEK_SEARCH_API_PROVIDER_ID.to_string()),
            fetch_provider: None,
        }
    }
}

impl WebToolsConfig {
    /// Configuration-time validation (`assertPositiveInteger`): every count,
    /// timeout, and character cap must be positive; misconfiguration fails
    /// loud before any registration.
    pub fn validate(&self) -> Result<(), WebError> {
        let positive = |name: &str, value: usize| {
            if value == 0 {
                return Err(WebError::ProviderMisconfigured(format!(
                    "dsh-web: {name} must be a positive integer"
                )));
            }
            Ok(())
        };
        positive("searchMaxResults", self.search_max_results)?;
        positive("searchMaxQueries", self.search_max_queries)?;
        positive("searchSummaryMaxChars", self.search_summary_max_chars)?;
        positive("fetchMaxOutputChars", self.fetch_max_output_chars)?;
        self.fetch_limits.validate()?;
        self.search_api.validate()?;
        Ok(())
    }
}
