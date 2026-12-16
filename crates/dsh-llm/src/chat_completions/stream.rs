use std::collections::{BTreeMap, BTreeSet};

use dsh_protocol::ids::ToolCallId;
use dsh_protocol::llm::{FinishReason, ReplayEnvelope, StreamChunk};
use dsh_protocol::message::{ContentBlock, TokenUsage};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{LlmError, codes};

use super::wire::{ChatUsage, DIRECT_REPLAY_FORMAT};

const REASONING: i64 = 0;
const TEXT: i64 = 1;
const FIRST_TOOL: i64 = 2;

#[derive(Deserialize)]
struct Chunk {
    object: String,
    choices: Vec<Choice>,
    usage: Option<ChatUsage>,
}

#[derive(Deserialize)]
struct Choice {
    index: u32,
    finish_reason: Option<String>,
    delta: Delta,
}

#[derive(Deserialize)]
struct Delta {
    role: Option<String>,
    content: Option<String>,
    reasoning_content: Option<String>,
    refusal: Option<String>,
    tool_calls: Option<Vec<ToolDelta>>,
}

#[derive(Deserialize)]
struct ToolDelta {
    index: u32,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: FunctionDelta,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

struct ToolCall {
    id: ToolCallId,
    name: String,
    arguments: String,
}

#[derive(Default)]
pub(super) struct ChatStream {
    reasoning: Option<String>,
    text: String,
    tools: BTreeMap<u32, ToolCall>,
    ids: BTreeSet<String>,
    usage: Option<TokenUsage>,
    finish: Option<FinishReason>,
}

impl ChatStream {
    pub(super) fn push(&mut self, value: Value) -> Result<Vec<StreamChunk>, LlmError> {
        let chunk: Chunk = serde_json::from_value(value).map_err(|_| malformed())?;
        if chunk.object != "chat.completion.chunk" || chunk.choices.len() > 1 {
            return Err(malformed());
        }
        if let Some(usage) = chunk.usage {
            self.usage = Some(usage.into_token_usage().ok_or_else(malformed)?);
        }
        let Some(choice) = chunk.choices.into_iter().next() else {
            return Ok(Vec::new());
        };
        let delta = choice.delta;
        if choice.index != 0
            || self.finish.is_some()
            || delta
                .role
                .as_deref()
                .is_some_and(|role| role != "assistant")
        {
            return Err(malformed());
        }
        if choice.finish_reason.as_deref() == Some("content_filter")
            || delta
                .refusal
                .as_deref()
                .is_some_and(|text| !text.is_empty())
        {
            return Err(LlmError::new(
                "The provider refused this completion",
                codes::CONTENT_REFUSED,
            ));
        }
        let mut output = Vec::new();
        if let Some(text) = delta.reasoning_content {
            let reasoning = self.reasoning.get_or_insert_with(String::new);
            if !text.is_empty() {
                if reasoning.is_empty() {
                    output.push(start(REASONING, "reasoning"));
                }
                reasoning.push_str(&text);
                output.push(StreamChunk::ReasoningDelta {
                    index: REASONING,
                    text,
                });
            }
        }
        if let Some(text) = delta.content.filter(|text| !text.is_empty()) {
            if self.text.is_empty() {
                output.push(start(TEXT, "text"));
            }
            self.text.push_str(&text);
            output.push(StreamChunk::TextDelta { index: TEXT, text });
        }
        for delta in delta.tool_calls.into_iter().flatten() {
            self.tool_delta(delta, &mut output)?;
        }
        self.finish = match choice.finish_reason.as_deref() {
            None => None,
            Some("stop") if self.tools.is_empty() => Some(FinishReason::Stop),
            Some("tool_calls") if !self.tools.is_empty() => Some(FinishReason::ToolCalls),
            Some("length") => Some(FinishReason::MaxTokens),
            _ => return Err(malformed()),
        };
        Ok(output)
    }

    fn tool_delta(
        &mut self,
        delta: ToolDelta,
        output: &mut Vec<StreamChunk>,
    ) -> Result<(), LlmError> {
        use std::collections::btree_map::Entry;

        if delta.kind.as_deref().is_some_and(|kind| kind != "function") {
            return Err(malformed());
        }
        let (tool, name) = match self.tools.entry(delta.index) {
            Entry::Vacant(slot) => {
                let id = delta.id.filter(|id| !id.is_empty()).ok_or_else(malformed)?;
                let name = delta
                    .function
                    .name
                    .filter(|name| !name.is_empty())
                    .ok_or_else(malformed)?;
                if !self.ids.insert(id.clone()) {
                    return Err(malformed());
                }
                (
                    slot.insert(ToolCall {
                        id: ToolCallId::new(id),
                        name: name.clone(),
                        arguments: String::new(),
                    }),
                    Some(name),
                )
            }
            Entry::Occupied(slot) => {
                let tool = slot.into_mut();
                if delta.id.as_deref().is_some_and(|id| id != tool.id.as_str())
                    || delta
                        .function
                        .name
                        .as_deref()
                        .is_some_and(|name| name != tool.name)
                {
                    return Err(malformed());
                }
                (tool, None)
            }
        };
        let arguments_delta = delta.function.arguments.unwrap_or_default();
        tool.arguments.push_str(&arguments_delta);
        let index = FIRST_TOOL + i64::from(delta.index);
        if name.is_some() {
            output.push(start(index, "tool-call"));
        }
        output.push(StreamChunk::ToolCallDelta {
            index,
            id: tool.id.clone(),
            name,
            arguments_delta,
        });
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Vec<StreamChunk>, LlmError> {
        let reason = self.finish.ok_or_else(incomplete)?;
        let mut output = Vec::new();
        let mut end = |index, block| {
            output.push(StreamChunk::BlockEnd {
                index,
                block: Box::new(block),
            })
        };
        if let Some(text) = self.reasoning.as_ref().filter(|text| !text.is_empty()) {
            end(REASONING, ContentBlock::Reasoning { text: text.clone() });
        }
        if !self.text.is_empty() {
            end(TEXT, ContentBlock::Text { text: self.text });
        }
        for (index, tool) in self.tools {
            end(
                FIRST_TOOL + i64::from(index),
                ContentBlock::ToolCall {
                    id: tool.id,
                    name: tool.name,
                    arguments: tool.arguments,
                },
            );
        }
        if let Some(usage) = self.usage {
            output.push(StreamChunk::Usage { usage });
        }
        output.push(StreamChunk::Finish {
            reason,
            replay_state: self.reasoning.map(|text| ReplayEnvelope {
                response: json!({"format":DIRECT_REPLAY_FORMAT,"reasoning_content":text}),
                blocks: None,
            }),
        });
        Ok(output)
    }
}

fn start(index: i64, kind: &str) -> StreamChunk {
    StreamChunk::BlockStart {
        index,
        block_type: kind.to_owned(),
    }
}

pub(super) fn malformed() -> LlmError {
    LlmError::new(
        "Invalid Chat Completions stream event",
        codes::MALFORMED_RESPONSE,
    )
}

pub(super) fn incomplete() -> LlmError {
    LlmError::new(
        "Chat Completions stream ended before its terminal event",
        codes::STREAM_CLOSED,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BlockAssembler;

    fn response(delta: Value, finish: Option<&str>) -> Value {
        json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    }

    #[test]
    fn merges_interleaved_function_arguments_and_retains_reasoning_and_usage() {
        let mut stream = ChatStream::default();
        let mut assembler = BlockAssembler::new();
        for value in [
            response(
                json!({"role":"assistant","reasoning_content":"think "}),
                None,
            ),
            response(
                json!({"reasoning_content":"again", "tool_calls":[
                    {"index":0,"id":"first","type":"function","function":{"name":"skill","arguments":"{\"name\":"}},
                    {"index":1,"id":"second","type":"function","function":{"name":"read","arguments":"{\"path\":"}},
                ]}),
                None,
            ),
            response(
                json!({"tool_calls":[
                    {"index":1,"function":{"arguments":"\"README.md\"}"}},
                    {"index":0,"function":{"arguments":"\"fixture\"}"}},
                ]}),
                Some("tool_calls"),
            ),
            json!({"object":"chat.completion.chunk","choices":[],
                "usage":{"prompt_tokens":12,"completion_tokens":8,"total_tokens":20,"prompt_cache_hit_tokens":3}}),
        ] {
            for chunk in stream.push(value).unwrap() {
                assembler.push(&chunk);
            }
        }
        let terminal = stream.finish().unwrap();
        assert!(matches!(terminal.last(), Some(StreamChunk::Finish {
            reason: FinishReason::ToolCalls, replay_state: Some(replay),
        }) if replay.response["reasoning_content"] == "think again"));
        assert!(matches!(&terminal[3], StreamChunk::Usage { usage }
            if usage.input_tokens == 9 && usage.cache_read_tokens == Some(3)));
        for chunk in &terminal {
            assembler.push(chunk);
        }
        let blocks = assembler.blocks().unwrap();
        assert!(matches!(&blocks[0], ContentBlock::Reasoning { text } if text == "think again"));
        assert!(
            matches!(&blocks[1], ContentBlock::ToolCall { id, arguments, .. }
            if id.as_str() == "first" && arguments == r#"{"name":"fixture"}"#)
        );
        assert!(
            matches!(&blocks[2], ContentBlock::ToolCall { id, arguments, .. }
            if id.as_str() == "second" && arguments == r#"{"path":"README.md"}"#)
        );
    }

    #[test]
    fn rejects_missing_finish_foreign_tool_identity_and_refused_content() {
        let mut stream = ChatStream::default();
        assert_eq!(
            stream
                .push(response(json!({"refusal":"blocked"}), None))
                .unwrap_err()
                .code(),
            codes::CONTENT_REFUSED
        );
        assert_eq!(
            stream
                .push(response(
                    json!({"tool_calls":[
                        {"index":0,"id":"same","function":{"name":"skill"}},
                        {"index":1,"id":"same","function":{"name":"read"}},
                    ]}),
                    None
                ))
                .unwrap_err()
                .code(),
            codes::MALFORMED_RESPONSE
        );
        assert_eq!(stream.finish().unwrap_err().code(), codes::STREAM_CLOSED);
    }
}
