//! Minimal native thinking metadata; durable Harness blocks own all response
//! text (`packages/llm/llm-deepseek/src/replay.ts`).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use dsh_protocol::llm::ReplayEnvelope;
use dsh_protocol::message::{AssistantMessage, ContentBlock};

use crate::error::{LlmError, codes};

/// Index-aligned metadata retained alongside each emitted Harness block
/// (`ReplayBlock`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayBlock {
    /// Block kind tag (`text`/`reasoning`/`tool-call`).
    #[serde(rename = "type")]
    pub kind: ReplayBlockKind,
    /// Native thinking signature; only valid on `reasoning` blocks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

/// The block kinds replay metadata tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayBlockKind {
    /// A text block.
    #[serde(rename = "text")]
    Text,
    /// A reasoning block.
    #[serde(rename = "reasoning")]
    Reasoning,
    /// A tool-call block.
    #[serde(rename = "tool-call")]
    ToolCall,
}

impl ReplayBlock {
    /// Metadata of a plain text block.
    pub fn text() -> Self {
        Self {
            kind: ReplayBlockKind::Text,
            signature: None,
        }
    }

    /// Metadata of a reasoning block with an optional initial signature.
    pub fn reasoning(signature: Option<String>) -> Self {
        Self {
            kind: ReplayBlockKind::Reasoning,
            signature,
        }
    }

    /// Metadata of a tool-call block.
    pub fn tool_call() -> Self {
        Self {
            kind: ReplayBlockKind::ToolCall,
            signature: None,
        }
    }

    /// The content-block type tag this replay block pairs with.
    pub fn type_tag(&self) -> &'static str {
        match self.kind {
            ReplayBlockKind::Text => "text",
            ReplayBlockKind::Reasoning => "reasoning",
            ReplayBlockKind::ToolCall => "tool-call",
        }
    }
}

/// Rejects a value that is not a JSON object (`object`).
pub fn object<'a>(
    value: &'a Value,
    code: &str,
) -> Result<&'a serde_json::Map<String, Value>, LlmError> {
    value
        .as_object()
        .ok_or_else(|| LlmError::new("DeepSeek Messages expected a JSON object", code))
}

/// Constructs response metadata without duplicating the assistant text
/// (`replayState`); the existing assembler persists this envelope.
pub fn replay_state(model: &str, blocks: Vec<ReplayBlock>) -> ReplayEnvelope {
    ReplayEnvelope {
        response: json!({"kind": "deepseek-messages", "version": 1, "model": model}),
        blocks: Some(
            blocks
                .into_iter()
                .map(|block| serde_json::to_value(block).unwrap_or(Value::Null))
                .collect(),
        ),
    }
}

fn invalid_replay(detail: &str) -> LlmError {
    LlmError::new(
        format!("DeepSeek Messages replay: {detail}"),
        codes::INVALID_REPLAY_STATE,
    )
}

/// The wire type tag of one durable content block; unknown merge-extended
/// blocks report their preserved `type` field.
pub(crate) fn content_type_tag(block: &ContentBlock) -> &str {
    match block {
        ContentBlock::Text { .. } => "text",
        ContentBlock::Reasoning { .. } => "reasoning",
        ContentBlock::Image { .. } => "image",
        ContentBlock::File { .. } => "file",
        ContentBlock::ToolCall { .. } => "tool-call",
        ContentBlock::ToolAddition { .. } => "tool-addition",
        ContentBlock::ToolRemoval { .. } => "tool-removal",
        ContentBlock::Unknown(value) => value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown"),
    }
}

fn validate_replay(
    message: &AssistantMessage,
    model: &str,
) -> Result<Option<Vec<ReplayBlock>>, LlmError> {
    let Some(replay) = &message.source.replay_state else {
        return Ok(None);
    };
    let envelope = object(replay, codes::INVALID_REPLAY_STATE)?;
    let response = object(
        envelope.get("response").unwrap_or(&Value::Null),
        codes::INVALID_REPLAY_STATE,
    )?;
    if response.get("kind").and_then(Value::as_str) != Some("deepseek-messages")
        || response.get("version").and_then(Value::as_i64) != Some(1)
    {
        return Err(invalid_replay("unsupported kind or version"));
    }
    if response.get("model").and_then(Value::as_str) != Some(message.source.model.as_str()) {
        return Err(invalid_replay(
            "model does not match assistant source model",
        ));
    }
    let raw_blocks = envelope
        .get("blocks")
        .and_then(Value::as_array)
        .filter(|blocks| blocks.len() == message.content.len())
        .ok_or_else(|| invalid_replay("block count mismatch"))?;
    let mut blocks = Vec::with_capacity(raw_blocks.len());
    for (index, value) in raw_blocks.iter().enumerate() {
        let block = object(value, codes::INVALID_REPLAY_STATE)?;
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != content_type_tag(&message.content[index])
            || !matches!(kind, "text" | "reasoning" | "tool-call")
        {
            return Err(invalid_replay("block type mismatch"));
        }
        let signature = block.get("signature");
        if signature.is_some() && (kind != "reasoning" || !signature.is_some_and(Value::is_string))
        {
            return Err(invalid_replay("invalid signature"));
        }
        blocks.push(ReplayBlock {
            kind: match kind {
                "reasoning" => ReplayBlockKind::Reasoning,
                "tool-call" => ReplayBlockKind::ToolCall,
                _ => ReplayBlockKind::Text,
            },
            signature: signature.and_then(Value::as_str).map(ToString::to_string),
        });
    }
    if response.get("model").and_then(Value::as_str) == Some(model) {
        Ok(Some(blocks))
    } else {
        // Cross-model signatures are not portable.
        Ok(None)
    }
}

/// Validates native replay, discarding unusable metadata before serializing
/// durable content (`readReplay`). Returns `None` for foreign, cross-model, or
/// degraded history; degradations are logged (the TS `onReplayDegrade`
/// diagnostic) without message content or signatures.
pub fn read_replay(message: &AssistantMessage, model: &str) -> Option<Vec<ReplayBlock>> {
    match validate_replay(message, model) {
        Ok(blocks) => blocks,
        Err(error) => {
            tracing::warn!(
                provider = message.source.provider.as_str(),
                model = message.source.model.as_str(),
                reason = error.message(),
                "llm-deepseek: unusable Messages replay state on assistant history; sending provider-neutral content"
            );
            None
        }
    }
}
