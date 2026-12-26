//! dsh-loop — the agent loop driver: a Rust port of the DeepSeek Harness
//! `packages/core/agent-loop` (plus `packages/core/agent`) session driver.
//!
//! The crate owns one full turn of work: queued inbox input, turn/step
//! boundaries, system-prompt admission, the runtime-context snapshot, request
//! header/context logging, assistant stream attempts with bounded retries,
//! context compaction, and the ordered tool-call batch with abort recovery.
//!
//! Central types: [`AgentLoop`] (factory), [`Agent`] (driver handle),
//! [`LoopSession`] (validated durable append with folds),
//! [`ReactLoopInbox`] (durable inbox commands), and the live
//! [`AgentChannels`] observation/interception seams.

pub mod attempt;
pub mod batch;
mod compaction;
pub mod driver;
pub mod error;
pub mod events;
mod image_offload;
pub mod inbox;
pub mod model;
pub mod prompt;
pub mod repair;
pub mod retry;
pub mod runtime_context;
pub mod session;
pub mod title;

pub use batch::{
    BatchLog, DEFAULT_MAX_PARALLEL_TOOL_CALLS, ToolBatchCall, ToolBatchInput, ToolBatchResult,
    ToolCallOutcome, execute_tool_batch,
};
pub use compaction::CompactionReceipt;
pub use driver::{Agent, AgentLoop, AgentLoopConfig, AgentOptions};
pub use error::LoopError;
pub use events::{AgentChannels, AgentStatus};
pub use inbox::{ReactLoopInbox, SPLICE_END};
pub use model::{AgentModel, ModelFold};
pub use prompt::{
    AssembleInput, PromptAssembly, RenderedSection, SystemPromptService, SystemUpdate,
    SystemUpdateIntent, system_updates,
};
pub use repair::ToolCallRecovery;
pub use retry::{RandomSource, RetryFold, install_llm_retry};
pub use session::{Clock, LoopSession, SessionState, SurfaceFold, system_clock};
pub use title::{FallbackTitleConfig, fallback_session_title, install_fallback_title};
