//! dsh-tools — scoped tool registry and guarded execution pipeline.
//!
//! Rust port of `@deepseek-ai/dsh-tools` (`packages/core/tools`): the scoped
//! [`ToolRegistry`] (contribution layers, inclusions, restrictions, guards,
//! policy hooks), the [`Tool`] definition contract, the frozen per-step
//! [`ToolStep`] declaration snapshot, and the [`ToolPipeline`] invocation
//! stages with the approval seam and cooperative cancellation.
//!
//! The crate owns only the registry and the pipeline; concrete tools
//! (filesystem, shell, …) live in their own crates, and batch/program
//! scheduling belongs to the agent-loop crate. See the crate README for the
//! full porting ledger, including what was deliberately not ported.

mod cancel;
mod error;
mod hooks;
mod pipeline;
mod registry;
mod result;
mod scope;
mod step;
mod tool;

pub use cancel::CancelToken;
pub use error::{
    ABORT_ERROR_NAME, APPROVAL_CANCELLED, APPROVAL_ERROR_NAME, APPROVAL_REJECTED,
    APPROVAL_UNAVAILABLE, INVALID_TOOL_COMPOSITION, RUN_CODE_NAME, RegistryError, TOOL_ABORTED,
    TOOL_ABORTED_BEFORE_DISPATCH, TOOL_CONTEXT_UNAVAILABLE, ToolFailure, UNKNOWN_TOOL,
};
pub use hooks::{
    BoxFuture, ExecuteNext, ExecuteWrapper, PostExecuteHook, PostExecuteNext, PostReplacement,
    PostToolAccept, PostToolDecision, PreExecuteHook, PreExecuteNext, PreToolDecision,
    ResultObserver, ToolGuard, ToolGuardDenial,
};
pub use pipeline::{
    ApprovalRequest, ApprovalService, ExecutionToken, PreparedToolCall, ScheduledToolResult,
    ToolExecution, ToolExecutionInput, ToolPipeline, ToolRunContext,
};
pub use registry::{Registration, ToolRegistry, ToolRestriction, ToolSource};
pub use result::{
    ToolExecutionFailure, ToolExecutionResult, ToolExecutionSuccess, error_content,
    failure_message_from_content,
};
pub use scope::{ScopeId, SourceId};
pub use step::{ImageInputUnavailable, ToolStep};
pub use tool::{Tool, project_tool_schema};
