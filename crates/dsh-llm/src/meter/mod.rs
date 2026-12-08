//! Replay-aware token accounting (`packages/llm/token-meter`): the fixed
//! density heuristic ([`estimate`]) and the exact per-turn usage fold
//! ([`turn_usage`]).
//!
//! The Cordis session projections and the `ctx.tokenMeter` service are not
//! part of this crate: the pure folds here are their shared core, operating on
//! `dsh-protocol` session events directly.

pub mod estimate;
pub mod turn_usage;

pub use turn_usage::{TurnTokenUsage, TurnTokenUsageRoute, derive_turn_token_usage};
