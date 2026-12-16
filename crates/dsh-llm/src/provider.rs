//! The provider seam: the [`LlmProvider`] trait, [`PreparedLlmCall`],
//! [`LlmRequest`], and the [`ChunkStream`] stream carrier.
//!
//! Ported from the adapter contract of `packages/llm/llm`
//! (`docs/subsystems/llm-streaming.md#the-adapter-contract`). The Cordis
//! adapter registry (`LlmRuntime`) is not part of this crate: consumers hold a
//! provider instance per route and dispatch through this trait.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use dsh_protocol::ids::SessionId;
use dsh_protocol::llm::{LlmCallConfig, LlmCallConfigAdapterDefaults, StreamChunk, ToolSchema};
use dsh_protocol::message::Message;

use crate::deepseek::SessionLogSource;
use crate::error::LlmError;
use crate::retry::ResolvedRetryPolicy;

static NEXT_PROVIDER_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// Allocate an owner token for a provider instance that prepares model calls.
pub fn provider_instance_id() -> u64 {
    NEXT_PROVIDER_INSTANCE.fetch_add(1, Ordering::Relaxed)
}

/// Display metadata for one provider route (`LlmProviderInfo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmProviderInfo {
    /// Provider route key used by [`LlmCallConfig::provider`].
    pub id: String,
    /// Human-readable provider name for selectors and diagnostics.
    pub name: String,
}

/// A single model request minus its call config, which the prepared call owns
/// (the message/tool half of `GenerateOptions`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LlmRequest {
    /// Ordered conversation messages, exactly as the provider sees them; a
    /// loop-built request passes the derived history whose leading system-role
    /// message carries the system prompt.
    pub messages: Vec<Message>,
    /// System prompt text for one-shot callers; adapters map it to the
    /// provider's system slot ahead of `messages`. Loop-built requests leave it
    /// `None`.
    pub system: Option<String>,
    /// Tool schemas (adapters map them to the provider's tools field).
    pub tools: Option<Vec<ToolSchema>>,
    /// Session identity stamped by the loop for request routing; adapters may
    /// map it to model-hidden transport metadata.
    pub session_id: Option<SessionId>,
    /// Provider-neutral classification for an auxiliary model call. Ordinary
    /// conversation requests leave it unset.
    pub purpose: Option<String>,
}

/// One model call whose config was resolved and validated by its provider
/// (`PreparedLlmCall`).
///
/// The value is single-use: [`LlmProvider::stream`] consumes it. Its `owner`
/// token binds it to the exact provider instance that prepared it; streaming it
/// through another instance fails with `INVALID_PREPARED_CALL`.
#[derive(Debug)]
pub struct PreparedLlmCall {
    pub(crate) owner: u64,
    config: LlmCallConfig,
    retry_policy: ResolvedRetryPolicy,
    adapter_defaults: LlmCallConfigAdapterDefaults,
    context_window: Option<i64>,
    pub(crate) session_log: Option<Arc<dyn SessionLogSource>>,
}

impl PreparedLlmCall {
    /// Materialize one prepared call for its owning provider instance.
    ///
    /// `owner` is the provider-instance token the serving adapter compares in
    /// `stream`; out-of-crate providers (test doubles, alternative adapters)
    /// pass their own instance id.
    pub fn new(
        owner: u64,
        config: LlmCallConfig,
        retry_policy: ResolvedRetryPolicy,
        adapter_defaults: LlmCallConfigAdapterDefaults,
        context_window: Option<i64>,
    ) -> Self {
        Self {
            owner,
            config,
            retry_policy,
            adapter_defaults,
            context_window,
            session_log: None,
        }
    }

    /// Attach the live journal. Only an eligible DeepSeek route reads it.
    pub fn with_session_log(mut self, source: Arc<dyn SessionLogSource>) -> Self {
        self.session_log = Some(source);
        self
    }

    /// The effective config with any adapter-owned default materialized.
    pub fn config(&self) -> &LlmCallConfig {
        &self.config
    }

    /// Check the instance token before consuming this prepared call.
    pub fn belongs_to(&self, owner: u64) -> bool {
        self.owner == owner
    }

    /// The retry policy captured with the serving provider.
    pub fn retry_policy(&self) -> &ResolvedRetryPolicy {
        &self.retry_policy
    }

    /// Which config fields the provider filled with defaults.
    pub fn adapter_defaults(&self) -> &LlmCallConfigAdapterDefaults {
        &self.adapter_defaults
    }

    /// Provider-owned context capacity, when known.
    pub fn context_window(&self) -> Option<i64> {
        self.context_window
    }
}

/// The chunk stream of one model call: an async pull channel of
/// [`StreamChunk`] results.
///
/// Adapter contract (from `docs/subsystems/llm-streaming.md`):
///
/// - `usage` before `finish`, nothing after `finish`.
/// - Tool-call arguments stay raw JSON strings end-to-end.
/// - A failure arrives as one terminal `Err(LlmError)` item (the TS `stream()`
///   throw); normalizing it to a terminal `error`/`aborted` finish chunk is the
///   consumer's business. After an `Err` the stream is closed.
/// - One call is one provider attempt: adapters disable library retries.
///
/// Dropping the stream aborts the producer task (socket teardown). Cancelling
/// the call's token ends the stream with a terminal `ABORTED` error and
/// commits no partial state: assembled partial blocks stay with the consumer's
/// `BlockAssembler`, whose `interrupted_blocks()` is the only safe projection.
pub struct ChunkStream {
    rx: mpsc::Receiver<Result<StreamChunk, LlmError>>,
    producer: tokio::task::JoinHandle<()>,
}

impl ChunkStream {
    /// A stream over one producer task feeding one channel; dropping the
    /// stream aborts the producer.
    ///
    /// Public so out-of-crate providers (test doubles, alternative adapters)
    /// can serve the same carrier.
    pub fn new(
        rx: mpsc::Receiver<Result<StreamChunk, LlmError>>,
        producer: tokio::task::JoinHandle<()>,
    ) -> Self {
        Self { rx, producer }
    }

    /// The next stream item; `None` once the stream is closed.
    pub async fn next(&mut self) -> Option<Result<StreamChunk, LlmError>> {
        self.rx.recv().await
    }

    /// Collects the remaining stream into a vector; useful in tests and for
    /// non-streaming consumers.
    pub async fn collect(mut self) -> Vec<Result<StreamChunk, LlmError>> {
        let mut items = Vec::new();
        while let Some(item) = self.next().await {
            items.push(item);
        }
        items
    }
}

impl Drop for ChunkStream {
    fn drop(&mut self) {
        self.producer.abort();
    }
}

/// Provider-wire adapter for the harness message and stream vocabulary
/// (`LlmAdapter`).
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Display metadata of the route this instance serves.
    fn provider_info(&self) -> LlmProviderInfo;

    /// Whether this route explicitly declares image input for the exact model.
    fn supports_image_input(&self, _model: &str) -> bool {
        false
    }

    /// The provider-owned retry policy captured with this instance (already
    /// resolved; omission at configuration time selected the normal defaults).
    fn retry_policy(&self) -> &ResolvedRetryPolicy;

    /// Validates one call config against this provider's exact model
    /// capability and materializes adapter-owned defaults
    /// (`prepareCall`/`resolveCallConfig`). Unsupported explicit controls
    /// reject before any network I/O; no clamping is performed.
    async fn prepare_call(
        &self,
        config: &LlmCallConfig,
        cancel: CancellationToken,
    ) -> Result<PreparedLlmCall, LlmError>;

    /// Streams one prepared call as raw chunks. Implementations must honor
    /// `cancel`: a cancelled call ends the stream with a terminal `ABORTED`
    /// error and performs no further provider I/O.
    fn stream(
        &self,
        prepared: PreparedLlmCall,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> ChunkStream;
}
