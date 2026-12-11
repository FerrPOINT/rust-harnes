//! dsh-compaction — context compaction strategies for the Rust harness core.
//!
//! Ported from the TypeScript packages `packages/compaction/compaction-basic`
//! and `packages/compaction/compaction-tool-result-pruner` (plus the pure
//! halves of `packages/compaction/compaction`) per PLAN.md T3.5; the crate
//! README lists the ported surface and the deferred integration.
//!
//! Every strategy is a pure function over `dsh-protocol` types: the caller
//! (the loop integration) supplies the current surface as [`SurfaceNode`]s and
//! lands the durable events. Nothing here performs IO, model calls, or session
//! mutation.
//!
//! - [`config`]: validated configuration and per-route budget scaling.
//! - [`measure`]: per-node heuristic token pricing (dsh-llm token meter).
//! - [`tool_pairing`]: tool-call/result cut balance — which cuts may border a
//!   replaced range.
//! - [`range`]: retention-tail range selection and region validation.
//! - [`prune`]: deterministic model-free tool-result pruning plan.
//! - [`summarize`]: summary framing, safe text projection, replayed
//!   summarizer input, and the shrink check.
//! - [`checkpoint`]: the `compact-checkpoint` message source.

#![forbid(unsafe_code)]

pub mod checkpoint;
pub mod config;
pub mod error;
pub mod measure;
pub mod prune;
pub mod range;
pub mod summarize;
pub mod surface;
pub mod tool_pairing;

pub use checkpoint::{
    COMPACT_CHECKPOINT_KIND, compact_checkpoint_source, is_compact_checkpoint_source,
};
pub use config::{
    BasicCompactionConfig, CompactionPolicyConfig, ModelCompactPolicyConfig, ResolvedCompactSpec,
    ResolvedConfig, ResolvedPolicyFields, ResolvedRetention, ResolvedTargetPolicy,
    needs_compaction, resolve_compact_spec, resolve_config, resolve_target_policy,
};
pub use error::CompactionError;
pub use measure::{NodePrice, price_nodes, total_tokens};
pub use prune::{
    PlannedPrune, PruneConfig, PrunePlan, ToolResultPruneConfig, code_point_length,
    measure_content, plan_session_prune, prune_content, resolve_prune_config,
};
pub use range::{CompactionRange, select_compactable_range, validate_region};
pub use summarize::{
    CHECKPOINT_PREAMBLE, COMPACTION_INSTRUCTION, SUMMARY_CLOSE_TAG, SUMMARY_OPEN_TAG,
    SummarizationInput, build_summarization_input, checkpoint_tokens, frame_summary,
    has_summary_text, summary_text, validate_shrink,
};
pub use surface::SurfaceNode;
pub use tool_pairing::{balanced_after, balanced_before, cut_balance};
