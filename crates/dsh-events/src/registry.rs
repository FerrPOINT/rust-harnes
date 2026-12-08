//! Shared listener registry and the RAII unsubscription guard.

use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};

static NEXT_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

fn next_listener_id() -> u64 {
    NEXT_LISTENER_ID.fetch_add(1, Ordering::Relaxed)
}

/// One registered listener with its liveness flag.
pub(crate) struct Entry<L> {
    id: u64,
    removed: Arc<AtomicBool>,
    pub(crate) listener: L,
}

impl<L> Entry<L> {
    /// Whether the guard was dropped before this listener's turn.
    pub(crate) fn is_removed(&self) -> bool {
        self.removed.load(Ordering::Acquire)
    }
}

/// The listener table of one channel, shared between channel clones.
pub(crate) struct Registry<L> {
    entries: RwLock<Vec<Arc<Entry<L>>>>,
}

impl<L> Registry<L> {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: RwLock::new(Vec::new()),
        })
    }

    /// The listeners a dispatch will walk. The snapshot is detached from the
    /// table: registrations and removals during a dispatch do not change it,
    /// but a listener removed before its turn is still skipped through
    /// [`Entry::is_removed`].
    pub(crate) fn snapshot(&self) -> Vec<Arc<Entry<L>>> {
        self.entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn remove(&self, id: u64) {
        self.entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|entry| entry.id != id);
    }
}

impl<L: Send + Sync + 'static> Registry<L> {
    pub(crate) fn register(self: &Arc<Self>, listener: L) -> Registration {
        let removed = Arc::new(AtomicBool::new(false));
        let id = next_listener_id();
        let entry = Arc::new(Entry {
            id,
            removed: Arc::clone(&removed),
            listener,
        });
        self.entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(entry);
        let weak = Weak::clone(&Arc::downgrade(self));
        Registration {
            removed,
            unregister: Box::new(move || {
                if let Some(registry) = weak.upgrade() {
                    registry.remove(id);
                }
            }),
        }
    }
}

/// The parts of a registration the guard needs: the shared liveness flag and
/// a type-erased removal into the owning registry.
pub(crate) struct Registration {
    pub(crate) removed: Arc<AtomicBool>,
    pub(crate) unregister: Box<dyn FnOnce() + Send>,
}

/// RAII unsubscription guard, the port of a Cordis disposer (`ctx.effect()`).
///
/// Dropping unsubscribes the listener. A dispatch walks a snapshot taken at
/// its start, so the exact race semantics are:
///
/// - a listener dropped before its turn is not called, even when its channel
///   is already dispatching (in a waterfall chain it is skipped as if it had
///   delegated immediately);
/// - a listener already running completes; dropping never cancels a call in
///   progress;
/// - registrations during a dispatch apply from the next dispatch.
///
/// Dropping the guard after its channel is gone is a no-op.
#[must_use = "dropping the guard unsubscribes the listener"]
pub struct Subscription<D> {
    removed: Arc<AtomicBool>,
    unregister: Option<Box<dyn FnOnce() + Send>>,
    domain: PhantomData<fn() -> D>,
}

impl<D> Subscription<D> {
    pub(crate) fn new(registration: Registration) -> Self {
        Self {
            removed: registration.removed,
            unregister: Some(registration.unregister),
            domain: PhantomData,
        }
    }

    /// Whether the listener is still registered.
    pub fn is_active(&self) -> bool {
        !self.removed.load(Ordering::Acquire)
    }
}

impl<D> Drop for Subscription<D> {
    fn drop(&mut self) {
        self.removed.store(true, Ordering::Release);
        if let Some(unregister) = self.unregister.take() {
            unregister();
        }
    }
}

impl<D> fmt::Debug for Subscription<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscription")
            .field("active", &self.is_active())
            .finish()
    }
}
