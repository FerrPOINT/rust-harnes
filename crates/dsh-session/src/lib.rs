//! dsh-session — session persistence: the physical JSONL reader and format
//! migration chain (v0–v3 → v4), the filesystem JSONL and SQLite backends,
//! and the durable fold projections (inbox, session stats, turn outline).
//!
//! Ports the TS `packages/session/*` persistence group per PLAN.md §4 T1.1:
//!
//! - [`migration`]: `session-format`, `session-format-v0-to-v1` …
//!   `session-format-v3-to-v4`, and the strict part of
//!   `session-persistence-jsonl`'s scanner. Reads a log of any released
//!   version and returns its current typed form; writes always target the
//!   current format (v4).
//! - [`store`]: the backend-shared `SessionPersistence` contract — stores,
//!   per-session handles, snapshots, and shared validation.
//! - [`jsonl`]: `session-persistence-jsonl` (uncompressed layout only).
//! - [`sqlite`]: `session-persistence-sqlite` (simplified single-version
//!   schema; no segment/cold/derivations layers).
//! - [`projection`]: `dsh-agent-loop`'s inbox, `session-stats`, and
//!   `session-turn-outline` fold units.
//!
//! Error taxonomy is typed: [`SessionError`] for store/handle failures,
//! [`MigrationError`] for format-chain refusals, and
//! [`projection::ProjectionError`] for fold refusals.

mod catalog;
pub mod error;
mod import;
pub mod jsonl;
pub mod migration;
pub mod projection;
pub mod sqlite;
pub mod store;
mod subagents;

pub use catalog::{DEFAULT_SESSIONS_DIR, default_sessions_dir, profile_sessions_dir};
pub use error::{MigrationError, SessionError};
pub use import::{ImportReceipt, RecoveredTail, import_jsonl_catalog};
pub use jsonl::JsonlStore;
pub use migration::{CURRENT_FORMAT_VERSION, StoredLog, load_jsonl_log};
pub use sqlite::SqliteStore;
pub use store::{
    CreateOptions, FormatStatus, LocationKind, ParentSource, SessionAccess, SessionHandle,
    SessionLocation, SessionSnapshot, SessionStore,
};
pub use subagents::{
    BranchDiagnostic, SubagentBranch, list_subagent_descendants, valid_subagent_name,
};
