//! `dsh-events` — typed event infrastructure of the DSH Rust core.
//!
//! Ports the Cordis dispatch modes used by the harness architecture
//! (`docs/architecture.md` "Events") into statically separated domains. The
//! domain is a type parameter of every channel, so listeners, guards and
//! dispatchers of different domains never mix:
//!
//! - [`session`] — durable session facts, broadcast after commit
//!   (observe-only).
//! - [`agent`] — live agent events: observation ([`Emitter`]), strictly
//!   ordered awaited notification ([`Serial`], the `agent/created` /
//!   `agent/turn-stopping` contract) and interception ([`Waterfall`],
//!   the `agent/pre-step` / `agent/request-error` contract).
//! - [`capability`] — policy and adapter seams (`fs/*`, `tools/*`,
//!   `telemetry/*`), the same three modes.
//!
//! Cordis→Rust mapping:
//!
//! | Cordis | Here |
//! |---|---|
//! | `ctx.emit` | [`Emitter::dispatch`] — awaited, errors aggregated |
//! | `ctx.serial` | [`Serial::dispatch`] — in order, first `Some` bails |
//! | `ctx.waterfall` | [`Waterfall::dispatch`] + explicit [`Next::call`] |
//! | `ctx.effect()` / disposer | RAII [`Subscription`]: `Drop` unsubscribes |
//!
//! ```
//! use std::convert::Infallible;
//!
//! use dsh_events::{Next, Waterfall};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let chain: dsh_events::capability::Waterfall<Vec<String>, String, Infallible> =
//!     Waterfall::new();
//! let _guard = chain.on_fn(
//!     |args: &mut Vec<String>, next: Next<'_, Vec<String>, String, Infallible>| {
//!         Box::pin(async move {
//!             args.push("policy".to_string());
//!             next.call(args).await
//!         })
//!     },
//! );
//! let mut args = vec!["call".to_string()];
//! let result = chain
//!     .dispatch(&mut args, |args: &mut Vec<String>| {
//!         Box::pin(async move { Ok(args.join("/")) })
//!     })
//!     .await;
//! assert_eq!(result.unwrap(), "call/policy");
//! # }
//! ```

pub mod domains;
mod emit;
mod registry;
mod serial;
pub mod session;
mod waterfall;

/// Live agent event channels (`agent/*`).
pub mod agent {
    /// Observe-mode agent events (`agent/status`, `agent/inbox/*`, ...).
    pub type Emitter<E, Err> = crate::Emitter<crate::domains::Agent, E, Err>;
    /// Strictly ordered awaited agent events (`agent/created`,
    /// `agent/turn-stopping`).
    pub type Serial<E, R, Err> = crate::Serial<crate::domains::Agent, E, R, Err>;
    /// Agent interception chains (`agent/pre-step`, `agent/request-error`).
    pub type Waterfall<A, R, Err> = crate::Waterfall<crate::domains::Agent, A, R, Err>;
    /// RAII unsubscription guard of an agent-domain listener.
    pub type Subscription = crate::Subscription<crate::domains::Agent>;
}

/// Capability seam event channels (`fs/*`, `tools/*`, `telemetry/*`).
pub mod capability {
    /// Observe-mode capability events (`fs/observed`, `tools/change`, ...).
    pub type Emitter<E, Err> = crate::Emitter<crate::domains::Capability, E, Err>;
    /// Strictly ordered awaited capability events.
    pub type Serial<E, R, Err> = crate::Serial<crate::domains::Capability, E, R, Err>;
    /// Capability policy chains (`fs/*-intent`, `tools/pre-execute`, ...).
    pub type Waterfall<A, R, Err> = crate::Waterfall<crate::domains::Capability, A, R, Err>;
    /// RAII unsubscription guard of a capability-domain listener.
    pub type Subscription = crate::Subscription<crate::domains::Capability>;
}

/// A boxed `Send` future borrowing its inputs, the return type of
/// closure-based listeners and waterfall terminals.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub use domains::{Agent, Capability, Session};
pub use emit::{EmitError, EmitListener, Emitter};
pub use registry::Subscription;
pub use serial::{Serial, SerialListener};
pub use session::SessionEventBus;
pub use waterfall::{Next, Waterfall, WaterfallListener};
