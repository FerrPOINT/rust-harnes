//! Surface retention selection and region validation
//! (`@deepseek-ai/dsh-compaction-basic` `region.ts`, selection half).
//!
//! The durable transaction (the `compaction/start` → `compaction/summary` →
//! replacement → `compaction/end` bracket) belongs to the integrating loop;
//! this module answers the pure questions: which span to compact and whether
//! a requested span is a valid replacement target.

use dsh_protocol::ids::SessionSeq;
use dsh_protocol::message::Message;

use crate::error::CompactionError;
use crate::measure::NodePrice;
use crate::surface::SurfaceNode;
use crate::tool_pairing::{balanced_after, balanced_before, cut_balance};

/// One validated inclusive span of current surface positions
/// (`{ start, end }` plus the shadowed-node list in surface order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionRange {
    /// Seq of the first shadowed node.
    pub start: SessionSeq,
    /// Seq of the last shadowed node.
    pub end: SessionSeq,
    /// All shadowed nodes in surface order (the authoritative set; a surface
    /// span is positional, so `start` can be greater than `end` after earlier
    /// replacements).
    pub shadowed_seqs: Vec<SessionSeq>,
}

/// Resolve the next range starting at the first non-system surface node while
/// retaining a priced recent tail and never splitting an assistant
/// tool-call/result pair (`selectCompactableRange`).
///
/// A `system` message at surface node 0 is never inside the range; without
/// one the range starts at node 0. The cut retained tail-ward of the range is
/// rounded head-ward until no unanswered tool call crosses it.
///
/// # Errors
///
/// Fails loud when the priced nodes are not exactly the current surface
/// (TS throws "token-meter surface does not match the current session
/// surface") or the surface pairing is corrupt.
pub fn select_compactable_range(
    nodes: &[SurfaceNode],
    prices: &[NodePrice],
    retain_tokens: u64,
) -> Result<Option<CompactionRange>, CompactionError> {
    if prices.is_empty() {
        return Ok(None);
    }
    if prices.len() != nodes.len()
        || prices
            .iter()
            .zip(nodes.iter())
            .any(|(price, node)| price.seq != node.seq)
    {
        return Err(CompactionError::ToolPairing(
            "token-meter surface does not match the current session surface".to_owned(),
        ));
    }
    let first_idx = usize::from(matches!(nodes[0].message, Message::System(_)));

    let mut accumulated = 0_u64;
    let mut keep_from = prices.len();
    for index in (0..prices.len()).rev() {
        accumulated += prices[index].tokens;
        keep_from = index;
        if accumulated >= retain_tokens {
            break;
        }
    }
    if keep_from <= first_idx {
        return Ok(None);
    }

    let cuts = cut_balance(nodes)?;
    while keep_from > first_idx && !balanced_before(&cuts, keep_from) {
        keep_from -= 1;
    }
    if keep_from <= first_idx {
        return Ok(None);
    }

    Ok(Some(CompactionRange {
        start: nodes[first_idx].seq,
        end: nodes[keep_from - 1].seq,
        shadowed_seqs: nodes[first_idx..keep_from]
            .iter()
            .map(|node| node.seq)
            .collect(),
    }))
}

/// Validate one requested surface-position span before asynchronous work
/// begins (`validateSurfaceRegion`): both boundaries on the current surface in
/// order, the protected initial system message excluded, and no unanswered
/// tool call crossing either boundary.
///
/// # Errors
///
/// Fails loud with the violated invariant.
pub fn validate_region(
    nodes: &[SurfaceNode],
    start: SessionSeq,
    end: SessionSeq,
) -> Result<CompactionRange, CompactionError> {
    let start_idx = nodes
        .iter()
        .position(|node| node.seq == start)
        .ok_or_else(|| {
            CompactionError::Region(format!(
                "compactRegion: start seq {start} not found in surface"
            ))
        })?;
    let end_idx = nodes
        .iter()
        .position(|node| node.seq == end)
        .ok_or_else(|| {
            CompactionError::Region(format!("compactRegion: end seq {end} not found in surface"))
        })?;
    if start_idx > end_idx {
        return Err(CompactionError::Region(format!(
            "compactRegion: start seq {start} (position {start_idx}) is after end seq {end} \
             (position {end_idx}) on the surface"
        )));
    }
    if start_idx == 0 && matches!(nodes[0].message, Message::System(_)) {
        return Err(CompactionError::Region(
            "compactRegion: the selected range includes the protected initial system message"
                .to_owned(),
        ));
    }
    let cuts = cut_balance(nodes)?;
    if !balanced_before(&cuts, start_idx) {
        return Err(CompactionError::Region(format!(
            "compactRegion: start seq {start} is not a balanced boundary (would split a step's \
             tool-call/result pair)"
        )));
    }
    if !balanced_after(&cuts, end_idx) {
        return Err(CompactionError::Region(format!(
            "compactRegion: end seq {end} is not a balanced boundary (would split a step, or the \
             step is still open)"
        )));
    }
    Ok(CompactionRange {
        start,
        end,
        shadowed_seqs: nodes[start_idx..=end_idx]
            .iter()
            .map(|node| node.seq)
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use dsh_protocol::ids::{MessageId, SessionSeq, ToolCallId};
    use dsh_protocol::message::{
        AssistantMessage, ContentBlock, Message, ModelMessageSource, SystemMessage,
        SystemPromptSource, ToolMessageSource, ToolResultMessage, UserMessage,
    };

    use super::*;
    use crate::measure::price_nodes;

    fn node(seq: u64, message: Message) -> SurfaceNode {
        SurfaceNode::new(SessionSeq(seq), message)
    }

    fn user(seq: u64, text_len: usize) -> SurfaceNode {
        node(
            seq,
            Message::User(UserMessage {
                role: Default::default(),
                id: MessageId::new(format!("m-{seq}")),
                content: vec![ContentBlock::Text {
                    text: "x".repeat(text_len),
                }],
                source: dsh_protocol::message::MessageSource::User {
                    client_time_zone: None,
                    rpc_id: None,
                },
            }),
        )
    }

    fn system(seq: u64) -> SurfaceNode {
        node(
            seq,
            Message::System(SystemMessage {
                role: Default::default(),
                id: MessageId::new(format!("m-{seq}")),
                content: vec![ContentBlock::Text {
                    text: "system".into(),
                }],
                source: SystemPromptSource {
                    kind: Default::default(),
                    complete: None,
                    reset: None,
                    sections: None,
                },
            }),
        )
    }

    fn assistant(seq: u64, calls: u64) -> SurfaceNode {
        let content = (0..calls)
            .map(|i| ContentBlock::ToolCall {
                id: ToolCallId::new(format!("call-{seq}-{i}")),
                name: "bash".into(),
                arguments: "{}".into(),
            })
            .collect();
        node(
            seq,
            Message::Assistant(AssistantMessage {
                role: Default::default(),
                id: MessageId::new(format!("m-{seq}")),
                content,
                source: ModelMessageSource {
                    kind: Default::default(),
                    provider: "p".into(),
                    model: "m".into(),
                    replay_state: None,
                },
            }),
        )
    }

    fn tool_result(seq: u64, call: &str) -> SurfaceNode {
        node(
            seq,
            Message::Tool(ToolResultMessage {
                role: Default::default(),
                id: MessageId::new(format!("m-{seq}")),
                content: vec![ContentBlock::Text { text: "ok".into() }],
                source: ToolMessageSource {
                    kind: Default::default(),
                    call_id: ToolCallId::new(call),
                },
                tool_call_id: ToolCallId::new(call),
                is_error: None,
            }),
        )
    }

    #[test]
    fn empty_surface_selects_nothing() {
        assert_eq!(
            select_compactable_range(&[], &[], 0).expect("empty surface"),
            None
        );
    }

    #[test]
    fn a_priced_surface_mismatch_fails_loud() {
        let nodes = vec![user(0, 8)];
        let prices = price_nodes(&[user(1, 8)]);
        let error =
            select_compactable_range(&nodes, &prices, 0).expect_err("mismatched pricing fails");
        assert!(error.to_string().contains("does not match"), "{error}");
    }

    #[test]
    fn selects_from_the_first_non_system_node_with_zero_retention() {
        let nodes = vec![system(0), user(1, 400), user(2, 400), user(3, 400)];
        let prices = price_nodes(&nodes);
        let range = select_compactable_range(&nodes, &prices, 0)
            .expect("selection")
            .expect("range exists");
        // retain 0 keeps exactly the last node; the range covers 1..=2.
        assert_eq!(range.start, SessionSeq(1));
        assert_eq!(range.end, SessionSeq(2));
        assert_eq!(range.shadowed_seqs, vec![SessionSeq(1), SessionSeq(2)]);
    }

    #[test]
    fn without_a_system_head_the_range_starts_at_node_zero() {
        let nodes = vec![user(0, 400), user(1, 400), user(2, 400)];
        let prices = price_nodes(&nodes);
        let range = select_compactable_range(&nodes, &prices, 0)
            .expect("selection")
            .expect("range exists");
        assert_eq!(range.start, SessionSeq(0));
        assert_eq!(range.end, SessionSeq(1));
    }

    #[test]
    fn retains_a_priced_recent_tail() {
        // Each user message of 40 chars prices at 40/4 + 4 + 4 = 18 tokens.
        let nodes = vec![user(0, 40), user(1, 40), user(2, 40), user(3, 40)];
        let prices = price_nodes(&nodes);
        let range = select_compactable_range(&nodes, &prices, 36)
            .expect("selection")
            .expect("range exists");
        // 36 retained tokens cover the two newest nodes.
        assert_eq!(range.shadowed_seqs, vec![SessionSeq(0), SessionSeq(1)]);
    }

    #[test]
    fn declines_when_only_the_system_head_precedes_the_retained_tail() {
        let nodes = vec![system(0), user(1, 40)];
        let prices = price_nodes(&nodes);
        assert_eq!(
            select_compactable_range(&nodes, &prices, 1_000).expect("selection"),
            None
        );
    }

    #[test]
    fn rounds_the_retention_cut_head_ward_to_preserve_tool_pairing() {
        let nodes = vec![
            system(0),
            user(1, 40),
            assistant(2, 1),
            tool_result(3, "call-2-0"),
            user(4, 40),
        ];
        let prices = price_nodes(&nodes);
        // The tail budget lands on the tool result (user 18 + result 9 = 27),
        // which would split the pair; the cut rounds head-ward to the
        // balanced boundary before the assistant message.
        let range = select_compactable_range(&nodes, &prices, 27)
            .expect("selection")
            .expect("range exists");
        assert_eq!(range.shadowed_seqs, vec![SessionSeq(1)]);
    }

    #[test]
    fn declines_when_rounding_would_consume_the_only_tool_pair() {
        // The whole surface is one indivisible pair: no balanced cut exists
        // head-ward of the retained tail.
        let nodes = vec![assistant(0, 1), tool_result(1, "call-0-0")];
        let prices = price_nodes(&nodes);
        assert_eq!(
            select_compactable_range(&nodes, &prices, 0).expect("selection"),
            None
        );
    }

    #[test]
    fn validate_region_rejects_bad_boundaries() {
        let nodes = vec![
            system(0),
            user(1, 40),
            assistant(2, 1),
            tool_result(3, "call-2-0"),
            user(4, 40),
        ];
        let err = |start, end| {
            validate_region(&nodes, SessionSeq(start), SessionSeq(end))
                .expect_err("invalid region")
                .to_string()
        };
        assert!(err(9, 1).contains("not found"), "start outside");
        assert!(err(1, 9).contains("not found"), "end outside");
        assert!(err(4, 1).contains("is after end"), "reversed");
        assert!(
            err(0, 1).contains("protected initial system"),
            "system head"
        );
        assert!(
            err(3, 4).contains("not a balanced boundary"),
            "unbalanced start"
        );
        assert!(
            err(1, 2).contains("not a balanced boundary"),
            "unbalanced end"
        );

        let range = validate_region(&nodes, SessionSeq(1), SessionSeq(3)).expect("valid region");
        assert_eq!(
            range.shadowed_seqs,
            vec![SessionSeq(1), SessionSeq(2), SessionSeq(3)]
        );
    }
}
