//! Phase-2 corpus scenario `multi-turn`: two text-only turns against the
//! retained writer oracle (`writer.expected.jsonl`), replayed from the pinned
//! v2 fixture (`sessionFormat.version: 2`).

mod common;

use dsh_snapshot_parity::corpus::phase2_corpus;

#[tokio::test]
async fn multi_turn_replays_the_writer_oracle() {
    let spec = phase2_corpus()
        .into_iter()
        .find(|spec| spec.name == "multi-turn")
        .expect("the corpus carries multi-turn");
    let Some(evidence) = common::run_or_skip(&spec).await else {
        return;
    };
    assert_eq!(
        evidence.outcome.receipts.len(),
        2,
        "two prompts were driven"
    );
    assert!(
        evidence.outcome.skipped_turns.is_empty(),
        "every turn carried prompt content"
    );
    common::assert_full_parity(&spec, &evidence);
}
