//! Typed failures of the MCP client bridge.
//!
//! Port of `packages/mcp/mcp-client/src/diagnostic.ts`: local failures
//! (configuration, registration, lifecycle) map onto the `McpLocalError`
//! identity, request-path failures onto `McpToolError`; the `code` strings are
//! the TS wire vocabulary (`MCP_*`). Configuration errors are plain load-time
//! failures in TS; the port gives them the `MCP_INVALID_CONFIG` /
//! `MCP_UNKNOWN_SERVER` codes so callers can classify them without string
//! matching.

use dsh_protocol::events::ToolError as ToolErrorInfo;
use dsh_tools::ToolFailure;

/// The server declared an `isError` tool result (`MCP_TOOL_ERROR`).
pub const MCP_TOOL_ERROR: &str = "MCP_TOOL_ERROR";
/// The result violates the MCP result shape (`MCP_INVALID_RESULT`).
pub const MCP_INVALID_RESULT: &str = "MCP_INVALID_RESULT";
/// The server's tool can only be invoked as an MCP task.
pub const MCP_UNSUPPORTED_TASK_EXECUTION: &str = "MCP_UNSUPPORTED_TASK_EXECUTION";
/// The connection closed while a request was in flight (`MCP_CONNECTION_CLOSED`).
pub const MCP_CONNECTION_CLOSED: &str = "MCP_CONNECTION_CLOSED";
/// A request exceeded its deadline (`MCP_TIMEOUT`).
pub const MCP_TIMEOUT: &str = "MCP_TIMEOUT";
/// The server was not connected (`MCP_SERVER_UNAVAILABLE`).
pub const MCP_SERVER_UNAVAILABLE: &str = "MCP_SERVER_UNAVAILABLE";
/// Any other protocol or transport failure (`MCP_REQUEST_FAILED`).
pub const MCP_REQUEST_FAILED: &str = "MCP_REQUEST_FAILED";
/// A foreign registration occupies the server's namespace (`MCP_TOOL_REGISTRATION_FAILED`).
pub const MCP_TOOL_REGISTRATION_FAILED: &str = "MCP_TOOL_REGISTRATION_FAILED";
/// Server instructions exceed `maxInstructionBytes` (`MCP_INSTRUCTIONS_TOO_LARGE`).
pub const MCP_INSTRUCTIONS_TOO_LARGE: &str = "MCP_INSTRUCTIONS_TOO_LARGE";
/// The server configuration is invalid (Rust-side addition; TS throws a plain `Error`).
pub const MCP_INVALID_CONFIG: &str = "MCP_INVALID_CONFIG";
/// The manager knows no server under this name (Rust-side addition).
pub const MCP_UNKNOWN_SERVER: &str = "MCP_UNKNOWN_SERVER";
/// A template references an unset or empty credential.
pub const MCP_CREDENTIAL_NOT_FOUND: &str = "MCP_CREDENTIAL_NOT_FOUND";
/// A committed OAuth grant needs operator action.
pub const MCP_AUTHORIZATION_REQUIRED: &str = "MCP_AUTHORIZATION_REQUIRED";
/// A local or authorization-server operation failed.
pub const MCP_OAUTH_FAILED: &str = "MCP_OAUTH_FAILED";
/// The MCP profile has no credential store.
pub const MCP_CREDENTIALS_UNAVAILABLE: &str = "MCP_CREDENTIALS_UNAVAILABLE";

/// Why the current grant cannot authorize the MCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuthorizationReason {
    #[error("missing")]
    Missing,
    #[error("expired")]
    Expired,
    #[error("binding")]
    Binding,
    #[error("rejected")]
    Rejected,
    #[error("scope")]
    Scope,
}

/// OAuth failures contain only local messages and named reasons.
#[derive(Debug, thiserror::Error)]
pub enum McpOAuthError {
    #[error("MCP OAuth requires authorization: {0}")]
    AuthorizationRequired(AuthorizationReason),
    #[error("MCP OAuth request failed")]
    Failed,
    #[error("MCP OAuth authorization {0}")]
    Interactive(&'static str),
    #[error("MCP OAuth requires a profile credential store")]
    CredentialsUnavailable,
}

impl McpOAuthError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::AuthorizationRequired(_) => MCP_AUTHORIZATION_REQUIRED,
            Self::Failed | Self::Interactive(_) => MCP_OAUTH_FAILED,
            Self::CredentialsUnavailable => MCP_CREDENTIALS_UNAVAILABLE,
        }
    }
}

/// The `name` of local (non-request) failures, as TS `McpLocalError`.
pub const MCP_LOCAL_ERROR_NAME: &str = "McpLocalError";
/// The `name` of request-path failures, as TS `McpToolError`.
pub const MCP_TOOL_ERROR_NAME: &str = "McpToolError";

/// Every failure of the MCP client bridge.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    /// OAuth request or grant validation.
    #[error(transparent)]
    OAuth(#[from] McpOAuthError),
    /// `serverName` does not match `[A-Za-z0-9_-]{1,32}`.
    #[error("server name {name:?} must match [A-Za-z0-9_-]{{1,32}}")]
    InvalidServerName {
        /// The offending name.
        name: String,
    },
    /// A configuration field failed validation.
    #[error("invalid configuration of server {server:?}: {field}: {reason}")]
    InvalidConfig {
        /// Server name the configuration belongs to.
        server: String,
        /// The offending field.
        field: String,
        /// Why the value is rejected.
        reason: String,
    },
    /// A named transport credential has no usable value.
    #[error("MCP server {server:?}: credential {reference:?} is not configured for {field}")]
    CredentialNotFound {
        /// Server name.
        server: String,
        /// Field that referenced the credential.
        field: String,
        /// Operator-selected credential reference.
        reference: String,
    },
    /// Two live servers claim one `serverName`.
    #[error("server name {name:?} is already in use by another MCP server instance")]
    DuplicateServerName {
        /// The duplicated name.
        name: String,
    },
    /// The manager knows no server under this name.
    #[error("unknown MCP server {name:?}")]
    UnknownServer {
        /// The requested name.
        name: String,
    },
    /// The server could not be reached, or a call was attempted while
    /// disconnected.
    #[error("MCP server {server:?} is unavailable for {operation}: {reason}")]
    Unavailable {
        /// Server name.
        server: String,
        /// The operation that needed the server.
        operation: String,
        /// The underlying reason (spawn failure, refused connection).
        reason: String,
    },
    /// The connection closed while the request was in flight; its outcome is
    /// unknown.
    #[error("MCP connection to {server:?} closed during {operation}")]
    ConnectionClosed {
        /// Server name.
        server: String,
        /// The interrupted operation.
        operation: String,
    },
    /// A stateful server refused this request before admitting it to execution.
    #[error(
        "MCP server {server:?} refused {operation}: the session expired and this request did not run"
    )]
    SessionExpired {
        /// Server name.
        server: String,
        /// The refused operation.
        operation: String,
    },
    /// A correlated HTTP 400 rejected the tool call before execution.
    #[error(
        "MCP {operation} on server {server:?} failed: HTTP 400 HeaderMismatch (-32020): {message}"
    )]
    HeaderMismatch {
        /// Server name.
        server: String,
        /// The refused operation.
        operation: String,
        /// Diagnostic from the peer.
        message: String,
    },
    /// The request exceeded its deadline; its outcome is unknown.
    #[error("MCP {operation} on server {server:?} timed out after {timeout_ms} ms")]
    Timeout {
        /// Server name.
        server: String,
        /// The interrupted operation.
        operation: String,
        /// The elapsed budget.
        timeout_ms: u64,
    },
    /// The HTTP endpoint answered a non-2xx status.
    #[error("MCP {operation} on server {server:?} failed: HTTP {status}: {body}")]
    Http {
        /// Server name.
        server: String,
        /// The failed operation.
        operation: String,
        /// HTTP status code.
        status: u16,
        /// Response body excerpt.
        body: String,
    },
    /// The server answered with a JSON-RPC error.
    #[error("MCP {operation} on server {server:?} failed: JSON-RPC error {code}: {message}")]
    Rpc {
        /// Server name.
        server: String,
        /// The failed operation.
        operation: String,
        /// JSON-RPC error code.
        code: i64,
        /// JSON-RPC error message.
        message: String,
    },
    /// The peer violated the MCP/JSON-RPC framing or result shape.
    #[error("MCP {operation} on server {server:?} failed: {reason}")]
    Protocol {
        /// Server name.
        server: String,
        /// The failed operation.
        operation: String,
        /// What was malformed.
        reason: String,
    },
    /// Attributed server instructions exceed `max_instruction_bytes`.
    #[error("server {server:?} instructions exceed maxInstructionBytes ({max})")]
    InstructionsTooLarge {
        /// Server name.
        server: String,
        /// The configured cap.
        max: usize,
    },
    /// Tool registration failed after rollback; no tool of this server stays
    /// registered.
    #[error("MCP tool registration for server {server:?} failed, no tools registered: {reason}")]
    ToolRegistrationFailed {
        /// Server name.
        server: String,
        /// The registry failure.
        reason: String,
    },
    /// The server answered the tool call with an `isError` result.
    #[error("{message}")]
    ToolFailed {
        /// Server name.
        server: String,
        /// The upstream tool name.
        tool: String,
        /// Extracted result text.
        message: String,
    },
    /// The server's result violates the MCP result shape.
    #[error("tool {tool:?} on server {server:?} returned an invalid MCP result: {reason}")]
    InvalidResult {
        /// Server name.
        server: String,
        /// The upstream tool name.
        tool: String,
        /// What is wrong with the result.
        reason: String,
    },
    /// The tool requires task-based execution, which the harness does not offer.
    #[error("tool {tool:?} on server {server:?} requires task-based execution")]
    UnsupportedTaskExecution {
        /// Server name.
        server: String,
        /// The upstream tool name.
        tool: String,
    },
}

impl McpError {
    /// The TS error-class name (`McpLocalError` / `McpToolError`).
    pub fn error_name(&self) -> &'static str {
        match self {
            Self::InvalidServerName { .. }
            | Self::OAuth(_)
            | Self::InvalidConfig { .. }
            | Self::CredentialNotFound { .. }
            | Self::DuplicateServerName { .. }
            | Self::UnknownServer { .. }
            | Self::InstructionsTooLarge { .. }
            | Self::ToolRegistrationFailed { .. } => MCP_LOCAL_ERROR_NAME,
            Self::Unavailable { .. }
            | Self::SessionExpired { .. }
            | Self::HeaderMismatch { .. }
            | Self::ConnectionClosed { .. }
            | Self::Timeout { .. }
            | Self::Http { .. }
            | Self::Rpc { .. }
            | Self::Protocol { .. }
            | Self::ToolFailed { .. }
            | Self::InvalidResult { .. }
            | Self::UnsupportedTaskExecution { .. } => MCP_TOOL_ERROR_NAME,
        }
    }

    /// The TS wire code (`MCP_*`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidServerName { .. }
            | Self::InvalidConfig { .. }
            | Self::DuplicateServerName { .. } => MCP_INVALID_CONFIG,
            Self::UnknownServer { .. } => MCP_UNKNOWN_SERVER,
            Self::OAuth(error) => error.code(),
            Self::CredentialNotFound { .. } => MCP_CREDENTIAL_NOT_FOUND,
            Self::Unavailable { .. } | Self::SessionExpired { .. } => MCP_SERVER_UNAVAILABLE,
            Self::ConnectionClosed { .. } => MCP_CONNECTION_CLOSED,
            Self::Timeout { .. } => MCP_TIMEOUT,
            Self::Http { .. }
            | Self::Rpc { .. }
            | Self::HeaderMismatch { .. }
            | Self::Protocol { .. } => MCP_REQUEST_FAILED,
            Self::InstructionsTooLarge { .. } => MCP_INSTRUCTIONS_TOO_LARGE,
            Self::ToolRegistrationFailed { .. } => MCP_TOOL_REGISTRATION_FAILED,
            Self::ToolFailed { .. } => MCP_TOOL_ERROR,
            Self::InvalidResult { .. } => MCP_INVALID_RESULT,
            Self::UnsupportedTaskExecution { .. } => MCP_UNSUPPORTED_TASK_EXECUTION,
        }
    }

    /// Project the failure onto the pipeline's canonical `ToolFailure`: the
    /// structured `{name, code}` identity rides the durable `tool/result`
    /// event beside the model-facing message.
    pub fn to_tool_failure(&self) -> ToolFailure {
        ToolFailure::with_info(
            self.to_string(),
            ToolErrorInfo {
                name: self.error_name().to_string(),
                code: self.code().to_string(),
                reason: match self {
                    Self::OAuth(McpOAuthError::AuthorizationRequired(reason)) => {
                        Some(reason.to_string())
                    }
                    _ => None,
                },
            },
        )
    }
}
