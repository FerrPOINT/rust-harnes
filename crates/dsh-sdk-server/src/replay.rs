//! Replay provider: serves recorded assistant chunk streams in call order.
//!
//! The SDK server binary uses it for the deterministic `--replay` gate; the
//! script file is `{"streams": [[AssistantStreamRecord, ...], ...]}` — one
//! record array per model call, expanded through
//! [`expand_assistant_stream`] exactly as the golden-session gate expands
//! persisted `data.stream` payloads.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use dsh_llm::assistant_stream::{AssistantStreamError, expand_assistant_stream};
use dsh_llm::error::{LlmError, codes};
use dsh_llm::provider::{ChunkStream, LlmProvider, LlmProviderInfo, LlmRequest, PreparedLlmCall};
use dsh_llm::retry::{BackoffConfig, ResolvedRetryPolicy, RetryPolicyConfig, resolve_retry_policy};
use dsh_protocol::llm::{
    AssistantStreamRecord, LlmCallConfig, LlmCallConfigAdapterDefaults, StreamChunk,
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use dsh_llm::deepseek::DEFAULT_PROVIDER_ID;

/// One failure while loading a replay script.
#[derive(Debug, Error)]
pub enum ReplayError {
    /// The script file could not be read.
    #[error("replay: cannot read {path}: {source}")]
    Io {
        /// The script path.
        path: PathBuf,
        /// The I/O failure.
        source: std::io::Error,
    },
    /// The script file is not valid JSON.
    #[error("replay: cannot parse {path}: {source}")]
    Parse {
        /// The script path.
        path: PathBuf,
        /// The JSON failure.
        source: serde_json::Error,
    },
    /// The script JSON is not `{"streams": [[record, ...], ...]}`.
    #[error("replay: {path}: {detail}")]
    Shape {
        /// The script path.
        path: PathBuf,
        /// What is wrong with the shape.
        detail: String,
    },
    /// One recorded stream failed validation during expansion.
    #[error("replay: {path}: stream {index}: {source}")]
    Expand {
        /// The script path.
        path: PathBuf,
        /// Index of the offending stream in the script.
        index: usize,
        /// The expansion failure.
        source: AssistantStreamError,
    },
}

/// Replay provider: serves recorded chunk streams in call order.
///
/// Exhaustion is a loud in-band failure (an `LlmError` chunk with the
/// `UNKNOWN` code), never a panic: the server binary is a long-running
/// process and a script that under-covers the traffic must surface as a
/// model error in the session log.
pub struct ReplayProvider {
    info: LlmProviderInfo,
    retry_policy: ResolvedRetryPolicy,
    streams: Mutex<VecDeque<Vec<StreamChunk>>>,
    context_windows: BTreeMap<String, i64>,
}

impl ReplayProvider {
    /// A provider for the fixture route with the recorded retry policy
    /// (`maxRetries` 2, 1ms backoff without jitter — the golden policy).
    pub fn new(streams: Vec<Vec<StreamChunk>>) -> Self {
        let config = RetryPolicyConfig::Normal {
            max_retries: Some(2.0),
            retryable_codes: None,
            backoff: Some(BackoffConfig {
                initial_delay_ms: Some(1.0),
                max_delay_ms: Some(1.0),
                jitter_ratio: Some(0.0),
            }),
        };
        let retry_policy =
            resolve_retry_policy(Some(&config), "replay").expect("fixture retry policy resolves");
        Self {
            info: LlmProviderInfo {
                id: DEFAULT_PROVIDER_ID.to_string(),
                name: "DeepSeek (replay)".to_string(),
            },
            retry_policy,
            streams: Mutex::new(streams.into()),
            context_windows: BTreeMap::new(),
        }
    }
}

#[async_trait::async_trait]
impl LlmProvider for ReplayProvider {
    fn provider_info(&self) -> LlmProviderInfo {
        self.info.clone()
    }

    fn retry_policy(&self) -> &ResolvedRetryPolicy {
        &self.retry_policy
    }

    async fn prepare_call(
        &self,
        config: &LlmCallConfig,
        _cancel: CancellationToken,
    ) -> Result<PreparedLlmCall, LlmError> {
        Ok(PreparedLlmCall::new(
            0,
            config.clone(),
            self.retry_policy.clone(),
            LlmCallConfigAdapterDefaults {
                reasoning_effort: None,
                max_tokens: None,
            },
            self.context_windows.get(&config.model).copied(),
        ))
    }

    fn stream(
        &self,
        _prepared: PreparedLlmCall,
        _request: LlmRequest,
        cancel: CancellationToken,
    ) -> ChunkStream {
        let chunks = self
            .streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let producer = tokio::spawn(async move {
            let Some(chunks) = chunks else {
                let _ = tx
                    .send(Err(LlmError::new(
                        "replay script exhausted: more model calls than recorded streams",
                        codes::UNKNOWN,
                    )))
                    .await;
                return;
            };
            for chunk in chunks {
                if cancel.is_cancelled() {
                    let _ = tx.send(Err(LlmError::new("aborted", codes::ABORTED))).await;
                    return;
                }
                if tx.send(Ok(chunk)).await.is_err() {
                    return;
                }
            }
        });
        ChunkStream::new(rx, producer)
    }
}

/// Load a replay script into a provider. `contextWindows` optionally records
/// positive token capacities by model id for compaction and route changes.
pub fn load_replay_script(path: &Path) -> Result<ReplayProvider, ReplayError> {
    let raw = std::fs::read_to_string(path).map_err(|source| ReplayError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|source| ReplayError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
    let script_path = path.to_path_buf();
    let streams_value = value
        .get("streams")
        .and_then(|streams| streams.as_array())
        .ok_or_else(|| ReplayError::Shape {
            path: script_path.clone(),
            detail: "expected an object with a \"streams\" array".to_string(),
        })?;
    let mut streams = Vec::with_capacity(streams_value.len());
    for (index, stream) in streams_value.iter().enumerate() {
        let records: Vec<AssistantStreamRecord> =
            serde_json::from_value(stream.clone()).map_err(|error| ReplayError::Shape {
                path: script_path.clone(),
                detail: format!("stream {index}: records do not parse: {error}"),
            })?;
        let timed = expand_assistant_stream(&records).map_err(|source| ReplayError::Expand {
            path: script_path.clone(),
            index,
            source,
        })?;
        streams.push(timed.into_iter().map(|timed| timed.chunk).collect());
    }
    let mut provider = ReplayProvider::new(streams);
    if let Some(windows) = value.get("contextWindows") {
        provider.context_windows =
            serde_json::from_value(windows.clone()).map_err(|error| ReplayError::Shape {
                path: script_path.clone(),
                detail: format!("contextWindows: {error}"),
            })?;
        if provider
            .context_windows
            .iter()
            .any(|(model, &window)| model.is_empty() || window <= 0)
        {
            return Err(ReplayError::Shape {
                path: script_path,
                detail: "contextWindows requires nonempty model ids and positive capacities".into(),
            });
        }
    }
    Ok(provider)
}
