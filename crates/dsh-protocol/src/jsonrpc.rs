//! JSON-RPC 2.0 envelopes and method types (`contracts/jsonrpc/`).
//!
//! The transport is newline-delimited JSON over stdio
//! (`JsonRpcLineTransport`). Only two error codes exist on the wire:
//! `-32601` (method without a registered handler) and `-32603` (handler
//! failure, message carries the thrown error text); malformed peer lines are
//! silently ignored — no `-32700`/`-32600` frame is emitted.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::const_str::const_string;
use crate::ids::{CommandId, MessageId, ReasoningEffortId, SessionId, SessionSeq, ToolCallId};
use crate::message::{ContentBlock, ImageMediaType};
use crate::session::SessionRecord;
use crate::user_questions::{QuestionItem, UserQuestionAnswer};

const_string!(/// JSON-RPC version tag (`"2.0"`).
JsonRpcVersion = "2.0");

/// JSON-RPC error code: method without a registered handler.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC error code: handler failure.
pub const INTERNAL_ERROR: i64 = -32603;

/// Wire method names.
pub mod method {
    /// `initialize` (client-to-server).
    pub const INITIALIZE: &str = "initialize";
    /// `shutdown` (client-to-server).
    pub const SHUTDOWN: &str = "shutdown";
    /// `session/prompt` (client-to-server).
    pub const SESSION_PROMPT: &str = "session/prompt";
    /// `session/query` (client-to-server).
    pub const SESSION_QUERY: &str = "session/query";
    /// `session/resume` (client-to-server).
    pub const SESSION_RESUME: &str = "session/resume";
    /// `session/wait` (client-to-server).
    pub const SESSION_WAIT: &str = "session/wait";
    /// `session/working-directory/get` (client-to-server).
    pub const SESSION_WORKING_DIRECTORY_GET: &str = "session/working-directory/get";
    /// `session/working-directory/set` (client-to-server).
    pub const SESSION_WORKING_DIRECTORY_SET: &str = "session/working-directory/set";
    /// `approval/request` (server-to-client).
    pub const APPROVAL_REQUEST: &str = "approval/request";
    /// `user-question/ask` (server-to-client, host).
    pub const USER_QUESTION_ASK: &str = "user-question/ask";
    /// `session.event` notification (server-to-client).
    pub const SESSION_EVENT: &str = "session.event";
    /// `session.status` notification (server-to-client).
    pub const SESSION_STATUS: &str = "session.status";
    /// `session.query.completed` notification (server-to-client).
    pub const SESSION_QUERY_COMPLETED: &str = "session.query.completed";
    /// `subagent.started` notification (server-to-client).
    pub const SUBAGENT_STARTED: &str = "subagent.started";
    /// `subagent.finished` notification (server-to-client).
    pub const SUBAGENT_FINISHED: &str = "subagent.finished";
    /// `user-question.cancelled` notification (server-to-client).
    pub const USER_QUESTION_CANCELLED: &str = "user-question.cancelled";
}

/// JSON-RPC request id; numbers and strings are both admitted.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    /// Numeric id.
    Number(i64),
    /// String id.
    String(String),
}

/// JSON-RPC 2.0 request envelope (has an `id`, expects a response).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    /// Protocol version (`2.0`).
    pub jsonrpc: JsonRpcVersion,
    /// Request id.
    pub id: JsonRpcId,
    /// Method name.
    pub method: String,
    /// Method params (absent for param-less methods like `shutdown`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 notification envelope (no `id`, no response).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    /// Protocol version (`2.0`).
    pub jsonrpc: JsonRpcVersion,
    /// Method name.
    pub method: String,
    /// Notification params.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    /// Error code (`-32601` or `-32603` on this transport).
    pub code: i64,
    /// Error message.
    pub message: String,
    /// Additional data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Successful JSON-RPC 2.0 response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcSuccess {
    /// Protocol version (`2.0`).
    pub jsonrpc: JsonRpcVersion,
    /// Id of the request being answered.
    pub id: JsonRpcId,
    /// Method result.
    pub result: Value,
}

/// Failed JSON-RPC 2.0 response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcFailure {
    /// Protocol version (`2.0`).
    pub jsonrpc: JsonRpcVersion,
    /// Id of the request being answered.
    pub id: JsonRpcId,
    /// Error object.
    pub error: JsonRpcError,
}

/// JSON-RPC 2.0 response: exactly one of `result` / `error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcResponse {
    /// Success.
    Success(JsonRpcSuccess),
    /// Failure.
    Failure(JsonRpcFailure),
}

/// Empty object result (`Record<string, never>`), used by `shutdown`,
/// `session/resume` and `session/wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyResult {}

/// Content block of `session/prompt` / `session/query` (`SdkPromptContentBlock`):
/// a durable [`ContentBlock`] or an inline base64 image awaiting admission.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PromptContentBlock {
    /// Inline base64 image awaiting admission.
    InlineImage(InlineImageBlock),
    /// Durable content block.
    Durable(ContentBlock),
}

/// Inline base64 image block of [`PromptContentBlock`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InlineImageBlock {
    /// Block type (`image`).
    #[serde(rename = "type")]
    pub content_type: InlineImageType,
    /// Base64-encoded image bytes.
    pub data: String,
    /// Image media type.
    pub mime_type: ImageMediaType,
    /// Original file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

const_string!(/// Block type of an inline image (`"image"`).
InlineImageType = "image");

/// Client capabilities of `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InitializeCapabilities {
    /// The client can answer `user-question/ask`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_questions: Option<bool>,
}

/// Params of `initialize`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InitializeParams {
    /// Working directory of the session.
    pub cwd: String,
    /// Enables `approval/request` callbacks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_requests: Option<bool>,
    /// Provider id.
    pub provider: String,
    /// Model id.
    pub model: String,
    /// Reasoning effort id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffortId>,
    /// Output token cap (positive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    /// Client capabilities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<InitializeCapabilities>,
}

/// Server identification of the `initialize` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerInfo {
    /// Server name (wire-stable: `deepseek-harness-sdk-runtime`).
    pub name: String,
    /// Server version.
    pub version: String,
}

/// Result of `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InitializeResult {
    /// Server identification.
    pub server_info: ServerInfo,
}

/// Params of `session/prompt`. An unknown `sessionId` lazily creates the
/// agent+session pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionPromptParams {
    /// Session id.
    pub session_id: SessionId,
    /// Prompt content.
    pub content_blocks: Vec<PromptContentBlock>,
    /// Time zone (UTC or IANA name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

/// Result of `session/prompt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionPromptResult {
    /// Id of the recorded user message.
    pub message_id: MessageId,
}

/// Params of `session/query` (ordinary-input and slash-command entry).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionQueryParams {
    /// Session id.
    pub session_id: SessionId,
    /// Query content.
    pub content_blocks: Vec<PromptContentBlock>,
    /// Time zone (UTC or IANA name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

/// Result of a finished slash command (`CommandResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum CommandResult {
    /// Command succeeded.
    #[serde(rename = "success")]
    Success {
        /// Result text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// Seq of the event the command produced.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_event_seq: Option<SessionSeq>,
    },
    /// Command failed.
    #[serde(rename = "error")]
    Error {
        /// Error text.
        text: String,
    },
}

/// Execution record of a command query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandExecution {
    /// Command id.
    pub command_id: CommandId,
    /// Command result.
    pub result: CommandResult,
}

/// Result of `session/query` (`SessionQueryResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum SessionQueryResult {
    /// The query was a prompt.
    #[serde(rename = "prompt")]
    Prompt {
        /// Id of the recorded user message.
        message_id: MessageId,
    },
    /// The query was a slash command.
    #[serde(rename = "command")]
    Command {
        /// Command execution record.
        execution: CommandExecution,
    },
}

/// Params of `session/resume`. Missing or already owned sessions are rejected
/// with `-32603`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionResumeParams {
    /// Session id.
    pub session_id: SessionId,
    /// Permission mode to resume with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

/// Params of `session/wait`. Waiting never creates a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionWaitParams {
    /// Session id.
    pub session_id: SessionId,
}

/// Params of `session/working-directory/get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkingDirectoryGetParams {
    /// Session id.
    pub session_id: SessionId,
}

/// Result of `session/working-directory/get` and `.../set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryResult {
    /// Current working directory.
    pub cwd: String,
}

/// Params of `session/working-directory/set`. A relative `path` resolves
/// against the session's current directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectorySetParams {
    /// Session id.
    #[serde(rename = "sessionId")]
    pub session_id: SessionId,
    /// New working directory.
    pub path: String,
}

/// Params of `approval/request` (server-to-client; sent only after the
/// client enables `approvalRequests` in `initialize`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalRequestParams {
    /// Session id.
    pub session_id: SessionId,
    /// Tool awaiting approval.
    pub tool_name: String,
    /// Tool call awaiting approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<ToolCallId>,
    /// Reason shown to the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Outcome of an `approval/request` (client answer vocabulary; note the
/// session-event outcome additionally admits `unavailable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApprovalRequestOutcome {
    /// Allowed this once.
    #[serde(rename = "allowed-once")]
    AllowedOnce,
    /// Rejected.
    #[serde(rename = "rejected")]
    Rejected,
    /// Cancelled.
    #[serde(rename = "cancelled")]
    Cancelled,
}

/// Result of `approval/request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequestResult {
    /// Decision.
    pub outcome: ApprovalRequestOutcome,
}

/// Params of the `session.event` notification: one session-log event,
/// streamed as it is recorded, for every session in the runtime.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionEventParams {
    /// Session id.
    pub session_id: SessionId,
    /// The recorded log line (event, header or plugin record).
    pub event: SessionRecord,
}

/// Whole-agent lifecycle status of the `session.status` notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionStatus {
    /// Idle.
    #[serde(rename = "idle")]
    Idle,
    /// Running.
    #[serde(rename = "running")]
    Running,
}

/// Params of the `session.status` notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionStatusParams {
    /// Session id.
    pub session_id: SessionId,
    /// Lifecycle state after the transition.
    pub status: SessionStatus,
}

/// Params of the `session.query.completed` notification (completion of a
/// command query, including model activity and automatic goal rounds it
/// started).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionQueryCompletedParams {
    /// Session id.
    pub session_id: SessionId,
    /// Command id.
    pub command_id: CommandId,
    /// Final response text.
    pub final_response: String,
    /// Finish reason of the query.
    pub finish_reason: String,
}

/// Params of the `subagent.started` notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentStartedParams {
    /// Parent session id.
    pub parent_session_id: SessionId,
    /// Child session id.
    pub child_session_id: SessionId,
}

/// Status of a finished subagent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SubagentStatus {
    /// Ok.
    #[serde(rename = "ok")]
    Ok,
    /// Error.
    #[serde(rename = "error")]
    Error,
}

/// Why a subagent run stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SubagentStopReason {
    /// Completed.
    #[serde(rename = "completed")]
    Completed,
    /// Aborted.
    #[serde(rename = "aborted")]
    Aborted,
    /// Errored.
    #[serde(rename = "error")]
    Error,
    /// Output token cap reached.
    #[serde(rename = "max-tokens")]
    MaxTokens,
    /// Refused.
    #[serde(rename = "refusal")]
    Refusal,
}

/// Params of the `subagent.finished` notification (in-process runs only;
/// remote runs are not reported).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentFinishedParams {
    /// Provider id.
    pub provider: String,
    /// Agent id.
    pub agent_id: String,
    /// Parent session id.
    pub parent_session_id: SessionId,
    /// Child session id.
    pub child_session_id: SessionId,
    /// Status.
    pub status: SubagentStatus,
    /// Why the run stopped.
    pub stop_reason: SubagentStopReason,
    /// Final assistant message content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_assistant_message: Option<Vec<ContentBlock>>,
}

/// Params of `user-question/ask` (runtime-to-host request for structured
/// user input).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserQuestionAskParams {
    /// Request id.
    pub request_id: String,
    /// Session id.
    pub session_id: SessionId,
    /// Questions to ask.
    pub questions: Vec<QuestionItem>,
}

/// Marker result of a dismissed `user-question/ask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserQuestionCancelledResult {
    /// Always `true`.
    pub cancelled: bool,
}

/// Result of `user-question/ask` (`SdkUserQuestionResult`): host answers or
/// explicit dismissal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserQuestionResult {
    /// The host answered.
    Answer(UserQuestionAnswer),
    /// The host dismissed the request.
    Cancelled(UserQuestionCancelledResult),
}

/// Params of the `user-question.cancelled` notification (runtime
/// cancellation of a pending host question; late answers are ignored).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserQuestionCancelledParams {
    /// Request id.
    pub request_id: String,
    /// Session id.
    pub session_id: SessionId,
}
