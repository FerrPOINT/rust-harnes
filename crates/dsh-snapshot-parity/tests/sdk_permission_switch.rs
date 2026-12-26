//! Replays the committed SDK permission switch through the stdio server.

use std::path::Path;

use dsh_snapshot_parity::compare::{check_notification_self_consistency, final_response};
use dsh_snapshot_parity::corpus::ScenarioSpec;
use dsh_snapshot_parity::error::parse_jsonl;
use dsh_snapshot_parity::runner::run_scenario;
use serde_json::Value;

#[tokio::test]
async fn permission_switch_replays_native_commands_and_durable_policy() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sdk/permission-switch");
    let spec = ScenarioSpec {
        name: "permission-switch",
        replay_input: "session.v4.jsonl",
        oracle: "session.v4.jsonl",
        expected_final_response: "SDK_PERMISSION_OK",
        driver_time_zone: None,
        replay_standalone_commands: true,
        comparison: Default::default(),
    };
    let work = tempfile::tempdir().expect("scratch directory");
    let outcome = run_scenario(&spec, &dir, work.path())
        .await
        .expect("permission switch replays");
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

    let policy = |events: &[Value]| {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event["type"].as_str(),
                    Some("permission/preset" | "sandbox/mode" | "approval/policy")
                )
            })
            .map(|event| (event["type"].clone(), event["data"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(policy(&log), policy(&oracle));
    let results = |events: &[Value]| {
        events
            .iter()
            .filter(|event| event["type"] == "command/done")
            .map(|event| (event["data"]["kind"].clone(), event["data"]["text"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(results(&log), results(&oracle));
    assert_eq!(outcome.command_executions.len(), 3);
    for command in &outcome.command_executions {
        let linked = log
            .iter()
            .filter(|event| event["data"]["commandId"] == command["commandId"])
            .collect::<Vec<_>>();
        let [start, done] = linked.as_slice() else {
            panic!("command run and done");
        };
        assert_eq!(start["type"], "command/run");
        assert_eq!(start["data"]["name"], "permission");
        assert_eq!(done["type"], "command/done");
        assert_eq!(done["data"]["text"], command["result"]["text"]);
        assert_eq!(done["data"]["kind"], command["result"]["kind"]);
    }
    let notice = |events: &[Value]| {
        events
            .iter()
            .filter(|event| {
                event["type"] == "user/message"
                    && event["data"]["source"]["kind"] == "user-approval"
            })
            .map(|event| event["data"]["content"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(notice(&log), notice(&oracle));
    assert_eq!(notice(&log).len(), 1);
}
