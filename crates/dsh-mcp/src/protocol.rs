//! MCP wire types: the JSON-RPC 2.0 method vocabulary the client speaks.
//!
//! The bridge covers handshake, tools, resources, and health. MCP prompts
//! and server-to-client requests (sampling, roots, elicitation) are
//! not part of this port; the stdio transport answers them with JSON-RPC
//! `-32601`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// JSON-RPC version tag.
pub const JSONRPC_VERSION: &str = "2.0";

/// Latest MCP revision negotiated through the `initialize` lifecycle.
pub const PROTOCOL_VERSION: &str = "2025-11-25";
/// MCP revision with per-request metadata and no session handshake.
pub const STATELESS_PROTOCOL_VERSION: &str = "2026-07-28";

pub(crate) const PROTOCOL_VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
pub(crate) const SUBSCRIPTION_ID_META: &str = "io.modelcontextprotocol/subscriptionId";
pub(crate) const HEADER_MISMATCH_ERROR_CODE: i64 = -32020;
const CLIENT_INFO_META: &str = "io.modelcontextprotocol/clientInfo";
const CLIENT_CAPABILITIES_META: &str = "io.modelcontextprotocol/clientCapabilities";

/// Wire revision offered to the configured MCP server.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProtocolVersion {
    /// Connection-scoped initialization and negotiation.
    #[default]
    #[serde(rename = "2025-11-25")]
    Initialize,
    /// Stateless discovery and per-request metadata.
    #[serde(rename = "2026-07-28")]
    Stateless,
}

pub(crate) fn stateless_params(mut params: Value) -> Value {
    params["_meta"][PROTOCOL_VERSION_META] = Value::String(STATELESS_PROTOCOL_VERSION.into());
    params["_meta"][CLIENT_INFO_META] = serde_json::json!({
        "name": CLIENT_NAME,
        "version": CLIENT_VERSION,
    });
    params["_meta"][CLIENT_CAPABILITIES_META] = serde_json::json!({});
    params
}

pub(crate) const SUPPORTED_INITIALIZE_VERSIONS: &[&str] = &[
    PROTOCOL_VERSION,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

/// Client identity sent in `initialize` (`{ name: 'dsh-mcp-client', version:
/// '0.0.1' }` in TS).
pub const CLIENT_NAME: &str = "dsh-mcp-client";
/// Client version sent in `initialize`.
pub const CLIENT_VERSION: &str = "0.0.1";

/// `initialize` request params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    /// Protocol revision the client offers.
    pub protocol_version: String,
    /// Client capabilities (none beyond the defaults).
    pub capabilities: ClientCapabilities,
    /// Client identity.
    pub client_info: ClientInfo,
}

/// Client capabilities of `initialize`; the port advertises none, so a server
/// must not send requests of optional capability families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct ClientCapabilities {}

/// Client identity of `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClientInfo {
    /// Client name.
    pub name: String,
    /// Client version.
    pub version: String,
}

/// Server identity of the `initialize` result.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ServerInfo {
    /// Server name.
    pub name: String,
    /// Server version.
    pub version: String,
}

/// Server capabilities of the `initialize` result.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct ServerCapabilities {
    /// Present when the server offers tools.
    #[serde(default)]
    pub tools: Option<Value>,
    /// Present when the server offers resources or resource templates.
    #[serde(default)]
    pub resources: Option<Value>,
}

/// One resource operation against an already selected MCP connection.
#[derive(Debug, Clone, Copy)]
pub enum ResourceRequest<'a> {
    /// List one page of resources.
    List { cursor: Option<&'a str> },
    /// List one page of URI templates.
    Templates { cursor: Option<&'a str> },
    /// Read a resource URI interpreted by the selected MCP server.
    Read { uri: &'a str },
}

/// Result of `initialize`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    /// Protocol revision the server selected.
    pub protocol_version: String,
    /// Server capabilities.
    #[serde(default)]
    pub capabilities: ServerCapabilities,
    /// Server identity.
    pub server_info: ServerInfo,
    /// Usage instructions for the model, when the server publishes them.
    #[serde(default)]
    pub instructions: Option<String>,
}

/// Server identity and capabilities returned by stateless discovery.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiscoverResult {
    pub supported_versions: Vec<String>,
    pub capabilities: ServerCapabilities,
    pub instructions: Option<String>,
    #[serde(default, rename = "_meta")]
    pub metadata: DiscoverMetadata,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct DiscoverMetadata {
    #[serde(rename = "io.modelcontextprotocol/serverInfo")]
    pub server_info: Option<ServerInfo>,
}

/// One tool entry of `tools/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedTool {
    /// The server's own tool name (sent on the wire in `tools/call`).
    pub name: String,
    /// Model-facing description.
    #[serde(default)]
    pub description: Option<String>,
    /// JSON Schema of the arguments (an object schema per the MCP contract).
    pub input_schema: Value,
    /// Advertised JSON Schema for successful structured results.
    #[serde(
        default,
        deserialize_with = "advertised_schema",
        skip_serializing_if = "Option::is_none"
    )]
    pub output_schema: Option<Value>,
    /// Requirements the server places on the way this tool is called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ToolExecutionOptions>,
    /// Validated routing annotations used only by the Streamable HTTP client.
    #[serde(skip)]
    pub(crate) headers: Vec<crate::headers::ToolHeader>,
}

impl ListedTool {
    pub(crate) fn requires_task(&self) -> bool {
        self.execution
            .as_ref()
            .and_then(|options| options.task_support)
            == Some(TaskSupport::Required)
    }

    /// Keep the admitted tool contract and require a change in the actual HTTP request.
    pub(crate) fn can_retry_with(&self, updated: &Self, arguments: &Value) -> bool {
        self.headers != updated.headers
            && self.name == updated.name
            && self.description == updated.description
            && self.output_schema == updated.output_schema
            && self.execution == updated.execution
            && crate::headers::without_annotations(&self.input_schema, &self.headers)
                == crate::headers::without_annotations(&updated.input_schema, &updated.headers)
            && matches!(
                (
                    crate::headers::mirror_arguments(&self.headers, arguments),
                    crate::headers::mirror_arguments(&updated.headers, arguments),
                ),
                (Ok(previous), Ok(current)) if previous != current
            )
    }
}

/// Execution options advertised for one tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecutionOptions {
    /// Whether this tool accepts or requires invocation as an MCP task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_support: Option<TaskSupport>,
}

/// Task invocation policy advertised for one MCP tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskSupport {
    /// Only ordinary calls are accepted.
    Forbidden,
    /// Both ordinary and task-based calls are accepted.
    Optional,
    /// Only task-based calls are accepted.
    Required,
}

fn advertised_schema<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(value).map(Some)
}

/// Result of one `tools/list` page.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListToolsResult {
    /// Listed tools.
    pub tools: Vec<ListedTool>,
    /// Cursor of the next page, when the listing continues.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// Result of `tools/call`. Content blocks stay loose `Value`s: the bridge
/// validates the frame (array of typed objects) and projects them textually.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    /// Ordered MCP content blocks.
    pub content: Vec<Value>,
    /// Structured result conforming to the advertised output schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    /// The server reports the call as failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// Wire method names.
pub mod method {
    /// `server/discover` reads the stateless server's capabilities.
    pub const DISCOVER: &str = "server/discover";
    /// `initialize` handshake.
    pub const INITIALIZE: &str = "initialize";
    /// `notifications/initialized` (no response).
    pub const INITIALIZED: &str = "notifications/initialized";
    /// `tools/list`.
    pub const TOOLS_LIST: &str = "tools/list";
    /// `tools/call`.
    pub const TOOLS_CALL: &str = "tools/call";
    /// Notification that the server changed its tool catalog.
    pub const TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";
    /// `subscriptions/listen` streams server change notifications.
    pub const SUBSCRIPTIONS_LISTEN: &str = "subscriptions/listen";
    /// The server has accepted a change-notification filter.
    pub const SUBSCRIPTION_ACKNOWLEDGED: &str = "notifications/subscriptions/acknowledged";
    /// Cancel an outstanding stdio request or an active subscription.
    pub const CANCELLED: &str = "notifications/cancelled";
    /// `resources/list`.
    pub const RESOURCES_LIST: &str = "resources/list";
    /// `resources/templates/list`.
    pub const RESOURCE_TEMPLATES_LIST: &str = "resources/templates/list";
    /// `resources/read`.
    pub const RESOURCES_READ: &str = "resources/read";
    /// `ping` (health probe).
    pub const PING: &str = "ping";
}
