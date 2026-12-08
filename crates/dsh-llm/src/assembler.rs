//! Incremental chunk-to-message assembler (`packages/llm/llm/src/assembler.ts`).
//!
//! This is the single canonical assembly algorithm: the agent loop feeds raw
//! chunks while logging them for replay fidelity, then reads [`BlockAssembler::blocks`]
//! / [`BlockAssembler::message`] / [`BlockAssembler::usage`] /
//! [`BlockAssembler::finish`] once the stream ends, or
//! [`BlockAssembler::interrupted_blocks`] when cancellation cut the stream short.

use std::collections::HashMap;

use dsh_protocol::ids::{MessageId, ToolCallId};
use dsh_protocol::llm::{FinishReason, ReplayEnvelope, StreamChunk};
use dsh_protocol::message::{
    AssistantMessage, AssistantRole, ContentBlock, ModelMessageSource, ModelSourceKind, TokenUsage,
};

#[derive(Debug, Default)]
struct PartialBlock {
    block_type: String,
    text: String,
    tool_call_id: Option<ToolCallId>,
    tool_call_name: Option<String>,
    tool_call_arguments: String,
    /// Set by `block-end` — authoritative, and freezes the partial.
    block: Option<ContentBlock>,
}

/// Incrementally assembles raw [`StreamChunk`]s into complete [`ContentBlock`]s
/// and a final assistant [`AssistantMessage`].
///
/// Tolerant of delta-only protocols (no block-start/end); deltas arriving for
/// an index already closed by `block-end` are ignored (malformed stream) so a
/// misbehaving adapter cannot grow memory or corrupt a completed block.
#[derive(Debug, Default)]
pub struct BlockAssembler {
    partials: HashMap<i64, PartialBlock>,
    order: Vec<i64>,
    usage: Option<TokenUsage>,
    finish: Option<FinishReason>,
    replay_state: Option<ReplayEnvelope>,
}

/// Assembly of an open block whose type is not closed by `block-end`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cannot assemble incomplete block of type \"{0}\"")]
pub struct IncompleteBlockError(pub String);

impl BlockAssembler {
    /// An empty assembly state.
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure(&mut self, index: i64, block_type: &str) -> &mut PartialBlock {
        if !self.partials.contains_key(&index) {
            self.order.push(index);
        }
        self.partials.entry(index).or_insert_with(|| PartialBlock {
            block_type: block_type.to_string(),
            ..PartialBlock::default()
        })
    }

    /// Feeds one chunk into the assembly state, in stream order.
    pub fn push(&mut self, chunk: &StreamChunk) {
        match chunk {
            StreamChunk::BlockStart { index, block_type } => {
                if !self.partials.contains_key(index) {
                    self.order.push(*index);
                    self.partials.insert(
                        *index,
                        PartialBlock {
                            block_type: block_type.clone(),
                            ..PartialBlock::default()
                        },
                    );
                }
            }
            StreamChunk::TextDelta { index, text } => {
                let partial = self.ensure(*index, "text");
                if partial.block.is_some() {
                    return; // closed by block-end; ignore stragglers
                }
                partial.text.push_str(text);
            }
            StreamChunk::ReasoningDelta { index, text } => {
                let partial = self.ensure(*index, "reasoning");
                if partial.block.is_some() {
                    return;
                }
                partial.text.push_str(text);
            }
            StreamChunk::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                let partial = self.ensure(*index, "tool-call");
                if partial.block.is_some() {
                    return;
                }
                partial.tool_call_id = Some(id.clone());
                if let Some(name) = name {
                    partial.tool_call_name = Some(name.clone());
                }
                partial.tool_call_arguments.push_str(arguments_delta);
            }
            StreamChunk::BlockEnd { index, block } => {
                let partial = self.ensure(*index, block_type_tag(block));
                // First close wins; ignoring re-close stragglers keeps streamed
                // output and the final assembled block in agreement.
                if partial.block.is_none() {
                    partial.block = Some((**block).clone());
                }
            }
            StreamChunk::Usage { usage } => {
                self.usage = Some(usage.clone());
            }
            StreamChunk::Finish {
                reason,
                replay_state,
            } => {
                self.finish = Some(reason.clone());
                self.replay_state = replay_state.clone();
            }
        }
    }

    fn assemble(&self, index: i64) -> Result<ContentBlock, IncompleteBlockError> {
        let Some(partial) = self.partials.get(&index) else {
            return Err(IncompleteBlockError(format!("internal index {index}")));
        };
        if let Some(block) = &partial.block {
            return Ok(block.clone());
        }
        match partial.block_type.as_str() {
            "text" => Ok(ContentBlock::Text {
                text: partial.text.clone(),
            }),
            "reasoning" => Ok(ContentBlock::Reasoning {
                text: partial.text.clone(),
            }),
            "tool-call" => Ok(ContentBlock::ToolCall {
                id: partial
                    .tool_call_id
                    .clone()
                    .unwrap_or_else(|| ToolCallId::new(format!("call-{index}"))),
                name: partial.tool_call_name.clone().unwrap_or_default(),
                arguments: partial.tool_call_arguments.clone(),
            }),
            other => Err(IncompleteBlockError(other.to_string())),
        }
    }

    /// The one shared keep/drop decision over all seen blocks: max-token
    /// truncation drops tool calls that cannot be executed safely. Emitted
    /// blocks and replay metadata both derive from this result, so they cannot
    /// disagree.
    fn assembled(
        &self,
    ) -> Result<(Vec<ContentBlock>, Option<ReplayEnvelope>), IncompleteBlockError> {
        let mut all = Vec::with_capacity(self.order.len());
        for &index in &self.order {
            all.push(self.assemble(index)?);
        }
        let drop_tool_calls = matches!(self.finish, Some(FinishReason::MaxTokens));
        let kept: Vec<ContentBlock> = if drop_tool_calls {
            all.iter()
                .filter(|block| !matches!(block, ContentBlock::ToolCall { .. }))
                .cloned()
                .collect()
        } else {
            all.clone()
        };
        let Some(envelope) = &self.replay_state else {
            return Ok((kept, None));
        };
        let Some(entries) = &envelope.blocks else {
            return Ok((kept, Some(envelope.clone())));
        };
        if entries.len() != all.len() {
            return Ok((kept, None));
        }
        if !drop_tool_calls || kept.len() == all.len() {
            return Ok((kept, Some(envelope.clone())));
        }
        let pruned: Vec<serde_json::Value> = all
            .iter()
            .zip(entries.iter())
            .filter(|(block, _)| !matches!(block, ContentBlock::ToolCall { .. }))
            .map(|(_, entry)| entry.clone())
            .collect();
        Ok((
            kept,
            Some(ReplayEnvelope {
                response: envelope.response.clone(),
                blocks: Some(pruned),
            }),
        ))
    }

    /// Assembles all blocks seen so far, in stream order: one block per seen
    /// index, except that max-token truncation drops tool calls that cannot be
    /// executed safely; an open block assembles from its accumulated deltas (an
    /// unknown block type never closed by `block-end` is an error).
    pub fn blocks(&self) -> Result<Vec<ContentBlock>, IncompleteBlockError> {
        Ok(self.assembled()?.0)
    }

    /// Assembles the prefix an interrupted stream can safely finalize: closed
    /// and open text/reasoning blocks with non-whitespace content, in stream
    /// order. Tool calls are omitted because interruption precedes dispatch;
    /// retaining one would require a fabricated result. Open unknown blocks are
    /// also omitted.
    pub fn interrupted_blocks(&self) -> Vec<ContentBlock> {
        self.order
            .iter()
            .filter_map(|&index| {
                let partial = self.partials.get(&index)?;
                let block_type = partial
                    .block
                    .as_ref()
                    .map(block_type_tag)
                    .unwrap_or(partial.block_type.as_str());
                if block_type != "text" && block_type != "reasoning" {
                    return None;
                }
                self.assemble(index).ok()
            })
            .filter(|block| match block {
                ContentBlock::Text { text } | ContentBlock::Reasoning { text } => {
                    !text.trim().is_empty()
                }
                _ => false,
            })
            .collect()
    }

    /// Usage from the `usage` chunk; `None` until one arrives.
    pub fn usage(&self) -> Option<&TokenUsage> {
        self.usage.as_ref()
    }

    /// Finish reason from the `finish` chunk; `stop` when the stream ended
    /// without one.
    pub fn finish(&self) -> FinishReason {
        self.finish.clone().unwrap_or(FinishReason::Stop)
    }

    /// Replay metadata from the terminal finish chunk, if any, with per-block
    /// entries pruned in step with [`BlockAssembler::blocks`]. `None` when the
    /// envelope's entries do not align with the emitted blocks.
    pub fn replay_state(&self) -> Option<ReplayEnvelope> {
        self.assembled().ok()?.1
    }

    /// The assembled assistant message over [`BlockAssembler::blocks`] (same
    /// open-block assembly rules), with a fresh message id and provider/model
    /// attribution.
    pub fn message(
        &self,
        provider: &str,
        model: &str,
        replay_state: Option<serde_json::Value>,
    ) -> Result<AssistantMessage, IncompleteBlockError> {
        Ok(AssistantMessage {
            role: AssistantRole::Expected,
            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
            content: self.blocks()?,
            source: ModelMessageSource {
                kind: ModelSourceKind::Expected,
                provider: provider.to_string(),
                model: model.to_string(),
                replay_state,
            },
        })
    }
}

/// The `type` tag of a known content block; unknown blocks keep their raw tag.
fn block_type_tag(block: &ContentBlock) -> &str {
    match block {
        ContentBlock::Text { .. } => "text",
        ContentBlock::Reasoning { .. } => "reasoning",
        ContentBlock::Image { .. } => "image",
        ContentBlock::File { .. } => "file",
        ContentBlock::ToolCall { .. } => "tool-call",
        ContentBlock::ToolAddition { .. } => "tool-addition",
        ContentBlock::ToolRemoval { .. } => "tool-removal",
        ContentBlock::Unknown(value) => value.get("type").and_then(|v| v.as_str()).unwrap_or(""),
    }
}
