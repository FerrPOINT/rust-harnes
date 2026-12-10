//! dsh-snapshot-parity — recorded-session snapshot replay against the Rust core.
//!
//! A dev-only runner (never published) that drives the real `dsh-sdk-server`
//! binary over stdio JSON-RPC with the recorded-session corpus of
//! `deepseek-harness/snapshots/sdk` and compares the notification stream, the
//! run results, and the persisted session JSONL against the committed oracle
//! after the same normalization the TS harness applies
//! (`packages/test-support/session-snapshot/src/normalize.ts` and
//! `identity.ts`, ported in [`normalize`] and [`identity`]).
//!
//! The snapshot checkout is located via `DSH_SNAPSHOTS_ROOT` or the sibling
//! `deepseek-harness` checkout; a missing checkout skips the scenario tests
//! with an explicit message. See the crate README for the corpus status.

pub mod client;
pub mod compare;
pub mod corpus;
pub mod error;
pub mod identity;
pub mod normalize;
pub mod replay;
pub mod runner;

pub use error::ParityError;
