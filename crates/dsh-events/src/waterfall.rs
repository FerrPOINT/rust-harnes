//! Around-middleware dispatch, the port of Cordis `waterfall`
//! (`agent/pre-step`, `agent/request-error`, `tools/*`, `fs/*`).

use std::marker::PhantomData;
use std::sync::Arc;

use async_trait::async_trait;

use crate::BoxFuture;
use crate::registry::{Entry, Registry, Subscription};

type ListenerBox<A, R, Err> = Arc<dyn WaterfallListener<A, R, Err> + Send + Sync>;
type Entries<A, R, Err> = [Arc<Entry<ListenerBox<A, R, Err>>>];

/// A listener of a waterfall chain.
///
/// Receives the shared arguments plus the rest of the chain as [`Next`].
/// Mutate `args` and call `next.call(args).await` to delegate; the delegated
/// result comes back as the call's return value and may be replaced on the
/// way out. Returning a result without calling `next` short-circuits the
/// remaining listeners and the built-in behavior — the single-decision veto.
#[async_trait]
pub trait WaterfallListener<A, R, Err>: Send + Sync {
    /// Handle one link of the chain.
    async fn handle(&self, args: &mut A, next: Next<'_, A, R, Err>) -> Result<R, Err>;
}

/// The remaining waterfall chain handed to a [`WaterfallListener`].
///
/// `Next` is consumed by [`Next::call`], so double delegation — a runtime
/// error in Cordis (`next() called multiple times`) — is a type error here.
pub struct Next<'a, A, R, Err> {
    remaining: &'a Entries<A, R, Err>,
    terminal: Box<dyn Terminal<A, R, Err> + Send + 'a>,
}

impl<A, R, Err> Next<'_, A, R, Err> {
    /// Delegate to the next live listener, finally to the built-in behavior.
    ///
    /// A listener whose guard was dropped after this dispatch began is
    /// skipped transparently, as if it had delegated immediately.
    pub async fn call(self, args: &mut A) -> Result<R, Err> {
        let Next {
            mut remaining,
            terminal,
        } = self;
        while let Some((first, rest)) = remaining.split_first() {
            remaining = rest;
            if first.is_removed() {
                tracing::trace!("listener removed before its turn; delegating");
                continue;
            }
            return first
                .listener
                .handle(
                    args,
                    Next {
                        remaining,
                        terminal,
                    },
                )
                .await;
        }
        terminal.run(args).await
    }
}

/// Around-middleware event channel (Cordis `waterfall`).
///
/// Dispatch composes the listeners around the terminal (the built-in
/// behavior) outermost-first in registration order. A listener error aborts
/// the chain and propagates to the dispatcher; cancellation is a typed error
/// of the domain, checked by the listener itself.
pub struct Waterfall<D, A, R, Err> {
    registry: Arc<Registry<ListenerBox<A, R, Err>>>,
    domain: PhantomData<fn() -> D>,
}

impl<D, A: 'static, R: 'static, Err: 'static> Waterfall<D, A, R, Err> {
    /// An empty channel.
    pub fn new() -> Self {
        Self {
            registry: Registry::new(),
            domain: PhantomData,
        }
    }

    /// Register a listener; dropping the returned guard unsubscribes it.
    /// Registration order is dispatch order (outermost first).
    pub fn on<L>(&self, listener: L) -> Subscription<D>
    where
        L: WaterfallListener<A, R, Err> + 'static,
    {
        Subscription::new(self.registry.register(Arc::new(listener)))
    }

    /// Register a closure as a listener (see [`Emitter::on_fn`] for why the
    /// closure returns a boxed future).
    ///
    /// [`Emitter::on_fn`]: crate::Emitter::on_fn
    pub fn on_fn<F>(&self, listener: F) -> Subscription<D>
    where
        F: for<'x> Fn(&'x mut A, Next<'x, A, R, Err>) -> BoxFuture<'x, Result<R, Err>>
            + Send
            + Sync
            + 'static,
        A: Send,
    {
        self.on(ClosureListener(listener))
    }

    /// Dispatch one chain around the terminal behavior.
    ///
    /// With no live listeners the terminal runs directly. Registrations and
    /// removals during a dispatch do not change its listener snapshot.
    pub async fn dispatch<F>(&self, args: &mut A, terminal: F) -> Result<R, Err>
    where
        F: for<'x> FnOnce(&'x mut A) -> BoxFuture<'x, Result<R, Err>> + Send,
        A: Send,
    {
        let snapshot = self.registry.snapshot();
        let next = Next {
            remaining: &snapshot,
            terminal: Box::new(ClosureTerminal(terminal)),
        };
        next.call(args).await
    }
}

impl<D, A: 'static, R: 'static, Err: 'static> Default for Waterfall<D, A, R, Err> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D, A, R, Err> Clone for Waterfall<D, A, R, Err> {
    fn clone(&self) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            domain: PhantomData,
        }
    }
}

struct ClosureListener<F>(F);

#[async_trait]
impl<A, R, Err, F> WaterfallListener<A, R, Err> for ClosureListener<F>
where
    F: for<'x> Fn(&'x mut A, Next<'x, A, R, Err>) -> BoxFuture<'x, Result<R, Err>> + Send + Sync,
    A: Send,
{
    async fn handle(&self, args: &mut A, next: Next<'_, A, R, Err>) -> Result<R, Err> {
        self.0(args, next).await
    }
}

/// The built-in behavior a waterfall chain wraps.
#[async_trait]
trait Terminal<A, R, Err>: Send {
    async fn run(self: Box<Self>, args: &mut A) -> Result<R, Err>;
}

struct ClosureTerminal<F>(F);

#[async_trait]
impl<A, R, Err, F> Terminal<A, R, Err> for ClosureTerminal<F>
where
    F: for<'x> FnOnce(&'x mut A) -> BoxFuture<'x, Result<R, Err>> + Send,
    A: Send,
{
    async fn run(self: Box<Self>, args: &mut A) -> Result<R, Err> {
        (self.0)(args).await
    }
}
