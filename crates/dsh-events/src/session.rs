//! The durable-session event domain: facts already committed to the log.

use dsh_protocol::SessionEvent;

use crate::BoxFuture;
use crate::domains;
use crate::emit::{EmitError, EmitListener, Emitter};
use crate::registry::Subscription;

/// Broadcast of durable session facts (the `session/event` channel).
///
/// Session events are facts appended to the log and then broadcast, so this
/// domain is observe-only by design: a committed fact cannot be intercepted,
/// and the dispatch mode is part of an event's contract. Listeners observe in
/// registration order and are awaited, so projections settle before the
/// producer continues.
pub struct SessionEventBus<Err> {
    emitter: Emitter<domains::Session, SessionEvent, Err>,
}

impl<Err> Clone for SessionEventBus<Err> {
    fn clone(&self) -> Self {
        Self {
            emitter: self.emitter.clone(),
        }
    }
}

impl<Err: 'static> Default for SessionEventBus<Err> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Err: 'static> SessionEventBus<Err> {
    /// An empty bus.
    pub fn new() -> Self {
        Self {
            emitter: Emitter::new(),
        }
    }

    /// Register an observer; dropping the returned guard unsubscribes it.
    pub fn on<L>(&self, listener: L) -> Subscription<domains::Session>
    where
        L: EmitListener<SessionEvent, Err> + 'static,
    {
        self.emitter.on(listener)
    }

    /// Register an async closure as an observer.
    pub fn on_fn<F>(&self, listener: F) -> Subscription<domains::Session>
    where
        F: for<'a> Fn(&'a SessionEvent) -> BoxFuture<'a, Result<(), Err>> + Send + Sync + 'static,
    {
        self.emitter.on_fn(listener)
    }

    /// Broadcast one committed event to every live observer in registration
    /// order.
    pub async fn broadcast(&self, event: &SessionEvent) -> Result<(), EmitError<Err>>
    where
        Err: std::error::Error,
    {
        self.emitter.dispatch(event).await
    }
}
