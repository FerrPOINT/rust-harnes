//! Translate Messages events while preserving block order and cumulative
//! usage (`packages/llm/llm-deepseek/src/translate.ts`).
//!
//! The TS generator yields chunks and throws terminal failures; this port
//! returns each event's output as a list of stream items where a terminal
//! failure is a trailing `Err` item (the provider stream closes after it).

use std::collections::HashMap;

use serde_json::Value;

use dsh_protocol::ids::ToolCallId;
use dsh_protocol::llm::{FinishReason, StreamChunk};
use dsh_protocol::message::{ContentBlock, TokenUsage};

use crate::deepseek::replay::{ReplayBlock, object, replay_state};
use crate::error::{LlmError, codes};

/// The largest exact integer of the JSON wire (`Number.isSafeInteger` bound).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// The item list one event produces (`Ok` chunks in wire order, then at most
/// one terminal `Err`).
type EventItems = Vec<Result<StreamChunk, LlmError>>;

fn malformed(detail: impl Into<String>) -> LlmError {
    LlmError::new(
        format!("DeepSeek Messages stream: {}", detail.into()),
        codes::MALFORMED_RESPONSE,
    )
}

/// Decodes a required string from provider JSON (`string`).
fn string_field(value: Option<&Value>) -> Result<String, LlmError> {
    match value.and_then(Value::as_str) {
        Some(value) => Ok(value.to_string()),
        None => Err(LlmError::new(
            "DeepSeek Messages expected a string field",
            codes::MALFORMED_RESPONSE,
        )),
    }
}

/// Reads a non-negative safe integer (`Number.isSafeInteger(value) && value >=
/// 0`), accepting the `12.0` form JSON numbers can take.
fn safe_index(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(value) = value.as_u64() {
        return (value <= MAX_SAFE_INTEGER).then_some(value as i64);
    }
    let value = value.as_f64()?;
    (value.fract() == 0.0 && value >= 0.0 && value <= MAX_SAFE_INTEGER as f64)
        .then_some(value as i64)
}

/// Renders a provider JSON value for diagnostics the way `String(value)`
/// would (only used inside failure messages).
fn display_value(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(value) => serde_json::to_string(value).unwrap_or_else(|_| "?".to_string()),
    }
}

fn block_type_tag(content: &ContentBlock) -> &'static str {
    match content {
        ContentBlock::Text { .. } => "text",
        ContentBlock::Reasoning { .. } => "reasoning",
        ContentBlock::ToolCall { .. } => "tool-call",
        _ => "unknown",
    }
}

/// One in-flight response block.
#[derive(Debug)]
struct TrackedBlock {
    /// Dense local block index (`StreamChunk::index`).
    index: i64,
    /// Accumulated block content (`text`/`reasoning`/`tool-call` only).
    content: ContentBlock,
    /// Index-aligned replay metadata.
    replay: ReplayBlock,
    /// Whether `content_block_stop` arrived.
    closed: bool,
    /// Accumulated `input_json_delta` text of a tool call.
    json: String,
}

/// Stateful translator of one Messages stream (`translate`).
#[derive(Debug)]
pub struct StreamTranslator {
    /// Blocks in local (emission) order.
    blocks: Vec<TrackedBlock>,
    /// Wire index to local position.
    by_wire: HashMap<i64, usize>,
    /// Cumulative token usage.
    usage: TokenUsage,
    /// Whether `message_start` arrived.
    started: bool,
    /// Terminal stop reason.
    reason: Option<FinishReason>,
    /// A `refusal` stop's failure, thrown after the final usage.
    refused: Option<LlmError>,
    /// Whether `message_stop` settled the stream.
    settled: bool,
    /// Requested model id stored in durable replay state.
    model: String,
}

impl StreamTranslator {
    /// A translator for one Messages stream of `model`.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            blocks: Vec::new(),
            by_wire: HashMap::new(),
            usage: TokenUsage {
                input_tokens: 0,
                output_tokens: 0,
                total_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
            },
            started: false,
            reason: None,
            refused: None,
            settled: false,
            model: model.into(),
        }
    }

    /// Applies one decoded provider event; a trailing `Err` item is terminal.
    pub fn push(&mut self, event: &Value) -> EventItems {
        match self.apply(event) {
            Ok(items) => items,
            Err(error) => vec![Err(error)],
        }
    }

    /// Ends the stream: without a settled `message_stop` the stream is closed
    /// early (`STREAM_CLOSED`).
    pub fn finish(self) -> EventItems {
        if self.settled {
            return Vec::new();
        }
        vec![Err(LlmError::new(
            "DeepSeek Messages stream ended before message_stop",
            codes::STREAM_CLOSED,
        ))]
    }

    fn apply(&mut self, event: &Value) -> Result<EventItems, LlmError> {
        let fields = object(event, codes::MALFORMED_RESPONSE)?;
        let event_type = fields.get("type").and_then(Value::as_str);
        if event_type == Some("message_start") {
            if self.started {
                return Err(malformed("duplicate message_start"));
            }
            let message = object(
                fields.get("message").unwrap_or(&Value::Null),
                codes::MALFORMED_RESPONSE,
            )?;
            self.update_usage(message.get("usage").unwrap_or(&Value::Null))?;
            self.started = true;
            return Ok(Vec::new());
        }
        if !matches!(
            event_type,
            Some(
                "content_block_start"
                    | "content_block_delta"
                    | "content_block_stop"
                    | "message_delta"
                    | "message_stop"
            )
        ) {
            // Anthropic permits additional event types; content-bearing events
            // remain validated below.
            return Ok(Vec::new());
        }
        if !self.started {
            return Err(malformed("event precedes message_start"));
        }
        match event_type {
            Some("content_block_start") => self.start_block(fields),
            Some("content_block_delta") => self.delta_block(fields),
            Some("content_block_stop") => self.stop_block(fields),
            Some("message_delta") => self.message_delta(fields),
            Some("message_stop") => self.message_stop(),
            _ => Ok(Vec::new()),
        }
    }

    /// Merges a provider usage object into the cumulative usage
    /// (`updateUsage`).
    fn update_usage(&mut self, raw: &Value) -> Result<(), LlmError> {
        let fields = object(raw, codes::MALFORMED_RESPONSE)?;
        let keys = [
            ("input_tokens", "input"),
            ("output_tokens", "output"),
            ("cache_read_input_tokens", "cache_read"),
            ("cache_creation_input_tokens", "cache_write"),
        ];
        for (wire, local) in keys {
            let Some(value) = fields.get(wire) else {
                continue;
            };
            let Some(count) = safe_index(Some(value)) else {
                return Err(malformed(format!("invalid {wire}")));
            };
            match local {
                "input" => self.usage.input_tokens = count,
                "output" => self.usage.output_tokens = count,
                "cache_read" => self.usage.cache_read_tokens = Some(count),
                _ => self.usage.cache_write_tokens = Some(count),
            }
        }
        Ok(())
    }

    fn wire_index(fields: &serde_json::Map<String, Value>) -> Result<i64, LlmError> {
        safe_index(fields.get("index")).ok_or_else(|| malformed("invalid block index"))
    }

    fn start_block(
        &mut self,
        fields: &serde_json::Map<String, Value>,
    ) -> Result<EventItems, LlmError> {
        let wire = Self::wire_index(fields)?;
        if self.by_wire.contains_key(&wire) || self.reason.is_some() {
            return Err(malformed(
                "block starts after settlement or repeats an index",
            ));
        }
        let native = object(
            fields.get("content_block").unwrap_or(&Value::Null),
            codes::MALFORMED_RESPONSE,
        )?;
        let index = self.blocks.len() as i64;
        let block = match native.get("type").and_then(Value::as_str) {
            Some("text") => TrackedBlock {
                index,
                content: ContentBlock::Text {
                    text: string_field(native.get("text"))?,
                },
                replay: ReplayBlock::text(),
                closed: false,
                json: String::new(),
            },
            Some("thinking") => TrackedBlock {
                index,
                content: ContentBlock::Reasoning {
                    text: string_field(native.get("thinking"))?,
                },
                replay: ReplayBlock::reasoning(match native.get("signature") {
                    None => None,
                    value => Some(string_field(value)?),
                }),
                closed: false,
                json: String::new(),
            },
            Some("tool_use") => {
                let id = string_field(native.get("id"))?;
                let name = string_field(native.get("name"))?;
                if id.is_empty() || name.is_empty() {
                    return Err(malformed("empty tool identity"));
                }
                let input = object(
                    native.get("input").unwrap_or(&Value::Null),
                    codes::MALFORMED_RESPONSE,
                )?;
                TrackedBlock {
                    index,
                    content: ContentBlock::ToolCall {
                        id: ToolCallId::new(id),
                        name,
                        arguments: serde_json::to_string(input)
                            .unwrap_or_else(|_| "{}".to_string()),
                    },
                    replay: ReplayBlock::tool_call(),
                    closed: false,
                    json: String::new(),
                }
            }
            other => {
                return Err(LlmError::new(
                    format!(
                        "DeepSeek Messages does not support response block {}",
                        other.unwrap_or("undefined")
                    ),
                    codes::UNSUPPORTED_CONTENT,
                ));
            }
        };
        let mut items: EventItems = vec![Ok(StreamChunk::BlockStart {
            index,
            block_type: block_type_tag(&block.content).to_string(),
        })];
        match &block.content {
            ContentBlock::Text { text } if !text.is_empty() => {
                items.push(Ok(StreamChunk::TextDelta {
                    index,
                    text: text.clone(),
                }));
            }
            ContentBlock::Reasoning { text } if !text.is_empty() => {
                items.push(Ok(StreamChunk::ReasoningDelta {
                    index,
                    text: text.clone(),
                }));
            }
            ContentBlock::ToolCall { id, name, .. } => {
                items.push(Ok(StreamChunk::ToolCallDelta {
                    index,
                    id: id.clone(),
                    name: Some(name.clone()),
                    arguments_delta: String::new(),
                }));
            }
            _ => {}
        }
        self.by_wire.insert(wire, self.blocks.len());
        self.blocks.push(block);
        Ok(items)
    }

    fn delta_block(
        &mut self,
        fields: &serde_json::Map<String, Value>,
    ) -> Result<EventItems, LlmError> {
        let wire = Self::wire_index(fields)?;
        let Some(position) = self.by_wire.get(&wire).copied() else {
            return Err(malformed("delta/stop without an open block"));
        };
        let block = &mut self.blocks[position];
        if block.closed {
            return Err(malformed("delta/stop without an open block"));
        }
        let delta = object(
            fields.get("delta").unwrap_or(&Value::Null),
            codes::MALFORMED_RESPONSE,
        )?;
        let delta_type = delta.get("type").and_then(Value::as_str);
        let index = block.index;
        let chunk = match (delta_type, &mut block.content) {
            (Some("text_delta"), ContentBlock::Text { text }) => {
                let delta_text = string_field(delta.get("text"))?;
                text.push_str(&delta_text);
                StreamChunk::TextDelta {
                    index,
                    text: delta_text,
                }
            }
            (Some("thinking_delta"), ContentBlock::Reasoning { text }) => {
                let delta_text = string_field(delta.get("thinking"))?;
                text.push_str(&delta_text);
                StreamChunk::ReasoningDelta {
                    index,
                    text: delta_text,
                }
            }
            (Some("signature_delta"), ContentBlock::Reasoning { .. }) => {
                let signature = string_field(delta.get("signature"))?;
                let existing = block.replay.signature.take().unwrap_or_default();
                block.replay.signature = Some(format!("{existing}{signature}"));
                return Ok(Vec::new());
            }
            (Some("input_json_delta"), ContentBlock::ToolCall { id, .. }) => {
                let partial = string_field(delta.get("partial_json"))?;
                block.json.push_str(&partial);
                StreamChunk::ToolCallDelta {
                    index,
                    id: id.clone(),
                    name: None,
                    arguments_delta: partial,
                }
            }
            (other, content) => {
                return Err(malformed(format!(
                    "unsupported delta {} for {}",
                    other.unwrap_or("undefined"),
                    block_type_tag(content)
                )));
            }
        };
        Ok(vec![Ok(chunk)])
    }

    fn stop_block(
        &mut self,
        fields: &serde_json::Map<String, Value>,
    ) -> Result<EventItems, LlmError> {
        let wire = Self::wire_index(fields)?;
        let Some(position) = self.by_wire.get(&wire).copied() else {
            return Err(malformed("delta/stop without an open block"));
        };
        let block = &mut self.blocks[position];
        if block.closed {
            return Err(malformed("delta/stop without an open block"));
        }
        block.closed = true;
        if let ContentBlock::ToolCall { arguments, .. } = &mut block.content
            && !block.json.is_empty()
        {
            *arguments = std::mem::take(&mut block.json);
        }
        Ok(vec![Ok(StreamChunk::BlockEnd {
            index: block.index,
            block: Box::new(block.content.clone()),
        })])
    }

    fn message_delta(
        &mut self,
        fields: &serde_json::Map<String, Value>,
    ) -> Result<EventItems, LlmError> {
        let delta = object(
            fields.get("delta").unwrap_or(&Value::Null),
            codes::MALFORMED_RESPONSE,
        )?;
        match delta.get("stop_reason") {
            Some(Value::Null) | None => {}
            Some(raw) if raw.as_str() == Some("refusal") => {
                self.refused = Some(refusal(delta.get("stop_details")));
            }
            Some(raw) => {
                self.reason = Some(match raw.as_str() {
                    Some("end_turn") | Some("stop_sequence") => FinishReason::Stop,
                    Some("tool_use") => FinishReason::ToolCalls,
                    Some("max_tokens") => FinishReason::MaxTokens,
                    _ => {
                        return Err(malformed(format!(
                            "unsupported stop reason {}",
                            display_value(Some(raw))
                        )));
                    }
                });
            }
        }
        if let Some(usage) = fields.get("usage") {
            self.update_usage(usage)?;
        }
        Ok(Vec::new())
    }

    fn message_stop(&mut self) -> Result<EventItems, LlmError> {
        self.usage.total_tokens = Some(
            self.usage.input_tokens
                + self.usage.output_tokens
                + self.usage.cache_read_tokens.unwrap_or(0)
                + self.usage.cache_write_tokens.unwrap_or(0),
        );
        self.settled = true;
        let usage = StreamChunk::Usage {
            usage: self.usage.clone(),
        };
        if let Some(refused) = self.refused.take() {
            // Tokens consumed before a refusal are billed, so report them
            // before failing.
            return Ok(vec![Ok(usage), Err(refused)]);
        }
        if self.reason.is_none() || self.blocks.iter().any(|block| !block.closed) {
            return Err(malformed(
                "message_stop without settled blocks and stop reason",
            ));
        }
        if self.blocks.is_empty() && self.reason == Some(FinishReason::Stop) {
            return Err(LlmError::new(
                "DeepSeek Messages returned no content",
                codes::EMPTY_RESPONSE,
            ));
        }
        // Truncated tool JSON is retained in the stream, then pruned by the
        // shared assembler.
        if self.reason != Some(FinishReason::MaxTokens) {
            for block in &self.blocks {
                if let ContentBlock::ToolCall {
                    name, arguments, ..
                } = &block.content
                {
                    check_tool_arguments(name, arguments)?;
                }
            }
        }
        let reason = self.reason.clone().unwrap_or(FinishReason::Stop);
        Ok(vec![
            Ok(usage),
            Ok(StreamChunk::Finish {
                reason,
                replay_state: Some(replay_state(
                    &self.model,
                    self.blocks
                        .iter()
                        .map(|block| block.replay.clone())
                        .collect(),
                )),
            }),
        ])
    }
}

/// The failure for a `refusal` stop, keeping the provider's explanation such
/// as blocked images.
fn refusal(details: Option<&Value>) -> LlmError {
    let explanation = details
        .and_then(|details| details.get("explanation"))
        .and_then(Value::as_str)
        .filter(|explanation| !explanation.is_empty());
    LlmError::new(
        match explanation {
            Some(explanation) => {
                format!("DeepSeek refused to answer under its content safety review: {explanation}")
            }
            None => "DeepSeek refused to answer under its content safety review".to_string(),
        },
        codes::CONTENT_REFUSED,
    )
}

/// Rejects completed model-generated tool arguments that are not one JSON
/// object (`checkToolArguments`).
fn check_tool_arguments(name: &str, arguments: &str) -> Result<(), LlmError> {
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(_)) => Ok(()),
        Ok(_) => Err(invalid_tool_arguments(
            name,
            arguments,
            "Tool arguments must be a JSON object".to_string(),
        )),
        Err(error) => Err(invalid_tool_arguments(name, arguments, error.to_string())),
    }
}

fn invalid_tool_arguments(name: &str, arguments: &str, problem: String) -> LlmError {
    LlmError::new(
        format!("Tool call \"{name}\": {problem}\n\nReceived arguments:\n{arguments}"),
        codes::INVALID_TOOL_ARGUMENTS,
    )
}
