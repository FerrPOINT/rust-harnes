//! Strictly ordered awaited dispatch, the port of Cordis `serial`
//! (`agent/created`, `agent/turn-stopping`).

use std::marker::PhantomData;
use std::sync::Arc;

use async_trait::async_trait;

use crate::BoxFuture;
use crate::registry::{Registry, Subscription};

type ListenerBox<E, R, Err> = Arc<dyn SerialListener<E, R, Err> + Send + Sync>;

/// A listener of a serial event.
#[async_trait]
pub trait SerialListener<E, R, Err>: Send + Sync {
    /// Handle one event. `Ok(Some(_))` bails: the chain stops and the value
    /// becomes the dispatch result (Cordis `isBailed`). `Ok(None)` passes to
    /// the next listener.
    async fn handle(&self, event: &E) -> Result<Option<R>, Err>;
}

/// Awaited in-order event channel (Cordis `serial`).
///
/// Listeners run strictly one after another in registration order, each
/// awaited before the next starts — the `agent/created` / `agent/turn-stopping`
/// contract. A listener error aborts the chain: later listeners do not run
/// and the error propagates to the dispatcher.
pub struct Serial<D, E, R, Err> {
    registry: Arc<Registry<ListenerBox<E, R, Err>>>,
    domain: PhantomData<fn() -> D>,
}

impl<D, E: 'static, R: 'static, Err: 'static> Serial<D, E, R, Err> {
    /// An empty channel.
    pub fn new() -> Self {
        Self {
            registry: Registry::new(),
            domain: PhantomData,
        }
    }

    /// Register a listener; dropping the returned guard unsubscribes it.
    pub fn on<L>(&self, listener: L) -> Subscription<D>
    where
        L: SerialListener<E, R, Err> + 'static,
    {
        Subscription::new(self.registry.register(Arc::new(listener)))
    }

    /// Register a closure as a listener (see [`Emitter::on_fn`] for why the
    /// closure returns a boxed future).
    ///
    /// [`Emitter::on_fn`]: crate::Emitter::on_fn
    pub fn on_fn<F>(&self, listener: F) -> Subscription<D>
    where
        F: for<'a> Fn(&'a E) -> BoxFuture<'a, Result<Option<R>, Err>> + Send + Sync + 'static,
        E: Sync,
    {
        self.on(ClosureListener(listener))
    }

    /// Dispatch one event in registration order.
    ///
    /// Returns the first bail value, or `None` when every listener passed.
    /// A listener whose guard was dropped before its turn is skipped, even
    /// when the dispatch is already in flight.
    pub async fn dispatch(&self, event: &E) -> Result<Option<R>, Err> {
        let snapshot = self.registry.snapshot();
        for entry in &snapshot {
            if entry.is_removed() {
                tracing::trace!("listener removed before its turn; skipping");
                continue;
            }
            if let Some(value) = entry.listener.handle(event).await? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }
}

impl<D, E: 'static, R: 'static, Err: 'static> Default for Serial<D, E, R, Err> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D, E, R, Err> Clone for Serial<D, E, R, Err> {
    fn clone(&self) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            domain: PhantomData,
        }
    }
}

struct ClosureListener<F>(F);

#[async_trait]
impl<E, R, Err, F> SerialListener<E, R, Err> for ClosureListener<F>
where
    F: for<'a> Fn(&'a E) -> BoxFuture<'a, Result<Option<R>, Err>> + Send + Sync,
    E: Sync,
{
    async fn handle(&self, event: &E) -> Result<Option<R>, Err> {
        self.0(event).await
    }
}
