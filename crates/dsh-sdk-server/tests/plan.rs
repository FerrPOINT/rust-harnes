//! Replay the committed SDK plan-review scenario through its native wire.

mod common;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use common::{
    TestClient, allow_all, find_log, golden_lines, golden_streams, initialize_params, lock,
    read_jsonl, rig, rig_at,
};
use dsh_protocol::events::SandboxMode;
use serde_json::{Value, json};

const SESSION: &str = "plan-review";

async fn query(client: &TestClient, text: &str) -> Value {
    client
        .call_ok(
            "session/query",
            json!({
                "sessionId":SESSION,
                "contentBlocks":[{"type":"text","text":text}],
            }),
        )
        .await
}

async fn wait(client: &TestClient) {
    client
        .call_ok("session/wait", json!({"sessionId":SESSION}))
        .await;
}

async fn initialize(client: &TestClient, cwd: &str) {
    let mut params = initialize_params(cwd);
    params["capabilities"] = json!({"userQuestions":true});
    client.call_ok("initialize", params).await;
}

#[tokio::test]
async fn plan_review_replays_revision_approval_and_dismissal_across_sdk_restart() {
    let golden = golden_lines("plan-review");
    let mut streams = golden_streams(&golden);
    assert_eq!(streams.len(), 6);
    let after_restart = streams.split_off(5);
    let first = rig(streams);
    let reviews = Arc::new(Mutex::new(Vec::new()));
    let answers = Arc::new(Mutex::new(VecDeque::from([
        json!({"answers":[{"id":"plan-review","selected":["Keep planning"],"custom":"Add rollback."}]}),
        json!({"answers":[{"id":"plan-review","selected":["Approve"]}]}),
        json!({"cancelled":true}),
    ])));
    let (client, server) = TestClient::connect_with_questions(
        &first.server,
        allow_all(),
        Some(Arc::new({
            let reviews = reviews.clone();
            let answers = answers.clone();
            move |params| {
                assert_eq!(params["sessionId"], SESSION);
                lock(&reviews).push(params["questions"][0].clone());
                lock(&answers).pop_front().expect("recorded answer")
            }
        })),
    );
    initialize(&client, &first.workspace).await;
    assert_eq!(
        query(&client, "Reply SDK_PLAN_INITIAL without tools.").await["kind"],
        "prompt"
    );
    wait(&client).await;
    let command = query(&client, "/plan Prepare a plan through exit_plan_mode; revise after feedback and acknowledge approval.").await;
    assert_eq!(command["kind"], "command");
    assert_eq!(
        command["execution"]["result"]["text"],
        "Plan mode on. Use /plan off to leave."
    );
    wait(&client).await;
    let command_id = &command["execution"]["commandId"];
    client
        .wait_for("final result of the command's model activity", |rows| {
            rows.iter().any(|row| {
                row["method"] == "session.query.completed"
                    && row["params"]["commandId"] == *command_id
                    && row["params"]["finishReason"] == "completed"
                    && row["params"]["finalResponse"] == "SDK_PLAN_APPROVED"
            })
        })
        .await;
    assert_eq!(
        query(&client, "/plan").await["execution"]["result"]["text"],
        "Plan mode on. Use /plan off to leave."
    );
    assert_eq!(
        query(&client, "Present another plan for review.").await["kind"],
        "prompt"
    );
    wait(&client).await;
    assert!(lock(&answers).is_empty());
    client.call_ok("shutdown", json!({})).await;
    server.await.expect("first SDK exits");
    client.finish().await;
    let journal = find_log(&first.sessions_dir);
    let before = std::fs::read_to_string(&journal).expect("durable first process");
    recover_after_approval(
        &first,
        &before,
        journal.strip_prefix(&first.sessions_dir).unwrap(),
        after_restart.clone(),
    )
    .await;

    let resumed = rig_at(
        first.scratch,
        first.workspace.into(),
        after_restart,
        SandboxMode::DangerFullAccess,
    );
    let (client, server) = TestClient::connect(&resumed.server, allow_all());
    initialize(&client, &resumed.workspace).await;
    client
        .call_ok("session/resume", json!({"sessionId":SESSION}))
        .await;
    assert_eq!(
        query(&client, "/plan off").await["execution"]["result"]["text"],
        "Plan mode off."
    );
    query(&client, "Reply SDK_PLAN_OK without tools.").await;
    wait(&client).await;
    client.call_ok("shutdown", json!({})).await;
    server.await.expect("resumed SDK exits");
    client.finish().await;
    assert!(
        std::fs::read_to_string(&journal)
            .expect("resumed journal")
            .starts_with(&before)
    );

    let actual = read_jsonl(&journal);
    assert_eq!(transcript(&actual), transcript(&golden));
    let expected_calls: Vec<_> = golden
        .iter()
        .filter(|row| row["type"] == "tool/call")
        .collect();
    let reviews = lock(&reviews);
    assert_eq!(reviews.len(), expected_calls.len());
    for (review, call) in reviews.iter().zip(expected_calls) {
        let args: Value =
            serde_json::from_str(call["data"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(review["detail"], args["plan"]);
        assert_eq!(
            review["intent"],
            json!({
                "kind":"plan-review","approve":"Approve","callId":call["data"]["callId"]
            })
        );
        assert_eq!(review["options"][1]["label"], "Keep planning");
    }
    let policy = |rows: &[Value]| {
        rows.iter()
            .filter(|row| {
                matches!(
                    row["type"].as_str(),
                    Some("permission/preset" | "sandbox/mode" | "approval/policy")
                )
            })
            .count()
    };
    assert_eq!(policy(&actual), 3);
    assert_eq!(
        actual
            .iter()
            .filter(|row| row["type"] == "tool/result"
                && row["data"]["meta"]["planReviewApproved"] == true)
            .count(),
        1,
    );
}

async fn recover_after_approval(
    original: &common::TestRig,
    log: &str,
    relative_journal: &std::path::Path,
    streams: Vec<Vec<dsh_protocol::llm::StreamChunk>>,
) {
    let restored = rig_at(
        tempfile::tempdir().expect("restore scratch"),
        PathBuf::from(&original.workspace),
        streams,
        SandboxMode::DangerFullAccess,
    );
    let target = restored.sessions_dir.join(relative_journal);
    std::fs::create_dir_all(target.parent().unwrap()).expect("restore catalog");
    let mut prefix = String::new();
    for line in log.split_inclusive('\n') {
        prefix.push_str(line);
        let event: Value = serde_json::from_str(line).expect("durable event");
        if event["type"] == "tool/result" && event["data"]["meta"]["planReviewApproved"] == true {
            break;
        }
    }
    assert!(
        prefix.len() < log.len(),
        "cut before the accepted mode change"
    );
    std::fs::write(&target, &prefix).expect("interrupted plan journal");
    let (client, server) = TestClient::connect(&restored.server, allow_all());
    initialize(&client, &restored.workspace).await;
    client
        .call_ok("session/resume", json!({"sessionId":SESSION}))
        .await;
    query(&client, "Continue after the saved approval.").await;
    wait(&client).await;
    client.call_ok("shutdown", json!({})).await;
    server.await.expect("restored process exits");
    client.finish().await;
    let log = std::fs::read_to_string(target).expect("restored journal");
    let suffix = log
        .strip_prefix(&prefix)
        .expect("approved prefix is preserved");
    let events: Vec<Value> = suffix
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mode = events
        .iter()
        .position(|row| row["type"] == "plan/mode")
        .expect("pending approval applied");
    let header = events
        .iter()
        .position(|row| row["type"] == "request/header")
        .expect("first resumed request");
    assert_eq!(events[mode]["data"]["active"], false);
    assert!(mode < header, "resumed model uses the approved mode");
}

fn transcript(log: &[Value]) -> Vec<Value> {
    log.iter()
        .filter_map(|row| {
            let kind = row["type"].as_str()?;
            let data = &row["data"];
            let part = match kind {
                "command/run" => json!({"name":data["name"],"args":data["args"]}),
                "command/done" => json!({"kind":data["kind"],"text":data["text"]}),
                "plan/mode" | "turn/end" => data.clone(),
                "tool/result" => json!({
                    "callId":data["message"]["toolCallId"],
                    "content":data["message"]["content"],
                    "isError":data["message"]["isError"],
                    "error":data["error"],
                }),
                _ => return None,
            };
            Some(json!([kind, part]))
        })
        .collect()
}
