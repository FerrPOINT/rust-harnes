//! dsh-llm — LLM seam of the DeepSeek Harness Rust core: the provider
//! contract, the DeepSeek (Anthropic Messages) adapter, the provider-owned
//! retry policy, stream assembly, and the token meter.
//!
//! Ported from the TypeScript package group `packages/llm/*`
//! (`llm`, `llm-deepseek`, `llm-retry`, `token-meter`) per PLAN.md §4; the
//! crate README lists the ported surface and the deferred capabilities.
//! Failure vocabulary lives in [`error`]; the adapter contract in
//! [`provider`]; the DeepSeek adapter in [`deepseek`].

pub mod assembler;
pub mod assistant_stream;
pub mod attribution;
pub mod chat_completions;
pub mod deepseek;
pub mod error;
pub mod meter;
pub mod provider;
pub mod retry;

pub use assembler::{BlockAssembler, IncompleteBlockError};
pub use assistant_stream::{
    AssistantStreamAccumulator, AssistantStreamError, TimedStreamChunk, assemble_assistant_stream,
    expand_assistant_stream, last_assistant_stream_chunk, stream_usage,
};
pub use attribution::{AppIdentity, attribution_headers, launch_suffix};
pub use deepseek::{DeepSeekConfig, DeepSeekOptions, DeepSeekProvider};
pub use error::{
    LlmError, RETRY_CODE_CHOICES, codes, is_context_window_exceeded_error, is_quota_exceeded_error,
};
pub use meter::turn_usage::{TurnTokenUsage, TurnTokenUsageRoute, derive_turn_token_usage};
pub use provider::{ChunkStream, LlmProvider, LlmProviderInfo, LlmRequest, PreparedLlmCall};
pub use retry::{
    BackoffConfig, MAX_TIMER_DELAY_MS, ResolvedBackoff, ResolvedRetryPolicy, RetryDecision,
    RetryPolicyConfig, resolve_retry_policy,
};
