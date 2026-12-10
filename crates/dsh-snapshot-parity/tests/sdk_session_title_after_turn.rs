//! Phase-2 corpus scenario `session-title-after-turn`: one text turn whose
//! oracle additionally records the LLM title provider.
//!
//! The title provider (`session-title-first-prompt-llm`) and the second
//! replay route are not ported, so the provider title records
//! (`session/title-llm-request`, the provider `session/title`, and the
//! `replay.override.json` script) are a documented drop; the deterministic
//! fallback title must match (crate README).

mod common;

use dsh_snapshot_parity::corpus::phase2_corpus;
use dsh_snapshot_parity::error::parse_jsonl;
use serde_json::Value;

#[tokio::test]
async fn session_title_after_turn_replays_the_fallback_title() {
    let spec = phase2_corpus()
        .into_iter()
        .find(|spec| spec.name == "session-title-after-turn")
        .expect("the corpus carries session-title-after-turn");
    let Some(evidence) = common::run_or_skip(&spec).await else {
        return;
    };
    let log = parse_jsonl(&evidence.outcome.log_text, "<actual>").expect("the actual log parses");
    let titles: Vec<&Value> = log
        .iter()
        .filter(|record| record.get("type").and_then(Value::as_str) == Some("session/title"))
        .collect();
    assert_eq!(titles.len(), 1, "exactly the fallback title is recorded");
    assert_eq!(
        titles[0]
            .get("data")
            .and_then(|data| data.get("source"))
            .and_then(|source| source.get("kind"))
            .and_then(Value::as_str),
        Some("fallback"),
        "the title comes from the deterministic fallback"
    );
    common::assert_full_parity(&spec, &evidence);
}
