//! Typed error taxonomy of the agent loop driver.

use dsh_llm::error::LlmError;
use dsh_session::SessionError;

/// Failure of one loop operation.
///
/// `Llm` carries the provider-structured failure verbatim so `turn/end` can
/// record it under the `error` reason; every other variant flattens to its
/// message under the `UNKNOWN` code, mirroring the TS driver.
#[derive(Debug, thiserror::Error)]
pub enum LoopError {
    /// Durable session write/read failed.
    #[error("session: {0}")]
    Session(#[from] SessionError),
    /// Provider call failed with a structured LLM failure.
    #[error("llm: {0}")]
    Llm(#[from] LlmError),
    /// Compaction configuration, range, or summary validation failed.
    #[error("{0}")]
    Compaction(#[from] dsh_compaction::CompactionError),
    /// A durable fold projection refused the event.
    #[error("projection: {0}")]
    Projection(String),
    /// Tool registry, prompt admission, or agent composition failed.
    #[error("composition: {0}")]
    Composition(String),
    /// The agent could not acquire its idle maintenance phase.
    #[error("agent \"{0}\" already has active work")]
    MaintenanceBusy(dsh_protocol::ids::SessionId),
    /// Assistant stream accumulation or block assembly failed.
    #[error("assembly: {0}")]
    Assembly(String),
    /// The owning activity was aborted (`signal.throwIfAborted`).
    #[error("operation aborted")]
    Aborted,
}

impl LoopError {
    /// A composition failure with a free-form message.
    pub fn composition(message: impl Into<String>) -> Self {
        Self::Composition(message.into())
    }

    /// A projection failure with a free-form message.
    pub fn projection(message: impl Into<String>) -> Self {
        Self::Projection(message.into())
    }
}
