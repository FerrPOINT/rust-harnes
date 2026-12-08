//! DeepSeek's supported subset of the Anthropic Messages request protocol
//! (`packages/llm/llm-deepseek/src/wire-types.ts`). Serialization-only: the
//! response side arrives as SSE events decoded into `serde_json::Value`.

use serde::Serialize;
use serde_json::{Map, Value};

/// Image source of a [`WireBlock::Image`]. The base64 form is modelled for
/// protocol completeness; the current serializer never produces image blocks
/// (image input is a deferred capability and fails loud with
/// `UNSUPPORTED_CONTENT`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum WireImageSource {
    /// Inline base64 bytes.
    #[serde(rename = "base64")]
    Base64 {
        /// Image media type.
        media_type: String,
        /// Base64-encoded bytes.
        data: String,
    },
    /// Reference to a file uploaded through the Files API.
    #[serde(rename = "file")]
    File {
        /// Provider file id.
        file_id: String,
    },
}

/// Tool reference of a `tool_addition`/`tool_removal` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireToolReference {
    /// Reference kind (`tool_reference`).
    #[serde(rename = "type")]
    pub kind: WireToolReferenceKind,
    /// Name of the declared tool.
    pub name: String,
}

/// The only tool reference kind the Messages subset supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WireToolReferenceKind {
    /// Reference to a declared tool (`tool_reference`).
    #[serde(rename = "tool_reference")]
    ToolReference,
}

/// Content serialized into one Messages conversation turn (`WireBlock`,
/// including the `WireInput` text/image subset accepted in user messages and
/// tool results).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum WireBlock {
    /// Plain text.
    #[serde(rename = "text")]
    Text {
        /// Block text.
        text: String,
    },
    /// Inline or file-referenced image.
    #[serde(rename = "image")]
    Image {
        /// Image source.
        source: WireImageSource,
    },
    /// Replayable model reasoning with its native signature.
    #[serde(rename = "thinking")]
    Thinking {
        /// Reasoning text.
        thinking: String,
        /// Native replay signature.
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Model tool invocation.
    #[serde(rename = "tool_use")]
    ToolUse {
        /// Tool call id.
        id: String,
        /// Tool name.
        name: String,
        /// Parsed arguments object.
        input: Map<String, Value>,
    },
    /// Tool result (inside a user-role message).
    #[serde(rename = "tool_result")]
    ToolResult {
        /// Id of the answered tool call.
        tool_use_id: String,
        /// Result content (text/image subset).
        content: Vec<WireBlock>,
        /// Whether the tool reported an error.
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
    /// Activates a deferred tool by name in conversation order.
    #[serde(rename = "tool_addition")]
    ToolAddition {
        /// Referenced tool.
        tool: WireToolReference,
    },
    /// Removes a tool by name in conversation order.
    #[serde(rename = "tool_removal")]
    ToolRemoval {
        /// Referenced tool.
        tool: WireToolReference,
    },
}

impl WireBlock {
    /// True for the mid-conversation tool-change blocks that require the
    /// `mid-conversation-tool-changes-2026-07-01` beta header.
    pub fn is_tool_change(&self) -> bool {
        matches!(self, Self::ToolAddition { .. } | Self::ToolRemoval { .. })
    }
}

/// One conversation turn (`WireMessage`); capable routes retain later system
/// updates in message history.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WireMessage {
    /// Turn role; tool results ride on `user`.
    pub role: WireRole,
    /// Turn content.
    pub content: Vec<WireBlock>,
}

/// Role tag of a [`WireMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WireRole {
    /// User input or tool results.
    #[serde(rename = "user")]
    User,
    /// Model output.
    #[serde(rename = "assistant")]
    Assistant,
    /// In-history system prompt update.
    #[serde(rename = "system")]
    System,
}

/// Thinking switch of a [`WireRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WireThinking {
    /// Thinking type (`enabled`/`disabled`).
    #[serde(rename = "type")]
    pub kind: WireThinkingType,
}

/// The `thinking.type` vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WireThinkingType {
    /// Thinking enabled.
    #[serde(rename = "enabled")]
    Enabled,
    /// Thinking disabled.
    #[serde(rename = "disabled")]
    Disabled,
}

/// Reasoning effort of a [`WireRequest`] (`output_config`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WireOutputConfig {
    /// Effort level.
    pub effort: WireEffort,
}

/// The `output_config.effort` vocabulary (`off` never reaches the wire: it is
/// expressed as `thinking: disabled` instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WireEffort {
    /// Low effort.
    #[serde(rename = "low")]
    Low,
    /// High effort.
    #[serde(rename = "high")]
    High,
    /// Max effort.
    #[serde(rename = "max")]
    Max,
}

/// One tool declaration of a [`WireRequest`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WireTool {
    /// Tool name.
    pub name: String,
    /// Tool description.
    pub description: String,
    /// JSON Schema of the tool parameters.
    pub input_schema: Map<String, Value>,
    /// Delays tool availability until a `tool_addition` block activates it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
}

/// JSON body submitted to the resolved Messages endpoint (`WireRequest`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WireRequest {
    /// Wire model id.
    pub model: String,
    /// Always streamed (`true`).
    pub stream: bool,
    /// Output token cap.
    pub max_tokens: i64,
    /// Conversation turns.
    pub messages: Vec<WireMessage>,
    /// Thinking switch.
    pub thinking: WireThinking,
    /// Reasoning effort (absent when thinking is disabled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<WireOutputConfig>,
    /// Effective system prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Sampling temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Stop sequences.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    /// Tool declarations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<WireTool>>,
}
