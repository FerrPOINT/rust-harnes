//! Golden replay of the `sdk/minimal-image-compaction` scenario at data
//! level: `fixtures/sdk/minimal-image-compaction/session.v4.jsonl` (and the
//! original snapshot checkout when `DSH_SNAPSHOTS_ROOT` is set) drives the
//! pure strategies, and the recorded `compaction/*` bracket plus the image
//! tool result are verified against them.
//!
//! The recorded session is one automatic in-turn compaction (`turn: 1`): a
//! protected system head (seq 4), two user messages (seqs 5-6), one assistant
//! message with a tool call (seq 10), its image-bearing tool result (seq 12),
//! then the bracket shadowing seqs 5-6.

mod common;

use dsh_compaction::tool_pairing::{balanced_after, balanced_before, cut_balance};
use dsh_compaction::{
    PruneConfig, ToolResultPruneConfig, frame_summary, is_compact_checkpoint_source,
    measure_content, plan_session_prune, price_nodes, resolve_prune_config,
    select_compactable_range,
};
use dsh_protocol::events::{SessionEvent, SessionEventKind, SurfaceOp};
use dsh_protocol::ids::SessionSeq;
use dsh_protocol::message::{ContentBlock, Message};

/// Verify one loaded `minimal-image-compaction` log against the strategies;
/// shared by the repo fixture and the original snapshot checkout.
fn verify_minimal_image_compaction(events: &[SessionEvent]) {
    let start = events
        .iter()
        .find(|event| matches!(event.kind, SessionEventKind::CompactionStart(_)))
        .expect("compaction/start recorded");
    let summary = events
        .iter()
        .find(|event| matches!(event.kind, SessionEventKind::CompactionSummary(_)))
        .expect("compaction/summary recorded");
    let SessionEventKind::CompactionSummary(summary_data) = &summary.kind else {
        unreachable!("filtered above");
    };
    let end = events
        .iter()
        .find(|event| matches!(event.kind, SessionEventKind::CompactionEnd(_)))
        .expect("compaction/end recorded");
    let SessionEventKind::CompactionEnd(end_data) = &end.kind else {
        unreachable!("filtered above");
    };
    // The automatic bracket succeeded inside turn 1.
    assert_eq!(end_data.error, None);
    assert_eq!(end_data.turn, Some(1));

    // The pre-compaction surface is a system head, two user messages, and one
    // assistant tool-call/result pair.
    let before = common::surface_before(events, start.seq);
    assert_eq!(
        before.iter().map(|node| node.seq).collect::<Vec<_>>(),
        vec![4, 5, 6, 10, 12]
            .into_iter()
            .map(SessionSeq)
            .collect::<Vec<_>>()
    );

    // The cut before the tool result is unbalanced (the assistant call is
    // still open); the cuts around the pair are balanced.
    let cuts = cut_balance(&before).expect("balanced surface");
    let result_idx = before
        .iter()
        .position(|node| node.seq == SessionSeq(12))
        .expect("tool result on the surface");
    assert!(!balanced_before(&cuts, result_idx));
    assert!(balanced_after(&cuts, result_idx));

    // Zero-retention selection must round the retained cut head-ward past the
    // open tool pair, reproducing the recorded shadowed span exactly.
    let prices = price_nodes(&before);
    let range = select_compactable_range(&before, &prices, 0)
        .expect("selection")
        .expect("a compactable range exists");
    assert_eq!(range.start, SessionSeq(5));
    assert_eq!(range.end, SessionSeq(6));
    assert_eq!(
        range.shadowed_seqs,
        vec![5, 6].into_iter().map(SessionSeq).collect::<Vec<_>>()
    );
    assert_eq!(summary_data.shadowed_seqs, range.shadowed_seqs);
    assert!(summary_data.shadowed_token_count > 0);

    // The checkpoint replacement carries exactly the framed summary.
    let checkpoint_seq = summary.seq.0 + 1;
    let checkpoint = &events[checkpoint_seq as usize];
    assert!(matches!(checkpoint.kind, SessionEventKind::UserMessage(_)));
    assert_eq!(
        checkpoint.surface_op,
        Some(SurfaceOp::Replace(dsh_protocol::events::SurfaceOpReplace {
            op: Default::default(),
            start_seq: range.start,
            end_seq: range.end,
        }))
    );
    let SessionEventKind::UserMessage(checkpoint_message) = &checkpoint.kind else {
        unreachable!("checked above");
    };
    assert!(is_compact_checkpoint_source(&checkpoint_message.source));
    assert_eq!(
        checkpoint_message.content,
        frame_summary(&summary_data.summary),
        "the checkpoint is exactly frame_summary of the recorded summary"
    );

    // The image-bearing tool result survives below the default threshold, and
    // a tight budget trims only its text while preserving the image block.
    let result_node = &before[result_idx];
    let Message::Tool(result_message) = &result_node.message else {
        unreachable!("the node is the tool result");
    };
    assert!(
        result_message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. }))
    );
    let defaults = resolve_prune_config(&ToolResultPruneConfig::default()).expect("defaults");
    let plan = plan_session_prune(&defaults, &before).expect("prune plan");
    assert!(
        plan.pruned.is_empty(),
        "102 text code points stay below the default threshold"
    );

    let tight = PruneConfig {
        threshold_chars: 50,
        head_chars: 2,
        tail_chars: 2,
    };
    let plan = plan_session_prune(&tight, &before).expect("prune plan");
    assert_eq!(plan.pruned.len(), 1);
    let entry = &plan.pruned[0];
    assert_eq!(entry.original_seq, SessionSeq(12));
    assert_eq!(entry.chars_before, measure_content(&result_message.content));
    assert_eq!(entry.chars_after, measure_content(&entry.content));
    // Text first, then the untouched image block, order preserved.
    assert_eq!(entry.content.len(), result_message.content.len());
    let ContentBlock::Text { text } = &entry.content[0] else {
        panic!("the text block stays first");
    };
    assert!(text.contains("[... tool result middle pruned ...]"));
    assert_eq!(entry.content[1], result_message.content[1]);
    assert!(entry.shadowed_token_count > 0);
}

#[test]
fn fixture_minimal_image_compaction() {
    let path = common::fixtures_root()
        .join("sdk")
        .join("minimal-image-compaction")
        .join("session.v4.jsonl");
    verify_minimal_image_compaction(&common::load_events(&path));
}

#[test]
fn snapshot_minimal_image_compaction() {
    let events = match common::snapshot_events("minimal-image-compaction") {
        Ok(events) => events,
        Err(skip) => {
            eprintln!(
                "skipping snapshot minimal-image-compaction: {}",
                skip.reason
            );
            return;
        }
    };
    verify_minimal_image_compaction(&events);
}
