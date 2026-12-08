//! DeepSeek provider: Anthropic Messages over SSE against the DeepSeek API
//! (`packages/llm/llm-deepseek`).
//!
//! The port covers the direct-fetch adapter path: request serialization,
//! SSE translation, native thinking replay, error classification, and the
//! provider-owned retry policy. The Cordis plugin surface, model listing
//! discovery, OAuth account auth, request extensions, and the image/Files-API
//! pipeline are not part of this crate (see the crate README).

mod config;
mod engine;
mod replay;
mod serialize;
mod sse;
mod translate;
mod transport;
mod wire;

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use dsh_protocol::ids::ReasoningEffortId;
use dsh_protocol::llm::{LlmCallConfig, LlmCallConfigAdapterDefaults, StreamChunk};

use crate::attribution::AppIdentity;
use crate::error::{LlmError, codes};
use crate::provider::{ChunkStream, LlmProvider, LlmProviderInfo, LlmRequest, PreparedLlmCall};
use crate::retry::ResolvedRetryPolicy;

pub use config::{
    API_KEY_ENV, BASE_URL_ENV, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_TOKENS,
    DEFAULT_STREAM_IDLE_TIMEOUT_MS, MESSAGES_TOOL_CHANGES_BETA, PUBLIC_BASE_URL,
};
pub use config::{
    CatalogModel, DeepSeekConfig, DeepSeekOptions, ModelModality, ReasoningEffort, RequestDefaults,
    SystemPromptUpdate, ThinkingPolicy, default_models, messages_api_root,
};
pub use transport::{provider_error, provider_error_detail, provider_request_id, retry_after_ms};
pub use wire::{
    WireBlock, WireEffort, WireImageSource, WireMessage, WireOutputConfig, WireRequest, WireRole,
    WireThinking, WireThinkingType, WireTool, WireToolReference, WireToolReferenceKind,
};

// Protocol internals are public so integration tests exercise them without a
// network; they are not the crate's primary API.
#[doc(hidden)]
pub use engine::{ByteSource, ChannelBytes, run_stream};
#[doc(hidden)]
pub use replay::{ReplayBlock, ReplayBlockKind, read_replay, replay_state};
#[doc(hidden)]
pub use serialize::serialize;
#[doc(hidden)]
pub use sse::{SseFrame, SseParser, decode_frame};
#[doc(hidden)]
pub use translate::StreamTranslator;

/// The default provider route key (`PROVIDER` of the official API-key plugin).
pub const DEFAULT_PROVIDER_ID: &str = "deepseek-official";

/// The Messages API version header value.
const ANTHROPIC_VERSION: &str = "2023-06-01";

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// Direct Messages transport with one cancellable lifecycle per model request
/// (`DeepSeekAdapter`).
pub struct DeepSeekProvider {
    /// Token binding prepared calls to this exact instance.
    instance_id: u64,
    /// Provider route key matched against `LlmCallConfig::provider`.
    provider_id: String,
    /// Provider label for selectors and diagnostics.
    provider_name: String,
    /// Validated connection facts, captured at construction.
    options: DeepSeekOptions,
    /// Public product identity sent as `User-Agent`.
    identity: AppIdentity,
    /// HTTP client (redirects rejected, as `redirect: 'error'`).
    client: reqwest::Client,
}

impl DeepSeekProvider {
    /// A provider with validated options and the harness attribution identity.
    pub fn new(config: DeepSeekConfig) -> Result<Self, LlmError> {
        Self::with_identity(config, AppIdentity::harness())
    }

    /// A provider with a white-label attribution identity.
    pub fn with_identity(config: DeepSeekConfig, identity: AppIdentity) -> Result<Self, LlmError> {
        let options = config.resolve()?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                LlmError::new(
                    format!("llm-deepseek: failed to build HTTP client: {error}"),
                    codes::INVALID_CONFIG,
                )
            })?;
        Ok(Self {
            instance_id: NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            provider_id: DEFAULT_PROVIDER_ID.to_string(),
            provider_name: "DeepSeek".to_string(),
            options,
            identity,
            client,
        })
    }

    /// Overrides the provider route key and label (default
    /// `deepseek-official`/`DeepSeek`).
    pub fn with_route(
        mut self,
        provider_id: impl Into<String>,
        provider_name: impl Into<String>,
    ) -> Self {
        self.provider_id = provider_id.into();
        self.provider_name = provider_name.into();
        self
    }

    /// The validated connection facts.
    pub fn options(&self) -> &DeepSeekOptions {
        &self.options
    }
}

#[async_trait]
impl LlmProvider for DeepSeekProvider {
    fn provider_info(&self) -> LlmProviderInfo {
        LlmProviderInfo {
            id: self.provider_id.clone(),
            name: self.provider_name.clone(),
        }
    }

    fn retry_policy(&self) -> &ResolvedRetryPolicy {
        &self.options.retry_policy
    }

    async fn prepare_call(
        &self,
        config: &LlmCallConfig,
        cancel: CancellationToken,
    ) -> Result<PreparedLlmCall, LlmError> {
        if cancel.is_cancelled() {
            return Err(engine::aborted());
        }
        if config.provider != self.provider_id {
            return Err(LlmError::new(
                format!("no adapter registered for provider \"{}\"", config.provider),
                codes::NO_ADAPTER,
            ));
        }
        let model = self
            .options
            .models
            .iter()
            .find(|entry| entry.id == config.model);
        let mut adapter_defaults = LlmCallConfigAdapterDefaults {
            reasoning_effort: None,
            max_tokens: None,
        };
        let max_tokens = match config.max_tokens {
            Some(max_tokens) => max_tokens,
            None => {
                adapter_defaults.max_tokens = Some(true);
                model
                    .and_then(|entry| entry.max_tokens)
                    .unwrap_or(self.options.max_tokens)
            }
        };
        let reasoning_effort = match &config.reasoning_effort {
            Some(effort) => {
                let effort = effort.as_str();
                if !matches!(effort, "off" | "low" | "high" | "max")
                    || (self.options.defaults.thinking == Some(ThinkingPolicy::Disabled)
                        && effort != "off")
                {
                    return Err(LlmError::new(
                        format!("DeepSeek Messages does not support reasoning effort {effort}"),
                        codes::UNSUPPORTED_REASONING_EFFORT,
                    ));
                }
                effort.to_string()
            }
            None => {
                adapter_defaults.reasoning_effort = Some(true);
                match self.options.defaults.reasoning_effort {
                    Some(effort) => effort.as_str().to_string(),
                    None => {
                        if self.options.defaults.thinking == Some(ThinkingPolicy::Disabled) {
                            "off".to_string()
                        } else {
                            "high".to_string()
                        }
                    }
                }
            }
        };
        let context_window = model
            .and_then(|entry| entry.context_window)
            .unwrap_or(self.options.default_context_window);
        let materialized = LlmCallConfig {
            provider: config.provider.clone(),
            model: config.model.clone(),
            reasoning_effort: Some(ReasoningEffortId::new(reasoning_effort)),
            temperature: config.temperature,
            max_tokens: Some(max_tokens),
            stop: config.stop.clone(),
        };
        Ok(PreparedLlmCall::new(
            self.instance_id,
            materialized,
            self.options.retry_policy.clone(),
            adapter_defaults,
            Some(context_window),
        ))
    }

    fn stream(
        &self,
        prepared: PreparedLlmCall,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> ChunkStream {
        let (tx, rx) = mpsc::channel::<Result<StreamChunk, LlmError>>(64);
        if prepared.owner != self.instance_id {
            let _ = tx.try_send(Err(LlmError::new(
                "a prepared LLM call can only be streamed by the provider that prepared it",
                codes::INVALID_PREPARED_CALL,
            )));
            drop(tx);
            return ChunkStream::new(rx, tokio::spawn(async {}));
        }
        let engine = HttpEngine {
            client: self.client.clone(),
            options: self.options.clone(),
            identity: self.identity.clone(),
            provider_id: self.provider_id.clone(),
        };
        let producer = tokio::spawn(async move {
            engine.run(prepared, request, cancel, tx).await;
        });
        ChunkStream::new(rx, producer)
    }
}

/// The reqwest-backed request lifecycle of one streamed call.
struct HttpEngine {
    client: reqwest::Client,
    options: DeepSeekOptions,
    identity: AppIdentity,
    provider_id: String,
}

impl HttpEngine {
    async fn run(
        self,
        prepared: PreparedLlmCall,
        request: LlmRequest,
        cancel: CancellationToken,
        tx: mpsc::Sender<Result<StreamChunk, LlmError>>,
    ) {
        if cancel.is_cancelled() {
            engine::send_error(&tx, engine::aborted()).await;
            return;
        }
        let Some(api_key) = self.options.api_key.clone() else {
            engine::send_error(
                &tx,
                LlmError::new(
                    format!(
                        "llm-deepseek: no credential for provider route \"{}\"",
                        self.provider_id
                    ),
                    codes::MISSING_CREDENTIAL,
                ),
            )
            .await;
            return;
        };
        let body = match serialize::serialize(prepared.config(), &self.options, &request) {
            Ok(body) => body,
            Err(error) => {
                engine::send_error(&tx, error).await;
                return;
            }
        };
        let url = format!("{}/messages", messages_api_root(&self.options.base_url));
        let mut builder = self
            .client
            .post(&url)
            .header("user-agent", self.identity.user_agent())
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("x-api-key", api_key)
            .json(&body);
        if body
            .messages
            .iter()
            .any(|message| message.content.iter().any(WireBlock::is_tool_change))
        {
            builder = builder.header("anthropic-beta", MESSAGES_TOOL_CHANGES_BETA);
        }
        if let Some(session_id) = &request.session_id {
            builder = builder.header("x-deepseek-harness-session-id", session_id.as_str());
        }
        if request.purpose.as_deref() == Some("compaction") {
            builder = builder.header("x-deepseek-harness-compact", "1");
        }
        let idle = self.options.stream_idle_timeout;
        let response = match engine::wait(idle, &cancel, builder.send()).await {
            engine::Wait::Value(Ok(response)) => response,
            engine::Wait::Value(Err(error)) => {
                engine::send_error(&tx, engine::transport_failed(error)).await;
                return;
            }
            engine::Wait::Timeout => {
                engine::send_error(&tx, engine::idle_timeout()).await;
                return;
            }
            engine::Wait::Cancelled => {
                engine::send_error(&tx, engine::aborted()).await;
                return;
            }
        };
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry_after = retry_after_ms(response.headers());
            let request_id = provider_request_id(response.headers());
            let text = match engine::wait(idle, &cancel, response.text()).await {
                engine::Wait::Value(Ok(text)) => text,
                engine::Wait::Value(Err(error)) => {
                    engine::send_error(&tx, engine::transport_failed(error)).await;
                    return;
                }
                engine::Wait::Timeout => {
                    engine::send_error(&tx, engine::idle_timeout()).await;
                    return;
                }
                engine::Wait::Cancelled => {
                    engine::send_error(&tx, engine::aborted()).await;
                    return;
                }
            };
            // HTTP status is authoritative when a gateway does not return JSON.
            let raw = serde_json::from_str::<serde_json::Value>(&text).ok();
            engine::send_error(
                &tx,
                provider_error(raw.as_ref(), Some(status), retry_after, request_id),
            )
            .await;
            return;
        }
        let translator = StreamTranslator::new(prepared.config().model.clone());
        let mut source = engine::ResponseByteSource::new(response);
        engine::run_stream(&mut source, translator, idle, &cancel, &tx).await;
    }
}
