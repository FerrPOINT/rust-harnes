//! dsh-mcp — MCP client bridge for the Rust harness core.
//!
//! Rust port of `@deepseek-ai/dsh-mcp-client` (`packages/mcp/mcp-client`):
//! connects to external MCP servers over child-process stdio or Streamable
//! HTTP, runs the `initialize` handshake, discovers tools (`tools/list`), and
//! registers them in the [`dsh_tools::ToolRegistry`] under the
//! `mcp__<serverName>__<rawName>` namespace so the agent loop calls them as
//! ordinary tools (`tools/call` on the wire, canonical `tool/result` events
//! through the pipeline — model-visible ⟺ logged).
//!
//! Entry points: [`ServerConfig`] (validated configuration), [`McpClient`]
//! (one connection generation), [`McpTool`] (the tool adaptation),
//! [`McpManager`] (the server-set lifecycle: connect / health / disconnect).
//! Failures are typed as [`McpError`] with the TS `MCP_*` code vocabulary.
//!
//! Deliberately not ported: the Cordis plugin mechanics, OAuth, credential
//! templates, the reconnect supervisor, on-demand tool loading, resources,
//! and image admission — see the crate README for the full ledger.

mod client;
mod config;
mod error;
mod manager;
mod protocol;
mod tool;
mod transport;

pub use client::{Handshake, McpClient};
pub use config::{
    DEFAULT_CLOSE_TIMEOUT_MS, DEFAULT_MAX_INSTRUCTION_BYTES, DEFAULT_TOOL_CALL_TIMEOUT_MS,
    SERVER_NAME_PATTERN, ServerConfig, StdioConfig, StreamableHttpConfig,
};
pub use error::{
    MCP_CONNECTION_CLOSED, MCP_INSTRUCTIONS_TOO_LARGE, MCP_INVALID_CONFIG, MCP_INVALID_RESULT,
    MCP_REQUEST_FAILED, MCP_SERVER_UNAVAILABLE, MCP_TIMEOUT, MCP_TOOL_ERROR,
    MCP_TOOL_REGISTRATION_FAILED, MCP_UNKNOWN_SERVER, McpError,
};
pub use manager::{McpManager, ServerStatus};
pub use protocol::{CallToolResult, ListedTool, PROTOCOL_VERSION, ServerCapabilities, ServerInfo};
pub use tool::{McpTool, public_tool_name};
