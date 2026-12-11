//! The manager: lifecycle of the configured MCP server set.
//!
//! Port of the `McpClientHost` mount/validate/dispose surface
//! (`packages/mcp/mcp-client/src/host.ts`) reduced to one scope's registry:
//! `connect` validates, handshakes, and syncs the server's tools into the
//! `dsh-tools` registry under the `mcp__<serverName>__` namespace;
//! `disconnect` unregisters exactly that namespace and closes the transport;
//! `health` is a `ping` probe. The TS reconnect supervisor, probes without
//! mounting, and OAuth authorization are not ported (see the crate README).

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use dsh_tools::{Registration, ScopeId, Tool, ToolRegistry};
use serde_json::Value;

use crate::client::McpClient;
use crate::config::ServerConfig;
use crate::error::McpError;
use crate::protocol::{CallToolResult, ServerInfo};
use crate::tool::McpTool;

fn lock<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Mounted server: its client and the live registrations it owns.
struct McpServer {
    client: Arc<McpClient>,
    /// Public names in registration order.
    tool_names: Vec<String>,
    registrations: StdMutex<Vec<Registration>>,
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
    /// Public names of the registered tools, in registration order.
    pub tool_names: Vec<String>,
}

/// Owns the configured MCP servers and their tool registrations.
///
/// The manager borrows the registry; every registration it creates is scoped
/// to `scope` (`None` = the global layer) and removed on `disconnect`.
pub struct McpManager {
    registry: ToolRegistry,
    scope: Option<ScopeId>,
    servers: tokio::sync::Mutex<HashMap<String, Arc<McpServer>>>,
}

impl McpManager {
    /// A manager publishing into `registry` at `scope` (`None` = global).
    pub fn new(registry: ToolRegistry, scope: Option<ScopeId>) -> Self {
        Self {
            registry,
            scope,
            servers: tokio::sync::Mutex::new(HashMap::new()),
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
        let mut servers = self.servers.lock().await;
        let server_name = config.server_name().to_string();
        if servers.contains_key(&server_name) {
            return Err(McpError::DuplicateServerName { name: server_name });
        }
        let startup = config.startup_timeout();
        let mounted = match startup {
            Some(budget) => {
                match tokio::time::timeout(
                    budget,
                    connect_and_sync(&config, &self.registry, self.scope),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(McpError::Timeout {
                        server: server_name.clone(),
                        operation: "startup".to_string(),
                        timeout_ms: budget.as_millis() as u64,
                    }),
                }
            }
            None => connect_and_sync(&config, &self.registry, self.scope).await,
        };
        match mounted {
            Ok(server) => {
                let tool_names = server.tool_names.clone();
                servers.insert(server_name, Arc::new(server));
                Ok(tool_names)
            }
            Err(error) => Err(error),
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
        for config in &configs {
            config.validate()?;
            if !seen.insert(config.server_name().to_string()) {
                return Err(McpError::DuplicateServerName {
                    name: config.server_name().to_string(),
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
        let server = self.servers.lock().await.remove(server_name);
        let Some(server) = server else {
            return Err(McpError::UnknownServer {
                name: server_name.to_string(),
            });
        };
        // Dropping the registrations unregisters exactly this namespace.
        lock(&server.registrations).clear();
        server.client.close().await
    }

    /// Disconnect every mounted server.
    pub async fn disconnect_all(&self) {
        let names: Vec<String> = self.servers.lock().await.keys().cloned().collect();
        for name in names {
            if let Err(error) = self.disconnect(&name).await {
                tracing::warn!("mcp({name}): disconnect failed: {error}");
            }
        }
    }

    /// Names of the mounted servers.
    pub async fn server_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.servers.lock().await.keys().cloned().collect();
        names.sort();
        names
    }

    /// Status snapshot of one mounted server.
    pub async fn status(&self, server_name: &str) -> Result<ServerStatus, McpError> {
        let server = self.server(server_name).await?;
        let handshake = server.client.handshake().clone();
        Ok(ServerStatus {
            server_name: server_name.to_string(),
            server_info: handshake
                .as_ref()
                .map(|handshake| handshake.server_info.clone()),
            protocol_version: handshake.map(|handshake| handshake.protocol_version),
            tool_names: server.tool_names.clone(),
        })
    }

    /// Health probe: `ping` the mounted server with its call timeout.
    pub async fn health(&self, server_name: &str) -> Result<(), McpError> {
        self.server(server_name).await?.client.ping().await
    }

    /// Direct call of one upstream tool by its raw name; an unknown server is
    /// a typed error.
    pub async fn call_tool(
        &self,
        server_name: &str,
        raw_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        self.server(server_name)
            .await?
            .client
            .call_tool(raw_name, arguments)
            .await
    }

    /// The mounted server, or the typed unknown-server failure.
    async fn server(&self, server_name: &str) -> Result<Arc<McpServer>, McpError> {
        self.servers
            .lock()
            .await
            .get(server_name)
            .cloned()
            .ok_or_else(|| McpError::UnknownServer {
                name: server_name.to_string(),
            })
    }
}

/// Handshake, then fetch and register the tool generation. On any failure the
/// client is closed and every partial registration rolled back.
async fn connect_and_sync(
    config: &ServerConfig,
    registry: &ToolRegistry,
    scope: Option<ScopeId>,
) -> Result<McpServer, McpError> {
    let server_name = config.server_name().to_string();
    let client = Arc::new(McpClient::connect(config).await?);
    let sync = sync_tools(&client, registry, scope).await;
    match sync {
        Ok((tool_names, registrations)) => Ok(McpServer {
            client,
            tool_names,
            registrations: StdMutex::new(registrations),
        }),
        Err(error) => {
            if let Err(close) = client.close().await {
                tracing::warn!("mcp({server_name}): cleanup of a failed startup failed: {close}");
            }
            Err(error)
        }
    }
}

/// Fetch the server's tool list and register it under public names
/// (`syncTools`): build the full generation first, then swap; a registration
/// conflict rolls the generation back to zero tools.
async fn sync_tools(
    client: &Arc<McpClient>,
    registry: &ToolRegistry,
    scope: Option<ScopeId>,
) -> Result<(Vec<String>, Vec<Registration>), McpError> {
    let server_name = client.server_name().to_string();
    let listed = client.list_tools().await?;
    // Phase 1: build the generation without touching the registry.
    let mut tools = Vec::with_capacity(listed.len());
    let mut names = std::collections::HashSet::with_capacity(listed.len());
    for entry in &listed {
        if !names.insert(&entry.name) {
            return Err(McpError::Protocol {
                server: server_name.clone(),
                operation: "tools/list".to_string(),
                reason: format!(
                    "server listed tool {:?} more than once — invalid tool list",
                    entry.name
                ),
            });
        }
        let tool = McpTool::new(
            &server_name,
            &entry.name,
            entry.description.as_deref(),
            &entry.input_schema,
            Arc::clone(client),
        )?;
        if tools
            .iter()
            .any(|built: &McpTool| built.name() == tool.name())
        {
            return Err(McpError::Protocol {
                server: server_name.clone(),
                operation: "tools/list".to_string(),
                reason: format!(
                    "tools of server {server_name:?} collide on the public name {:?}",
                    tool.name()
                ),
            });
        }
        tools.push(tool);
    }
    // Phase 2: register; a conflict means a foreign registration squats on
    // this server's namespace — roll back so the model sees all or nothing.
    let mut tool_names = Vec::with_capacity(tools.len());
    let mut registrations = Vec::with_capacity(tools.len());
    for tool in tools {
        let public_name = tool.name().to_string();
        match registry.register(scope, Arc::new(tool)) {
            Ok(registration) => {
                tool_names.push(public_name);
                registrations.push(registration);
            }
            Err(error) => {
                drop(registrations);
                return Err(McpError::ToolRegistrationFailed {
                    server: server_name,
                    reason: error.to_string(),
                });
            }
        }
    }
    Ok((tool_names, registrations))
}
