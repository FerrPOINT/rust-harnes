//! Map system snapshots, tool changes, and conversation turns to Messages
//! using the configured route capability
//! (`packages/llm/llm-deepseek/src/serialize.ts`).
//!
//! Prepared image bytes enter vision messages; already offloaded occurrences
//! render a stable text reference.

use serde_json::{Map, Value};

use dsh_protocol::llm::{LlmCallConfig, ToolSchema};
use dsh_protocol::message::{AssistantMessage, ContentBlock, Message};

use crate::deepseek::config::{DeepSeekOptions, SystemPromptUpdate, ThinkingPolicy};
use crate::deepseek::images::{PreparedImages, supports_images};
use crate::deepseek::replay::{content_type_tag, read_replay};
use crate::deepseek::wire::{
    WireBlock, WireEffort, WireMessage, WireOutputConfig, WireRequest, WireRole, WireThinking,
    WireThinkingType, WireTool, WireToolReference, WireToolReferenceKind,
};
use crate::error::{LlmError, codes};
use crate::provider::LlmRequest;

fn unsupported(detail: impl Into<String>) -> LlmError {
    LlmError::new(
        format!("DeepSeek Messages cannot represent {}", detail.into()),
        codes::UNSUPPORTED_CONTENT,
    )
}

/// Historical arguments that Messages cannot represent use empty input;
/// durable content stays unchanged (`toolInput`).
fn tool_input(raw: &str) -> Map<String, Value> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Serializes one assistant message, attaching native thinking signatures from
/// validated replay metadata.
fn assistant(message: &AssistantMessage, model: &str) -> Result<Vec<WireBlock>, LlmError> {
    let replay = read_replay(message, model);
    let mut blocks = Vec::new();
    for (index, block) in message.content.iter().enumerate() {
        match block {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    blocks.push(WireBlock::Text { text: text.clone() });
                }
            }
            ContentBlock::Reasoning { text } => {
                let signature = replay
                    .as_ref()
                    .and_then(|blocks| blocks.get(index))
                    .and_then(|block| block.signature.clone());
                blocks.push(WireBlock::Thinking {
                    thinking: text.clone(),
                    signature,
                });
            }
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } => blocks.push(WireBlock::ToolUse {
                id: id.as_str().to_string(),
                name: name.clone(),
                input: tool_input(arguments),
            }),
            other => {
                return Err(unsupported(format!(
                    "assistant content {}",
                    content_type_tag(other)
                )));
            }
        }
    }
    Ok(blocks)
}

/// Serializes user/tool-result content: text passes, reasoning and tool-call
/// blocks are omitted, everything else is unrepresentable.
fn input(
    blocks: &[ContentBlock],
    images: &PreparedImages,
    vision: bool,
) -> Result<Vec<WireBlock>, LlmError> {
    let mut out = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    out.push(WireBlock::Text { text: text.clone() });
                }
            }
            ContentBlock::Reasoning { .. } | ContentBlock::ToolCall { .. } => {}
            ContentBlock::Image { attachment, .. } if !vision => {
                let id = attachment.attachment_id.as_str();
                let short: String = id
                    .strip_prefix("sha256:")
                    .unwrap_or(id)
                    .chars()
                    .take(8)
                    .collect();
                out.push(WireBlock::Text {
                    text: format!("[image omitted because this model accepts text only; attachment sha256:{short}]"),
                });
            }
            ContentBlock::Image {
                attachment,
                offloaded: Some(true),
            } => {
                let id = &attachment.attachment_id;
                let identity = match &attachment.name {
                    Some(name) => format!("{} ({id})", serde_json::Value::String(name.clone())),
                    None => id.to_string(),
                };
                out.push(WireBlock::Text {
                    text: format!("[image omitted to fit request image limits; {identity}. No local normalized image path is available; ask the user to attach it again if needed.]"),
                });
            }
            ContentBlock::Image { attachment, .. } => {
                let source = images
                    .get(attachment)
                    .ok_or_else(|| unsupported("user/tool-result content image"))?
                    .clone();
                out.push(WireBlock::Image { source });
            }
            other => {
                return Err(unsupported(format!(
                    "user/tool-result content {}",
                    content_type_tag(other)
                )));
            }
        }
    }
    Ok(out)
}

/// Extracts and joins only text blocks in content order, trimming each and
/// omitting blocks left empty (`extractTextContent` with `trim`).
fn extract_text_content(content: &[ContentBlock], separator: &str) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.trim()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

/// Moves accumulated system updates after the preceding user/tool-result turn
/// (`flushSystemUpdates`). Harness admits system updates before user input;
/// Messages places the same update after that turn and before the next
/// assistant.
fn flush_system_updates(
    messages: &mut Vec<WireMessage>,
    updates: &mut Vec<WireMessage>,
) -> Result<(), LlmError> {
    if updates.is_empty() {
        return Ok(());
    }
    if messages.last().map(|message| message.role) != Some(WireRole::User) {
        return Err(unsupported(
            "system update without a preceding user or tool-result turn",
        ));
    }
    messages.append(updates);
    Ok(())
}

/// Serializes one complete request (`serialize`).
///
/// `config` is the prepared call config (adapter defaults already
/// materialized); `request` carries the messages, optional one-shot system
/// prompt, and tool declarations.
pub fn serialize(
    config: &LlmCallConfig,
    options: &DeepSeekOptions,
    request: &LlmRequest,
    images: &PreparedImages,
) -> Result<WireRequest, LlmError> {
    let model = options.models.iter().find(|entry| entry.id == config.model);
    let in_history =
        model.and_then(|entry| entry.system_prompt_update) == Some(SystemPromptUpdate::InHistory);
    let vision = supports_images(options, &config.model);

    let mut messages: Vec<WireMessage> = Vec::new();
    let mut history_system: Option<String> = None;
    let mut system_updates: Vec<WireMessage> = Vec::new();

    for message in &request.messages {
        if let Message::Developer(developer) = message {
            let mut content = Vec::new();
            for block in &developer.content {
                match block {
                    ContentBlock::Text { text } => {
                        if !text.is_empty() {
                            content.push(WireBlock::Text { text: text.clone() });
                        }
                    }
                    ContentBlock::ToolAddition { tool_name } => {
                        content.push(WireBlock::ToolAddition {
                            tool: WireToolReference {
                                kind: WireToolReferenceKind::ToolReference,
                                name: tool_name.clone(),
                            },
                        });
                    }
                    ContentBlock::ToolRemoval { tool_name } => {
                        content.push(WireBlock::ToolRemoval {
                            tool: WireToolReference {
                                kind: WireToolReferenceKind::ToolReference,
                                name: tool_name.clone(),
                            },
                        });
                    }
                    other => {
                        return Err(unsupported(format!(
                            "developer content {}",
                            content_type_tag(other)
                        )));
                    }
                }
            }
            if !content.is_empty() {
                system_updates.push(WireMessage {
                    role: WireRole::System,
                    content,
                });
            }
            continue;
        }
        let content_blocks: &[ContentBlock] = match message {
            Message::System(message) => &message.content,
            Message::Developer(_) => continue, // handled above
            Message::User(message) => &message.content,
            Message::Assistant(message) => &message.content,
            Message::Tool(message) => &message.content,
        };
        if content_blocks.iter().any(|block| {
            matches!(
                block,
                ContentBlock::ToolAddition { .. } | ContentBlock::ToolRemoval { .. }
            )
        }) {
            return Err(unsupported("tool-change blocks outside developer messages"));
        }
        if let Message::System(system) = message {
            if content_blocks
                .iter()
                .any(|block| !matches!(block, ContentBlock::Text { .. }))
            {
                return Err(unsupported("non-text system message"));
            }
            let text = extract_text_content(&system.content, "\n\n");
            if text.is_empty() {
                continue;
            }
            if in_history && !messages.is_empty() {
                system_updates.push(WireMessage {
                    role: WireRole::System,
                    content: vec![WireBlock::Text { text }],
                });
            } else {
                history_system = Some(match history_system {
                    Some(existing) => format!("{existing}\n\n{text}"),
                    None => text,
                });
            }
            continue;
        }
        let (wire_role, content) = match message {
            Message::Assistant(assistant_message) => {
                let content = assistant(assistant_message, &config.model)?;
                (WireRole::Assistant, content)
            }
            Message::Tool(tool) => (
                WireRole::User,
                vec![WireBlock::ToolResult {
                    tool_use_id: tool.tool_call_id.as_str().to_string(),
                    content: input(&tool.content, images, vision)?,
                    is_error: tool.is_error,
                }],
            ),
            Message::User(user) => (WireRole::User, input(&user.content, images, vision)?),
            Message::System(_) | Message::Developer(_) => continue, // handled above
        };
        if matches!(message, Message::User(_) | Message::Assistant(_)) && content.is_empty() {
            continue;
        }
        if wire_role == WireRole::Assistant {
            flush_system_updates(&mut messages, &mut system_updates)?;
        }
        match messages.last_mut() {
            Some(previous) if previous.role == wire_role => previous.content.extend(content),
            _ => messages.push(WireMessage {
                role: wire_role,
                content,
            }),
        }
    }
    flush_system_updates(&mut messages, &mut system_updates)?;

    // Tool calls must pair with immediate results; user turns carry results
    // first.
    let mut pending: Vec<String> = Vec::new();
    for message in &mut messages {
        match message.role {
            WireRole::Assistant => {
                let calls: Vec<String> = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        WireBlock::ToolUse { id, .. } => Some(id.clone()),
                        _ => None,
                    })
                    .collect();
                let unique: std::collections::HashSet<_> = calls.iter().collect();
                if unique.len() != calls.len() {
                    return Err(LlmError::new(
                        "DeepSeek Messages duplicate tool call id",
                        codes::INVALID_REQUEST,
                    ));
                }
                pending = calls;
            }
            WireRole::User => {
                let mut results = Vec::new();
                let mut rest = Vec::new();
                for block in std::mem::take(&mut message.content) {
                    match block {
                        WireBlock::ToolResult { .. } => results.push(block),
                        _ => rest.push(block),
                    }
                }
                for block in &results {
                    if let WireBlock::ToolResult { tool_use_id, .. } = block {
                        let Some(position) = pending.iter().position(|id| id == tool_use_id) else {
                            return Err(LlmError::new(
                                "DeepSeek Messages tool result has no matching call",
                                codes::INVALID_REQUEST,
                            ));
                        };
                        pending.remove(position);
                    }
                }
                if !pending.is_empty() {
                    return Err(LlmError::new(
                        "DeepSeek Messages tool calls need immediate results",
                        codes::INVALID_REQUEST,
                    ));
                }
                results.extend(rest);
                message.content = results;
            }
            WireRole::System => {}
        }
    }
    if !pending.is_empty() {
        return Err(LlmError::new(
            "DeepSeek Messages history ends with unresolved tools",
            codes::INVALID_REQUEST,
        ));
    }

    let effort = match &config.reasoning_effort {
        Some(effort) => effort.as_str().to_string(),
        None => match options.defaults.reasoning_effort {
            Some(effort) => effort.as_str().to_string(),
            None => {
                if options.defaults.thinking == Some(ThinkingPolicy::Disabled) {
                    "off".to_string()
                } else {
                    "high".to_string()
                }
            }
        },
    };
    if !matches!(effort.as_str(), "off" | "low" | "high" | "max")
        || (options.defaults.thinking == Some(ThinkingPolicy::Disabled) && effort != "off")
    {
        return Err(LlmError::new(
            format!("DeepSeek Messages does not support reasoning effort {effort}"),
            codes::UNSUPPORTED_REASONING_EFFORT,
        ));
    }
    let system = [request.system.clone(), history_system]
        .into_iter()
        .flatten()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(WireRequest {
        model: config.model.clone(),
        stream: true,
        max_tokens: config
            .max_tokens
            .or(model.and_then(|entry| entry.max_tokens))
            .unwrap_or(options.max_tokens),
        thinking: WireThinking {
            kind: if effort == "off" {
                WireThinkingType::Disabled
            } else {
                WireThinkingType::Enabled
            },
        },
        output_config: match effort.as_str() {
            "off" => None,
            "low" => Some(WireOutputConfig {
                effort: WireEffort::Low,
            }),
            "max" => Some(WireOutputConfig {
                effort: WireEffort::Max,
            }),
            _ => Some(WireOutputConfig {
                effort: WireEffort::High,
            }),
        },
        system: (!system.is_empty()).then_some(system),
        temperature: config.temperature,
        stop_sequences: config.stop.clone(),
        tools: request.tools.as_ref().map(|tools| {
            tools
                .iter()
                .map(|tool: &ToolSchema| WireTool {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.parameters.clone(),
                    defer_loading: tool.defer_loading.filter(|defer| *defer),
                })
                .collect()
        }),
        messages,
    })
}
