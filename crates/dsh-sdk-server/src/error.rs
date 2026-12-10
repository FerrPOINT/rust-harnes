//! The SDK server error type. Every failure becomes a `-32603` JSON-RPC
//! error response whose message is the `Display` text — the TS server throws
//! `Error`/`TypeError` values and the wire carries their `message`.

use dsh_llm::error::LlmError;
use dsh_loop::LoopError;
use dsh_session::SessionError;
use thiserror::Error;

/// One JSON-RPC handler failure.
#[derive(Debug, Error)]
pub enum SdkError {
    /// A method requiring `initialize` ran before it.
    #[error("SDK server is not initialized")]
    NotInitialized,
    /// The server is shutting down.
    #[error("SDK server is shutting down")]
    ShuttingDown,
    /// The method has no registered handler.
    #[error("unknown DeepSeek Harness SDK runtime method: {0}")]
    UnknownMethod(String),
    /// Parameter validation failure; the message carries the TS `TypeError`
    /// text verbatim.
    #[error("{0}")]
    Validation(String),
    /// An internal failure without a narrower category; the message carries
    /// the TS `Error` text verbatim (e.g. `SDK server teardown failed: ...`).
    #[error("{0}")]
    Internal(String),
    /// A recorded agent failure surfaced by `session/wait` (the flattened
    /// error chain, as the TS server rethrows the observed error).
    #[error("{0}")]
    AgentFailure(String),
    /// Provider call validation or streaming failure.
    #[error("llm: {0}")]
    Llm(#[from] LlmError),
    /// Agent loop failure.
    #[error("{0}")]
    Loop(#[from] LoopError),
    /// Session persistence failure.
    #[error("{0}")]
    Session(#[from] SessionError),
}

impl SdkError {
    /// A parameter validation failure with the exact TS text.
    pub fn validation(message: impl Into<String>) -> Self {
        Self::Validation(message.into())
    }
}
