//! LLM call/stream vocabulary (`contracts/common/llm.json`).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::ids::{ProviderRequestId, ReasoningEffortId, ToolCallId};
use crate::message::{ContentBlock, TokenUsage};

/// Typed LLM failure (`llmFailure`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LlmFailure {
    /// Human-readable failure message.
    pub message: String,
    /// Machine-readable failure code (provider vocabulary).
    pub code: String,
    /// HTTP status, when the failure came from an HTTP response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Provider-requested retry delay in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_retry_after_ms: Option<f64>,
    /// Provider request id, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<ProviderRequestId>,
    /// Number of images offloaded before the retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offload_images: Option<i64>,
}

/// LLM call configuration (`llmCallConfig`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LlmCallConfig {
    /// Provider id.
    pub provider: String,
    /// Model id.
    pub model: String,
    /// Reasoning effort id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffortId>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    /// Stop sequences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
}

/// Which call-config fields the adapter fills with defaults
/// (`llmCallConfigAdapterDefaults`). Each field is `true` when present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LlmCallConfigAdapterDefaults {
    /// The adapter defaults the reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<bool>,
    /// The adapter defaults the output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<bool>,
}

/// Tool definition handed to the model (`toolSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolSchema {
    /// Tool name.
    pub name: String,
    /// Tool description.
    pub description: String,
    /// JSON Schema of the tool parameters.
    pub parameters: serde_json::Map<String, Value>,
    /// Marker: the full definition is loaded on demand (`true` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
}

/// Why an LLM call finished (`finishReason`).
///
/// Merge-extensible (`FinishReasonMap`): adapter-specific kinds deserialize
/// into [`FinishReason::Unknown`] with their payload preserved.
#[derive(Debug, Clone, PartialEq)]
pub enum FinishReason {
    /// Model stopped on its own (`stop`).
    Stop,
    /// Model requested tool calls (`tool-calls`).
    ToolCalls,
    /// Output token cap reached (`max-tokens`).
    MaxTokens,
    /// Call was aborted (`aborted`).
    Aborted {
        /// Underlying failure.
        failure: LlmFailure,
    },
    /// Call failed (`error`).
    Error {
        /// Underlying failure.
        failure: LlmFailure,
    },
    /// Adapter-specific kind outside the core vocabulary; payload kept verbatim.
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
enum FinishReasonRepr {
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "tool-calls")]
    ToolCalls,
    #[serde(rename = "max-tokens")]
    MaxTokens,
    #[serde(rename = "aborted")]
    Aborted { failure: LlmFailure },
    #[serde(rename = "error")]
    Error { failure: LlmFailure },
}

const KNOWN_FINISH_REASONS: [&str; 5] = ["stop", "tool-calls", "max-tokens", "aborted", "error"];

impl From<FinishReasonRepr> for FinishReason {
    fn from(repr: FinishReasonRepr) -> Self {
        match repr {
            FinishReasonRepr::Stop => Self::Stop,
            FinishReasonRepr::ToolCalls => Self::ToolCalls,
            FinishReasonRepr::MaxTokens => Self::MaxTokens,
            FinishReasonRepr::Aborted { failure } => Self::Aborted { failure },
            FinishReasonRepr::Error { failure } => Self::Error { failure },
        }
    }
}

impl From<FinishReason> for FinishReasonRepr {
    fn from(reason: FinishReason) -> Self {
        match reason {
            FinishReason::Stop => Self::Stop,
            FinishReason::ToolCalls => Self::ToolCalls,
            FinishReason::MaxTokens => Self::MaxTokens,
            FinishReason::Aborted { failure } => Self::Aborted { failure },
            FinishReason::Error { failure } => Self::Error { failure },
            FinishReason::Unknown(_) => unreachable!("Unknown is handled by the caller"),
        }
    }
}

impl Serialize for FinishReason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown(value) => value.serialize(serializer),
            known => FinishReasonRepr::from(known.clone()).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for FinishReason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let tag = value
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if KNOWN_FINISH_REASONS.contains(&tag) {
            let repr = FinishReasonRepr::deserialize(value).map_err(serde::de::Error::custom)?;
            Ok(repr.into())
        } else {
            Ok(Self::Unknown(value))
        }
    }
}

/// Adapter-private opaque replay state (`replayEnvelope`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayEnvelope {
    /// Opaque provider response.
    pub response: Value,
    /// Opaque provider blocks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<Value>>,
}

/// One chunk of an LLM stream (`streamChunk`). Closed union.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum StreamChunk {
    /// A content block started (`block-start`).
    #[serde(rename = "block-start")]
    BlockStart {
        /// Block index within the message.
        index: i64,
        /// Block type tag (`text`, `reasoning`, `tool-call`, ...).
        block_type: String,
    },
    /// Text delta (`text-delta`).
    #[serde(rename = "text-delta")]
    TextDelta {
        /// Block index within the message.
        index: i64,
        /// Delta text.
        text: String,
    },
    /// Reasoning delta (`reasoning-delta`).
    #[serde(rename = "reasoning-delta")]
    ReasoningDelta {
        /// Block index within the message.
        index: i64,
        /// Delta text.
        text: String,
    },
    /// Tool-call arguments delta (`tool-call-delta`).
    #[serde(rename = "tool-call-delta")]
    ToolCallDelta {
        /// Block index within the message.
        index: i64,
        /// Tool call id (present on the first delta of the call).
        id: ToolCallId,
        /// Tool name (present on the first delta of the call).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Raw JSON arguments delta.
        arguments_delta: String,
    },
    /// A content block completed (`block-end`).
    #[serde(rename = "block-end")]
    BlockEnd {
        /// Block index within the message.
        index: i64,
        /// The completed block.
        block: Box<ContentBlock>,
    },
    /// Token usage of the call (`usage`).
    #[serde(rename = "usage")]
    Usage {
        /// Token counts.
        usage: TokenUsage,
    },
    /// The stream finished (`finish`).
    #[serde(rename = "finish")]
    Finish {
        /// Why the call finished.
        reason: FinishReason,
        /// Adapter-private replay state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_state: Option<ReplayEnvelope>,
    },
}

/// Compactly recorded assistant stream (`assistantStreamRecord`).
///
/// Compact runs (`*-chunks`) store member gaps in `dt` (`len = members - 1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum AssistantStreamRecord {
    /// Compacted text deltas (`text-chunks`).
    #[serde(rename = "text-chunks")]
    TextChunks {
        /// Timestamp of the first member.
        time0: i64,
        /// Block index within the message.
        index: i64,
        /// Gaps between member timestamps.
        dt: Vec<i64>,
        /// Member texts.
        texts: Vec<String>,
    },
    /// Compacted reasoning deltas (`reasoning-chunks`).
    #[serde(rename = "reasoning-chunks")]
    ReasoningChunks {
        /// Timestamp of the first member.
        time0: i64,
        /// Block index within the message.
        index: i64,
        /// Gaps between member timestamps.
        dt: Vec<i64>,
        /// Member texts.
        texts: Vec<String>,
    },
    /// Compacted tool-call argument deltas (`tool-call-chunks`).
    #[serde(rename = "tool-call-chunks")]
    ToolCallChunks {
        /// Timestamp of the first member.
        time0: i64,
        /// Block index within the message.
        index: i64,
        /// Gaps between member timestamps.
        dt: Vec<i64>,
        /// Tool call id.
        id: ToolCallId,
        /// Tool name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Member argument deltas.
        args: Vec<String>,
    },
    /// A single uncompacted chunk (`chunk`).
    #[serde(rename = "chunk")]
    Chunk {
        /// Chunk timestamp.
        time: i64,
        /// The chunk itself.
        chunk: StreamChunk,
    },
}
