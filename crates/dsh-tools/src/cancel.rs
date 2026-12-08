//! Cancellation primitives for the tool execution pipeline.
//!
//! Port of the `AbortSignal` role in `packages/core/tools/src/pipeline.ts`:
//! every invocation carries a required caller-owned signal; the pipeline
//! checks it at stage boundaries, and tool bodies observe it cooperatively.
//! Unlike the JS runtime, dropping a Rust future already cancels it at the
//! next await point, so no signal fusing or listener disposal is needed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

/// Cooperative cancellation signal of one tool invocation.
///
/// Clones share the same underlying state; cancelling any clone cancels the
/// invocation. The token is a flat flag with a wakeup, not a tree: wrapper
/// signal replacement from the TS runtime is deliberately not ported (see
/// the crate README).
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    state: Arc<CancelState>,
}

#[derive(Debug, Default)]
struct CancelState {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelToken {
    /// A fresh, never-cancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancel the invocation; wakes every task waiting in [`Self::cancelled`].
    pub fn cancel(&self) {
        if !self.state.cancelled.swap(true, Ordering::SeqCst) {
            self.state.notify.notify_waiters();
        }
    }

    /// Whether the invocation was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::SeqCst)
    }

    /// Resolves once the token is cancelled; returns immediately when it
    /// already is.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.state.notify.notified();
            tokio::pin!(notified);
            // Register the waiter before re-checking the flag so a cancel
            // landing between the check and the await is not missed.
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}
