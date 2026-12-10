//! Phase-2 corpus scenario `serial-created`: the achievable SDK subset of the
//! plugin-driven serial-creation recording.
//!
//! The TS scenario is steered by the `serial-created-fixture` plugin (inbox
//! injection plus `agent.cancel`), which the SDK wire cannot reproduce, so the
//! first turn's abort segment is a documented drop (crate README). This test
//! verifies what the wire does reproduce: the completed turn with the
//! recorded stream, the fallback title, and the run wiring — with the oracle
//! turn numbers shifted by the omitted aborted turn.

mod common;

use dsh_snapshot_parity::corpus::phase2_corpus;
use dsh_snapshot_parity::error::parse_jsonl;
use serde_json::Value;

#[tokio::test]
async fn serial_created_replays_the_sdk_subset() {
    let spec = phase2_corpus()
        .into_iter()
        .find(|spec| spec.name == "serial-created")
        .expect("the corpus carries serial-created");
    let Some(evidence) = common::run_or_skip(&spec).await else {
        return;
    };
    assert_eq!(
        evidence.outcome.skipped_turns,
        vec![1],
        "the plugin-driven first turn is not reproducible over the SDK wire"
    );
    // The scenario composition pinned `workspace-write`/`ask`; the ported
    // server always opens sessions with `danger-full-access`/`never`
    // (documented deviation), so the oracle setup records are excluded from
    // the comparison and the actual ones are asserted here.
    let log = parse_jsonl(&evidence.outcome.log_text, "<actual>").expect("the actual log parses");
    let setup: Vec<(&str, &str)> = log[1..4]
        .iter()
        .map(|record| {
            (
                record
                    .get("type")
                    .and_then(Value::as_str)
                    .expect("setup record type"),
                record
                    .get("data")
                    .and_then(Value::as_object)
                    .and_then(|data| {
                        data.get("preset")
                            .or_else(|| data.get("mode"))
                            .or_else(|| data.get("policy"))
                    })
                    .and_then(Value::as_str)
                    .expect("setup record value"),
            )
        })
        .collect();
    assert_eq!(
        setup,
        vec![
            ("permission/preset", "danger-full-access"),
            ("sandbox/mode", "danger-full-access"),
            ("approval/policy", "never"),
        ],
        "the ported server writes its documented setup records"
    );
    common::assert_full_parity(&spec, &evidence);
}
