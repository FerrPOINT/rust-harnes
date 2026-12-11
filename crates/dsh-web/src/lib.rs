//! dsh-web — web search and fetch tools for the Rust harness core.
//!
//! Rust port of the TypeScript web packages (`packages/web/`):
//!
//! - the capability seam `dsh-web` (`packages/web/web`): provider traits, the
//!   shared request/result vocabulary, and provider-selecting execution —
//!   [`WebProviders`];
//! - the model-facing tools `web_search` / `web_fetch`
//!   (`packages/web/tool-web`): schemas, validation, multi-query merge, output
//!   bounding, formatting, and the replayable presentation meta —
//!   [`WebSearchTool`], [`WebFetchTool`];
//! - the providers: DeepSeek Search API (`deepseek-search-api`,
//!   [`DeepSeekSearchApiProvider`]), DeepSeek Fetch API (`deepseek-fetch-api`,
//!   [`DeepSeekFetchApiProvider`]), and the anonymous local HTTP(S) fetcher
//!   (`http`, [`HttpFetchProvider`]).
//!
//! The tools register directly in the [`dsh_tools::ToolRegistry`] through
//! [`WebTools::register`] (search first, then fetch, the TS declared order)
//! and run through the guarded `ToolPipeline`, so durable `tool/call` →
//! `tool/result` events follow the `dsh-protocol` contracts (model-visible ⟺
//! logged). Failures are typed as [`WebError`] with the TS `WEB_*` code
//! vocabulary and surface as `{name: "WebError", code}` on the error result.
//!
//! Behaviour without credentials: the tools stay registered; a call whose
//! provider has no API key fails loud with `WEB_PROVIDER_CREDENTIAL_MISSING`
//! naming the credential reference and its recovery — never a silent skip.
//!
//! Deliberately not ported (see the crate README): the Cordis plugin
//! mechanics, the account sign-in credential (API key only), the
//! `web-search-deepseek` Messages provider, `ori_question`, turndown's full
//! GFM conversion, system-prompt guidance sections, and UI presentation
//! projections beyond the replayable `meta` payloads.

mod config;
mod deepseek;
mod error;
mod fetch_api;
mod fetch_http;
mod html;
mod policy;
mod seam;
mod search_api;
mod tool_fetch;
mod tool_search;

pub use config::{DEFAULT_FETCH_MAX_OUTPUT_CHARS, WebToolsConfig};
pub use deepseek::{DEEPSEEK_WEB_API_BASE_URL, DEFAULT_API_KEY_ENV, DeepSeekApiConfig};
pub use error::{
    ARGS_ERROR_NAME, INVALID_ARGS, TransportFailure, WEB_ABORTED, WEB_BLOCKED_URL,
    WEB_DUPLICATE_PROVIDER, WEB_ERROR_NAME, WEB_FETCH_CERTIFICATE_INVALID,
    WEB_FETCH_CONNECTION_INTERRUPTED, WEB_FETCH_CONNECTION_REFUSED, WEB_FETCH_CONNECTION_TIMEOUT,
    WEB_FETCH_DNS_FAILED, WEB_FETCH_NETWORK_ERROR, WEB_FETCH_NETWORK_UNREACHABLE,
    WEB_FETCH_TIMEOUT, WEB_FETCH_TOO_LARGE, WEB_INVALID_URL, WEB_PROVIDER_AMBIGUOUS,
    WEB_PROVIDER_CONFIGURED_MISSING, WEB_PROVIDER_CONFIGURED_UNAVAILABLE,
    WEB_PROVIDER_CREDENTIAL_MISSING, WEB_PROVIDER_ERROR, WEB_PROVIDER_MISCONFIGURED,
    WEB_PROVIDER_UNAVAILABLE, WEB_REDIRECT_BLOCKED, WEB_UNSUPPORTED_CONTENT_TYPE, WebError,
    args_error,
};
pub use fetch_api::{DEEPSEEK_FETCH_API_PROVIDER_ID, DeepSeekFetchApiProvider};
pub use fetch_http::{
    DEFAULT_USER_AGENT, HttpFetchLimits, HttpFetchProvider, LOCAL_FETCH_PROVIDER_ID,
};
pub use html::{MAX_CONVERSION_DEPTH, decode_entities, exceeds_conversion_depth, html_to_text};
pub use policy::{
    FetchableKind, WEB_FETCH_MAX_URL_LENGTH, classify_content_type, is_same_origin,
    parse_fetch_url, validate_fetch_url,
};
pub use seam::{
    DSH_WEB_FETCH_PROVIDER_ENV, DSH_WEB_SEARCH_PROVIDER_ENV, WebFetchBody, WebFetchProvider,
    WebFetchRequest, WebFetchResult, WebProviders, WebSearchProvider, WebSearchRequest,
    WebSearchResult, WebSearchSource,
};
pub use search_api::{
    DEEPSEEK_DEFAULT_COUNT, DEEPSEEK_SEARCH_API_PROVIDER_ID, DEEPSEEK_SEARCH_REQUESTS_PER_SECOND,
    DeepSeekSearchApiConfig, DeepSeekSearchApiProvider, map_search_response,
};
pub use tool_fetch::{WebFetchTool, parse_fetch_args};
pub use tool_search::{
    EXTERNAL_WEB_CONTENT_NOTICE, WEB_SEARCH_MAX_QUERIES, WEB_SEARCH_MAX_RESULTS,
    WEB_SEARCH_SUMMARY_MAX_CHARS, WebSearchTool, format_search_output, parse_search_args,
};

use std::sync::Arc;

use dsh_tools::{Registration, RegistryError, ScopeId, ToolRegistry};

/// The web tools over one provider seam.
///
/// Build once and register into a [`ToolRegistry`]; the returned
/// [`Registration`] handles remove exactly these registrations when dropped.
pub struct WebTools {
    providers: Arc<WebProviders>,
    config: WebToolsConfig,
}

impl WebTools {
    /// The default tool suite: the DeepSeek Search API provider for
    /// `web_search` (reading `DEEPSEEK_API_KEY`) and the anonymous local
    /// HTTP(S) fetch provider for `web_fetch`.
    pub fn new() -> Result<Self, WebError> {
        Self::with_config(WebToolsConfig::default())
    }

    /// The default provider set with explicit configuration; misconfiguration
    /// fails loud before any registration.
    pub fn with_config(config: WebToolsConfig) -> Result<Self, WebError> {
        config.validate()?;
        let mut providers = WebProviders::new();
        providers.register_search_provider(Arc::new(DeepSeekSearchApiProvider::new(
            config.search_api.clone(),
        )?))?;
        providers.register_fetch_provider(Arc::new(HttpFetchProvider::new(
            config.fetch_limits.clone(),
        )?))?;
        Self::with_providers(config, providers)
    }

    /// The tool suite over a caller-assembled provider seam (custom or
    /// additional providers, such as the DeepSeek Fetch API).
    pub fn with_providers(
        config: WebToolsConfig,
        mut providers: WebProviders,
    ) -> Result<Self, WebError> {
        config.validate()?;
        if let Some(id) = &config.search_provider {
            providers.configure_search_provider(id.clone());
        }
        if let Some(id) = &config.fetch_provider {
            providers.configure_fetch_provider(id.clone());
        }
        Ok(Self {
            providers: Arc::new(providers),
            config,
        })
    }

    /// The provider seam the tools execute through.
    pub fn providers(&self) -> &Arc<WebProviders> {
        &self.providers
    }

    /// Register the enabled tools in `scope` (`None` = the global layer),
    /// `web_search` first, then `web_fetch` (the TS declared order).
    pub fn register(
        &self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
    ) -> Result<Vec<Registration>, RegistryError> {
        let mut registrations = Vec::new();
        if self.config.search {
            registrations.push(registry.register(
                scope,
                Arc::new(WebSearchTool::new(
                    Arc::clone(&self.providers),
                    self.config.search_max_results,
                    self.config.search_max_queries,
                    self.config.search_summary_max_chars,
                )),
            )?);
        }
        if self.config.fetch {
            registrations.push(registry.register(
                scope,
                Arc::new(WebFetchTool::new(
                    Arc::clone(&self.providers),
                    self.config.fetch_max_output_chars,
                )),
            )?);
        }
        Ok(registrations)
    }
}
