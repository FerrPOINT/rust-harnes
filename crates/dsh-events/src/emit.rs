//! Observe-mode dispatch, the port of Cordis `emit`.

use std::marker::PhantomData;
use std::sync::Arc;

use async_trait::async_trait;

use crate::BoxFuture;
use crate::registry::{Registry, Subscription};

/// A listener of an observe-mode event.
#[async_trait]
pub trait EmitListener<E, Err>: Send + Sync {
    /// Observe one dispatched event.
    async fn handle(&self, event: &E) -> Result<(), Err>;
}

/// One or more listeners failed while observing an event.
///
/// Every live listener still ran (failures do not stop observation); the
/// failures are collected in registration order.
#[derive(Debug, thiserror::Error)]
#[error("{} listener(s) failed while observing an event", .failures.len())]
pub struct EmitError<Err: std::error::Error> {
    failures: Vec<Err>,
}

impl<Err: std::error::Error> EmitError<Err> {
    /// The listener failures in registration order.
    pub fn failures(&self) -> &[Err] {
        &self.failures
    }

    /// Consume into the listener failures.
    pub fn into_failures(self) -> Vec<Err> {
        self.failures
    }
}

/// Observe-mode event channel (Cordis `emit`).
///
/// Listeners observe the event one after another in registration order and
/// are awaited. Unlike Cordis, where `emit` does not await returned promises,
/// dispatch awaits every listener so consumers (projections folding durable
/// events) settle before the producer continues; a failing listener never
/// stops the rest.
pub struct Emitter<D, E, Err> {
    registry: Arc<Registry<Arc<dyn EmitListener<E, Err> + Send + Sync>>>,
    domain: PhantomData<fn() -> D>,
}

impl<D, E: 'static, Err: 'static> Emitter<D, E, Err> {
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
        L: EmitListener<E, Err> + 'static,
    {
        Subscription::new(self.registry.register(Arc::new(listener)))
    }

    /// Register a closure as a listener.
    ///
    /// The closure returns `Box::pin(async move { ... })` so its future may
    /// borrow the event (async-closure `Send`-future bounds are not
    /// expressible on stable Rust).
    pub fn on_fn<F>(&self, listener: F) -> Subscription<D>
    where
        F: for<'a> Fn(&'a E) -> BoxFuture<'a, Result<(), Err>> + Send + Sync + 'static,
        E: Sync,
    {
        self.on(ClosureListener(listener))
    }

    /// Dispatch one event to every live listener in registration order.
    ///
    /// A listener whose guard was dropped before its turn is skipped, even
    /// when the dispatch is already in flight.
    pub async fn dispatch(&self, event: &E) -> Result<(), EmitError<Err>>
    where
        Err: std::error::Error,
    {
        let snapshot = self.registry.snapshot();
        let mut failures = Vec::new();
        for entry in &snapshot {
            if entry.is_removed() {
                tracing::trace!("listener removed before its turn; skipping");
                continue;
            }
            if let Err(error) = entry.listener.handle(event).await {
                failures.push(error);
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(EmitError { failures })
        }
    }
}

impl<D, E: 'static, Err: 'static> Default for Emitter<D, E, Err> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D, E, Err> Clone for Emitter<D, E, Err> {
    fn clone(&self) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            domain: PhantomData,
        }
    }
}

struct ClosureListener<F>(F);

#[async_trait]
impl<E, Err, F> EmitListener<E, Err> for ClosureListener<F>
where
    F: for<'a> Fn(&'a E) -> BoxFuture<'a, Result<(), Err>> + Send + Sync,
    E: Sync,
{
    async fn handle(&self, event: &E) -> Result<(), Err> {
        self.0(event).await
    }
}
