//! Map text chat and typed reasoning through the AI Hub callback.

use dsh_llm::chat_completions::{ChatUsage, HUB_REPLAY_FORMAT};
use dsh_llm::error::{LlmError, codes};
use dsh_protocol::ids::ToolCallId;
use dsh_protocol::llm::{FinishReason, ReplayEnvelope, StreamChunk};
use dsh_protocol::message::ContentBlock;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Completion {
    id: String,
    object: String,
    model: String,
    choices: Vec<Choice>,
    usage: Option<ChatUsage>,
}

#[derive(Deserialize)]
struct Choice {
    index: u32,
    finish_reason: String,
    message: Assistant,
}

#[derive(Deserialize)]
struct Assistant {
    role: String,
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<Call>,
    reasoning_items: Option<Vec<ReasoningItem>>,
}

#[derive(Deserialize)]
struct Call {
    id: String,
    r#type: String,
    function: Function,
}

#[derive(Deserialize)]
struct Function {
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct ReasoningItem {
    r#type: String,
    #[serde(default)]
    summary: Vec<ReasoningText>,
    #[serde(default)]
    content: Vec<ReasoningText>,
}

#[derive(Deserialize)]
struct ReasoningText {
    r#type: String,
    text: String,
}

pub(super) fn completion(value: &Value) -> Result<Vec<StreamChunk>, LlmError> {
    let invalid = || {
        LlmError::new(
            "Fleet returned an invalid model completion",
            codes::INVALID_RESPONSE,
        )
    };
    let raw_reasoning = value["choices"][0]["message"]["reasoning_items"]
        .as_array()
        .cloned();
    let completion: Completion = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    if completion.object != "chat.completion"
        || completion.id.is_empty()
        || completion.model.is_empty()
        || completion.choices.len() != 1
    {
        return Err(invalid());
    }
    let choice = completion.choices.into_iter().next().ok_or_else(invalid)?;
    if choice.index != 0 || choice.message.role != "assistant" {
        return Err(invalid());
    }
    let message = choice.message;
    let reason = match choice.finish_reason.as_str() {
        "stop" if message.tool_calls.is_empty() => FinishReason::Stop,
        "tool_calls" if !message.tool_calls.is_empty() => FinishReason::ToolCalls,
        "length" => FinishReason::MaxTokens,
        "content_filter" => {
            return Err(LlmError::new(
                "AI Hub refused this completion",
                codes::CONTENT_REFUSED,
            ));
        }
        _ => return Err(invalid()),
    };
    let mut chunks = Vec::new();
    let mut index = 0i64;
    for item in message.reasoning_items.into_iter().flatten() {
        if item.r#type != "reasoning"
            || item
                .summary
                .iter()
                .any(|text| text.r#type != "summary_text")
            || item
                .content
                .iter()
                .any(|text| text.r#type != "reasoning_text")
        {
            return Err(invalid());
        }
        for text in item
            .summary
            .into_iter()
            .chain(item.content)
            .map(|part| part.text)
            .filter(|text| !text.is_empty())
        {
            append_block(&mut chunks, index, ContentBlock::Reasoning { text });
            index += 1;
        }
    }
    if let Some(text) = message.content.filter(|text| !text.is_empty()) {
        append_block(&mut chunks, index, ContentBlock::Text { text });
        index += 1;
    }
    let mut call_ids = std::collections::BTreeSet::new();
    for call in message.tool_calls {
        if call.r#type != "function"
            || call.id.is_empty()
            || call.function.name.is_empty()
            || !call_ids.insert(call.id.clone())
        {
            return Err(invalid());
        }
        append_block(
            &mut chunks,
            index,
            ContentBlock::ToolCall {
                id: ToolCallId::new(call.id),
                name: call.function.name,
                arguments: call.function.arguments,
            },
        );
        index += 1;
    }
    if let Some(usage) = completion.usage {
        chunks.push(StreamChunk::Usage {
            usage: usage.into_token_usage().ok_or_else(invalid)?,
        });
    }
    let replay_state = raw_reasoning.map(|items| ReplayEnvelope {
        response: json!({"format":HUB_REPLAY_FORMAT,"reasoning_items":items}),
        blocks: None,
    });
    chunks.push(StreamChunk::Finish {
        reason,
        replay_state,
    });
    Ok(chunks)
}

fn append_block(chunks: &mut Vec<StreamChunk>, index: i64, block: ContentBlock) {
    let (kind, delta) = match &block {
        ContentBlock::Text { text } => (
            "text",
            StreamChunk::TextDelta {
                index,
                text: text.clone(),
            },
        ),
        ContentBlock::Reasoning { text } => (
            "reasoning",
            StreamChunk::ReasoningDelta {
                index,
                text: text.clone(),
            },
        ),
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } => (
            "tool-call",
            StreamChunk::ToolCallDelta {
                index,
                id: id.clone(),
                name: Some(name.clone()),
                arguments_delta: arguments.clone(),
            },
        ),
        _ => return,
    };
    chunks.extend([
        StreamChunk::BlockStart {
            index,
            block_type: kind.to_owned(),
        },
        delta,
        StreamChunk::BlockEnd {
            index,
            block: Box::new(block),
        },
    ]);
}
