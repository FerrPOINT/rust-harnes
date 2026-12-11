//! MCP wire types: the JSON-RPC 2.0 method vocabulary the client speaks.
//!
//! Only the tool-bridge surface is modelled: `initialize` +
//! `notifications/initialized`, `tools/list`, `tools/call`, `ping`. Resources,
//! prompts, and server-to-client requests (sampling, roots, elicitation) are
//! not part of this port; the stdio transport answers them with JSON-RPC
//! `-32601`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// JSON-RPC version tag.
pub const JSONRPC_VERSION: &str = "2.0";

/// Protocol version the client offers in `initialize`
/// (`versionNegotiation: 'auto'` starts from the newest the SDK knows; the
/// port pins one revision and accepts the server's answer verbatim).
pub const PROTOCOL_VERSION: &str = "2025-06-18";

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
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ServerInfo {
    /// Server name.
    pub name: String,
    /// Server version.
    pub version: String,
}

/// Server capabilities of the `initialize` result; only the presence of the
/// `tools` capability gates `tools/list`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct ServerCapabilities {
    /// Present when the server offers tools.
    #[serde(default)]
    pub tools: Option<Value>,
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
    /// Advertised structured-output schema, when present. Kept verbatim for
    /// callers; the bridge does not validate results against it (see the
    /// crate README).
    #[serde(default)]
    pub output_schema: Option<Value>,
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
    /// `initialize` handshake.
    pub const INITIALIZE: &str = "initialize";
    /// `notifications/initialized` (no response).
    pub const INITIALIZED: &str = "notifications/initialized";
    /// `tools/list`.
    pub const TOOLS_LIST: &str = "tools/list";
    /// `tools/call`.
    pub const TOOLS_CALL: &str = "tools/call";
    /// `ping` (health probe).
    pub const PING: &str = "ping";
}
