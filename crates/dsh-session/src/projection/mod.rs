//! Fold projections over the typed v4 session log.
//!
//! Ports three TS projection units as plain fold functions without the TS
//! `ProjectionDefinition` registry wrapper (this crate has no change-feed to
//! gate on reference identity):
//!
//! - [`inbox`]: `agent-loop`'s durable inbox (`stateVersion` 3);
//! - [`stats`]: `session-stats` whole-log counters (`stateVersion` 1);
//! - [`turn_outline`]: `session-turn-outline` chat-rail previews
//!   (`stateVersion` 2).

mod inbox;
mod stats;
mod turn_outline;

pub use inbox::{InboxClaim, InboxQueues, InboxState};
pub use stats::{OpenStep, SessionStatsState};
pub use turn_outline::{TurnOutlineEntry, TurnOutlineState};

use dsh_protocol::events::SessionEvent;

/// One projection: a pure fold of events into a persistent JSON state.
///
/// Implemented by the three unit structs of this module. The fold takes the
/// previous state by value and returns the next state; unchanged events
/// return the state unchanged.
pub trait Projection {
    /// Persistent fold state.
    type State;
    /// The unit's `stateVersion` from its TS definition.
    const STATE_VERSION: u32;
    /// The initial state before any event (TS `init`).
    fn init() -> Self::State;
    /// Fold one typed v4 event (TS `apply`).
    fn apply(state: Self::State, event: &SessionEvent) -> Result<Self::State, ProjectionError>;
}

/// Refusal of a projection fold: the persisted log contradicts the unit's
/// contract.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ProjectionError(pub String);

/// The inbox projection unit (TS `inboxProjectionDefinition`, `stateVersion` 3).
pub struct InboxProjection;

impl Projection for InboxProjection {
    type State = InboxState;
    const STATE_VERSION: u32 = inbox::STATE_VERSION;

    fn init() -> Self::State {
        inbox::init()
    }

    fn apply(state: Self::State, event: &SessionEvent) -> Result<Self::State, ProjectionError> {
        inbox::apply(state, event)
    }
}

/// The session-stats projection unit (TS `sessionStatsProjectionDefinition`,
/// `stateVersion` 1).
pub struct SessionStatsProjection;

impl Projection for SessionStatsProjection {
    type State = SessionStatsState;
    const STATE_VERSION: u32 = stats::STATE_VERSION;

    fn init() -> Self::State {
        stats::init()
    }

    fn apply(state: Self::State, event: &SessionEvent) -> Result<Self::State, ProjectionError> {
        stats::apply(state, event)
    }
}

/// The turn-outline projection unit (TS `turnOutlineProjectionDefinition`,
/// `stateVersion` 2).
pub struct TurnOutlineProjection;

impl Projection for TurnOutlineProjection {
    type State = TurnOutlineState;
    const STATE_VERSION: u32 = turn_outline::STATE_VERSION;

    fn init() -> Self::State {
        turn_outline::init()
    }

    fn apply(state: Self::State, event: &SessionEvent) -> Result<Self::State, ProjectionError> {
        turn_outline::apply(state, event)
    }
}
