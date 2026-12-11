//! Golden replay of the `sdk/manual-compact` scenario at data level:
//! `fixtures/sdk/manual-compact/session.v4.jsonl` (and the original snapshot
//! checkout when `DSH_SNAPSHOTS_ROOT` is set) drives the pure strategies, and
//! the recorded `compaction/*` bracket is verified against them.
//!
//! The recorded session is one manual `/compact` between turns: a protected
//! system head (seq 7), four user messages (seqs 8-11), one assistant reply
//! (seq 16), then the `compaction/start` → `compaction/summary` → checkpoint
//! `user/message` → `compaction/end` bracket shadowing seqs 8-11.

mod common;

use dsh_compaction::{
    frame_summary, is_compact_checkpoint_source, price_nodes, select_compactable_range,
};
use dsh_protocol::events::{SessionEvent, SessionEventKind, SurfaceOp};
use dsh_protocol::ids::SessionSeq;
use dsh_protocol::message::Message;

/// Verify one loaded `manual-compact` log against the strategies; shared by
/// the repo fixture and the original snapshot checkout.
fn verify_manual_compact(events: &[SessionEvent]) {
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
    // The manual bracket succeeded between turns.
    assert_eq!(end_data.error, None);
    assert_eq!(end_data.turn, None);
    assert!(end.seq > summary.seq && summary.seq > start.seq);

    // The pure selection over the pre-compaction surface with zero retention
    // reproduces the recorded shadowed span exactly.
    let before = common::surface_before(events, start.seq);
    assert_eq!(
        before.iter().map(|node| node.seq).collect::<Vec<_>>(),
        vec![7, 8, 9, 10, 11, 16]
            .into_iter()
            .map(SessionSeq)
            .collect::<Vec<_>>()
    );
    let prices = price_nodes(&before);
    let range = select_compactable_range(&before, &prices, 0)
        .expect("selection")
        .expect("a compactable range exists");
    assert_eq!(range.start, SessionSeq(8));
    assert_eq!(range.end, SessionSeq(11));
    assert_eq!(
        range.shadowed_seqs,
        vec![8, 9, 10, 11]
            .into_iter()
            .map(SessionSeq)
            .collect::<Vec<_>>()
    );

    // The recorded summary cites the same span and a positive shadow price.
    assert_eq!(summary_data.shadowed_range.start, range.start);
    assert_eq!(summary_data.shadowed_range.end, range.end);
    assert_eq!(summary_data.shadowed_seqs, range.shadowed_seqs);
    assert!(summary_data.shadowed_token_count > 0);

    // The checkpoint replacement carries exactly the framed summary.
    let checkpoint_seq = summary.seq.0 + 1;
    let checkpoint = &events[checkpoint_seq as usize];
    assert!(matches!(checkpoint.kind, SessionEventKind::UserMessage(_)));
    assert_eq!(checkpoint.seq, SessionSeq(checkpoint_seq));
    assert_eq!(
        checkpoint.surface_op,
        Some(SurfaceOp::Replace(dsh_protocol::events::SurfaceOpReplace {
            op: Default::default(),
            start_seq: range.start,
            end_seq: range.end,
        }))
    );
    let mut expected_sources = vec![start.seq, summary.seq];
    expected_sources.extend(range.shadowed_seqs.iter().copied());
    assert_eq!(checkpoint.source_event_seqs, Some(expected_sources));
    let SessionEventKind::UserMessage(checkpoint_message) = &checkpoint.kind else {
        unreachable!("checked above");
    };
    assert!(is_compact_checkpoint_source(&checkpoint_message.source));
    assert_eq!(
        checkpoint_message.content,
        frame_summary(&summary_data.summary),
        "the checkpoint is exactly frame_summary of the recorded summary"
    );

    // The final surface keeps a system head (the second turn's replacement)
    // and replaces the shadowed span with the checkpoint.
    let surface = common::surface(events);
    assert!(matches!(surface[0].message, Message::System(_)));
    assert_eq!(surface[1].seq, checkpoint.seq);
    assert!(
        surface
            .iter()
            .all(|node| !range.shadowed_seqs.contains(&node.seq))
    );
}

#[test]
fn fixture_manual_compact() {
    let path = common::fixtures_root()
        .join("sdk")
        .join("manual-compact")
        .join("session.v4.jsonl");
    verify_manual_compact(&common::load_events(&path));
}

#[test]
fn snapshot_manual_compact() {
    let events = match common::snapshot_events("manual-compact") {
        Ok(events) => events,
        Err(skip) => {
            eprintln!("skipping snapshot manual-compact: {}", skip.reason);
            return;
        }
    };
    verify_manual_compact(&events);
}
