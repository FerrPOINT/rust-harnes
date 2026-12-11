//! Summary framing and summarizer-input construction
//! (`@deepseek-ai/dsh-compaction-basic` `summarizer.ts` and the replay-input
//! half of `region.ts`).
//!
//! The LLM call itself belongs to the integrating loop (`dsh-loop` owns the
//! provider seam); this module owns the model-visible text: the compaction
//! instruction, the durable checkpoint framing, the safe text-only summary
//! projection, the replayed conversation prefix, and the shrink check.

use dsh_llm::meter::estimate::{ROLE_OVERHEAD, estimate_content};
use dsh_protocol::ids::SessionSeq;
use dsh_protocol::llm::ToolSchema;
use dsh_protocol::message::{ContentBlock, Message};

use crate::error::CompactionError;
use crate::surface::SurfaceNode;

/// Tag wrapping the structured summary inside the landed checkpoint node.
pub const SUMMARY_OPEN_TAG: &str = "<compacted-summary>";

/// Closing tag of [`SUMMARY_OPEN_TAG`].
pub const SUMMARY_CLOSE_TAG: &str = "</compacted-summary>";

/// The summarization directive, delivered as the FINAL user message after the
/// replayed conversation rather than as a distinct summarizer system prompt.
/// Keeping the conversation's own system prompt, tools, and message prefix in
/// front of it makes the auxiliary call a genuine prefix of the last routed
/// request, so the provider's KV cache is reused instead of invalidated.
pub const COMPACTION_INSTRUCTION: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. \
Create a handoff summary for another LLM that will resume the task.\n\
\n\
Include:\n\
- Current progress and key decisions made\n\
- Important context, constraints, or user preferences\n\
- What remains to be done (clear next steps)\n\
- Any critical data, examples, or references needed to continue\n\
\n\
Be concise, structured, and focused on helping the next LLM seamlessly continue the work.\n\
\n\
- Output only the checkpoint text: do not call any tool.\n\
- If the conversation contains an earlier <compacted-summary> block, preserve facts that are \
still true and merge newer information into this summary instead of copying it forward.\n";

/// Framing that makes the replacement user message established context.
pub const CHECKPOINT_PREAMBLE: &str = "This is an automatically generated checkpoint condensing \
an earlier span of the conversation to free up context. Treat the captured context as \
established background and build on it without restating it. Continue the task directly from \
the messages that follow, without acknowledging this checkpoint.";

/// The replayed conversation surface the summarizer condenses
/// (`SummarizationInput`). Reproducing the last routed request's system
/// prompt, tools, and leading messages verbatim lets the auxiliary call reuse
/// the provider's warm prefix cache; the trailing compaction instruction
/// (appended by the caller as the final user message) is then the only novel
/// input.
#[derive(Debug, Clone, PartialEq)]
pub struct SummarizationInput {
    /// The conversation's tool schemas, reused for prefix-cache alignment;
    /// absent when the request carried none.
    pub tools: Option<Vec<ToolSchema>>,
    /// The derived system head, when present and non-empty, followed by the
    /// shadowed region in surface order.
    pub messages: Vec<Message>,
}

/// Wrap raw summary blocks in the durable checkpoint framing
/// (`frameSummary`): preamble + open tag, the summary, the close tag.
pub fn frame_summary(summary: &[ContentBlock]) -> Vec<ContentBlock> {
    let mut framed = Vec::with_capacity(summary.len() + 2);
    framed.push(ContentBlock::Text {
        text: format!("{CHECKPOINT_PREAMBLE}\n\n{SUMMARY_OPEN_TAG}"),
    });
    framed.extend(summary.iter().cloned());
    framed.push(ContentBlock::Text {
        text: SUMMARY_CLOSE_TAG.to_owned(),
    });
    framed
}

/// Reject visual output and keep only text before synthesizing a user message
/// (`summaryText`); image output fails rather than disappearing.
///
/// # Errors
///
/// Fails loud when any block is an image.
pub fn summary_text(blocks: &[ContentBlock]) -> Result<Vec<ContentBlock>, CompactionError> {
    if blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Image { .. }))
    {
        return Err(CompactionError::Summary(
            "compaction summary cannot contain image output".to_owned(),
        ));
    }
    Ok(blocks
        .iter()
        .filter(|block| matches!(block, ContentBlock::Text { .. }))
        .cloned()
        .collect())
}

/// Whether a safe summary carries at least one non-blank text block
/// (`summarization produced no text summary content` guard).
pub fn has_summary_text(summary: &[ContentBlock]) -> bool {
    summary
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { text } if !text.trim().is_empty()))
}

/// Reconstruct the shadowed region's cacheable prefix
/// (`buildSummarizationInput`): the system prompt held by the surface node 0
/// (only when non-empty), the header's tool schemas, then the region's own
/// messages in surface order. Empty-content system/developer/assistant nodes
/// are omitted, matching `deriveMessages`. The summarizer appends only
/// [`COMPACTION_INSTRUCTION`] after this, so the call is a genuine prefix of
/// the conversation and reuses the provider's KV cache.
///
/// `shadowed_seqs` must be surface-node seqs in surface order (the
/// [`crate::range::CompactionRange::shadowed_seqs`] of the selected region);
/// seqs absent from the surface are ignored by position, mirroring the TS
/// surface-validated caller.
pub fn build_summarization_input(
    nodes: &[SurfaceNode],
    shadowed_seqs: &[SessionSeq],
    tools: Option<Vec<ToolSchema>>,
) -> SummarizationInput {
    let head = match nodes.first() {
        Some(node) => match &node.message {
            Message::System(message) if !message.content.is_empty() => Some(node.message.clone()),
            _ => None,
        },
        None => None,
    };
    let mut messages: Vec<Message> = head.into_iter().collect();
    messages.extend(
        nodes
            .iter()
            .filter(|node| shadowed_seqs.contains(&node.seq))
            .filter_map(|node| match &node.message {
                Message::System(message) if message.content.is_empty() => None,
                Message::Developer(message) if message.content.is_empty() => None,
                Message::Assistant(message) if message.content.is_empty() => None,
                message => Some(message.clone()),
            }),
    );
    SummarizationInput { tools, messages }
}

/// Heuristic price of the framed checkpoint as a user message — text-only,
/// so its fixed-heuristic price IS its route price (TS prices the checkpoint
/// with `meter.estimateMessage`).
pub fn checkpoint_tokens(checkpoint: &[ContentBlock]) -> u64 {
    (estimate_content(checkpoint) + ROLE_OVERHEAD) as u64
}

/// The shrink comparison (`framedSummaryTokenCount >= shadowedRouteTokenCount`
/// fails): does the framed replacement lower the next request's pressure.
/// Returns the framed price on success.
///
/// # Errors
///
/// Fails loud when the framed summary is not smaller than the shadowed
/// content.
pub fn validate_shrink(
    shadowed_route_tokens: u64,
    checkpoint: &[ContentBlock],
) -> Result<u64, CompactionError> {
    let framed = checkpoint_tokens(checkpoint);
    if framed >= shadowed_route_tokens {
        return Err(CompactionError::Summary(format!(
            "summary is not smaller than the shadowed content ({framed} estimated framed tokens \
             >= {shadowed_route_tokens})"
        )));
    }
    Ok(framed)
}

#[cfg(test)]
mod tests {
    use dsh_protocol::ids::{AttachmentId, MessageId, SessionSeq};
    use dsh_protocol::message::{
        ContentBlock, ImageAttachmentRef, ImageMediaType, Message, SystemMessage,
        SystemPromptSource, UserMessage,
    };

    use super::*;
    use crate::surface::SurfaceNode;

    fn text(value: &str) -> ContentBlock {
        ContentBlock::Text { text: value.into() }
    }

    fn user_node(seq: u64, value: &str) -> SurfaceNode {
        SurfaceNode::new(
            SessionSeq(seq),
            Message::User(UserMessage {
                role: Default::default(),
                id: MessageId::new(format!("m-{seq}")),
                content: vec![text(value)],
                source: dsh_protocol::message::MessageSource::User {
                    client_time_zone: None,
                    rpc_id: None,
                },
            }),
        )
    }

    fn system_node(seq: u64, value: &str) -> SurfaceNode {
        let content = if value.is_empty() {
            Vec::new()
        } else {
            vec![text(value)]
        };
        SurfaceNode::new(
            SessionSeq(seq),
            Message::System(SystemMessage {
                role: Default::default(),
                id: MessageId::new(format!("m-{seq}")),
                content,
                source: SystemPromptSource {
                    kind: Default::default(),
                    complete: None,
                    reset: None,
                    sections: None,
                },
            }),
        )
    }

    #[test]
    fn frames_the_checkpoint_with_preamble_and_tags() {
        let framed = frame_summary(&[text("summary body")]);
        assert_eq!(
            framed,
            vec![
                text(&format!("{CHECKPOINT_PREAMBLE}\n\n{SUMMARY_OPEN_TAG}")),
                text("summary body"),
                text(SUMMARY_CLOSE_TAG),
            ]
        );
    }

    #[test]
    fn instruction_ends_with_newline_and_mentions_prior_summaries() {
        assert!(COMPACTION_INSTRUCTION.ends_with('\n'));
        assert!(COMPACTION_INSTRUCTION.contains(SUMMARY_OPEN_TAG));
        assert!(COMPACTION_INSTRUCTION.starts_with("You are performing a CONTEXT CHECKPOINT"));
    }

    #[test]
    fn rejects_image_output_and_keeps_only_text() {
        let image = ContentBlock::Image {
            attachment: ImageAttachmentRef {
                attachment_id: AttachmentId::new("sha256:aa"),
                media_type: ImageMediaType::Png,
                bytes: 1,
                width: 1,
                height: 1,
                name: None,
                original_dimensions: None,
            },
            offloaded: None,
        };
        let error = summary_text(&[image]).expect_err("image output fails");
        assert!(error.to_string().contains("image output"), "{error}");

        let safe = summary_text(&[
            text("kept"),
            ContentBlock::Reasoning {
                text: "dropped".into(),
            },
        ])
        .expect("text survives");
        assert_eq!(safe, vec![text("kept")]);
    }

    #[test]
    fn builds_the_replay_prefix_with_system_head_and_region() {
        let nodes = vec![
            system_node(0, "SYSTEM"),
            user_node(1, "one"),
            user_node(2, "two"),
            user_node(3, "three"),
        ];
        let input = build_summarization_input(&nodes, &[SessionSeq(1), SessionSeq(2)], None);
        assert!(input.tools.is_none());
        let roles: Vec<&str> = input
            .messages
            .iter()
            .map(|message| match message {
                Message::System(_) => "system",
                Message::User(_) => "user",
                _ => "other",
            })
            .collect();
        assert_eq!(roles, vec!["system", "user", "user"]);
    }

    #[test]
    fn omits_an_empty_system_head_and_empty_region_records() {
        let nodes = vec![
            system_node(0, ""),
            user_node(1, "one"),
            system_node(2, ""),
            user_node(3, "three"),
        ];
        let input =
            build_summarization_input(&nodes, &[SessionSeq(1), SessionSeq(2), SessionSeq(3)], None);
        assert!(
            input
                .messages
                .iter()
                .all(|message| !matches!(message, Message::System(_)))
        );
        assert_eq!(input.messages.len(), 2);
    }

    #[test]
    fn shrink_check_compares_framed_price_against_the_span() {
        let checkpoint = frame_summary(&[text("short")]);
        let framed = validate_shrink(10_000, &checkpoint).expect("shrinks");
        assert_eq!(framed, checkpoint_tokens(&checkpoint));
        let error = validate_shrink(1, &checkpoint).expect_err("does not shrink");
        assert!(error.to_string().contains("not smaller"), "{error}");
    }
}
