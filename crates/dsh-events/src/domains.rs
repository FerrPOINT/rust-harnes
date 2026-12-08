//! Domain markers separating the three event domains of the harness
//! architecture (`docs/architecture.md` "Events").
//!
//! The marker is a type parameter of every channel, so a listener registered
//! in one domain cannot be dispatched in another and guards do not cross
//! domains. Markers are never instantiated.

/// Durable session events: facts committed to the log and broadcast through
/// `session/event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Session {}

/// Live agent events (`agent/*`): observe or intercept work in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Agent {}

/// Capability seam events (`fs/*`, `tools/*`, `telemetry/*`): policy and
/// adapters attached to a seam without importing the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {}
