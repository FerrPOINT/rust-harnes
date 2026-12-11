//! Tool-call/result pairing balance over the current surface
//! (`@deepseek-ai/dsh-compaction` `tool-pairing.ts`).
//!
//! Safe compaction cuts are derived from tool-call/result content in current
//! surface order, not from step markers: an assistant message opens one
//! in-progress call per `tool-call` block and a tool result closes one. A cut
//! is balanced when no unanswered call crosses it; only balanced cuts may
//! border a replaced range.

use dsh_protocol::message::ContentBlock;
use dsh_protocol::message::Message;

use crate::error::CompactionError;
use crate::surface::SurfaceNode;

/// How one surface node changes the in-progress tool-call count
/// (`eventDelta`).
fn node_delta(node: &SurfaceNode) -> i64 {
    match &node.message {
        Message::Assistant(message) => message
            .content
            .iter()
            .filter(|block| matches!(block, ContentBlock::ToolCall { .. }))
            .count() as i64,
        Message::Tool(_) => -1,
        _ => 0,
    }
}

/// Balance of every surface cut in current order: a surface of `n` nodes has
/// `n + 1` cuts, entry `i` being the cut before node `i` and the final entry
/// the cut after the surface tail (`balanceCache`'s `cutBalanced`, computed
/// from scratch — the pure core of the incremental TS cache).
///
/// # Errors
///
/// Fails loud when a tool result has no matching open call (corrupt surface).
pub fn cut_balance(nodes: &[SurfaceNode]) -> Result<Vec<bool>, CompactionError> {
    let mut cuts = Vec::with_capacity(nodes.len() + 1);
    cuts.push(true);
    let mut in_progress: i64 = 0;
    for node in nodes {
        in_progress += node_delta(node);
        if in_progress < 0 {
            return Err(CompactionError::ToolPairing(format!(
                "tool/result at surface seq {} has no matching tool-call (corrupt surface)",
                node.seq
            )));
        }
        cuts.push(in_progress == 0);
    }
    Ok(cuts)
}

/// Whether the cut immediately before node `index` is balanced
/// (`toolPairingBalancedBefore`).
pub fn balanced_before(cuts: &[bool], index: usize) -> bool {
    cuts.get(index).copied().unwrap_or(false)
}

/// Whether the cut immediately after node `index` is balanced
/// (`toolPairingBalancedAfter`).
pub fn balanced_after(cuts: &[bool], index: usize) -> bool {
    cuts.get(index + 1).copied().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use dsh_protocol::ids::{MessageId, SessionSeq, ToolCallId};
    use dsh_protocol::message::{
        AssistantMessage, ContentBlock, Message, ModelMessageSource, ToolMessageSource,
        ToolResultMessage, UserMessage,
    };

    use super::*;

    fn user(seq: u64, text: &str) -> SurfaceNode {
        SurfaceNode::new(
            SessionSeq(seq),
            Message::User(UserMessage {
                role: Default::default(),
                id: MessageId::new(format!("m-{seq}")),
                content: vec![ContentBlock::Text { text: text.into() }],
                source: dsh_protocol::message::MessageSource::User {
                    client_time_zone: None,
                    rpc_id: None,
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
        SurfaceNode::new(
            SessionSeq(seq),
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
        SurfaceNode::new(
            SessionSeq(seq),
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
    fn empty_surface_has_one_balanced_cut() {
        assert_eq!(cut_balance(&[]).expect("empty surface"), vec![true]);
    }

    #[test]
    fn an_open_call_unbalances_the_cuts_it_crosses() {
        let nodes = vec![
            user(0, "hi"),
            assistant(1, 2),
            tool_result(2, "call-1-0"),
            tool_result(3, "call-1-1"),
            user(4, "done"),
        ];
        let cuts = cut_balance(&nodes).expect("balanced surface");
        assert_eq!(cuts, vec![true, true, false, false, true, true]);
        assert!(balanced_before(&cuts, 1));
        assert!(!balanced_after(&cuts, 1));
        assert!(!balanced_before(&cuts, 3));
        assert!(balanced_after(&cuts, 3));
    }

    #[test]
    fn a_result_without_an_open_call_fails_loud() {
        let nodes = vec![user(0, "hi"), tool_result(1, "orphan")];
        let error = cut_balance(&nodes).expect_err("corrupt surface must fail");
        assert!(
            matches!(error, CompactionError::ToolPairing(_)),
            "unexpected error: {error}"
        );
        assert!(error.to_string().contains("seq 1"), "{error}");
    }

    #[test]
    fn out_of_range_cuts_are_unbalanced() {
        let cuts = cut_balance(&[user(0, "hi")]).expect("one node");
        assert!(!balanced_before(&cuts, 5));
        assert!(!balanced_after(&cuts, 5));
    }
}
