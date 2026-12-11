//! Deterministic, model-free tool-result pruning
//! (`@deepseek-ai/dsh-compaction-tool-result-pruner`).
//!
//! Every tool result whose text exceeds the threshold is rewritten to a
//! bounded head, the fixed marker, and a bounded tail; non-text blocks keep
//! their relative order. The strategy is pure: it returns the planned
//! replacements, and the integrating loop lands the `compaction/prune`
//! shadow-price event plus the replacement `tool/result` citing the original
//! through `sourceEventSeqs`.

use dsh_llm::meter::estimate::estimate_message;
use dsh_protocol::ids::{SessionSeq, ToolCallId};
use dsh_protocol::message::{ContentBlock, Message};
use serde::{Deserialize, Serialize};

use crate::error::CompactionError;
use crate::surface::SurfaceNode;

/// Fixed marker substituted for every removed middle span (`PRUNE_MARKER`).
pub const PRUNE_MARKER: &str = "\n\n[... tool result middle pruned ...]\n\n";

/// Default: prune when combined text exceeds this many Unicode code points.
pub const DEFAULT_THRESHOLD_CHARS: usize = 8_192;

/// Default: leading Unicode code points retained.
pub const DEFAULT_HEAD_CHARS: usize = 4_096;

/// Default: trailing Unicode code points retained.
pub const DEFAULT_TAIL_CHARS: usize = 1_024;

/// Count Unicode code points without splitting surrogate pairs
/// (`codePointLength`).
pub fn code_point_length(text: &str) -> usize {
    text.chars().count()
}

/// Character-budget policy for deterministic tool-result pruning
/// (`ToolResultPruneConfig`). Every field is optional; resolution supplies
/// the defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolResultPruneConfig {
    /// Prune when total text exceeds this many Unicode code points.
    /// Defaults to `8192`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_chars: Option<usize>,
    /// Maximum leading Unicode code points retained. Defaults to `4096`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_chars: Option<usize>,
    /// Maximum trailing Unicode code points retained. Defaults to `1024`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_chars: Option<usize>,
}

/// Validated character budgets (`ResolvedConfig`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneConfig {
    /// Prune when total text exceeds this many Unicode code points.
    pub threshold_chars: usize,
    /// Maximum leading Unicode code points retained.
    pub head_chars: usize,
    /// Maximum trailing Unicode code points retained.
    pub tail_chars: usize,
}

impl Default for PruneConfig {
    /// The low-friction defaults for coding-agent tool output (`DEFAULTS`).
    fn default() -> Self {
        Self {
            threshold_chars: DEFAULT_THRESHOLD_CHARS,
            head_chars: DEFAULT_HEAD_CHARS,
            tail_chars: DEFAULT_TAIL_CHARS,
        }
    }
}

/// Resolve and validate pruning budgets (`resolveConfig`): a positive
/// threshold, non-negative head/tail, and head + marker + tail within the
/// threshold so a valid configuration trims every over-budget result without
/// growth or repeated rewriting.
pub fn resolve_prune_config(
    config: &ToolResultPruneConfig,
) -> Result<PruneConfig, CompactionError> {
    let resolved = PruneConfig {
        threshold_chars: config.threshold_chars.unwrap_or(DEFAULT_THRESHOLD_CHARS),
        head_chars: config.head_chars.unwrap_or(DEFAULT_HEAD_CHARS),
        tail_chars: config.tail_chars.unwrap_or(DEFAULT_TAIL_CHARS),
    };
    if resolved.threshold_chars == 0 {
        return Err(CompactionError::Config(format!(
            "ToolResultPruneConfig: thresholdChars ({}) must be a positive integer",
            resolved.threshold_chars
        )));
    }
    let emitted = resolved.head_chars + code_point_length(PRUNE_MARKER) + resolved.tail_chars;
    if emitted > resolved.threshold_chars {
        return Err(CompactionError::Config(format!(
            "ToolResultPruneConfig: headChars + marker + tailChars ({emitted}) must be at most \
             thresholdChars ({})",
            resolved.threshold_chars
        )));
    }
    Ok(resolved)
}

/// Measure text content in Unicode code points; non-text blocks cost zero
/// (`measureContent`).
pub fn measure_content(blocks: &[ContentBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => code_point_length(text),
            _ => 0,
        })
        .sum()
}

/// Replace an over-budget text middle while retaining rich-block order
/// (`pruneContent`). Text slicing is by Unicode code point, so a retained
/// boundary cannot split a surrogate pair; grapheme clusters may still split.
///
/// Returns `None` when the text is within budget.
///
/// # Errors
///
/// Fails loud on a violated emission invariant (unreachable under
/// [`resolve_prune_config`]-validated budgets; TS throws the same guards).
pub fn prune_content(
    config: &PruneConfig,
    blocks: &[ContentBlock],
) -> Result<Option<Vec<ContentBlock>>, CompactionError> {
    let total_chars = measure_content(blocks);
    if total_chars <= config.threshold_chars {
        return Ok(None);
    }

    let removed_start = config.head_chars;
    let removed_end = total_chars - config.tail_chars;
    let mut pruned: Vec<ContentBlock> = Vec::new();
    let mut consumed = 0_usize;
    let mut marker_inserted = false;

    for block in blocks {
        let ContentBlock::Text { text } = block else {
            pruned.push(block.clone());
            continue;
        };

        let points: Vec<char> = text.chars().collect();
        let block_start = consumed;
        let block_end = block_start + points.len();
        let head_end = points.len().min(removed_start.saturating_sub(block_start));
        let tail_start = points.len().min(removed_end.saturating_sub(block_start));
        let intersects_removed = block_start < removed_end && block_end > removed_start;
        let marker = if intersects_removed && !marker_inserted {
            marker_inserted = true;
            PRUNE_MARKER
        } else {
            ""
        };
        let mut text: String = points[..head_end].iter().collect();
        text.push_str(marker);
        text.extend(points[tail_start..].iter());
        if !text.is_empty() {
            pruned.push(ContentBlock::Text { text });
        }
        consumed = block_end;
    }

    if !marker_inserted {
        return Err(CompactionError::Prune(
            "failed to locate the removed text span".to_owned(),
        ));
    }
    let chars_after = measure_content(&pruned);
    if chars_after > config.threshold_chars || chars_after >= total_chars {
        return Err(CompactionError::Prune(
            "replacement must be smaller and within threshold".to_owned(),
        ));
    }
    Ok(Some(pruned))
}

/// One planned replacement of an over-budget tool result (`PrunedEntry`
/// without `replacementSeq` — the seq exists only after the loop lands the
/// event).
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedPrune {
    /// Seq of the surface node shadowed by the replacement.
    pub original_seq: SessionSeq,
    /// Tool call shared by the original and the replacement.
    pub call_id: ToolCallId,
    /// Original text size in Unicode code points.
    pub chars_before: usize,
    /// Replacement text size in Unicode code points.
    pub chars_after: usize,
    /// Replacement content blocks for the new `tool/result` message.
    pub content: Vec<ContentBlock>,
    /// Heuristic token price of the shadowed node, to be recorded on the
    /// `compaction/prune` shadow-price event immediately preceding the
    /// replacement.
    pub shadowed_token_count: u64,
}

/// Aggregate outcome of one stable-surface pruning pass (`PruneResult`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrunePlan {
    /// Planned replacements in surface order.
    pub pruned: Vec<PlannedPrune>,
    /// Total Unicode code points removed across replacements.
    pub chars_removed: usize,
}

/// Plan the pruning of every over-budget tool result on one stable
/// current-surface snapshot (`pruneSession` without the mutation): the pass
/// is deterministic and converges in one application.
///
/// # Errors
///
/// Fails loud on a violated emission invariant (see [`prune_content`]).
pub fn plan_session_prune(
    config: &PruneConfig,
    nodes: &[SurfaceNode],
) -> Result<PrunePlan, CompactionError> {
    let mut plan = PrunePlan::default();
    for node in nodes {
        let Message::Tool(message) = &node.message else {
            continue;
        };
        let Some(content) = prune_content(config, &message.content)? else {
            continue;
        };
        let chars_before = measure_content(&message.content);
        let chars_after = measure_content(&content);
        plan.chars_removed += chars_before - chars_after;
        plan.pruned.push(PlannedPrune {
            original_seq: node.seq,
            call_id: message.tool_call_id.clone(),
            chars_before,
            chars_after,
            content,
            shadowed_token_count: estimate_message(&node.message) as u64,
        });
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use dsh_protocol::ids::{MessageId, SessionSeq, ToolCallId};
    use dsh_protocol::message::{Message, ToolMessageSource, ToolResultMessage};

    use super::*;

    const SMALL: PruneConfig = PruneConfig {
        threshold_chars: 50,
        head_chars: 4,
        tail_chars: 3,
    };

    fn text(value: &str) -> ContentBlock {
        ContentBlock::Text { text: value.into() }
    }

    #[test]
    fn resolves_defaults_and_rejects_invalid_budgets() {
        assert_eq!(
            resolve_prune_config(&ToolResultPruneConfig::default()).expect("defaults"),
            PruneConfig::default()
        );
        let error = resolve_prune_config(&ToolResultPruneConfig {
            threshold_chars: Some(0),
            ..ToolResultPruneConfig::default()
        })
        .expect_err("zero threshold fails");
        assert!(error.to_string().contains("positive integer"), "{error}");
        let error = resolve_prune_config(&ToolResultPruneConfig {
            threshold_chars: Some(50),
            head_chars: Some(20),
            tail_chars: Some(20),
        })
        .expect_err("output budget above threshold fails");
        assert!(
            error.to_string().contains("headChars + marker + tailChars"),
            "{error}"
        );
        let error = serde_json::from_str::<ToolResultPruneConfig>(r#"{"threshold": 10}"#)
            .expect_err("unknown key fails");
        assert!(error.to_string().contains("unknown field"), "{error}");
    }

    #[test]
    fn measures_text_code_points_only_and_skips_content_within_threshold() {
        let blocks = vec![
            text("a\u{1F600}b"),
            ContentBlock::Reasoning {
                text: "not measured".into(),
            },
        ];
        assert_eq!(measure_content(&blocks), 3);
        assert_eq!(prune_content(&SMALL, &blocks).expect("prune"), None);
        assert_eq!(code_point_length("a\u{1F600}b"), 3);
    }

    #[test]
    fn keeps_configured_head_and_tail_without_splitting_surrogate_pairs() {
        let result = prune_content(&SMALL, &[text(&"\u{1F600}".repeat(60))])
            .expect("prune")
            .expect("over budget");
        assert_eq!(
            result,
            vec![text(&format!(
                "{}{PRUNE_MARKER}{}",
                "\u{1F600}".repeat(4),
                "\u{1F600}".repeat(3)
            ))]
        );
        assert!(measure_content(&result) <= 50);
    }

    #[test]
    fn preserves_non_text_blocks_and_their_relative_order() {
        let reasoning = ContentBlock::Reasoning {
            text: "private-rich-block".into(),
        };
        let call = ContentBlock::ToolCall {
            id: ToolCallId::new("nested"),
            name: "nested".into(),
            arguments: "{}".into(),
        };
        let result = prune_content(
            &SMALL,
            &[
                text(&"A".repeat(40)),
                reasoning.clone(),
                text(&"B".repeat(30)),
                call.clone(),
                text(&"C".repeat(30)),
            ],
        )
        .expect("prune")
        .expect("over budget");
        assert_eq!(
            result,
            vec![
                text(&format!("AAAA{PRUNE_MARKER}")),
                reasoning,
                call,
                text("CCC"),
            ]
        );
        assert!(measure_content(&result) <= 50);
    }

    #[test]
    fn supports_zero_sized_head_and_tail_while_still_shrinking() {
        let config = PruneConfig {
            threshold_chars: code_point_length(PRUNE_MARKER),
            head_chars: 0,
            tail_chars: 0,
        };
        let result = prune_content(&config, &[text(&"x".repeat(100))])
            .expect("prune")
            .expect("over budget");
        assert_eq!(result, vec![text(PRUNE_MARKER)]);
        assert_eq!(measure_content(&result), config.threshold_chars);
    }

    fn tool_result_node(seq: u64, call: &str, content: Vec<ContentBlock>) -> SurfaceNode {
        SurfaceNode::new(
            SessionSeq(seq),
            Message::Tool(ToolResultMessage {
                role: Default::default(),
                id: MessageId::new(format!("m-{seq}")),
                content,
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
    fn plans_multiple_results_skips_short_ones_and_converges_in_one_pass() {
        let nodes = vec![
            tool_result_node(0, "a", vec![text(&"A".repeat(100))]),
            tool_result_node(1, "b", vec![text("short")]),
            tool_result_node(2, "c", vec![text(&"C".repeat(80))]),
        ];
        let plan = plan_session_prune(&SMALL, &nodes).expect("plan");
        assert_eq!(
            plan.pruned
                .iter()
                .map(|entry| entry.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert_eq!(
            plan.chars_removed,
            plan.pruned
                .iter()
                .map(|entry| entry.chars_before - entry.chars_after)
                .sum::<usize>()
        );
        // A second pass over the pruned content finds nothing: one-pass
        // convergence (the emitted text fits within the threshold).
        let pruned_nodes: Vec<SurfaceNode> = nodes
            .iter()
            .map(|node| {
                let Some(entry) = plan
                    .pruned
                    .iter()
                    .find(|entry| entry.original_seq == node.seq)
                else {
                    return node.clone();
                };
                tool_result_node(node.seq.0, entry.call_id.as_str(), entry.content.clone())
            })
            .collect();
        let second = plan_session_prune(&SMALL, &pruned_nodes).expect("plan");
        assert_eq!(second, PrunePlan::default());
    }
}
