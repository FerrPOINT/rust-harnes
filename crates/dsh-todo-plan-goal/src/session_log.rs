//! Session-log boundary of the todo/plan/goal capabilities.
//!
//! The TS capabilities commit through `agent.session.append(...)` and read
//! state through the session-projection registry. The Rust port isolates
//! exactly that surface behind [`SessionLog`]: append one log-only event and
//! read the committed log back for the pure folds. The integration layer
//! binds this trait to the live session (e.g. `dsh-loop`'s `LoopSession`);
//! tests use an in-memory log.

use async_trait::async_trait;
use dsh_protocol::events::{SessionEvent, SessionEventKind};

/// Failure of the owning session log.
#[derive(Debug, thiserror::Error)]
pub enum SessionLogError {
    /// The durable append was rejected; nothing committed.
    #[error("{0}")]
    Append(String),
    /// The committed log could not be read back.
    #[error("{0}")]
    Read(String),
}

/// The durable session log a capability commits through and folds from
/// (TS `Session.append` + the projection registry's event drive).
#[async_trait]
pub trait SessionLog: Send + Sync {
    /// Append one log-only event; on success returns the committed event with
    /// its assigned `seq`/`time` (TS `Session.append`).
    async fn append(&self, kind: SessionEventKind) -> Result<SessionEvent, SessionLogError>;

    /// The committed events in sequence order, for the replay folds.
    async fn events(&self) -> Result<Vec<SessionEvent>, SessionLogError>;
}
