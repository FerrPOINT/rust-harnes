use dsh_protocol::llm::LlmCallConfig;
use dsh_protocol::message::{ContentBlock, Message, TokenUsage};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{LlmError, codes};
use crate::provider::LlmRequest;

pub const HUB_REPLAY_FORMAT: &str = "fleet-hub-chat/v1";
pub(super) const DIRECT_REPLAY_FORMAT: &str = "chat-completions/v1";

/// Selects the Chat Completions fields understood by the serving transport.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChatTransport {
    /// Fleet callback, with typed AI Hub reasoning and a server-owned budget.
    SignedHub,
    /// The installed direct provider. DeepSeek uses its own token and effort fields.
    Direct { deepseek: bool },
}

/// Render history and available function tools in the Chat Completions format.
pub fn invocation(
    config: &LlmCallConfig,
    request: &LlmRequest,
    transport: ChatTransport,
) -> Result<Value, LlmError> {
    let signed = transport == ChatTransport::SignedHub;
    let mut messages = Vec::new();
    if let Some(system) = request
        .system
        .as_deref()
        .filter(|system| !system.is_empty())
    {
        messages.push(json!({"role":"system","content":system}));
    }
    for message in &request.messages {
        let content = text_blocks(message.content(), matches!(message, Message::Assistant(_)))?;
        let entry = match message {
            Message::System(_) => json!({"role":"system","content":content}),
            Message::Developer(_) => json!({
                "role": if signed { "developer" } else { "system" },
                "content": content,
            }),
            Message::User(_) => json!({"role":"user","content":content}),
            Message::Tool(tool) => {
                json!({"role":"tool","content":content,"tool_call_id":tool.tool_call_id})
            }
            Message::Assistant(assistant) => {
                let calls: Vec<_> = assistant.content.iter().filter_map(|block| match block {
                    ContentBlock::ToolCall { id, name, arguments } => {
                        Some(json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments}}))
                    }
                    _ => None,
                }).collect();
                if content.is_empty() && calls.is_empty() {
                    continue;
                }
                let mut entry = json!({"role":"assistant","content":if content.is_empty() {None} else {Some(content)}});
                if !calls.is_empty() {
                    entry["tool_calls"] = json!(calls);
                }
                if assistant.source.provider == config.provider
                    && assistant.source.model == config.model
                    && let Some(replay) = &assistant.source.replay_state
                {
                    let response = &replay["response"];
                    let format = response["format"].as_str();
                    if signed
                        && format == Some(HUB_REPLAY_FORMAT)
                        && let Some(items) = response["reasoning_items"].as_array()
                    {
                        entry["reasoning_items"] = json!(items);
                    }
                    if !signed
                        && format == Some(DIRECT_REPLAY_FORMAT)
                        && let Some(reasoning) = response["reasoning_content"].as_str()
                    {
                        entry["reasoning_content"] = json!(reasoning);
                    }
                }
                entry
            }
        };
        messages.push(entry);
    }
    let mut invocation = json!({"model":config.model,"messages":messages,"stream":!signed});
    if let Some(effort) = &config.reasoning_effort {
        let effort = match (transport, effort.as_str()) {
            (ChatTransport::Direct { .. }, "off") => "none",
            (ChatTransport::Direct { deepseek: false }, "max") => "xhigh",
            (_, effort) => effort,
        };
        invocation["reasoning_effort"] = json!(effort);
    }
    if let Some(temperature) = config.temperature {
        invocation["temperature"] = json!(temperature);
    }
    if let ChatTransport::Direct { deepseek } = transport {
        invocation["stream_options"] = json!({"include_usage":true});
        if let Some(max_tokens) = config.max_tokens {
            let key = if deepseek {
                "max_tokens"
            } else {
                "max_completion_tokens"
            };
            invocation[key] = json!(max_tokens);
        }
        if let Some(stop) = &config.stop {
            invocation["stop"] = json!(stop);
        }
    }
    if let Some(tools) = request.tools.as_ref().filter(|tools| !tools.is_empty()) {
        invocation["tools"] =
            json!(tools.iter().map(|tool| {
            json!({"type":"function","function":{
                "name":tool.name,"description":tool.description,"parameters":tool.parameters
            }})
        }).collect::<Vec<_>>());
    }
    Ok(invocation)
}

fn text_blocks(blocks: &[ContentBlock], assistant: bool) -> Result<String, LlmError> {
    let mut pieces = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => pieces.push(text.as_str()),
            ContentBlock::Reasoning { .. } | ContentBlock::ToolCall { .. } if assistant => {}
            ContentBlock::ToolAddition { .. } | ContentBlock::ToolRemoval { .. } => {}
            _ => {
                return Err(LlmError::new(
                    "The installed Chat Completions model accepts text and function calls",
                    codes::UNSUPPORTED_CONTENT,
                ));
            }
        }
    }
    Ok(pieces.join("\n\n"))
}

/// Token counts returned by the Chat Completions protocol.
#[derive(Deserialize)]
pub struct ChatUsage {
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    prompt_tokens_details: Option<Cached>,
    prompt_cache_hit_tokens: Option<i64>,
    completion_tokens_details: Option<OutputDetails>,
}

#[derive(Deserialize)]
struct Cached {
    cached_tokens: Option<i64>,
}

#[derive(Deserialize)]
struct OutputDetails {
    reasoning_tokens: Option<i64>,
}

impl ChatUsage {
    /// Convert inclusive provider counters to the harness's separate buckets.
    pub fn into_token_usage(self) -> Option<TokenUsage> {
        let cache = self
            .prompt_tokens_details
            .and_then(|details| details.cached_tokens)
            .or(self.prompt_cache_hit_tokens);
        let cached = cache.unwrap_or(0);
        let reasoning = self
            .completion_tokens_details
            .and_then(|details| details.reasoning_tokens);
        if ![
            self.prompt_tokens,
            self.completion_tokens,
            self.total_tokens,
            cached,
            reasoning.unwrap_or(0),
        ]
        .into_iter()
        .all(|count| (0..=9_007_199_254_740_991).contains(&count))
            || cached > self.prompt_tokens
            || reasoning.is_some_and(|count| count > self.completion_tokens)
        {
            return None;
        }
        Some(TokenUsage {
            input_tokens: self.prompt_tokens - cached,
            output_tokens: self.completion_tokens,
            total_tokens: Some(self.total_tokens),
            cache_read_tokens: cache,
            cache_write_tokens: None,
            reasoning_tokens: reasoning,
        })
    }
}
