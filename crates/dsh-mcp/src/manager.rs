//! The manager: lifecycle of the configured MCP server set.
//!
//! Port of the `McpClientHost` mount/validate/dispose surface
//! (`packages/mcp/mcp-client/src/host.ts`) reduced to one scope's registry:
//! `connect` validates, handshakes, and syncs the server's tools into the
//! `dsh-tools` registry under the `mcp__<serverName>__` namespace;
//! `disconnect` unregisters exactly that namespace and closes the transport;
//! `health` is a `ping` probe. Each mounted server owns its recovery and
//! publishes a replacement connection together with its validated catalog.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard, Weak};
use std::time::Duration;

use dsh_config::Credentials;
use dsh_tools::{CancelToken, Registration, ScopeId, Tool, ToolFailure, ToolRegistry};
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::client::McpClient;
use crate::config::{ServerConfig, ToolLoading};
use crate::credentials::{CredentialBinding, CredentialRedactor};
use crate::error::{McpError, McpOAuthError};
use crate::loader::{LOADER_RAW_NAME, LoadTools};
use crate::protocol::{CallToolResult, ListedTool, ServerInfo};
use crate::resource::{McpPromptSection, RESOURCE_SECTION, ResourceTool};
use crate::tool::McpTool;

fn lock<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Mounted server: its client and the live registrations it owns.
pub(crate) struct McpServer {
    state: StdMutex<ServerState>,
    registry: ToolRegistry,
    scope: Option<ScopeId>,
    refresh: tokio::sync::Mutex<()>,
    stopped: CancelToken,
    supervisor: StdMutex<Option<JoinHandle<()>>>,
}

struct ServerState {
    generation: Arc<Generation>,
    catalog: ToolCatalog,
}

struct Generation {
    client: Arc<McpClient>,
    connected_at: Instant,
    /// Outcome of the first reconnect attempt after this particular generation.
    replaced: watch::Sender<Option<Replacement>>,
}

enum Replacement {
    Opened(Weak<Generation>),
    Failed,
}

impl Generation {
    fn new(client: McpClient) -> Self {
        Self {
            client: Arc::new(client),
            connected_at: Instant::now(),
            replaced: watch::Sender::new(None),
        }
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        self.stopped.cancel();
    }
}

impl McpServer {
    fn generation(&self) -> Arc<Generation> {
        lock(&self.state).generation.clone()
    }

    fn mounted_tool(&self, tool: &McpTool) -> Result<(Arc<Generation>, CatalogTool), McpError> {
        let state = lock(&self.state);
        if let Some(entry) = state
            .catalog
            .tools
            .iter()
            .find(|entry| std::ptr::eq(entry.definition.as_ref(), tool))
        {
            return Ok((state.generation.clone(), entry.clone()));
        }
        Err(McpError::Unavailable {
            server: state.generation.client.server_name().to_owned(),
            operation: format!("tool {:?}", tool.raw_name()),
            reason: "its definition has been withdrawn".into(),
        })
    }

    pub(crate) async fn invoke(
        self: &Arc<Self>,
        tool: &McpTool,
        args: Value,
    ) -> Result<CallToolResult, McpError> {
        let (generation, entry) = self.mounted_tool(tool)?;
        let result = self.call_with_catalog(&generation, &entry, &args).await;
        if !matches!(result, Err(McpError::SessionExpired { .. })) {
            return result;
        }
        let mut replacement = generation.replaced.subscribe();
        let next = tokio::select! {
            () = self.stopped.cancelled() => return result,
            outcome = replacement.wait_for(Option::is_some) => {
                match outcome.ok().as_deref().and_then(Option::as_ref) {
                    Some(Replacement::Opened(next)) => next.upgrade(),
                    Some(Replacement::Failed) | None => None,
                }
            }
        };
        let Some(next) = next else { return result };
        // The rejected request did not run. Retry once with exactly the
        // definition originally admitted to the model's step.
        if !Arc::ptr_eq(&self.mounted_tool(tool)?.0, &next) {
            return result;
        }
        next.client.call_tool_checked(tool, &args).await
    }

    async fn call_with_catalog(
        self: &Arc<Self>,
        generation: &Arc<Generation>,
        admitted: &CatalogTool,
        args: &Value,
    ) -> Result<CallToolResult, McpError> {
        let result = generation
            .client
            .call_tool_checked(&admitted.definition, args)
            .await;
        if !matches!(result, Err(McpError::HeaderMismatch { .. }))
            || !self
                .refresh_catalog(generation, Some(&admitted.definition))
                .await?
        {
            return result;
        }
        let updated = {
            let state = lock(&self.state);
            if !self.is_current(&state, generation) {
                return result;
            }
            state
                .catalog
                .tools
                .iter()
                .find(|entry| entry.listed.name == admitted.listed.name)
                .cloned()
        };
        if let Some(updated) = updated
            && admitted.listed.can_retry_with(&updated.listed, args)
        {
            return generation
                .client
                .call_tool_checked(&updated.definition, args)
                .await;
        }
        result
    }

    fn is_current(&self, state: &ServerState, generation: &Arc<Generation>) -> bool {
        Arc::ptr_eq(&state.generation, generation)
            && !generation.client.lost.is_cancelled()
            && !self.stopped.is_cancelled()
    }

    async fn refresh_catalog(
        self: &Arc<Self>,
        generation: &Arc<Generation>,
        rejected: Option<&Arc<McpTool>>,
    ) -> Result<bool, McpError> {
        let _refresh = self.refresh.lock().await;
        let revision = {
            let state = lock(&self.state);
            if !self.is_current(&state, generation) {
                return Ok(false);
            }
            let revision = generation.client.tool_revision();
            let rejected_still_mounted = rejected.is_some_and(|definition| {
                state
                    .catalog
                    .tools
                    .iter()
                    .any(|entry| Arc::ptr_eq(&entry.definition, definition))
            });
            if state.catalog.revision == revision && !rejected_still_mounted {
                return Ok(true);
            }
            revision
        };
        let listed = generation.client.list_tools().await;
        let mut state = lock(&self.state);
        if !self.is_current(&state, generation) {
            return Ok(false);
        }
        let name = generation.client.server_name();
        let next = compile_tools(self, name, listed?, &state.catalog)?;
        publish(&self.registry, self.scope, name, &mut state.catalog, next)?;
        state.catalog.revision = revision;
        Ok(true)
    }

    pub(crate) fn load(
        &self,
        loader: &LoadTools,
        scope: ScopeId,
        requested: &[&str],
    ) -> Result<String, ToolFailure> {
        let mut state = lock(&self.state);
        let server = state.generation.client.server_name().to_owned();
        let catalog = &mut state.catalog;
        let on_demand = catalog
            .on_demand
            .as_mut()
            .filter(|on_demand| {
                std::ptr::eq(on_demand.loader.as_ref(), loader) && !catalog.registrations.is_empty()
            })
            .ok_or_else(|| {
                ToolFailure::context_unavailable(format!(
                    "MCP server {server} has no live tool loader"
                ))
            })?;

        let available: HashMap<_, _> = catalog
            .tools
            .iter()
            .map(|tool| (tool.listed.name.as_str(), &tool.definition))
            .collect();
        let unknown = requested
            .iter()
            .filter(|name| !available.contains_key(**name))
            .map(|name| format!("{name:?}"))
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            return Err(ToolFailure::invalid_arguments(vec![format!(
                "MCP server {server} does not offer {}; use names from its on-demand tool list",
                unknown.join(", ")
            )]));
        }

        let agent = on_demand.agents.entry(scope).or_default();
        let mut seen = HashSet::new();
        let mut loaded = Vec::new();
        let mut present = Vec::new();
        let mut selected = agent.names.clone();
        for &name in requested {
            if !seen.insert(name) {
                continue;
            }
            if let Some(definition) = available.get(name) {
                if selected.iter().any(|selected| selected == name) {
                    present.push(definition.name());
                } else {
                    selected.push(name.to_owned());
                    loaded.push(definition.name());
                }
            }
        }
        if !loaded.is_empty() {
            let definitions = selected
                .iter()
                .filter_map(|name| available.get(name.as_str()))
                .map(|def| (*def).clone() as Arc<dyn Tool>)
                .collect();
            self.registry
                .replace_local_tools(scope, &mut agent.registrations, definitions)
                .map_err(|error| registration_error(&server, error).to_tool_failure())?;
            agent.names = selected;
        }
        let mut result = Vec::new();
        if !loaded.is_empty() {
            result.push(format!("Loaded: {}.", loaded.join(", ")));
        }
        if !present.is_empty() {
            result.push(format!("Already loaded: {}.", present.join(", ")));
        }
        Ok(result.join("\n"))
    }
}

#[derive(Clone)]
struct CatalogTool {
    listed: Arc<ListedTool>,
    definition: Arc<McpTool>,
}

struct ToolCatalog {
    revision: u64,
    tools: Vec<CatalogTool>,
    registrations: Vec<Registration>,
    on_demand: Option<OnDemand>,
}

struct OnDemand {
    loader: Arc<LoadTools>,
    agents: HashMap<ScopeId, AgentTools>,
}

#[derive(Default)]
struct AgentTools {
    names: Vec<String>,
    registrations: Vec<Registration>,
}

impl ToolCatalog {
    fn names(&self) -> Vec<String> {
        if let Some(on_demand) = &self.on_demand {
            return if self.registrations.is_empty() {
                Vec::new()
            } else {
                vec![on_demand.loader.name().to_owned()]
            };
        }
        self.tools
            .iter()
            .map(|tool| tool.definition.name().to_owned())
            .collect()
    }

    fn withdraw(&mut self) {
        self.registrations.clear();
        self.tools.clear();
        if let Some(on_demand) = &mut self.on_demand {
            on_demand.agents.clear();
        }
    }
}

#[derive(Default)]
pub(crate) struct MountedServers {
    servers: HashMap<String, Arc<McpServer>>,
    resource_tools: Vec<Registration>,
}

impl MountedServers {
    pub(crate) fn client(&self, name: &str) -> Option<Arc<McpClient>> {
        self.servers
            .get(name)
            .map(|server| server.generation().client.clone())
    }
}

/// Status snapshot of one mounted server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    /// Server name.
    pub server_name: String,
    /// Identity the server reported in `initialize`.
    pub server_info: Option<ServerInfo>,
    /// Protocol revision the server selected.
    pub protocol_version: Option<String>,
    /// Public names registered in the mount's scope, in registration order.
    pub tool_names: Vec<String>,
}

/// Owns the configured MCP servers and their tool registrations.
///
/// The manager borrows the registry; every registration it creates is scoped
/// to `scope` (`None` = the global layer) and removed on `disconnect`.
pub struct McpManager {
    registry: ToolRegistry,
    scope: Option<ScopeId>,
    credentials: Arc<Credentials>,
    mounted: Arc<tokio::sync::Mutex<MountedServers>>,
}

impl McpManager {
    /// A manager publishing into `registry` at `scope` (`None` = global).
    pub fn new(registry: ToolRegistry, scope: Option<ScopeId>) -> Self {
        Self::with_credentials(registry, scope, Arc::new(Credentials::inherited()))
    }

    /// Use the profile's shared credential snapshot for every mounted server.
    pub fn with_credentials(
        registry: ToolRegistry,
        scope: Option<ScopeId>,
        credentials: Arc<Credentials>,
    ) -> Self {
        Self {
            registry,
            scope,
            credentials,
            mounted: Arc::new(tokio::sync::Mutex::new(MountedServers::default())),
        }
    }

    /// Connect one server and publish its tools.
    ///
    /// Validation and handshake failures are typed and fail loud; a partially
    /// started server is closed and unregistered before the error returns, so
    /// the model sees either the full tool generation or none of it.
    ///
    /// Returns the registered public tool names.
    pub async fn connect(&self, config: ServerConfig) -> Result<Vec<String>, McpError> {
        config.validate()?;
        let mut mounted_servers = self.mounted.lock().await;
        let server_name = config.server_name().to_string();
        if mounted_servers.servers.contains_key(&server_name) {
            return Err(McpError::DuplicateServerName { name: server_name });
        }
        let redactor = Arc::new(CredentialRedactor::new(Arc::clone(&self.credentials)));
        let binding = redactor.binding(&config);
        let (generation, revision, listed) = open(&config, redactor, &binding).await?;
        let generation = Arc::new(generation);
        let (loading, description_limit) = config.tool_loading();
        let server = Arc::new_cyclic(|server| McpServer {
            state: StdMutex::new(ServerState {
                generation: generation.clone(),
                catalog: ToolCatalog {
                    revision,
                    tools: Vec::new(),
                    registrations: Vec::new(),
                    on_demand: (loading == ToolLoading::OnDemand).then(|| OnDemand {
                        loader: Arc::new(LoadTools::new(
                            server.clone(),
                            &server_name,
                            description_limit,
                        )),
                        agents: HashMap::new(),
                    }),
                },
            }),
            registry: self.registry.clone(),
            scope: self.scope,
            refresh: tokio::sync::Mutex::new(()),
            stopped: CancelToken::new(),
            supervisor: StdMutex::new(None),
        });
        let finish = (|| {
            let mut state = lock(&server.state);
            let tools = compile_tools(&server, &server_name, listed, &state.catalog)?;
            publish(
                &self.registry,
                self.scope,
                &server_name,
                &mut state.catalog,
                tools,
            )?;
            Ok::<_, McpError>(state.catalog.names())
        })();
        match finish {
            Ok(tool_names) => {
                if mounted_servers.servers.is_empty() {
                    match ResourceTool::register(&self.registry, self.scope, &self.mounted) {
                        Ok(registrations) => mounted_servers.resource_tools = registrations,
                        Err(error) => {
                            lock(&server.state).catalog.withdraw();
                            drop(mounted_servers);
                            if let Err(close) = generation.client.close().await {
                                tracing::warn!(
                                    "mcp({server_name}): cleanup of a failed startup failed: {close}"
                                );
                            }
                            return Err(McpError::ToolRegistrationFailed {
                                server: server_name,
                                reason: error.to_string(),
                            });
                        }
                    }
                }
                mounted_servers.servers.insert(server_name, server.clone());
                *lock(&server.supervisor) = Some(tokio::spawn(supervise(
                    Arc::downgrade(&server),
                    server.stopped.clone(),
                    config,
                    self.registry.clone(),
                    self.scope,
                    generation,
                    binding,
                )));
                Ok(tool_names)
            }
            Err(error) => {
                drop(mounted_servers);
                let _ = generation.client.close().await;
                Err(error)
            }
        }
    }

    /// Validate the whole list (fail loud on the first invalid or duplicated
    /// entry), then connect each server. When one server fails to connect,
    /// everything this call connected is disconnected again.
    pub async fn connect_all(
        &self,
        configs: impl IntoIterator<Item = ServerConfig>,
    ) -> Result<(), McpError> {
        let configs: Vec<ServerConfig> = configs.into_iter().collect();
        let mut seen = std::collections::HashSet::new();
        let mut grants = HashSet::new();
        for config in &configs {
            config.validate()?;
            if !seen.insert(config.server_name().to_string()) {
                return Err(McpError::DuplicateServerName {
                    name: config.server_name().to_string(),
                });
            }
            if let Some(oauth) = config.oauth()
                && !grants.insert(&oauth.credential_key)
            {
                return Err(McpError::InvalidConfig {
                    server: config.server_name().to_string(),
                    field: "oauth.credentialKey".into(),
                    reason: "each server must own a distinct OAuth credential record".into(),
                });
            }
        }
        let mut connected: Vec<String> = Vec::new();
        for config in configs {
            let name = config.server_name().to_string();
            if let Err(error) = self.connect(config).await {
                for mounted in connected {
                    let _ = self.disconnect(&mounted).await;
                }
                return Err(error);
            }
            connected.push(name);
        }
        Ok(())
    }

    /// Disconnect one server: unregister its tools and close the transport.
    /// An unknown name is a typed error, never a silent skip.
    pub async fn disconnect(&self, server_name: &str) -> Result<(), McpError> {
        let mut mounted = self.mounted.lock().await;
        let server = mounted.servers.remove(server_name);
        let Some(server) = server else {
            return Err(McpError::UnknownServer {
                name: server_name.to_string(),
            });
        };
        // Dropping the registrations unregisters exactly this namespace.
        {
            let mut state = lock(&server.state);
            server.stopped.cancel();
            state.catalog.withdraw();
        }
        if mounted.servers.is_empty() {
            mounted.resource_tools.clear();
        }
        drop(mounted);
        let supervisor = lock(&server.supervisor).take();
        if let Some(supervisor) = supervisor {
            let _ = supervisor.await;
        }
        server.generation().client.close().await
    }

    /// Disconnect every mounted server.
    pub async fn disconnect_all(&self) {
        let names = self.server_names().await;
        for name in names {
            if let Err(error) = self.disconnect(&name).await {
                tracing::warn!("mcp({name}): disconnect failed: {error}");
            }
        }
    }

    /// Names of the mounted servers.
    pub async fn server_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.mounted.lock().await.servers.keys().cloned().collect();
        names.sort();
        names
    }

    /// Withdraw this agent's on-demand tools when its runtime is disposed.
    pub async fn release_agent(&self, scope: ScopeId) {
        let mounted = self.mounted.lock().await;
        for server in mounted.servers.values() {
            if let Some(on_demand) = &mut lock(&server.state).catalog.on_demand {
                on_demand.agents.remove(&scope);
            }
        }
    }

    /// Status snapshot of one mounted server.
    pub async fn status(&self, server_name: &str) -> Result<ServerStatus, McpError> {
        let server = self.server(server_name).await?;
        let state = lock(&server.state);
        let handshake = state.generation.client.handshake().clone();
        let tool_names = state.catalog.names();
        Ok(ServerStatus {
            server_name: server_name.to_string(),
            server_info: handshake
                .as_ref()
                .and_then(|handshake| handshake.server_info.clone()),
            protocol_version: handshake.map(|handshake| handshake.protocol_version),
            tool_names,
        })
    }

    /// Fetch catalogs invalidated by server notifications before capturing a new model step.
    pub async fn refresh_tools(&self) -> Result<(), McpError> {
        let mut servers: Vec<_> = self
            .mounted
            .lock()
            .await
            .servers
            .iter()
            .map(|(name, server)| (name.clone(), server.clone()))
            .collect();
        servers.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (_, server) in servers {
            server.refresh_catalog(&server.generation(), None).await?;
        }
        Ok(())
    }

    /// Health probe: `ping` the mounted server with its call timeout.
    pub async fn health(&self, server_name: &str) -> Result<(), McpError> {
        self.server(server_name)
            .await?
            .generation()
            .client
            .ping()
            .await
    }

    /// Literal MCP prompt sections for the tools admitted to a model step.
    pub async fn prompt_sections(&self, tools: &[Arc<dyn Tool>]) -> Vec<McpPromptSection> {
        let mounted = self.mounted.lock().await;
        let mut servers: Vec<_> = mounted.servers.iter().collect();
        servers.sort_unstable_by_key(|(name, _)| *name);
        let visible = |name: &str| tools.iter().any(|tool| tool.name() == name);
        let resource_tools: Vec<_> = ResourceTool::names().filter(|name| visible(name)).collect();
        let mut sections = Vec::new();
        if !resource_tools.is_empty() && !servers.is_empty() {
            let names: Vec<_> = servers.iter().map(|(name, _)| *name).collect();
            let tools = match resource_tools.as_slice() {
                [list, templates, read] => format!("{list}, {templates}, or {read}"),
                other => other.join(" or "),
            };
            sections.push(McpPromptSection {
                name: RESOURCE_SECTION.to_owned(),
                text: format!(
                    "## MCP resource servers\n\nUse {tools} with one of these names as the server argument: {}.",
                    serde_json::json!(names)
                ),
                replacement: None,
            });
        }
        for (name, server) in servers {
            let state = lock(&server.state);
            let loader_visible = state.catalog.on_demand.as_ref().filter(|on_demand| {
                let loader: &dyn Tool = on_demand.loader.as_ref();
                tools
                    .iter()
                    .any(|entry| std::ptr::addr_eq(entry.as_ref(), loader))
            });
            if resource_tools.is_empty()
                && loader_visible.is_none()
                && !state
                    .catalog
                    .tools
                    .iter()
                    .any(|tool| visible(tool.definition.name()))
            {
                continue;
            }
            if let Some(text) = state
                .generation
                .client
                .handshake()
                .as_ref()
                .and_then(|state| state.instructions.clone())
            {
                let name = format!("mcp:{name}");
                sections.push(McpPromptSection {
                    replacement: McpPromptSection::retirement(&name),
                    name,
                    text,
                });
            }
            if let Some(on_demand) = loader_visible
                && let Some(section) = on_demand
                    .loader
                    .catalog(state.catalog.tools.iter().map(|tool| tool.listed.as_ref()))
            {
                sections.push(section);
            }
        }
        sections
    }

    /// Direct call by raw name using the schema of a mounted catalog entry.
    pub async fn call_tool(
        &self,
        server_name: &str,
        raw_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        let server = self.server(server_name).await?;
        let (generation, tool) = {
            let state = lock(&server.state);
            let tool = state
                .catalog
                .tools
                .iter()
                .find(|entry| entry.listed.name == raw_name)
                .cloned();
            (state.generation.clone(), tool)
        };
        match tool {
            Some(tool) => {
                server
                    .call_with_catalog(&generation, &tool, &arguments)
                    .await
            }
            None => generation.client.call_tool(raw_name, arguments).await,
        }
    }

    /// The mounted server, or the typed unknown-server failure.
    async fn server(&self, server_name: &str) -> Result<Arc<McpServer>, McpError> {
        self.mounted
            .lock()
            .await
            .servers
            .get(server_name)
            .cloned()
            .ok_or_else(|| McpError::UnknownServer {
                name: server_name.to_string(),
            })
    }
}

/// Establish a wire generation and read its complete initial catalog.
async fn open(
    config: &ServerConfig,
    credentials: Arc<CredentialRedactor>,
    binding: &CredentialBinding,
) -> Result<(Generation, u64, Vec<ListedTool>), McpError> {
    let startup = async {
        let client = McpClient::connect_bound(config, credentials, binding).await?;
        let revision = client.tool_revision();
        match client.list_tools().await {
            Ok(tools) => Ok((Generation::new(client), revision, tools)),
            Err(error) => {
                let _ = client.close().await;
                Err(error)
            }
        }
    };
    match config.startup_timeout() {
        Some(budget) => {
            tokio::time::timeout(budget, startup)
                .await
                .map_err(|_| McpError::Timeout {
                    server: config.server_name().to_owned(),
                    operation: "startup".into(),
                    timeout_ms: budget.as_millis() as u64,
                })?
        }
        None => startup.await,
    }
}

/// One worker per mount. Connections are replaced serially, and withdrawing
/// the mount cancels both idle monitoring and scheduled attempts.
async fn supervise(
    server: Weak<McpServer>,
    stopped: CancelToken,
    config: ServerConfig,
    registry: ToolRegistry,
    scope: Option<ScopeId>,
    mut current: Arc<Generation>,
    mut binding: CredentialBinding,
) {
    let policy = config.reconnect();
    let max_delay = Duration::from_millis(policy.max_delay_ms);
    let initial_delay = Duration::from_millis(policy.initial_delay_ms);
    let name = config.server_name();
    let mut attempts = 0;
    let mut delay = initial_delay;
    let mut online = true;
    let redactor = current.client.credentials.clone();
    'mount: loop {
        let changed = tokio::select! {
            biased;
            () = stopped.cancelled() => return,
            next = redactor.binding_changed(&binding) => Some(next),
            () = current.client.lost.cancelled(), if online => None,
        };
        online = false;
        let rotation = changed.is_some();
        if let Some(changed) = changed {
            binding = changed;
            current.client.lost.cancel();
            current.replaced.send_replace(Some(Replacement::Failed));
            if let Some(server) = server.upgrade() {
                lock(&server.state).catalog.withdraw();
            }
            let _ = current.client.close().await;
        }
        if rotation || current.connected_at.elapsed() >= max_delay {
            attempts = 0;
            delay = initial_delay;
        }
        if !rotation && (!policy.enabled || current.client.authorization_lost()) {
            current.replaced.send_replace(Some(Replacement::Failed));
            if current.client.authorization_lost()
                && let Some(server) = server.upgrade()
            {
                lock(&server.state).catalog.withdraw();
            }
            let _ = current.client.close().await;
            if !binding.has_references() {
                return;
            }
            continue;
        }

        let mut next_retry = if rotation {
            Instant::now()
        } else {
            Instant::now() + delay
        };
        let mut first_attempt = true;
        let mut connected = None;
        while attempts < policy.max_attempts {
            tokio::select! {
                biased;
                () = stopped.cancelled() => return,
                _ = redactor.binding_changed(&binding) => continue 'mount,
                () = tokio::time::sleep_until(next_retry) => {}
            }
            if first_attempt && !rotation {
                let _ = current.client.close().await;
            }
            attempts += 1;
            delay = delay.saturating_mul(2).min(max_delay);
            let result = tokio::select! {
                () = stopped.cancelled() => return,
                result = open(&config, redactor.clone(), &binding) => result,
            };
            if redactor.updated_binding(&binding).is_some() {
                if let Ok((generation, _, _)) = result {
                    let _ = generation.client.close().await;
                }
                continue 'mount;
            }
            let result = match result {
                Ok((generation, revision, listed)) => {
                    let generation = Arc::new(generation);
                    let Some(server) = server.upgrade() else {
                        let _ = generation.client.close().await;
                        return;
                    };
                    let result = replace_generation(
                        &server,
                        &registry,
                        scope,
                        name,
                        generation.clone(),
                        revision,
                        listed,
                    );
                    if !matches!(result, Ok(true)) {
                        let _ = generation.client.close().await;
                    }
                    match result {
                        Ok(true) => Ok(generation),
                        Ok(false) => return,
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };
            if first_attempt && !rotation {
                current.replaced.send_replace(Some(match &result {
                    Ok(generation) => Replacement::Opened(Arc::downgrade(generation)),
                    Err(_) => Replacement::Failed,
                }));
            }
            first_attempt = false;
            match result {
                Ok(generation) => {
                    tracing::debug!(server = name, attempt = attempts, "MCP connection restored");
                    connected = Some(generation);
                    break;
                }
                Err(error) => {
                    tracing::warn!(
                        server = name,
                        attempt = attempts,
                        code = error.code(),
                        "MCP reconnect failed"
                    );
                    if !policy.enabled
                        || matches!(
                            error,
                            McpError::CredentialNotFound { .. }
                                | McpError::OAuth(McpOAuthError::AuthorizationRequired(_))
                        )
                    {
                        break;
                    }
                    next_retry = Instant::now() + delay;
                }
            }
        }
        match connected {
            Some(generation) => {
                current = generation;
                online = true;
            }
            None => {
                current.replaced.send_replace(Some(Replacement::Failed));
                let _ = current.client.close().await;
                if let Some(server) = server.upgrade() {
                    let mut state = lock(&server.state);
                    state.catalog.withdraw();
                }
                tracing::warn!(server = name, attempts, "MCP connection remains closed");
                if !binding.has_references() {
                    return;
                }
            }
        }
    }
}

fn replace_generation(
    server: &Arc<McpServer>,
    registry: &ToolRegistry,
    scope: Option<ScopeId>,
    name: &str,
    generation: Arc<Generation>,
    revision: u64,
    listed: Vec<ListedTool>,
) -> Result<bool, McpError> {
    let mut state = lock(&server.state);
    if server.stopped.is_cancelled() {
        return Ok(false);
    }
    let next = compile_tools(server, name, listed, &state.catalog)?;
    publish(registry, scope, name, &mut state.catalog, next)?;
    state.catalog.revision = revision;
    state.generation = generation;
    Ok(true)
}
/// Validate the complete catalog, retaining unchanged tool identities.
fn compile_tools(
    server: &Arc<McpServer>,
    server_name: &str,
    listed: Vec<ListedTool>,
    catalog: &ToolCatalog,
) -> Result<Vec<CatalogTool>, McpError> {
    let mut tools = Vec::with_capacity(listed.len());
    let mut names = HashSet::with_capacity(listed.len());
    let mut public_names = HashSet::with_capacity(listed.len());
    let previous: HashMap<_, _> = catalog
        .tools
        .iter()
        .map(|tool| (tool.listed.name.as_str(), tool))
        .collect();
    for entry in listed {
        if catalog.on_demand.is_some() && entry.name == LOADER_RAW_NAME {
            tracing::warn!(
                server = server_name,
                name = LOADER_RAW_NAME,
                "MCP server tool conflicts with its on-demand loader"
            );
            continue;
        }
        if !names.insert(entry.name.clone()) {
            return Err(McpError::Protocol {
                server: server_name.to_owned(),
                operation: "tools/list".to_string(),
                reason: format!(
                    "server listed tool {:?} more than once — invalid tool list",
                    entry.name
                ),
            });
        }
        let definition = match previous.get(entry.name.as_str()) {
            Some(existing) if existing.listed.as_ref() == &entry => existing.definition.clone(),
            _ => Arc::new(McpTool::new(server_name, &entry, Arc::downgrade(server))?),
        };
        if !public_names.insert(definition.name().to_owned()) {
            return Err(McpError::Protocol {
                server: server_name.to_owned(),
                operation: "tools/list".to_string(),
                reason: format!(
                    "tools of server {server_name:?} collide on the public name {:?}",
                    definition.name()
                ),
            });
        }
        tools.push(CatalogTool {
            listed: Arc::new(entry),
            definition,
        });
    }
    Ok(tools)
}

fn publish(
    registry: &ToolRegistry,
    scope: Option<ScopeId>,
    server: &str,
    catalog: &mut ToolCatalog,
    tools: Vec<CatalogTool>,
) -> Result<(), McpError> {
    let global = match &catalog.on_demand {
        Some(on_demand) => vec![on_demand.loader.clone() as Arc<dyn Tool>],
        None => tools
            .iter()
            .map(|tool| tool.definition.clone() as Arc<dyn Tool>)
            .collect(),
    };
    registry
        .replace_tools(scope, &mut catalog.registrations, global)
        .map_err(|error| registration_error(server, error))?;
    if let Some(on_demand) = &mut catalog.on_demand {
        let available: HashMap<_, _> = tools
            .iter()
            .map(|tool| (tool.listed.name.as_str(), &tool.definition))
            .collect();
        on_demand.agents.retain(|scope, agent| {
            agent.names.retain(|name| available.contains_key(name.as_str()));
            if agent.names.is_empty() {
                return false;
            }
            let selected = agent.names.iter()
                .filter_map(|name| available.get(name.as_str()))
                .map(|definition| (*definition).clone() as Arc<dyn Tool>)
                .collect();
            if let Err(error) = registry.replace_local_tools(*scope, &mut agent.registrations, selected) {
                tracing::warn!(server, ?scope, %error, "could not restore loaded MCP tools for agent");
                return false;
            }
            true
        });
    }
    catalog.tools = tools;
    Ok(())
}

fn registration_error(server: &str, error: dsh_tools::RegistryError) -> McpError {
    McpError::ToolRegistrationFailed {
        server: server.to_owned(),
        reason: error.to_string(),
    }
}
