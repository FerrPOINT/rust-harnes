//! The web capability seam (`ctx.web` of `packages/web/web`): provider traits,
//! the shared request/result vocabulary, and provider-selecting execution.
//!
//! Selection semantics (resolved at call time, never order-dependent):
//!
//! - A configured id (config field, else `$DSH_WEB_SEARCH_PROVIDER` /
//!   `$DSH_WEB_FETCH_PROVIDER`) that is registered and `available()` wins.
//! - A configured id not registered → [`WebError::ConfiguredMissing`].
//! - A configured id registered but unavailable →
//!   [`WebError::ConfiguredUnavailable`].
//! - No id configured, exactly one usable provider → that provider.
//! - No id configured, multiple usable providers → [`WebError::ProviderAmbiguous`].
//! - No id configured, no usable provider → [`WebError::ProviderUnavailable`].
//!
//! Not ported: the Cordis `Remote` provider listing, the localized picker
//! descriptions, and the route-based DeepSeek provider preference (there is no
//! LLM route vocabulary in the Rust core yet); see the crate README.

use std::sync::Arc;

use async_trait::async_trait;

use crate::error::WebError;

/// Environment variable selecting the search provider (TS `DSH_WEB_SEARCH_PROVIDER`).
pub const DSH_WEB_SEARCH_PROVIDER_ENV: &str = "DSH_WEB_SEARCH_PROVIDER";
/// Environment variable selecting the fetch provider (TS `DSH_WEB_FETCH_PROVIDER`).
pub const DSH_WEB_FETCH_PROVIDER_ENV: &str = "DSH_WEB_FETCH_PROVIDER";

/// What one search-capable backend is asked to search (`WebSearchRequest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchRequest {
    /// The query text.
    pub query: String,
    /// Upper bound on returned sources; the seam truncates to it.
    pub max_results: Option<usize>,
}

/// One citeable source (`WebSearchSource`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebSearchSource {
    /// The source URL; always present.
    pub url: String,
    /// Display title.
    pub title: Option<String>,
    /// Short excerpt suited to display.
    pub snippet: Option<String>,
    /// Longer excerpt suited to model reading; consumers bound its length.
    pub summary: Option<String>,
    /// Publication/crawl timestamp as a provider-supplied string.
    pub published_at: Option<String>,
}

/// Normalized search outcome (`WebSearchResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchResult {
    /// Optional provider-generated answer text or summary.
    pub content: Option<String>,
    /// Citeable sources, already truncated to the request's `max_results`.
    pub sources: Vec<WebSearchSource>,
    /// True when the seam dropped sources to honor `max_results`.
    pub truncated: bool,
}

/// What one fetch-capable backend is asked to retrieve (`WebFetchRequest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFetchRequest {
    /// The URL to fetch.
    pub url: String,
}

/// The decoded body of a fetched resource: a CLOSED discriminated union owned
/// by this crate (`WebFetchBody`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebFetchBody {
    /// HTML markup, converted to text by the tool's render layer.
    Html {
        /// The decoded body.
        content: String,
    },
    /// Plain or structured text, passed through verbatim.
    Text {
        /// The decoded body.
        content: String,
    },
}

impl WebFetchBody {
    /// The decoded content of either kind.
    pub fn content(&self) -> &str {
        match self {
            Self::Html { content } | Self::Text { content } => content,
        }
    }

    /// The discriminant (`html` / `text`).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Html { .. } => "html",
            Self::Text { .. } => "text",
        }
    }
}

/// Normalized fetch outcome (`WebFetchResult`). A successful network fetch of
/// a non-2xx response is a result, not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFetchResult {
    /// The final URL after allowed redirects.
    pub url: String,
    /// HTTP status code of the fetched response.
    pub status_code: u16,
    /// Decoded body, classified by content kind.
    pub body: WebFetchBody,
    /// True when the provider capped the decoded body.
    pub truncated: bool,
}

/// A search-capable backend (`WebSearchProvider`).
#[async_trait]
pub trait WebSearchProvider: Send + Sync {
    /// Stable registry id, unique within the search capability kind.
    fn id(&self) -> &str;
    /// Cheap local usability check; must not make network calls.
    fn available(&self) -> bool;
    /// Run one search.
    async fn search(&self, request: &WebSearchRequest) -> Result<WebSearchResult, WebError>;
}

/// A fetch-capable backend (`WebFetchProvider`).
#[async_trait]
pub trait WebFetchProvider: Send + Sync {
    /// Stable registry id, unique within the fetch capability kind.
    fn id(&self) -> &str;
    /// Cheap local usability check; must not make network calls.
    fn available(&self) -> bool;
    /// Retrieve one URL.
    async fn fetch(&self, request: &WebFetchRequest) -> Result<WebFetchResult, WebError>;
}

/// The provider registry and provider-selecting execution (`WebRuntime`).
#[derive(Default)]
pub struct WebProviders {
    search: Vec<Arc<dyn WebSearchProvider>>,
    fetch: Vec<Arc<dyn WebFetchProvider>>,
    /// Configured search provider id; the env var applies when unset.
    configured_search: Option<String>,
    /// Configured fetch provider id; the env var applies when unset.
    configured_fetch: Option<String>,
}

impl WebProviders {
    /// An empty registry with no configured providers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Pin the search provider id (the config `searchProvider` field).
    pub fn configure_search_provider(&mut self, id: impl Into<String>) {
        self.configured_search = Some(id.into());
    }

    /// Pin the fetch provider id (the config `fetchProvider` field).
    pub fn configure_fetch_provider(&mut self, id: impl Into<String>) {
        self.configured_fetch = Some(id.into());
    }

    /// Register a search provider (`registerSearchProvider`).
    ///
    /// # Errors
    /// [`WebError::DuplicateProvider`] when the id is already registered.
    pub fn register_search_provider(
        &mut self,
        provider: Arc<dyn WebSearchProvider>,
    ) -> Result<(), WebError> {
        if self.search.iter().any(|entry| entry.id() == provider.id()) {
            return Err(WebError::DuplicateProvider {
                id: provider.id().to_string(),
            });
        }
        self.search.push(provider);
        Ok(())
    }

    /// Register a fetch provider (`registerFetchProvider`).
    ///
    /// # Errors
    /// [`WebError::DuplicateProvider`] when the id is already registered.
    pub fn register_fetch_provider(
        &mut self,
        provider: Arc<dyn WebFetchProvider>,
    ) -> Result<(), WebError> {
        if self.fetch.iter().any(|entry| entry.id() == provider.id()) {
            return Err(WebError::DuplicateProvider {
                id: provider.id().to_string(),
            });
        }
        self.fetch.push(provider);
        Ok(())
    }

    /// Registered search provider ids, in registration order.
    pub fn search_provider_ids(&self) -> Vec<String> {
        self.search
            .iter()
            .map(|provider| provider.id().to_string())
            .collect()
    }

    /// Registered fetch provider ids, in registration order.
    pub fn fetch_provider_ids(&self) -> Vec<String> {
        self.fetch
            .iter()
            .map(|provider| provider.id().to_string())
            .collect()
    }

    /// Run one search through the selected provider; the seam enforces
    /// `request.max_results` on the way back (`WebRuntime.search`).
    pub async fn search(&self, request: &WebSearchRequest) -> Result<WebSearchResult, WebError> {
        let result = self.select_search_provider()?.search(request).await?;
        Ok(cap_sources(result, request.max_results))
    }

    /// Retrieve one URL through the selected provider (`WebRuntime.fetch`).
    /// A non-2xx response is a result, not a throw.
    pub async fn fetch(&self, request: &WebFetchRequest) -> Result<WebFetchResult, WebError> {
        self.select_fetch_provider()?.fetch(request).await
    }

    /// Select the search provider with the seam's selection rules.
    fn select_search_provider(&self) -> Result<&Arc<dyn WebSearchProvider>, WebError> {
        let configured = self
            .configured_search
            .clone()
            .or_else(|| configured_env(DSH_WEB_SEARCH_PROVIDER_ENV));
        let index = resolve_provider(&self.search, configured.as_deref())?;
        Ok(&self.search[index])
    }

    /// Select the fetch provider with the seam's selection rules.
    fn select_fetch_provider(&self) -> Result<&Arc<dyn WebFetchProvider>, WebError> {
        let configured = self
            .configured_fetch
            .clone()
            .or_else(|| configured_env(DSH_WEB_FETCH_PROVIDER_ENV));
        let index = resolve_provider(&self.fetch, configured.as_deref())?;
        Ok(&self.fetch[index])
    }
}

/// Resolve the index of the selected provider (`resolveProvider`).
fn resolve_provider<T: ProviderEntry>(
    entries: &[T],
    configured_id: Option<&str>,
) -> Result<usize, WebError> {
    if let Some(configured) = configured_id {
        let index = entries
            .iter()
            .position(|entry| entry.provider_id() == configured)
            .ok_or_else(|| WebError::ConfiguredMissing {
                id: configured.to_string(),
            })?;
        if !entries[index].provider_available() {
            return Err(WebError::ConfiguredUnavailable {
                id: configured.to_string(),
            });
        }
        return Ok(index);
    }
    let usable: Vec<(usize, &str)> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.provider_available())
        .map(|(index, entry)| (index, entry.provider_id()))
        .collect();
    match usable.len() {
        0 => Err(WebError::ProviderUnavailable),
        1 => Ok(usable[0].0),
        _ => Err(WebError::ProviderAmbiguous {
            ids: usable
                .iter()
                .map(|(_, id)| (*id).to_string())
                .collect::<Vec<_>>()
                .join(", "),
        }),
    }
}

/// Shared surface of both provider entries for selection.
trait ProviderEntry {
    fn provider_id(&self) -> &str;
    fn provider_available(&self) -> bool;
}

impl ProviderEntry for Arc<dyn WebSearchProvider> {
    fn provider_id(&self) -> &str {
        self.id()
    }

    fn provider_available(&self) -> bool {
        self.available()
    }
}

impl ProviderEntry for Arc<dyn WebFetchProvider> {
    fn provider_id(&self) -> &str {
        self.id()
    }

    fn provider_available(&self) -> bool {
        self.available()
    }
}

/// Read a non-empty provider-selection environment variable.
fn configured_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Enforce `max_results` on a search result: truncate `sources` and flag it
/// (`capSources`).
fn cap_sources(result: WebSearchResult, max_results: Option<usize>) -> WebSearchResult {
    let Some(max) = max_results else {
        return result;
    };
    if result.sources.len() <= max {
        return result;
    }
    WebSearchResult {
        sources: result.sources.into_iter().take(max).collect(),
        truncated: true,
        ..result
    }
}
