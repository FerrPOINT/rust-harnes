//! DeepSeek provider: Anthropic Messages over SSE against the DeepSeek API
//! (`packages/llm/llm-deepseek`).
//!
//! The port covers the direct-fetch adapter path: request serialization,
//! SSE translation, native thinking replay, error classification, and the
//! provider-owned retry policy. The Cordis plugin surface, model listing
//! discovery, OAuth account auth and generic extension registration are
//! tracked in the crate README.

mod config;
mod engine;
mod file_index;
mod files;
mod images;
mod replay;
mod serialize;
mod sse;
mod translate;
mod transport;
mod wire;

use std::sync::Arc;

use dsh_config::Credentials;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use dsh_protocol::deepseek_log::SessionLogUpload;
use dsh_protocol::events::SessionLogDeepseekDeliveryAcceptedData;
use dsh_protocol::ids::{ReasoningEffortId, SessionId};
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
    CatalogModel, DeepSeekConfig, DeepSeekOptions, ImageBudgetConfig, ModelModality,
    ReasoningEffort, RequestDefaults, SessionLogConfig, SystemPromptUpdate, ThinkingPolicy,
    default_models, messages_api_root,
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
pub use images::PreparedImages;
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

/// The live canonical journal owned by the runtime. Adapters only see the
/// prepared envelope, with no access to the store or workspace.
#[async_trait]
pub trait SessionLogSource: std::fmt::Debug + Send + Sync {
    /// Prepare a bounded suffix for the exact live session.
    async fn snapshot(
        &self,
        id: &SessionId,
        purpose: Option<&str>,
        max_bytes: usize,
    ) -> Result<Option<SessionLogUpload>, Box<dyn std::error::Error + Send + Sync>>;

    /// Record the acceptance in the same journal before SSE consumption.
    async fn accepted(
        &self,
        receipt: SessionLogDeepseekDeliveryAcceptedData,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
}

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
    credentials: Option<Arc<Credentials>>,
    /// Public product identity sent as `User-Agent`.
    identity: AppIdentity,
    /// HTTP client (redirects rejected, as `redirect: 'error'`).
    client: reqwest::Client,
    attachments: Option<dsh_attachment::AttachmentStore>,
    file_store: Option<Arc<files::FileStore>>,
}

impl DeepSeekProvider {
    /// A provider with validated options and the harness attribution identity.
    pub fn new(config: DeepSeekConfig) -> Result<Self, LlmError> {
        Self::with_identity(config, AppIdentity::harness())
    }

    /// A provider with a white-label attribution identity.
    pub fn with_identity(config: DeepSeekConfig, identity: AppIdentity) -> Result<Self, LlmError> {
        let options = config.resolve()?;
        let mut client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if options.session_log_max_bytes.is_some()
            && reqwest::Url::parse(&options.base_url).is_ok_and(|url| config::is_loopback(&url))
        {
            client = client.no_proxy();
        }
        let client = client.build().map_err(|error| {
            LlmError::new(
                format!("llm-deepseek: failed to build HTTP client: {error}"),
                codes::INVALID_CONFIG,
            )
        })?;
        Ok(Self {
            instance_id: crate::provider::provider_instance_id(),
            provider_id: DEFAULT_PROVIDER_ID.to_string(),
            provider_name: "DeepSeek".to_string(),
            options,
            credentials: None,
            identity,
            client,
            attachments: None,
            file_store: None,
        })
    }

    /// Resolve the profile credential once per Messages operation, including
    /// the Files requests and retries belonging to that operation.
    pub fn with_credential_store(mut self, credentials: Arc<Credentials>) -> Self {
        self.options.api_key = None;
        self.credentials = Some(credentials);
        self
    }

    /// Equip the provider with the profile's durable image store.
    pub fn with_attachments(mut self, store: dsh_attachment::AttachmentStore) -> Self {
        self.file_store = Some(Arc::new(files::FileStore::new(store.root())));
        self.attachments = Some(store);
        self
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

    fn supports_image_input(&self, model: &str) -> bool {
        images::supports_images(&self.options, model)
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
        let mut options = self.options.clone();
        if let Some(source) = &self.credentials {
            options.api_key = source.resolve(API_KEY_ENV);
        }
        let engine = HttpEngine {
            client: self.client.clone(),
            options,
            identity: self.identity.clone(),
            provider_id: self.provider_id.clone(),
            attachments: self.attachments.clone(),
            file_store: self.file_store.clone(),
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
    attachments: Option<dsh_attachment::AttachmentStore>,
    file_store: Option<Arc<files::FileStore>>,
}

impl HttpEngine {
    async fn run(
        self,
        mut prepared: PreparedLlmCall,
        request: LlmRequest,
        cancel: CancellationToken,
        tx: mpsc::Sender<Result<StreamChunk, LlmError>>,
    ) {
        if cancel.is_cancelled() {
            engine::send_error(&tx, engine::aborted()).await;
            return;
        }
        let journal = prepared.session_log.take();
        let upload = match (
            &journal,
            &request.session_id,
            self.options.session_log_max_bytes,
        ) {
            (Some(journal), Some(id), Some(max_bytes)) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        engine::send_error(&tx, engine::aborted()).await;
                        return;
                    }
                    result = journal.snapshot(id, request.purpose.as_deref(), max_bytes) => {
                        match result {
                            Ok(upload) => upload.filter(|value| {
                                &value.receipt.session_id == id && value.body.get().len() <= max_bytes
                            }),
                            Err(_) => {
                                tracing::warn!("DeepSeek session log preparation failed");
                                None
                            }
                        }
                    }
                }
            }
            _ => None,
        };
        let response = match self
            .response(
                &prepared,
                &request,
                &cancel,
                upload.as_ref().map(|value| value.body.as_ref()),
            )
            .await
        {
            Ok(response) => response,
            Err(error) => {
                engine::send_error(&tx, error).await;
                return;
            }
        };
        if let (Some(journal), Some(upload)) = (journal, upload) {
            // Dropping a stream must not cancel an in-progress journal append.
            // Await the append before consuming SSE in the normal path.
            if !matches!(
                tokio::spawn(async move { journal.accepted(upload.receipt).await }).await,
                Ok(Ok(()))
            ) {
                tracing::warn!("DeepSeek session log acceptance could not be recorded");
            }
        }
        let translator = StreamTranslator::new(prepared.config().model.clone());
        let mut source = engine::ResponseByteSource::new(response);
        engine::run_stream(
            &mut source,
            translator,
            self.options.stream_idle_timeout,
            &cancel,
            &tx,
        )
        .await;
    }

    async fn response(
        &self,
        prepared: &PreparedLlmCall,
        request: &LlmRequest,
        cancel: &CancellationToken,
        session_log: Option<&serde_json::value::RawValue>,
    ) -> Result<reqwest::Response, LlmError> {
        let api_key = self.options.api_key.as_deref().ok_or_else(|| {
            LlmError::new(
                format!(
                    "llm-deepseek: no credential for provider route \"{}\"",
                    self.provider_id
                ),
                codes::MISSING_CREDENTIAL,
            )
        })?;
        let vision = images::supports_images(&self.options, &prepared.config().model);
        let images = images::prepare(
            &request.messages,
            self.attachments.as_ref(),
            vision,
            self.options.images.raw(),
            cancel,
        )
        .await?;
        let user_agent = self.identity.user_agent();
        let files = self.file_store.as_deref().map(|store| {
            files::Files::new(&self.client, &self.options, store, &user_agent, api_key)
        });
        let mut retried = false;
        loop {
            if cancel.is_cancelled() {
                return Err(engine::aborted());
            }
            let file_attempt = match &files {
                Some(files) => files.resolve(&images, cancel).await?,
                None => None,
            };
            if cancel.is_cancelled() {
                return Err(engine::aborted());
            }
            let inline;
            let sources = match &file_attempt {
                Some(attempt) => &attempt.sources,
                None => {
                    inline = images.inline(self.options.images.inline())?;
                    &inline
                }
            };
            let body = serialize::serialize(prepared.config(), &self.options, request, sources)?;
            let response = self
                .wait_http(
                    self.messages_request(
                        request,
                        &body,
                        api_key,
                        file_attempt.is_some(),
                        session_log,
                    )
                    .send(),
                    cancel,
                )
                .await?;
            if response.status().is_success() {
                return Ok(response);
            }
            let status = response.status().as_u16();
            let retry_after = retry_after_ms(response.headers());
            let request_id = provider_request_id(response.headers());
            let text = self.wait_http(response.text(), cancel).await?;
            // HTTP status is authoritative when a gateway does not return JSON.
            let raw = serde_json::from_str::<serde_json::Value>(&text).ok();
            if matches!(status, 400 | 404 | 410 | 422)
                && let (Some(files), Some(attempt), Some(raw)) = (&files, &file_attempt, &raw)
                && files
                    .invalidate_rejected(attempt, &provider_error_detail(raw), cancel)
                    .await?
                && !retried
            {
                retried = true;
                continue;
            }
            return Err(provider_error(
                raw.as_ref(),
                Some(status),
                retry_after,
                request_id,
            ));
        }
    }

    fn messages_request(
        &self,
        request: &LlmRequest,
        body: &WireRequest,
        api_key: &str,
        has_file_ids: bool,
        session_log: Option<&serde_json::value::RawValue>,
    ) -> reqwest::RequestBuilder {
        #[derive(serde::Serialize)]
        struct Body<'a> {
            #[serde(flatten)]
            model_input: &'a WireRequest,
            #[serde(skip_serializing_if = "Option::is_none")]
            dsh_session_log: Option<&'a serde_json::value::RawValue>,
        }
        let url = format!("{}/messages", messages_api_root(&self.options.base_url));
        let mut builder = self
            .client
            .post(&url)
            .header("user-agent", self.identity.user_agent())
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("x-api-key", api_key)
            .json(&Body {
                model_input: body,
                dsh_session_log: session_log,
            });
        let mut betas = Vec::new();
        if has_file_ids {
            betas.push(config::MESSAGES_FILES_BETA);
        }
        if body
            .messages
            .iter()
            .any(|message| message.content.iter().any(WireBlock::is_tool_change))
        {
            betas.push(MESSAGES_TOOL_CHANGES_BETA);
        }
        if !betas.is_empty() {
            builder = builder.header("anthropic-beta", betas.join(","));
        }
        if let Some(session_id) = &request.session_id {
            builder = builder.header("x-deepseek-harness-session-id", session_id.as_str());
        }
        if request.purpose.as_deref() == Some("compaction") {
            builder = builder.header("x-deepseek-harness-compact", "1");
        }
        builder
    }

    async fn wait_http<T>(
        &self,
        request: impl std::future::Future<Output = Result<T, reqwest::Error>>,
        cancel: &CancellationToken,
    ) -> Result<T, LlmError> {
        match engine::wait(self.options.stream_idle_timeout, cancel, request).await {
            engine::Wait::Value(result) => result.map_err(engine::transport_failed),
            engine::Wait::Timeout => Err(engine::idle_timeout()),
            engine::Wait::Cancelled => Err(engine::aborted()),
        }
    }
}
