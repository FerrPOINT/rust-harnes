//! The MCP client: handshake, tool discovery, tool calls, health, closure.
//!
//! Port of the `Client` usage in `packages/mcp/mcp-client/src/connection.ts`
//! without the Cordis supervisor: one `McpClient` is one connection
//! generation. A dropped connection is reported by the next request as a
//! typed failure; reconnect is the manager's caller business (see the crate
//! README for the supervisor gap).

use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::ServerConfig;
use crate::error::McpError;
use crate::protocol::{
    CLIENT_NAME, CLIENT_VERSION, CallToolResult, ClientCapabilities, ClientInfo, InitializeParams,
    InitializeResult, ListToolsResult, ListedTool, PROTOCOL_VERSION, ServerCapabilities,
    ServerInfo, method,
};
use crate::transport::{McpTransport, TransportError, create_transport};

/// The state `initialize` negotiated with the server.
#[derive(Debug, Clone)]
pub struct Handshake {
    /// Protocol revision the server selected.
    pub protocol_version: String,
    /// Server capabilities.
    pub capabilities: ServerCapabilities,
    /// Server identity.
    pub server_info: ServerInfo,
    /// Attributed usage instructions (`### MCP server: <name>\n\n…`), when
    /// the server published any.
    pub instructions: Option<String>,
}

/// One connection generation to one MCP server.
///
/// Cloning is deliberately absent: the manager owns the client and hands out
/// `Arc` references. Requests are safe to issue concurrently.
pub struct McpClient {
    server_name: String,
    transport: Box<dyn McpTransport>,
    tool_call_timeout: Duration,
    next_id: AtomicU64,
    handshake: StdMutex<Option<Handshake>>,
}

impl McpClient {
    /// Start the transport, run the `initialize` handshake, and announce
    /// `notifications/initialized`.
    ///
    /// The handshake budget is `startup_timeout_ms`, falling back to
    /// `tool_call_timeout_ms` (the TS SDK's default request timeout plays the
    /// same role when no startup budget is configured). The manager applies
    /// the startup budget once more around connect plus the initial tool
    /// sync, as TS does.
    pub async fn connect(config: &ServerConfig) -> Result<Self, McpError> {
        let server_name = config.server_name().to_string();
        let transport = create_transport(config).map_err(|error| {
            map_transport_error(&server_name, "connect", error, config.tool_call_timeout())
        })?;
        let client = Self {
            server_name,
            transport,
            tool_call_timeout: config.tool_call_timeout(),
            next_id: AtomicU64::new(1),
            handshake: StdMutex::new(None),
        };
        let startup = config
            .startup_timeout()
            .unwrap_or_else(|| config.tool_call_timeout());
        let result = client
            .request(
                method::INITIALIZE,
                json!(InitializeParams {
                    protocol_version: PROTOCOL_VERSION.to_string(),
                    capabilities: ClientCapabilities {},
                    client_info: ClientInfo {
                        name: CLIENT_NAME.to_string(),
                        version: CLIENT_VERSION.to_string(),
                    },
                }),
                startup,
            )
            .await?;
        let result: InitializeResult =
            serde_json::from_value(result).map_err(|error| McpError::Protocol {
                server: client.server_name.clone(),
                operation: method::INITIALIZE.to_string(),
                reason: format!("malformed initialize result: {error}"),
            })?;
        client
            .transport
            .set_protocol_version(&result.protocol_version);
        let instructions = result
            .instructions
            .as_deref()
            .map(str::trim_end)
            .filter(|text| !text.is_empty())
            .map(|text| format!("### MCP server: {}\n\n{text}", client.server_name));
        if let Some(text) = &instructions
            && text.len() > config.max_instruction_bytes()
        {
            return Err(McpError::InstructionsTooLarge {
                server: client.server_name.clone(),
                max: config.max_instruction_bytes(),
            });
        }
        *client.handshake() = Some(Handshake {
            protocol_version: result.protocol_version,
            capabilities: result.capabilities,
            server_info: result.server_info,
            instructions,
        });
        client
            .transport
            .notify(method::INITIALIZED, json!({}))
            .await
            .map_err(|error| {
                map_transport_error(
                    &client.server_name,
                    method::INITIALIZED,
                    error,
                    client.tool_call_timeout,
                )
            })?;
        Ok(client)
    }

    /// The server's stable local namespace.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// The negotiated handshake, once connected.
    pub fn handshake(&self) -> std::sync::MutexGuard<'_, Option<Handshake>> {
        self.handshake
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Whether the server advertised the `tools` capability.
    pub fn supports_tools(&self) -> bool {
        self.handshake()
            .as_ref()
            .is_some_and(|handshake| handshake.capabilities.tools.is_some())
    }

    /// Aggregate `tools/list` across cursor pages. A server without the
    /// `tools` capability lists nothing (the TS SDK answers the same empty
    /// page).
    pub async fn list_tools(&self) -> Result<Vec<ListedTool>, McpError> {
        if !self.supports_tools() {
            return Ok(Vec::new());
        }
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let page = self
                .request(method::TOOLS_LIST, params, self.tool_call_timeout)
                .await?;
            let page: ListToolsResult =
                serde_json::from_value(page).map_err(|error| McpError::Protocol {
                    server: self.server_name.clone(),
                    operation: method::TOOLS_LIST.to_string(),
                    reason: format!("malformed tools/list result: {error}"),
                })?;
            tools.extend(page.tools);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(tools),
            }
        }
    }

    /// Invoke one upstream tool (`tools/call`) with the call timeout.
    pub async fn call_tool(
        &self,
        raw_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let result = self
            .transport
            .request(
                id,
                method::TOOLS_CALL,
                json!({ "name": raw_name, "arguments": arguments }),
                self.tool_call_timeout,
            )
            .await
            .map_err(|error| {
                map_transport_error(
                    &self.server_name,
                    &format!("tool {raw_name:?}"),
                    error,
                    self.tool_call_timeout,
                )
            })?;
        serde_json::from_value(result).map_err(|error| McpError::InvalidResult {
            server: self.server_name.clone(),
            tool: raw_name.to_string(),
            reason: format!("malformed tools/call result: {error}"),
        })
    }

    /// Health probe (`ping` with the call timeout).
    pub async fn ping(&self) -> Result<(), McpError> {
        self.request(method::PING, json!({}), self.tool_call_timeout)
            .await?;
        Ok(())
    }

    /// Close the connection; in-flight requests fail with
    /// [`McpError::ConnectionClosed`]. Idempotent.
    pub async fn close(&self) -> Result<(), McpError> {
        self.transport.close().await.map_err(|error| {
            map_transport_error(&self.server_name, "close", error, self.tool_call_timeout)
        })
    }

    /// Send one JSON-RPC request through the transport.
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.transport
            .request(id, method, params, timeout)
            .await
            .map_err(|error| map_transport_error(&self.server_name, method, error, timeout))
    }
}

/// Attach the server and operation names to a transport failure.
fn map_transport_error(
    server: &str,
    operation: &str,
    error: TransportError,
    timeout: Duration,
) -> McpError {
    let operation = operation.to_string();
    let server = || server.to_string();
    match error {
        TransportError::Io {
            operation: "spawn",
            source,
        } => McpError::Unavailable {
            server: server(),
            operation,
            reason: format!("failed to spawn the server process: {source}"),
        },
        TransportError::Io { .. } => McpError::ConnectionClosed {
            server: server(),
            operation,
        },
        TransportError::Http(error) if error.is_timeout() => McpError::Timeout {
            server: server(),
            operation,
            timeout_ms: timeout.as_millis() as u64,
        },
        TransportError::Http(error) if error.is_connect() => McpError::Unavailable {
            server: server(),
            operation,
            reason: error.to_string(),
        },
        TransportError::Http(error) => McpError::Protocol {
            server: server(),
            operation,
            reason: error.to_string(),
        },
        TransportError::HttpStatus { status, body } => McpError::Http {
            server: server(),
            operation,
            status,
            body,
        },
        TransportError::Rpc { code, message } => McpError::Rpc {
            server: server(),
            operation,
            code,
            message,
        },
        TransportError::Timeout { timeout } => McpError::Timeout {
            server: server(),
            operation,
            timeout_ms: timeout.as_millis() as u64,
        },
        TransportError::Closed => McpError::ConnectionClosed {
            server: server(),
            operation,
        },
        TransportError::Protocol(reason) => McpError::Protocol {
            server: server(),
            operation,
            reason,
        },
    }
}
