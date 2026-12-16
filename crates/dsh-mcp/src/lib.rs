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
//! The crate README tracks the remaining port and verification work.

mod client;
mod config;
mod credentials;
mod error;
mod headers;
mod loader;
mod manager;
mod oauth;
mod probe;
mod protocol;
mod resource;
mod tool;
mod transport;

pub use client::{Handshake, McpClient};
pub use config::McpOAuthConfig;
pub use config::{
    DEFAULT_CLOSE_TIMEOUT_MS, DEFAULT_MAX_INSTRUCTION_BYTES, DEFAULT_TOOL_CALL_TIMEOUT_MS,
    ReconnectConfig, SERVER_NAME_PATTERN, ServerConfig, StdioConfig, StreamableHttpConfig,
    ToolLoading,
};
pub use error::{AuthorizationReason, McpOAuthError};
pub use error::{
    MCP_CONNECTION_CLOSED, MCP_CREDENTIAL_NOT_FOUND, MCP_INSTRUCTIONS_TOO_LARGE,
    MCP_INVALID_CONFIG, MCP_INVALID_RESULT, MCP_REQUEST_FAILED, MCP_SERVER_UNAVAILABLE,
    MCP_TIMEOUT, MCP_TOOL_ERROR, MCP_TOOL_REGISTRATION_FAILED, MCP_UNKNOWN_SERVER,
    MCP_UNSUPPORTED_TASK_EXECUTION, McpError,
};
pub use manager::{McpManager, ServerStatus};
pub use oauth::authorize;
pub use probe::{ProbeCatalog, ProbeOptions, ProbeResult, ProbeStage, probe};
pub use protocol::{
    CallToolResult, ListedTool, PROTOCOL_VERSION, ProtocolVersion, ResourceRequest,
    STATELESS_PROTOCOL_VERSION, ServerCapabilities, ServerInfo, TaskSupport, ToolExecutionOptions,
};
pub use resource::McpPromptSection;
pub use tool::{McpTool, public_tool_name};
