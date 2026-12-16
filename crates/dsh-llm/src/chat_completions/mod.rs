//! Direct Chat Completions transport and the wire format shared with Fleet AI Hub.

mod stream;
#[cfg(test)]
mod tests;
mod wire;

use std::time::Duration;

use async_trait::async_trait;
use dsh_protocol::llm::{LlmCallConfig, LlmCallConfigAdapterDefaults, StreamChunk};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, Response, Url};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::deepseek::{SseParser, provider_error, retry_after_ms};
use crate::error::{LlmError, codes};
use crate::provider::{
    ChunkStream, LlmProvider, LlmProviderInfo, LlmRequest, PreparedLlmCall, provider_instance_id,
};
use crate::retry::{ResolvedRetryPolicy, resolve_retry_policy};

use stream::{ChatStream, incomplete, malformed};
pub use wire::{ChatTransport, ChatUsage, HUB_REPLAY_FORMAT, invocation};

const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_ERROR_BYTES: usize = 64 * 1024;
const MANAGED_MODEL_HOST: &str = "fleet-managed-model.invalid";
pub const API_KEY_ENV: &str = "DSH_MODEL_API_KEY";

/// One direct provider and model published by Fleet.
#[derive(Clone)]
pub struct ChatCompletionsProvider {
    owner: u64,
    provider: String,
    model: String,
    endpoint: Url,
    authorization: HeaderValue,
    transport: ChatTransport,
    client: Client,
    retry: ResolvedRetryPolicy,
}

impl ChatCompletionsProvider {
    /// Validate the installed route and build a client that keeps its bearer
    /// credential on the configured HTTPS endpoint.
    pub fn new(
        provider: &str,
        model: &str,
        base_url: &str,
        api_key: &str,
    ) -> Result<Self, LlmError> {
        let invalid = || {
            LlmError::new(
                "Invalid direct Fleet model configuration",
                codes::INVALID_CONFIG,
            )
        };
        if provider == "fleet-hub"
            || !provider
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_lowercase)
            || provider.len() > 64
            || !provider
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || model.is_empty()
            || model.len() > 256
            || model.trim() != model
            || model.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        let mut endpoint = Url::parse(base_url).map_err(|_| invalid())?;
        if endpoint.scheme() != "https"
            || endpoint
                .host_str()
                .is_none_or(|host| host == MANAGED_MODEL_HOST)
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(invalid());
        }
        let deepseek = endpoint.host_str() == Some("api.deepseek.com") || provider == "deepseek";
        endpoint
            .path_segments_mut()
            .map_err(|_| invalid())?
            .pop_if_empty()
            .extend(["chat", "completions"]);
        if api_key.is_empty() {
            return Err(LlmError::new(
                "DSH_MODEL_API_KEY is required for the direct Fleet model",
                codes::MISSING_CREDENTIAL,
            ));
        }
        let bad_key = || {
            LlmError::new(
                "Invalid DSH_MODEL_API_KEY credential",
                codes::INVALID_CREDENTIAL,
            )
        };
        if !api_key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(bad_key());
        }
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|_| bad_key())?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(IDLE_TIMEOUT)
            .build()
            .map_err(|_| invalid())?;
        Ok(Self {
            owner: provider_instance_id(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            endpoint,
            authorization,
            transport: ChatTransport::Direct { deepseek },
            client,
            retry: resolve_retry_policy(None, "fleet.direct_model.retry")?,
        })
    }

    async fn generate(
        &self,
        prepared: PreparedLlmCall,
        request: LlmRequest,
        sender: &mpsc::Sender<Result<StreamChunk, LlmError>>,
    ) -> Result<(), LlmError> {
        if !prepared.belongs_to(self.owner) {
            return Err(LlmError::new(
                "Chat Completions call belongs to another provider instance",
                codes::INVALID_PREPARED_CALL,
            ));
        }
        let body = invocation(prepared.config(), &request, self.transport)?;
        let response = self
            .client
            .post(self.endpoint.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(ACCEPT, "text/event-stream")
            .json(&body)
            .send()
            .await
            .map_err(transport_error)?;
        consume(response, sender).await
    }
}

#[async_trait]
impl LlmProvider for ChatCompletionsProvider {
    fn provider_info(&self) -> LlmProviderInfo {
        LlmProviderInfo {
            id: self.provider.clone(),
            name: self.provider.clone(),
        }
    }

    fn retry_policy(&self) -> &ResolvedRetryPolicy {
        &self.retry
    }

    async fn prepare_call(
        &self,
        config: &LlmCallConfig,
        cancel: CancellationToken,
    ) -> Result<PreparedLlmCall, LlmError> {
        if cancel.is_cancelled() {
            return Err(aborted());
        }
        if config.provider != self.provider
            || config.model != self.model
            || config
                .max_tokens
                .is_some_and(|tokens| !(1..=9_007_199_254_740_991).contains(&tokens))
            || config
                .temperature
                .is_some_and(|temperature| !(0.0..=2.0).contains(&temperature))
        {
            return Err(LlmError::new(
                "Invalid call configuration for the direct Fleet model",
                codes::INVALID_REQUEST,
            ));
        }
        Ok(PreparedLlmCall::new(
            self.owner,
            config.clone(),
            self.retry.clone(),
            LlmCallConfigAdapterDefaults {
                reasoning_effort: None,
                max_tokens: None,
            },
            None,
        ))
    }

    fn stream(
        &self,
        prepared: PreparedLlmCall,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> ChunkStream {
        let (sender, receiver) = mpsc::channel(64);
        let provider = self.clone();
        let producer = tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(aborted()),
                result = provider.generate(prepared, request, &sender) => result,
            };
            if let Err(error) = result {
                let _ = sender.send(Err(error)).await;
            }
        });
        ChunkStream::new(receiver, producer)
    }
}

async fn consume(
    mut response: Response,
    sender: &mpsc::Sender<Result<StreamChunk, LlmError>>,
) -> Result<(), LlmError> {
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let delay = retry_after_ms(response.headers());
        let mut body = Vec::new();
        while let Ok(Some(bytes)) = response.chunk().await {
            if bytes.len() > MAX_ERROR_BYTES - body.len() {
                break;
            }
            body.extend(bytes);
        }
        let raw = serde_json::from_slice(&body).ok();
        return Err(rejected(raw.as_ref(), Some(status), delay));
    }
    if !response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
    {
        return Err(LlmError::new(
            "The Chat Completions endpoint returned a non-streaming response",
            codes::INVALID_RESPONSE,
        ));
    }
    let mut parser = SseParser::new();
    let mut stream = ChatStream::default();
    while let Some(bytes) = response.chunk().await.map_err(transport_error)? {
        for frame in parser.push(&bytes) {
            let done = frame.data.trim() == "[DONE]";
            let chunks = if done {
                return send(sender, stream.finish()?).await;
            } else {
                let value: Value = serde_json::from_str(&frame.data).map_err(|_| malformed())?;
                if value.get("error").is_some_and(|value| !value.is_null()) {
                    return Err(rejected(Some(&value), None, None));
                }
                stream.push(value)?
            };
            send(sender, chunks).await?;
        }
    }
    Err(incomplete())
}

async fn send(
    sender: &mpsc::Sender<Result<StreamChunk, LlmError>>,
    chunks: Vec<StreamChunk>,
) -> Result<(), LlmError> {
    for chunk in chunks {
        sender.send(Ok(chunk)).await.map_err(|_| aborted())?;
    }
    Ok(())
}

fn rejected(raw: Option<&Value>, status: Option<u16>, delay: Option<f64>) -> LlmError {
    let mut failure = provider_error(raw, status, delay, None).failure();
    failure.message = match status {
        Some(status) => format!("Chat Completions request rejected (HTTP {status})"),
        None => "Chat Completions provider sent a stream error".to_owned(),
    };
    LlmError::from_failure(failure)
}

fn transport_error(error: reqwest::Error) -> LlmError {
    if error.is_timeout() {
        LlmError::new("Chat Completions request timed out", codes::TIMEOUT)
    } else {
        LlmError::new("Chat Completions transport failed", codes::TRANSPORT)
    }
}

fn aborted() -> LlmError {
    LlmError::new("Chat Completions request cancelled", codes::ABORTED)
}
