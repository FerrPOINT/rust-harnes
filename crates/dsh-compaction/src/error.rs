//! Failure vocabulary of the compaction strategies.
//!
//! TS reports configuration failures as plain `Error`s and distinguishes the
//! target-specific pressure misconfiguration (`TargetPressureConfigError`)
//! only by type. Here every failure is one typed [`CompactionError`]; the
//! `Config` variant carries the failing field path in its message, mirroring
//! the TS `BasicCompactionConfig: ...` / `ToolResultPruneConfig: ...`
//! diagnostics.

/// All failures of the pure compaction strategies.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompactionError {
    /// Invalid compaction or pruning configuration (fails loud at resolve).
    #[error("invalid compaction configuration: {0}")]
    Config(String),
    /// The surface's tool-call/result pairing is corrupt (a result without a
    /// matching open call, or a priced surface that is not the current one).
    #[error("tool-pairing balance: {0}")]
    ToolPairing(String),
    /// A requested compaction region is not a valid replacement target.
    #[error("compaction region: {0}")]
    Region(String),
    /// A pruning pass violated its own size invariants.
    #[error("tool-result prune: {0}")]
    Prune(String),
    /// A summary cannot become the checkpoint (image output, empty text, or
    /// not smaller than the shadowed content).
    #[error("compaction summary: {0}")]
    Summary(String),
}
