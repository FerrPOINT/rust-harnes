//! Execution-local outcome of one tool call (`ToolExecutionResult`).
//!
//! Port of `ToolExecutionSuccess`/`ToolExecutionFailure` from
//! `packages/core/tools/src/contracts.ts`. The canonical `value` is
//! execution-local: durable events persist only `content`, the structured
//! `error` identity, and `meta` — replay reproduces presentation but cannot
//! reconstruct canonical intermediate values.

use dsh_protocol::events::ToolError as ToolErrorInfo;
use dsh_protocol::ids::{MessageId, ToolCallId};
use dsh_protocol::message::{
    ContentBlock, ToolMessageSource, ToolResultMessage, ToolRole, ToolSourceKind, UserMessage,
};
use serde_json::Value;

use crate::error::ToolFailure;

/// Successful canonical tool execution, including its model projection.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolExecutionSuccess {
    /// Execution-local canonical value; deliberately omitted from durable events.
    pub value: Value,
    /// Model-facing content blocks (the rendered projection).
    pub content: Vec<ContentBlock>,
    /// Tool-owned presentation metadata, when the tool declares a projector.
    pub meta: Option<Value>,
    /// Context deferred to after the durable `tool/result`.
    pub additional_contexts: Vec<UserMessage>,
    /// The agent loop stops after committing this successful result batch.
    pub concludes_turn: bool,
}

/// Failed canonical tool execution; failures never carry a successful value.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolExecutionFailure {
    /// Canonical failure detail.
    pub error: ToolFailure,
    /// Model-facing content blocks (the rendered error text).
    pub content: Vec<ContentBlock>,
    /// Tool-owned presentation metadata, when present.
    pub meta: Option<Value>,
    /// Context deferred to after the durable `tool/result`.
    pub additional_contexts: Vec<UserMessage>,
}

/// The discriminated, execution-local outcome of one tool call.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolExecutionResult {
    /// The call succeeded.
    Success(ToolExecutionSuccess),
    /// The call failed.
    Failure(ToolExecutionFailure),
}

impl ToolExecutionResult {
    /// A success result with rendered content and no metadata or context.
    pub fn success(value: Value, content: Vec<ContentBlock>) -> Self {
        Self::Success(ToolExecutionSuccess {
            value,
            content,
            meta: None,
            additional_contexts: Vec::new(),
            concludes_turn: false,
        })
    }

    /// An error result whose model-facing content is the `Error: `-enveloped
    /// failure message — the exact shape golden `tool/result` rows record.
    pub fn failure(error: ToolFailure) -> Self {
        let content = error_content(&error.message);
        Self::Failure(ToolExecutionFailure {
            error,
            content,
            meta: None,
            additional_contexts: Vec::new(),
        })
    }

    /// Whether the call failed.
    pub fn is_error(&self) -> bool {
        matches!(self, Self::Failure(_))
    }

    /// The model-facing content blocks.
    pub fn content(&self) -> &[ContentBlock] {
        match self {
            Self::Success(success) => &success.content,
            Self::Failure(failure) => &failure.content,
        }
    }

    /// The canonical value (successes only).
    pub fn value(&self) -> Option<&Value> {
        match self {
            Self::Success(success) => Some(&success.value),
            Self::Failure(_) => None,
        }
    }

    /// Tool-owned presentation metadata.
    pub fn meta(&self) -> Option<&Value> {
        match self {
            Self::Success(success) => success.meta.as_ref(),
            Self::Failure(failure) => failure.meta.as_ref(),
        }
    }

    /// Context deferred to after the durable `tool/result`.
    pub fn additional_contexts(&self) -> &[UserMessage] {
        match self {
            Self::Success(success) => &success.additional_contexts,
            Self::Failure(failure) => &failure.additional_contexts,
        }
    }

    /// Whether the agent loop stops after committing this result batch.
    pub fn concludes_turn(&self) -> bool {
        match self {
            Self::Success(success) => success.concludes_turn,
            Self::Failure(_) => false,
        }
    }

    /// The failure detail (failures only).
    pub fn error(&self) -> Option<&ToolFailure> {
        match self {
            Self::Success(_) => None,
            Self::Failure(failure) => Some(&failure.error),
        }
    }

    /// The structured error identity persisted on the durable `tool/result`
    /// event (`data.error`), present only on classified failures.
    pub fn error_info(&self) -> Option<&ToolErrorInfo> {
        self.error().and_then(|error| error.info.as_ref())
    }

    /// Replace the content blocks, preserving every other field (the
    /// post-execute `accept` content replacement and the definition's
    /// `project_content`/`finalize_content` transforms).
    pub fn with_content(self, content: Vec<ContentBlock>) -> Self {
        match self {
            Self::Success(success) => Self::Success(ToolExecutionSuccess { content, ..success }),
            Self::Failure(failure) => Self::Failure(ToolExecutionFailure { content, ..failure }),
        }
    }

    /// Replace the deferred context list (the dispatch-time merge prepends
    /// the body-deferred contexts before the result's own).
    pub fn with_contexts(self, contexts: Vec<UserMessage>) -> Self {
        match self {
            Self::Success(success) => Self::Success(ToolExecutionSuccess {
                additional_contexts: contexts,
                ..success
            }),
            Self::Failure(failure) => Self::Failure(ToolExecutionFailure {
                additional_contexts: contexts,
                ..failure
            }),
        }
    }

    /// Append contexts, preserving call order (existing first).
    pub fn with_appended_contexts(mut self, mut contexts: Vec<UserMessage>) -> Self {
        match &mut self {
            Self::Success(success) => success.additional_contexts.append(&mut contexts),
            Self::Failure(failure) => failure.additional_contexts.append(&mut contexts),
        }
        self
    }

    /// Project the durable `tool/result` message (`toolResultMessage`).
    ///
    /// Ids are owned by the session log writer; `message_id` is the id the
    /// writer assigned to this message. `isError` is always materialized, as
    /// in the golden corpus.
    pub fn to_result_message(
        &self,
        call_id: &ToolCallId,
        message_id: MessageId,
    ) -> ToolResultMessage {
        ToolResultMessage {
            role: ToolRole::default(),
            id: message_id,
            content: self.content().to_vec(),
            source: ToolMessageSource {
                kind: ToolSourceKind::default(),
                call_id: call_id.clone(),
            },
            tool_call_id: call_id.clone(),
            is_error: Some(self.is_error()),
        }
    }
}

/// The `Error: `-enveloped model-facing text of a failure message.
pub fn error_content(message: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text {
        text: format!("Error: {message}"),
    }]
}

/// Derive a failure message from post-execute `block` feedback without
/// changing its rendered blocks.
pub fn failure_message_from_content(content: &[ContentBlock]) -> String {
    let text = content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.clone(),
            other => format!("[{} content]", block_type_tag(other)),
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        "tool result blocked by post-execute policy".to_string()
    } else {
        text
    }
}

/// The wire `type` tag of a content block, for failure-message summaries.
fn block_type_tag(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text { .. } => "text".to_string(),
        ContentBlock::Reasoning { .. } => "reasoning".to_string(),
        ContentBlock::Image { .. } => "image".to_string(),
        ContentBlock::File { .. } => "file".to_string(),
        ContentBlock::ToolCall { .. } => "tool-call".to_string(),
        ContentBlock::ToolAddition { .. } => "tool-addition".to_string(),
        ContentBlock::ToolRemoval { .. } => "tool-removal".to_string(),
        ContentBlock::Unknown(value) => value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
    }
}
