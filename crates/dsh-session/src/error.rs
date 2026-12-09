//! Typed errors of the session persistence crate.

use dsh_protocol::session::SessionRecordError;
use thiserror::Error;

/// Refusal of one format migration stage (`v0 → v1 → v2 → v3 → v4`).
///
/// The stage name is part of the message text (for example
/// `"v1-to-v2: assistant/message 5 does not cite its complete v1 chunk
/// attempt"`). Unlike the TS reference, which wraps every stage failure into
/// `SessionFormatUnsupportedMigrationError`, this port keeps the malformed /
/// unsupported classification of the throw site.
#[derive(Debug, Error)]
pub enum MigrationError {
    /// The source violates the released physical or logical contract.
    #[error("{0}")]
    Malformed(String),
    /// The source uses constructs the migration cannot safely transform
    /// (unknown required event types, retired syntax, unsupported ids).
    #[error("{0}")]
    Unsupported(String),
}

impl MigrationError {
    pub(crate) fn malformed(message: impl Into<String>) -> Self {
        Self::Malformed(message.into())
    }

    pub(crate) fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(message.into())
    }
}

/// Stable failures of the session stores and their handles.
#[derive(Debug, Error)]
pub enum SessionError {
    /// The requested session identity has no durable log in this backend.
    #[error("session \"{session_id}\" not found")]
    NotFound {
        /// Absent session id.
        session_id: String,
    },
    /// `create` targeted a session identity that already exists.
    #[error("session \"{session_id}\" already exists")]
    AlreadyExists {
        /// Occupied session id.
        session_id: String,
    },
    /// A write open found the session bound to another active write handle.
    #[error("session \"{session_id}\" is already owned by an active write handle")]
    AlreadyOwned {
        /// Owned session id.
        session_id: String,
    },
    /// A mutation was called on a read handle.
    #[error("session \"{session_id}\": {operation} is not available on a read handle")]
    ReadOnly {
        /// Observed session id.
        session_id: String,
        /// Refused operation (`append` or `flush`).
        operation: &'static str,
    },
    /// An operation was called after `close`.
    #[error("session \"{session_id}\": {operation} on a closed handle")]
    HandleClosed {
        /// Addressed session id.
        session_id: String,
        /// Refused operation name.
        operation: &'static str,
    },
    /// Durable contents failed validation after a successful backend read.
    #[error("corrupt session log: {0}")]
    Corruption(String),
    /// The stored log is intact but this build cannot interpret it (newer
    /// format version, or an event type unknown to this build).
    #[error("{0}")]
    FormatUnsupported(String),
    /// Caller supplied invalid input (a header row in an append batch, an
    /// inconsistent seed count, ...).
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// An append batch does not contiguously continue the stored log.
    #[error(
        "append seq mismatch for \"{session_id}\": expected {expected} at index {index}, got {got}"
    )]
    AppendSeqMismatch {
        /// Session the batch belongs to.
        session_id: String,
        /// Expected next seq.
        expected: u64,
        /// Index inside the batch.
        index: usize,
        /// Seq found at that index.
        got: u64,
    },
    /// A legacy log failed migration to the current format.
    #[error("session migration failed: {0}")]
    Migration(#[from] MigrationError),
    /// A record failed the typed v4 contract gate.
    #[error(transparent)]
    Record(#[from] SessionRecordError),
    /// Filesystem failure of the JSONL backend.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Database failure of the SQLite backend.
    #[error("sqlite error: {0}")]
    Sql(#[from] sqlx::Error),
}
