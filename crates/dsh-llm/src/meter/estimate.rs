//! Fixed-density heuristic token pricing (`packages/llm/token-meter/src/estimate.ts`).
//!
//! Text and routes without image pricing use this approximate heuristic; it is
//! an estimate, not billing — CJK text and JSON schemas underprice badly at
//! four characters per token.

use dsh_protocol::events::EpochHeader;
use dsh_protocol::message::{ContentBlock, Message};

/// Fixed text-density estimate used until exact tokenization is needed.
pub const CHARS_PER_TOKEN: usize = 4;

/// Per-block structural overhead for JSON framing and type tags.
pub const BLOCK_OVERHEAD: usize = 4;

/// Role-field framing overhead added to every priced message.
pub const ROLE_OVERHEAD: usize = 4;

fn json_len<T: serde::Serialize>(value: &T) -> usize {
    // JSON.stringify and serde_json agree on the byte count of the same
    // structure: key order does not change length, and both escape identically.
    serde_json::to_string(value).map_or(0, |text| text.len())
}

/// Structural JSON price of one block outside the typed pricing arms: the
/// fixed heuristic for merge-extended blocks and for image references, whose
/// request price is route-owned rather than fixed. Image offload marks do not
/// change this reference-only heuristic (`estimateStructuralBlock`).
pub fn estimate_structural_block(block: &ContentBlock) -> usize {
    let value = match block {
        ContentBlock::Image {
            attachment,
            offloaded: _,
        } => serde_json::json!({
            "type": "image",
            "attachment": attachment,
        }),
        other => serde_json::to_value(other).unwrap_or(serde_json::Value::Null),
    };
    BLOCK_OVERHEAD + json_len(&value).div_ceil(CHARS_PER_TOKEN)
}

/// Prices content blocks recursively under the fixed density heuristic
/// (`estimateContent`).
pub fn estimate_content(blocks: &[ContentBlock]) -> usize {
    let mut tokens = 0;
    for block in blocks {
        match block {
            ContentBlock::Text { text } | ContentBlock::Reasoning { text } => {
                tokens += text.len().div_ceil(CHARS_PER_TOKEN) + BLOCK_OVERHEAD;
            }
            ContentBlock::ToolCall {
                name, arguments, ..
            } => {
                tokens += name.len().div_ceil(CHARS_PER_TOKEN)
                    + arguments.len().div_ceil(CHARS_PER_TOKEN)
                    + BLOCK_OVERHEAD;
            }
            other => tokens += estimate_structural_block(other),
        }
    }
    tokens
}

/// Prices the rendered system prompt: the `system/message` surface node's
/// text (`estimateSystemMessage`). Adapters serialize the prompt as a plain
/// string, so the price is text density plus blank-line separators and role
/// framing with no per-block overhead. `0` for empty content ("no system
/// prompt").
pub fn estimate_system_message(message: &dsh_protocol::message::SystemMessage) -> usize {
    let mut characters = 0;
    for block in &message.content {
        let text = match block {
            ContentBlock::Text { text } => text.trim().to_string(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        if text.is_empty() {
            continue;
        }
        if characters > 0 {
            characters += 2;
        }
        characters += text.len();
    }
    if characters == 0 {
        0
    } else {
        characters.div_ceil(CHARS_PER_TOKEN) + ROLE_OVERHEAD
    }
}

/// Heuristically prices one model-visible message (`estimateMessage`): content
/// and role-framing tokens under the fixed heuristic; a system-role message
/// prices as [`estimate_system_message`].
pub fn estimate_message(message: &Message) -> usize {
    match message {
        Message::System(system) => estimate_system_message(system),
        Message::Developer(message) => estimate_content(&message.content) + ROLE_OVERHEAD,
        Message::User(message) => estimate_content(&message.content) + ROLE_OVERHEAD,
        Message::Assistant(message) => estimate_content(&message.content) + ROLE_OVERHEAD,
        Message::Tool(message) => estimate_content(&message.content) + ROLE_OVERHEAD,
    }
}

/// Prices the tool-schema part of a canonical request envelope — the
/// envelope's only priced field, since the system prompt is a surface node
/// (`estimateToolsTokens`). `0` when absent or empty.
pub fn estimate_tools_tokens(header: Option<&EpochHeader>) -> usize {
    let Some(tools) = header.and_then(|header| header.tools.as_ref()) else {
        return 0;
    };
    if tools.is_empty() {
        return 0;
    }
    json_len(tools).div_ceil(CHARS_PER_TOKEN) + BLOCK_OVERHEAD
}
