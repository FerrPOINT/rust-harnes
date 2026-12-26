//! Conversation message vocabulary (`contracts/common/message.json`).
//!
//! `ContentBlock` and `MessageSource` are merge-extensible unions in the TS
//! contract: plugins may declare additional kinds. Unknown kinds are preserved
//! verbatim in the `Unknown` payload variant instead of failing or being
//! dropped, so replay never loses data.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::const_str::const_string;
use crate::ids::{AttachmentId, MessageId, ToolCallId};

const_string!(/// Role tag shared by every [`Message`] variant (`"system"`).
SystemRole = "system");
const_string!(/// Role tag of [`DeveloperMessage`] (`"developer"`).
DeveloperRole = "developer");
const_string!(/// Role tag of [`UserMessage`] (`"user"`).
UserRole = "user");
const_string!(/// Role tag of [`AssistantMessage`] (`"assistant"`).
AssistantRole = "assistant");
const_string!(/// Role tag of [`ToolResultMessage`] (`"tool"`).
ToolRole = "tool");
const_string!(/// `kind` of the system-prompt message source (`"system-prompt"`).
SystemPromptSourceKind = "system-prompt");
const_string!(/// `kind` of the model message source (`"model"`).
ModelSourceKind = "model");
const_string!(/// `kind` of the tool message source (`"tool"`).
ToolSourceKind = "tool");

/// Image media types admitted by the attachment contract (`imageMediaType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageMediaType {
    /// PNG image.
    #[serde(rename = "image/png")]
    Png,
    /// JPEG image.
    #[serde(rename = "image/jpeg")]
    Jpeg,
    /// WebP image.
    #[serde(rename = "image/webp")]
    WebP,
    /// GIF image.
    #[serde(rename = "image/gif")]
    Gif,
}

/// Pixel dimensions of an attachment.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dimensions {
    /// Width in pixels.
    pub width: i64,
    /// Height in pixels.
    pub height: i64,
}

/// Reference to a stored image attachment (`imageAttachmentRef`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImageAttachmentRef {
    /// Content-addressed attachment id.
    pub attachment_id: AttachmentId,
    /// Media type of the stored bytes.
    pub media_type: ImageMediaType,
    /// Size in bytes.
    pub bytes: i64,
    /// Width in pixels.
    pub width: i64,
    /// Height in pixels.
    pub height: i64,
    /// Original file name, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Dimensions before preprocessing, if they differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_dimensions: Option<Dimensions>,
}

/// Reference to a stored non-image file attachment (`fileAttachmentRef`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileAttachmentRef {
    /// Content-addressed attachment id.
    pub attachment_id: AttachmentId,
    /// File name.
    pub name: String,
    /// Size in bytes.
    pub bytes: i64,
}

/// Conversation content block (`contentBlock`).
///
/// The union is merge-extensible: block types outside the core vocabulary
/// deserialize into [`ContentBlock::Unknown`] with their payload preserved.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    /// Plain text (`text`).
    Text {
        /// Block text.
        text: String,
    },
    /// Model reasoning trace (`reasoning`).
    Reasoning {
        /// Reasoning text.
        text: String,
    },
    /// Stored image (`image`).
    Image {
        /// Attachment reference.
        attachment: ImageAttachmentRef,
        /// Marker that the bytes were offloaded from the log (`true` when present).
        offloaded: Option<bool>,
    },
    /// Stored non-image file (`file`).
    File {
        /// Attachment reference.
        attachment: FileAttachmentRef,
    },
    /// Tool invocation produced by the model (`tool-call`).
    ToolCall {
        /// Tool call id.
        id: ToolCallId,
        /// Tool name.
        name: String,
        /// Raw JSON arguments exactly as the model produced them (unparsed).
        arguments: String,
    },
    /// Activates a tool definition from a historical request header (`tool-addition`).
    ToolAddition {
        /// Name of the tool being activated.
        tool_name: String,
    },
    /// Deactivates a tool (`tool-removal`).
    ToolRemoval {
        /// Name of the tool being removed.
        tool_name: String,
    },
    /// Plugin-declared block type outside the core vocabulary; payload kept verbatim.
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
enum ContentBlockRepr {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "reasoning")]
    Reasoning { text: String },
    #[serde(rename = "image")]
    Image {
        attachment: ImageAttachmentRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offloaded: Option<bool>,
    },
    #[serde(rename = "file")]
    File { attachment: FileAttachmentRef },
    #[serde(rename = "tool-call")]
    ToolCall {
        id: ToolCallId,
        name: String,
        arguments: String,
    },
    #[serde(rename = "tool-addition")]
    ToolAddition { tool_name: String },
    #[serde(rename = "tool-removal")]
    ToolRemoval { tool_name: String },
}

const KNOWN_CONTENT_BLOCKS: [&str; 7] = [
    "text",
    "reasoning",
    "image",
    "file",
    "tool-call",
    "tool-addition",
    "tool-removal",
];

impl From<ContentBlockRepr> for ContentBlock {
    fn from(repr: ContentBlockRepr) -> Self {
        match repr {
            ContentBlockRepr::Text { text } => Self::Text { text },
            ContentBlockRepr::Reasoning { text } => Self::Reasoning { text },
            ContentBlockRepr::Image {
                attachment,
                offloaded,
            } => Self::Image {
                attachment,
                offloaded,
            },
            ContentBlockRepr::File { attachment } => Self::File { attachment },
            ContentBlockRepr::ToolCall {
                id,
                name,
                arguments,
            } => Self::ToolCall {
                id,
                name,
                arguments,
            },
            ContentBlockRepr::ToolAddition { tool_name } => Self::ToolAddition { tool_name },
            ContentBlockRepr::ToolRemoval { tool_name } => Self::ToolRemoval { tool_name },
        }
    }
}

impl From<ContentBlock> for ContentBlockRepr {
    fn from(block: ContentBlock) -> Self {
        match block {
            ContentBlock::Text { text } => Self::Text { text },
            ContentBlock::Reasoning { text } => Self::Reasoning { text },
            ContentBlock::Image {
                attachment,
                offloaded,
            } => Self::Image {
                attachment,
                offloaded,
            },
            ContentBlock::File { attachment } => Self::File { attachment },
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } => Self::ToolCall {
                id,
                name,
                arguments,
            },
            ContentBlock::ToolAddition { tool_name } => Self::ToolAddition { tool_name },
            ContentBlock::ToolRemoval { tool_name } => Self::ToolRemoval { tool_name },
            ContentBlock::Unknown(_) => unreachable!("Unknown is handled by the caller"),
        }
    }
}

impl Serialize for ContentBlock {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown(value) => value.serialize(serializer),
            known => ContentBlockRepr::from(known.clone()).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let tag = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if KNOWN_CONTENT_BLOCKS.contains(&tag) {
            let repr = ContentBlockRepr::deserialize(value).map_err(serde::de::Error::custom)?;
            Ok(repr.into())
        } else {
            Ok(Self::Unknown(value))
        }
    }
}

/// State of one system-prompt section (`systemPromptSectionState`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all_fields = "camelCase")]
pub enum SystemPromptSectionState {
    /// Section is part of the active prompt.
    #[serde(rename = "active")]
    Active {
        /// Section name (owner-qualified, e.g. `tool:bash`).
        name: String,
        /// Indexes of notice blocks belonging to the section.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice_index: Option<Vec<i64>>,
        /// Sort order of the section.
        order: f64,
        /// Index of the section's content block.
        content_index: i64,
    },
    /// Section was retired from the prompt.
    #[serde(rename = "retired")]
    Retired {
        /// Section name.
        name: String,
        /// Indexes of notice blocks belonging to the section.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice_index: Option<Vec<i64>>,
    },
}

/// Narrowed source of [`SystemMessage`]: always the system prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SystemPromptSource {
    /// Source kind tag (`system-prompt`).
    pub kind: SystemPromptSourceKind,
    /// Marker: the message carries the complete prompt (`true` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complete: Option<bool>,
    /// Marker: the prompt was fully reset (`true` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<bool>,
    /// Section states, when the producer tracks them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<SystemPromptSectionState>>,
}

/// Narrowed source of [`AssistantMessage`] (`ModelMessageSource` +
/// `AssistantProviderMetadata`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelMessageSource {
    /// Source kind tag (`model`).
    pub kind: ModelSourceKind,
    /// Provider id.
    pub provider: String,
    /// Model id.
    pub model: String,
    /// Adapter-private replay state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_state: Option<Value>,
}

/// Narrowed source of [`ToolResultMessage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolMessageSource {
    /// Source kind tag (`tool`).
    pub kind: ToolSourceKind,
    /// Id of the tool call this message answers.
    pub call_id: ToolCallId,
}

/// Producer of a conversation message (`messageSource`).
///
/// Merge-extensible: dozens of plugin kinds exist (`runtime-context`,
/// `goal`, `team-message`, ...). Unknown kinds are preserved verbatim.
#[derive(Debug, Clone, PartialEq)]
pub enum MessageSource {
    /// Direct user input (`user`).
    User {
        /// Client time zone at input time (UTC or IANA name).
        client_time_zone: Option<String>,
        /// Originating RPC id.
        rpc_id: Option<String>,
    },
    /// User prompt accepted through the Fleet run protocol.
    FleetUser(Box<crate::fleet::FleetRunIdentity>),
    /// Produced by a model (`model`).
    Model {
        /// Provider id.
        provider: String,
        /// Model id.
        model: String,
        /// Adapter-private replay state.
        replay_state: Option<Value>,
    },
    /// Produced by a tool (`tool`).
    Tool {
        /// Id of the originating tool call.
        call_id: ToolCallId,
    },
    /// System prompt (`system-prompt`).
    SystemPrompt {
        /// Marker: complete prompt (`true` when present).
        complete: Option<bool>,
        /// Marker: prompt reset (`true` when present).
        reset: Option<bool>,
        /// Section states.
        sections: Option<Vec<SystemPromptSectionState>>,
    },
    /// Plugin-declared source kind; payload kept verbatim.
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
enum MessageSourceRepr {
    #[serde(rename = "user")]
    User {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_time_zone: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rpc_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fleet_run: Option<Box<crate::fleet::FleetRunIdentity>>,
    },
    #[serde(rename = "model")]
    Model {
        provider: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_state: Option<Value>,
    },
    #[serde(rename = "tool")]
    Tool { call_id: ToolCallId },
    #[serde(rename = "system-prompt")]
    SystemPrompt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        complete: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reset: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sections: Option<Vec<SystemPromptSectionState>>,
    },
}

const KNOWN_MESSAGE_SOURCES: [&str; 4] = ["user", "model", "tool", "system-prompt"];

impl From<MessageSourceRepr> for MessageSource {
    fn from(repr: MessageSourceRepr) -> Self {
        match repr {
            MessageSourceRepr::User {
                client_time_zone,
                rpc_id,
                fleet_run,
            } => match fleet_run {
                Some(identity) => Self::FleetUser(identity),
                None => Self::User {
                    client_time_zone,
                    rpc_id,
                },
            },
            MessageSourceRepr::Model {
                provider,
                model,
                replay_state,
            } => Self::Model {
                provider,
                model,
                replay_state,
            },
            MessageSourceRepr::Tool { call_id } => Self::Tool { call_id },
            MessageSourceRepr::SystemPrompt {
                complete,
                reset,
                sections,
            } => Self::SystemPrompt {
                complete,
                reset,
                sections,
            },
        }
    }
}

impl From<MessageSource> for MessageSourceRepr {
    fn from(source: MessageSource) -> Self {
        match source {
            MessageSource::User {
                client_time_zone,
                rpc_id,
            } => Self::User {
                client_time_zone,
                rpc_id,
                fleet_run: None,
            },
            MessageSource::FleetUser(identity) => Self::User {
                client_time_zone: None,
                rpc_id: None,
                fleet_run: Some(identity),
            },
            MessageSource::Model {
                provider,
                model,
                replay_state,
            } => Self::Model {
                provider,
                model,
                replay_state,
            },
            MessageSource::Tool { call_id } => Self::Tool { call_id },
            MessageSource::SystemPrompt {
                complete,
                reset,
                sections,
            } => Self::SystemPrompt {
                complete,
                reset,
                sections,
            },
            MessageSource::Unknown(_) => unreachable!("Unknown is handled by the caller"),
        }
    }
}

impl Serialize for MessageSource {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown(value) => value.serialize(serializer),
            known => MessageSourceRepr::from(known.clone()).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for MessageSource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let tag = value
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if KNOWN_MESSAGE_SOURCES.contains(&tag) {
            let repr = MessageSourceRepr::deserialize(value).map_err(serde::de::Error::custom)?;
            Ok(repr.into())
        } else {
            Ok(Self::Unknown(value))
        }
    }
}

/// System message (`systemMessage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemMessage {
    /// Role tag (`system`).
    pub role: SystemRole,
    /// Message id.
    pub id: MessageId,
    /// Content blocks.
    pub content: Vec<ContentBlock>,
    /// Source: always the system prompt.
    pub source: SystemPromptSource,
}

/// Developer message (`developerMessage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeveloperMessage {
    /// Role tag (`developer`).
    pub role: DeveloperRole,
    /// Message id.
    pub id: MessageId,
    /// Content blocks.
    pub content: Vec<ContentBlock>,
    /// Producer of the message.
    pub source: MessageSource,
}

/// User message (`userMessage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserMessage {
    /// Role tag (`user`).
    pub role: UserRole,
    /// Message id.
    pub id: MessageId,
    /// Content blocks.
    pub content: Vec<ContentBlock>,
    /// Producer of the message.
    pub source: MessageSource,
}

/// Assistant message (`assistantMessage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMessage {
    /// Role tag (`assistant`).
    pub role: AssistantRole,
    /// Message id.
    pub id: MessageId,
    /// Content blocks.
    pub content: Vec<ContentBlock>,
    /// Source: always the model.
    pub source: ModelMessageSource,
}

/// Tool result message (`toolResultMessage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolResultMessage {
    /// Role tag (`tool`).
    pub role: ToolRole,
    /// Message id.
    pub id: MessageId,
    /// Content blocks.
    pub content: Vec<ContentBlock>,
    /// Source: always a tool.
    pub source: ToolMessageSource,
    /// Id of the tool call this message answers.
    pub tool_call_id: ToolCallId,
    /// Whether the tool reported an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// Any persisted conversation message, discriminated by `role` (`message`).
///
/// The variants are tried in declaration order; the constant `role` tag of
/// each member type performs the actual discrimination.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Message {
    /// System prompt message.
    System(SystemMessage),
    /// Developer message.
    Developer(DeveloperMessage),
    /// User message.
    User(UserMessage),
    /// Assistant message.
    Assistant(AssistantMessage),
    /// Tool result message.
    Tool(ToolResultMessage),
}

impl Message {
    /// Ordered content for every conversation role.
    pub fn content(&self) -> &[ContentBlock] {
        match self {
            Self::System(message) => &message.content,
            Self::Developer(message) => &message.content,
            Self::User(message) => &message.content,
            Self::Assistant(message) => &message.content,
            Self::Tool(message) => &message.content,
        }
    }

    /// Mutable content for deriving a provider request from a journaled message.
    pub fn content_mut(&mut self) -> &mut Vec<ContentBlock> {
        match self {
            Self::System(message) => &mut message.content,
            Self::Developer(message) => &mut message.content,
            Self::User(message) => &mut message.content,
            Self::Assistant(message) => &mut message.content,
            Self::Tool(message) => &mut message.content,
        }
    }
}

/// Token accounting of one LLM call (`tokenUsage`). Counts are disjoint:
/// cached input is reported separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenUsage {
    /// Uncached input tokens.
    pub input_tokens: i64,
    /// Output tokens.
    pub output_tokens: i64,
    /// Total tokens, when the provider reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<i64>,
    /// Cache-read input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<i64>,
    /// Cache-write input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<i64>,
    /// Reasoning tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<i64>,
}
