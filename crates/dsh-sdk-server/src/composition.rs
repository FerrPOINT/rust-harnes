//! The SDK server composition: session store, provider routes, and the tool
//! registry the created agents share (`SdkComposition`).

use std::collections::HashMap;
use std::sync::Arc;

use dsh_llm::provider::LlmProvider;
use dsh_session::JsonlStore;
use dsh_tools::ToolRegistry;

/// Everything the server needs to create and drive sessions.
///
/// The registry is shared by reference: `ToolRegistry` clones share the
/// contribution state, so server-level hooks (the approval bridge) apply to
/// every agent the loop factory creates.
pub struct SdkComposition {
    /// Session persistence root.
    pub store: JsonlStore,
    /// Provider routes by id (`deepseek-official` for the default profile).
    pub providers: HashMap<String, Arc<dyn LlmProvider>>,
    /// The shared tool registry (empty in the ported product profile).
    pub registry: ToolRegistry,
}

impl SdkComposition {
    /// A composition over one JSONL store root with no tools and no
    /// providers; register routes with [`Self::with_provider`].
    pub fn new(store: JsonlStore) -> Self {
        Self {
            store,
            providers: HashMap::new(),
            registry: ToolRegistry::new(),
        }
    }

    /// Register one provider route, keyed by its `provider_info().id`.
    pub fn with_provider(mut self, provider: Arc<dyn LlmProvider>) -> Self {
        self.providers
            .insert(provider.provider_info().id.clone(), provider);
        self
    }
}
