//! The MCP client: handshake, tool discovery, tool calls, health, closure.
//!
//! Port of the `Client` usage in `packages/mcp/mcp-client/src/connection.ts`
//! without the Cordis supervisor: one `McpClient` is one connection
//! generation. The manager supervises reconnects for mounted clients.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use dsh_tools::CancelToken;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use crate::McpTool;
use crate::config::ServerConfig;
use crate::credentials::{CredentialBinding, CredentialRedactor};
use crate::error::McpError;
use crate::headers::{ToolHeader, mirror_arguments, tool_headers};
use crate::protocol::{
    CLIENT_NAME, CLIENT_VERSION, CallToolResult, ClientCapabilities, ClientInfo, DiscoverResult,
    InitializeParams, InitializeResult, ListToolsResult, ListedTool, PROTOCOL_VERSION,
    ProtocolVersion, ResourceRequest, STATELESS_PROTOCOL_VERSION, SUPPORTED_INITIALIZE_VERSIONS,
    ServerCapabilities, ServerInfo, method, stateless_params,
};
use crate::transport::{McpTransport, TransportClose, TransportError, create_transport};

/// The server information observed when establishing this connection.
#[derive(Debug, Clone)]
pub struct Handshake {
    /// Protocol revision the server selected.
    pub protocol_version: String,
    /// Server capabilities.
    pub capabilities: ServerCapabilities,
    /// Server identity.
    pub server_info: Option<ServerInfo>,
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
    protocol: ProtocolVersion,
    transport: Box<dyn McpTransport>,
    tool_call_timeout: Duration,
    next_id: Arc<AtomicU64>,
    tool_revision: Arc<AtomicU64>,
    pub(crate) lost: CancelToken,
    pub(crate) credentials: Arc<CredentialRedactor>,
    handshake: StdMutex<Option<Handshake>>,
}

impl McpClient {
    pub(crate) fn authorization_lost(&self) -> bool {
        self.transport.authorization_lost()
    }

    /// Start the transport and read the server capabilities at the configured revision.
    ///
    /// The handshake budget is `startup_timeout_ms`, falling back to
    /// `tool_call_timeout_ms` (the TS SDK's default request timeout plays the
    /// same role when no startup budget is configured). The manager applies
    /// the startup budget once more around connect plus the initial tool
    /// sync, as TS does.
    pub async fn connect(config: &ServerConfig) -> Result<Self, McpError> {
        let credentials: Arc<CredentialRedactor> = Arc::default();
        let binding = credentials.binding(config);
        Self::connect_bound(config, credentials, &binding).await
    }

    pub(crate) async fn connect_bound(
        config: &ServerConfig,
        credentials: Arc<CredentialRedactor>,
        binding: &CredentialBinding,
    ) -> Result<Self, McpError> {
        let client = Self::start_bound(config, credentials, binding)?;
        let startup = config
            .startup_timeout()
            .unwrap_or_else(|| config.tool_call_timeout());
        if let Err(error) = client.establish(config, startup).await {
            let _ = client.close().await;
            return Err(error);
        }
        if client.supports_tool_updates() {
            client
                .transport
                .start_tool_notifications(startup, client.next_id.clone());
        }
        Ok(client)
    }

    pub(crate) fn start_bound(
        config: &ServerConfig,
        credentials: Arc<CredentialRedactor>,
        binding: &CredentialBinding,
    ) -> Result<Self, McpError> {
        config.validate()?;
        let wire = credentials.bind(config, binding)?;
        let server_name = config.server_name().to_string();
        let tool_revision = Arc::new(AtomicU64::new(0));
        let lost = CancelToken::new();
        let transport = create_transport(
            &wire,
            tool_revision.clone(),
            lost.clone(),
            credentials.clone(),
            binding,
        )
        .map_err(|error| {
            map_transport_error(
                &server_name,
                "connect",
                error,
                config.tool_call_timeout(),
                &credentials,
            )
        })?;
        Ok(Self {
            server_name,
            protocol: config.protocol_version(),
            transport,
            tool_call_timeout: config.tool_call_timeout(),
            next_id: Arc::new(AtomicU64::new(1)),
            tool_revision,
            lost,
            credentials,
            handshake: StdMutex::new(None),
        })
    }

    pub(crate) async fn establish(
        &self,
        config: &ServerConfig,
        startup: Duration,
    ) -> Result<(), McpError> {
        let (operation, params) = match self.protocol {
            ProtocolVersion::Initialize => (
                method::INITIALIZE,
                json!(InitializeParams {
                    protocol_version: PROTOCOL_VERSION.to_string(),
                    capabilities: ClientCapabilities {},
                    client_info: ClientInfo {
                        name: CLIENT_NAME.to_string(),
                        version: CLIENT_VERSION.to_string(),
                    },
                }),
            ),
            ProtocolVersion::Stateless => (method::DISCOVER, json!({})),
        };
        let result = self
            .request(operation, params, startup, HeaderMap::new())
            .await?;
        let malformed =
            |error| self.protocol_error(operation, format!("malformed result: {error}"));
        let unsupported = || {
            self.protocol_error(
                operation,
                "server selected an unsupported MCP protocol version",
            )
        };
        let mut handshake = match self.protocol {
            ProtocolVersion::Initialize => {
                let result: InitializeResult = serde_json::from_value(result).map_err(malformed)?;
                if !SUPPORTED_INITIALIZE_VERSIONS.contains(&result.protocol_version.as_str()) {
                    return Err(unsupported());
                }
                Handshake {
                    protocol_version: result.protocol_version,
                    capabilities: result.capabilities,
                    server_info: Some(result.server_info),
                    instructions: result.instructions,
                }
            }
            ProtocolVersion::Stateless => {
                let result: DiscoverResult = serde_json::from_value(result).map_err(malformed)?;
                if !result
                    .supported_versions
                    .iter()
                    .any(|version| version == STATELESS_PROTOCOL_VERSION)
                {
                    return Err(unsupported());
                }
                Handshake {
                    protocol_version: STATELESS_PROTOCOL_VERSION.into(),
                    capabilities: result.capabilities,
                    server_info: result.metadata.server_info,
                    instructions: result.instructions,
                }
            }
        };
        let instructions = handshake
            .instructions
            .as_deref()
            .map(str::trim_end)
            .filter(|text| !text.is_empty())
            .map(|text| format!("### MCP server: {}\n\n{text}", self.server_name));
        if let Some(text) = &instructions
            && text.len() > config.max_instruction_bytes()
        {
            return Err(McpError::InstructionsTooLarge {
                server: self.server_name.clone(),
                max: config.max_instruction_bytes(),
            });
        }
        for entries in [
            &mut handshake.capabilities.tools,
            &mut handshake.capabilities.resources,
        ]
        .into_iter()
        .flatten()
        {
            self.credentials.redact_json(entries);
        }
        if let Some(info) = &mut handshake.server_info {
            info.name = self.credentials.redact(&info.name);
            info.version = self.credentials.redact(&info.version);
        }
        handshake.instructions = instructions.map(|text| self.credentials.redact(&text));
        if self.protocol == ProtocolVersion::Initialize {
            self.transport
                .set_protocol_version(&handshake.protocol_version);
            self.transport
                .notify(method::INITIALIZED, json!({}))
                .await
                .map_err(|error| {
                    map_transport_error(
                        &self.server_name,
                        method::INITIALIZED,
                        error,
                        startup,
                        &self.credentials,
                    )
                })?;
        }
        *self.handshake() = Some(handshake);
        Ok(())
    }

    fn protocol_error(&self, operation: &str, reason: impl AsRef<str>) -> McpError {
        McpError::Protocol {
            server: self.server_name.clone(),
            operation: self.credentials.redact(operation),
            reason: self.credentials.redact(reason.as_ref()),
        }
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

    fn supports_tool_updates(&self) -> bool {
        self.handshake()
            .as_ref()
            .and_then(|handshake| handshake.capabilities.tools.as_ref())
            .and_then(|tools| tools.get("listChanged"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub(crate) fn tool_revision(&self) -> u64 {
        if self.supports_tool_updates() {
            self.tool_revision.load(Ordering::Acquire)
        } else {
            0
        }
    }

    /// Run one resource request and preserve the returned JSON for programmatic callers.
    pub async fn resource(&self, request: ResourceRequest<'_>) -> Result<Value, McpError> {
        let (operation, items, params) = match request {
            ResourceRequest::List { cursor } => {
                (method::RESOURCES_LIST, "resources", resource_cursor(cursor))
            }
            ResourceRequest::Templates { cursor } => (
                method::RESOURCE_TEMPLATES_LIST,
                "resourceTemplates",
                resource_cursor(cursor),
            ),
            ResourceRequest::Read { uri } => {
                (method::RESOURCES_READ, "contents", json!({ "uri": uri }))
            }
        };
        if !matches!(request, ResourceRequest::Read { .. })
            && self
                .handshake()
                .as_ref()
                .is_none_or(|handshake| handshake.capabilities.resources.is_none())
        {
            return Ok(json!({ (items): [] }));
        }
        let mut result = self
            .request(operation, params, self.tool_call_timeout, HeaderMap::new())
            .await?;
        let string = |item: &Value, key: &str| item[key].is_string();
        let valid_items = result[items].as_array().is_some_and(|entries| {
            entries.iter().all(|item| match request {
                ResourceRequest::List { .. } => string(item, "name") && string(item, "uri"),
                ResourceRequest::Templates { .. } => {
                    string(item, "name") && string(item, "uriTemplate")
                }
                ResourceRequest::Read { .. } => {
                    string(item, "uri") && (string(item, "text") || string(item, "blob"))
                }
            })
        });
        if !valid_items
            || result
                .get("nextCursor")
                .is_some_and(|cursor| !cursor.is_string())
        {
            return Err(McpError::Protocol {
                server: self.server_name.clone(),
                operation: operation.to_owned(),
                reason: format!("malformed resource result ({items})"),
            });
        }
        self.credentials.redact_json(&mut result);
        Ok(result)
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
        let mut seen = HashSet::new();
        loop {
            let page = self
                .list_tools_page(cursor.as_deref(), self.tool_call_timeout)
                .await?;
            tools.extend(page.tools);
            let Some(next) = page.next_cursor else {
                return Ok(tools);
            };
            if !seen.insert(next.clone()) {
                return Err(McpError::Protocol {
                    server: self.server_name.clone(),
                    operation: method::TOOLS_LIST.to_owned(),
                    reason: "server repeated a tool-list cursor".to_owned(),
                });
            }
            cursor = Some(next);
        }
    }

    pub(crate) async fn list_tools_page(
        &self,
        cursor: Option<&str>,
        timeout: Duration,
    ) -> Result<ListToolsResult, McpError> {
        let result = self
            .request(
                method::TOOLS_LIST,
                resource_cursor(cursor),
                timeout,
                HeaderMap::new(),
            )
            .await?;
        let mut page: ListToolsResult =
            serde_json::from_value(result).map_err(|error| McpError::Protocol {
                server: self.server_name.clone(),
                operation: method::TOOLS_LIST.into(),
                reason: self
                    .credentials
                    .redact(&format!("malformed tools/list result: {error}")),
            })?;
        for tool in &mut page.tools {
            if self.credentials.contains(&tool.name)
                || self.credentials.redact_json(&mut tool.input_schema)
            {
                return Err(McpError::Protocol {
                    server: self.server_name.clone(),
                    operation: method::TOOLS_LIST.into(),
                    reason: "tool name or input schema contains a transport credential".into(),
                });
            }
            if let Some(description) = &mut tool.description {
                *description = self.credentials.redact(description);
            }
            if let Some(schema) = &mut tool.output_schema
                && self.credentials.redact_json(schema)
            {
                return Err(McpError::Protocol {
                    server: self.server_name.clone(),
                    operation: method::TOOLS_LIST.into(),
                    reason: "output schema contains a transport credential".into(),
                });
            }
        }
        if self.transport.mirrors_tool_headers() {
            page.tools.retain_mut(|tool| match tool_headers(&tool.input_schema) {
                Ok(headers) => {
                    tool.headers = headers;
                    true
                }
                Err(reason) => {
                    tracing::warn!(server = %self.server_name, tool = ?tool.name, %reason, "ignoring invalid MCP header annotations");
                    false
                }
            });
        }
        Ok(page)
    }

    /// Send a low-level tool request. Stateless HTTP reads the tool definition
    /// when the caller has no mounted definition to supply its routing headers.
    pub async fn call_tool(
        &self,
        raw_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        if !self.transport.mirrors_tool_headers() {
            return self.send_tool_call(raw_name, &arguments, &[], None).await;
        }
        let listed = self.find_http_tool(raw_name).await?;
        let result = self
            .send_tool_call(raw_name, &arguments, &listed.headers, None)
            .await;
        if !matches!(result, Err(McpError::HeaderMismatch { .. })) {
            return result;
        }
        let updated = self.find_http_tool(raw_name).await?;
        if listed.can_retry_with(&updated, &arguments) {
            return self
                .send_tool_call(raw_name, &arguments, &updated.headers, None)
                .await;
        }
        result
    }

    pub(crate) async fn call_tool_checked(
        &self,
        tool: &McpTool,
        arguments: &Value,
    ) -> Result<CallToolResult, McpError> {
        let output = tool.call_validator()?;
        self.send_tool_call(tool.raw_name(), arguments, &tool.headers, output)
            .await
    }

    async fn find_http_tool(&self, raw_name: &str) -> Result<ListedTool, McpError> {
        let listed = self
            .list_tools()
            .await?
            .into_iter()
            .find(|tool| tool.name == raw_name)
            .ok_or_else(|| {
                self.protocol_error(
                    &format!("tool {raw_name:?}"),
                    "the server has no validated definition for this tool",
                )
            })?;
        if listed.requires_task() {
            return Err(McpError::UnsupportedTaskExecution {
                server: self.server_name.clone(),
                tool: self.credentials.redact(raw_name),
            });
        }
        Ok(listed)
    }

    async fn send_tool_call(
        &self,
        raw_name: &str,
        arguments: &Value,
        bindings: &[ToolHeader],
        output: Option<&jsonschema::Validator>,
    ) -> Result<CallToolResult, McpError> {
        let headers = mirror_arguments(bindings, arguments)
            .map_err(|reason| self.protocol_error(&format!("tool {raw_name:?}"), reason))?;
        let result = self
            .request(
                method::TOOLS_CALL,
                json!({ "name": raw_name, "arguments": arguments }),
                self.tool_call_timeout,
                headers,
            )
            .await?;
        let mut result: CallToolResult =
            serde_json::from_value(result).map_err(|error| McpError::InvalidResult {
                server: self.server_name.clone(),
                tool: self.credentials.redact(raw_name),
                reason: self
                    .credentials
                    .redact(&format!("malformed tools/call result: {error}")),
            })?;
        if result.is_error != Some(true)
            && let Some(output) = output
        {
            let invalid = |reason: String| McpError::InvalidResult {
                server: self.server_name.clone(),
                tool: self.credentials.redact(raw_name),
                reason,
            };
            let value = result.structured_content.as_ref().ok_or_else(|| {
                invalid("the tool has an output schema but returned no structured content".into())
            })?;
            if !value.is_object() {
                return Err(invalid("structured content must be a JSON object".into()));
            }
            // Validate the wire value before projecting known credentials out.
            output.validate(value).map_err(|error| {
                invalid(format!(
                    "structured content does not match the output schema (keyword {:?})",
                    error.kind().keyword()
                ))
            })?;
        }
        for content in &mut result.content {
            self.credentials.redact_json(content);
        }
        if let Some(structured) = &mut result.structured_content {
            self.credentials.redact_json(structured);
        }
        Ok(result)
    }

    /// Health probe (`ping` with the call timeout).
    pub async fn ping(&self) -> Result<(), McpError> {
        self.request(
            method::PING,
            json!({}),
            self.tool_call_timeout,
            HeaderMap::new(),
        )
        .await?;
        Ok(())
    }

    /// Close the connection; in-flight requests fail with
    /// [`McpError::ConnectionClosed`]. Idempotent.
    pub async fn close(&self) -> Result<(), McpError> {
        self.close_transport(self.tool_call_timeout)
            .await
            .map(|report| {
                if let TransportClose::SessionCleanupFailed(error) = report {
                    tracing::debug!("mcp http: session DELETE failed: {error}");
                }
            })
    }

    pub(crate) async fn close_transport(
        &self,
        timeout: Duration,
    ) -> Result<TransportClose, McpError> {
        self.transport.close().await.map_err(|error| {
            map_transport_error(
                &self.server_name,
                "close",
                error,
                timeout,
                &self.credentials,
            )
        })
    }

    /// Send one JSON-RPC request through the transport.
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        headers: HeaderMap,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let operation = match (method, params["name"].as_str()) {
            (method::TOOLS_CALL, Some(name)) => Cow::Owned(format!("tool {name:?}")),
            _ => Cow::Borrowed(method),
        };
        let stateless = self.protocol == ProtocolVersion::Stateless;
        let params = if stateless {
            stateless_params(params)
        } else {
            params
        };
        let mut result = self
            .transport
            .request(id, method, params, timeout, headers)
            .await
            .map_err(|error| {
                map_transport_error(
                    &self.server_name,
                    &operation,
                    error,
                    timeout,
                    &self.credentials,
                )
            })?;
        if stateless {
            let result_type = result
                .as_object_mut()
                .and_then(|object| object.remove("resultType"));
            match result_type.as_ref().and_then(Value::as_str) {
                Some("complete") => {}
                Some("input_required") => {
                    return Err(self.protocol_error(
                        &operation,
                        "server requested additional input via an unsupported MCP capability",
                    ));
                }
                _ => {
                    return Err(
                        self.protocol_error(&operation, "invalid or missing MCP resultType")
                    );
                }
            }
        }
        Ok(result)
    }
}

fn resource_cursor(cursor: Option<&str>) -> Value {
    cursor.map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }))
}

/// Attach the server and operation names to a transport failure.
fn map_transport_error(
    server: &str,
    operation: &str,
    error: TransportError,
    timeout: Duration,
    credentials: &CredentialRedactor,
) -> McpError {
    let operation = credentials.redact(operation);
    let server = || server.to_string();
    match error {
        TransportError::Io {
            operation: "spawn",
            source,
        } => McpError::Unavailable {
            server: server(),
            operation,
            reason: credentials.redact(&format!("failed to spawn the server process: {source}")),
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
            reason: credentials.redact(&error.without_url().to_string()),
        },
        TransportError::Http(error) => McpError::Protocol {
            server: server(),
            operation,
            reason: credentials.redact(&error.without_url().to_string()),
        },
        TransportError::OAuth(error) => McpError::OAuth(error),
        TransportError::HttpStatus { status, body } => McpError::Http {
            server: server(),
            operation,
            status,
            body,
        },
        TransportError::SessionExpired => McpError::SessionExpired {
            server: server(),
            operation,
        },
        TransportError::Rpc { code, message } => McpError::Rpc {
            server: server(),
            operation,
            code,
            message: credentials.redact(&message),
        },
        TransportError::HeaderMismatch(message) => McpError::HeaderMismatch {
            server: server(),
            operation,
            message: credentials.redact(&message),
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
            reason: credentials.redact(&reason),
        },
    }
}
