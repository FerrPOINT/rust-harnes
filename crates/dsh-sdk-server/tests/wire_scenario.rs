//! The SDK wire scenario: replay `fixtures/sdk/max-tokens-continue` through
//! the in-process stdio transport, then compare the persisted session log
//! against the golden (SDK normalizations) and the `session.event`
//! notifications against the log (self-consistency).

mod common;

use common::{TestClient, allow_all, assert_sdk_golden, golden_lines, golden_streams, rig};
use serde_json::{Value, json};

const SESSION: &str = "wire-session";

#[tokio::test]
async fn max_tokens_continue_replays_the_golden_session() {
    let golden = golden_lines("max-tokens-continue");
    let streams = golden_streams(&golden);
    let rig = rig(streams);
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());

    let result = client
        .call_ok("initialize", common::initialize_params(&rig.workspace))
        .await;
    assert_eq!(
        result,
        json!({
            "serverInfo": {
                "name": "deepseek-harness-sdk-runtime",
                "version": "0.0.1",
            },
        })
    );

    for prompt in [
        "This turn is cut off at the output limit while calling a tool.",
        "Continue: summarize what happened without retrying the tool.",
    ] {
        let receipt = client
            .call_ok(
                "session/prompt",
                json!({
                    "sessionId": SESSION,
                    "contentBlocks": [{"type": "text", "text": prompt}],
                    "timeZone": "UTC",
                }),
            )
            .await;
        assert!(receipt["messageId"].as_str().is_some());
        client
            .call_ok("session/wait", json!({"sessionId": SESSION}))
            .await;
    }

    // The terminal turn/end notification is the last event of the log;
    // waiting for it settles the notification stream before shutdown.
    client
        .wait_for("the turn 2 turn/end notification", |notifications| {
            notifications.iter().any(|notification| {
                notification["method"] == "session.event"
                    && notification["params"]["event"]["type"] == "turn/end"
                    && notification["params"]["event"]["data"]["turn"] == 2
            })
        })
        .await;

    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    let notifications = client.notifications();
    client.finish().await;

    // The persisted log replays the golden.
    let log = common::find_log(rig.scratch.path());
    let actual = common::read_jsonl(&log);
    assert_sdk_golden("max-tokens-continue", &actual, &rig.workspace);

    // Self-consistency: every durable event past the three setup records was
    // notified, in order, with the same payload (seq/time are volatile).
    let events: Vec<&Value> = notifications
        .iter()
        .filter(|n| n["method"] == "session.event")
        .map(|n| &n["params"]["event"])
        .collect();
    let logged = &actual[4..];
    assert_eq!(
        events.len(),
        logged.len(),
        "notification count vs durable events (after the 3 setup records)"
    );
    for (index, (notified, persisted)) in events.iter().zip(logged.iter()).enumerate() {
        let mut notified = (*notified).clone();
        let mut persisted = persisted.clone();
        for value in [&mut notified, &mut persisted] {
            if let Some(object) = value.as_object_mut() {
                object.remove("seq");
                object.remove("time");
            }
        }
        assert_eq!(
            notified,
            persisted,
            "notification {} differs from the durable record",
            index + 1
        );
    }

    // Status notifications bracket each turn: running first, idle last.
    let statuses: Vec<&str> = notifications
        .iter()
        .filter(|n| n["method"] == "session.status")
        .filter_map(|n| n["params"]["status"].as_str())
        .collect();
    assert!(
        statuses.contains(&"running"),
        "a running status was notified: {statuses:?}"
    );
    assert_eq!(
        statuses.last(),
        Some(&"idle"),
        "the last status is idle: {statuses:?}"
    );
}
