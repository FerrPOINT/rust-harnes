//! Replays the committed SDK command fixture through the real stdio server.

use std::path::Path;

use dsh_snapshot_parity::compare::{
    check_notification_self_consistency, check_status_bracket, final_response,
};
use dsh_snapshot_parity::corpus::{ROOT_SESSION_ID, ScenarioSpec};
use dsh_snapshot_parity::error::parse_jsonl;
use dsh_snapshot_parity::runner::run_scenario;
use serde_json::{Value, json};

fn compaction_lifecycle(log: &[Value]) -> Vec<&Value> {
    log.iter()
        .filter(|record| {
            matches!(
                record["type"].as_str(),
                Some(
                    "command/run"
                        | "compaction/start"
                        | "compaction/summary"
                        | "compaction/end"
                        | "command/done"
                )
            ) || record["data"]["source"]["kind"] == "compact-checkpoint"
        })
        .collect()
}

#[tokio::test]
async fn manual_compact_replays_the_sdk_command_and_checkpoint() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sdk/manual-compact");
    let spec = ScenarioSpec {
        name: "manual-compact",
        replay_input: "session.v4.jsonl",
        oracle: "session.v4.jsonl",
        expected_final_response: "SDK_COMPACT_OK",
        driver_time_zone: None,
        replay_standalone_commands: true,
        comparison: Default::default(),
    };
    let work = tempfile::tempdir().expect("scratch directory");
    let outcome = run_scenario(&spec, &dir, work.path())
        .await
        .expect("recorded compaction replays");
    let log = parse_jsonl(&outcome.log_text, "<actual>").expect("actual journal parses");
    let oracle = std::fs::read_to_string(dir.join(spec.oracle)).expect("oracle fixture reads");
    let oracle = parse_jsonl(&oracle, spec.oracle).expect("oracle journal parses");

    assert_eq!(outcome.receipts.len(), 2);
    assert!(outcome.skipped_turns.is_empty());
    assert_eq!(
        final_response(&log).as_deref(),
        Some(spec.expected_final_response)
    );
    check_notification_self_consistency(spec.name, &log, &outcome.notifications)
        .expect("SDK notifications mirror the journal");
    check_status_bracket(spec.name, &outcome.notifications).expect("SDK returns to idle");

    let lifecycle = compaction_lifecycle(&log);
    let expected = compaction_lifecycle(&oracle);
    let types = |records: &[&Value]| {
        records
            .iter()
            .map(|record| record["type"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(types(&lifecycle), types(&expected));
    let [run, start, summary, checkpoint, end, done] = lifecycle.as_slice() else {
        panic!("one command with a completed compaction and checkpoint");
    };
    let [
        expected_run,
        expected_start,
        expected_summary,
        expected_checkpoint,
        expected_end,
        expected_done,
    ] = expected.as_slice()
    else {
        panic!("the fixture records a complete compaction");
    };
    for key in ["name", "args", "source"] {
        assert_eq!(run["data"][key], expected_run["data"][key]);
    }
    let command = &run["data"]["commandId"];
    assert!(command.as_str().is_some_and(|id| !id.is_empty()));
    let compaction = &start["data"]["compactionId"];
    assert!(compaction.as_str().is_some_and(|id| !id.is_empty()));
    for event in [start, summary, end] {
        assert_eq!(&event["data"]["sourceCommandId"], command);
        assert_eq!(&event["data"]["compactionId"], compaction);
        assert!(event["data"].get("error").is_none());
    }
    assert_eq!(start["data"]["turn"], expected_start["data"]["turn"]);
    assert_eq!(end["data"]["turn"], expected_end["data"]["turn"]);
    for key in [
        "summary",
        "rawOutput",
        "llmStreamCall",
        "provider",
        "model",
        "maxTokens",
        "usage",
    ] {
        assert_eq!(
            summary["data"][key], expected_summary["data"][key],
            "summary {key}"
        );
    }
    assert_eq!(
        checkpoint["data"]["content"],
        expected_checkpoint["data"]["content"]
    );
    assert_eq!(&checkpoint["data"]["source"]["sourceCommandId"], command);
    assert_eq!(&checkpoint["data"]["source"]["compactionId"], compaction);
    let range = &summary["data"]["shadowedRange"];
    assert_eq!(
        checkpoint["surfaceOp"],
        json!({
            "op":"replace","startSeq":range["start"],"endSeq":range["end"],
        })
    );
    let replaced = summary["data"]["shadowedSeqs"]
        .as_array()
        .expect("shadowed events");
    assert_eq!(replaced.first(), Some(&range["start"]));
    assert_eq!(replaced.last(), Some(&range["end"]));
    assert!(log.iter().any(|entry| {
        replaced.contains(&entry["seq"])
            && entry["data"]["source"]["kind"] == "user"
            && entry["data"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("DSH_COMMANDS_OLD_USER_INPUT"))
    }));
    assert_eq!(done["data"]["kind"], expected_done["data"]["kind"]);
    assert_eq!(&done["data"]["commandId"], command);
    assert_eq!(done["data"]["sourceEventSeq"], summary["seq"]);
    let [execution] = outcome.command_executions.as_slice() else {
        panic!("one command execution receipt");
    };
    assert_eq!(&execution["commandId"], command);
    for key in ["kind", "text", "sourceEventSeq"] {
        assert_eq!(execution["result"][key], done["data"][key]);
    }
    assert!(outcome.notifications.iter().any(|notification| {
        notification["method"] == "session.query.completed"
            && notification["params"]
                == json!({
                    "sessionId":ROOT_SESSION_ID,"commandId":command,
                    "finalResponse":done["data"]["text"],"finishReason":"completed",
                })
    }));
    let turns = |records: &[Value]| {
        records
            .iter()
            .filter(|record| matches!(record["type"].as_str(), Some("turn/start" | "turn/end")))
            .map(|record| record["data"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(turns(&log), turns(&oracle));
    let caller_inputs = |records: &[Value]| {
        records
            .iter()
            .filter(|record| {
                record["type"] == "user/message" && record["data"]["source"]["kind"] == "user"
            })
            .map(|record| {
                json!({
                    "content": record["data"]["content"],
                    "source": record["data"]["source"],
                })
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(caller_inputs(&log), caller_inputs(&oracle));
}
