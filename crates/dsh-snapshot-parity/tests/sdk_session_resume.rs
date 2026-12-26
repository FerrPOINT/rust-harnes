//! Replays the committed SDK transcript in two successive Rust processes.

use std::path::Path;

use dsh_snapshot_parity::client::StdioServer;
use dsh_snapshot_parity::compare::{
    check_event_notifications, check_notification_self_consistency, check_status_bracket,
};
use dsh_snapshot_parity::corpus::ROOT_SESSION_ID;
use dsh_snapshot_parity::error::{ParityError, parse_jsonl};
use dsh_snapshot_parity::replay::{
    SdkAction, TurnAction, derive_replay_script, fixture_profile, sdk_actions,
};
use dsh_snapshot_parity::runner::{
    find_session_log, initialize, prompt, sdk_server_binary, settle_turns,
};
use serde_json::{Map, Value, json};

#[tokio::test]
async fn restart_preserves_history_and_applies_recorded_model_and_permissions() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/sdk/session-resume/session.v4.jsonl");
    let raw = std::fs::read_to_string(fixture).expect("committed resume fixture");
    let oracle = parse_jsonl(&raw, "sdk/session-resume").expect("fixture journal");
    let profile = fixture_profile(&raw).expect("initial profile");
    let actions = sdk_actions(&raw, false).expect("recorded prompts");
    let [SdkAction::Turn(first), SdkAction::Turn(second)] = actions.as_slice() else {
        panic!("session-resume records two turns");
    };
    let replay = derive_replay_script(&raw).expect("recorded assistant streams");
    let [first_stream, second_stream] = replay["streams"].as_array().expect("streams").as_slice()
    else {
        panic!("one model call in each recorded turn");
    };
    let selection = oracle
        .iter()
        .find(|event| event["type"] == "model/selection")
        .expect("recorded model switch");
    let destination = selection["data"]["model"]
        .as_str()
        .expect("destination model");
    let windows = oracle
        .iter()
        .filter(|event| event["type"] == "request/context")
        .map(|event| {
            let context = &event["data"];
            (
                context["model"].as_str().expect("context model").to_owned(),
                context["contextWindow"].clone(),
            )
        })
        .collect::<Map<_, _>>();
    let permission = oracle
        .iter()
        .rev()
        .find(|event| event["type"] == "permission/preset")
        .expect("resume permission preset");
    assert_eq!(profile.model, "deepseek-v4-flash");
    assert_eq!(destination, "deepseek-v4-pro");
    assert_eq!(profile.sandbox_mode, "danger-full-access");
    assert_eq!(permission["data"]["preset"], "read-only");

    let work = tempfile::tempdir().expect("scratch directory");
    let sessions = work.path().join("sessions");
    let workspace = work.path().join("workspace");
    std::fs::create_dir(&workspace).expect("workspace separate from session storage");
    let cwd = workspace
        .to_str()
        .expect("workspace path")
        .replace('\\', "/");
    let script_path = work.path().join("replay.json");
    let binary = sdk_server_binary().await.expect("SDK binary");
    let write_script = |stream: &Value| {
        let script = json!({"streams": [stream], "contextWindows": windows});
        std::fs::write(&script_path, script.to_string()).expect("one turn replay script");
    };
    write_script(first_stream);
    let server = StdioServer::spawn(&binary, &sessions, &profile.sandbox_mode, &script_path)
        .await
        .expect("first SDK process");
    initialize(&server, &cwd, &profile.model)
        .await
        .expect("initialize flash");
    let first_receipt = run_turn(&server, first).await;
    let first_notifications = server.notifications();
    server.shutdown().await.expect("first SDK process exits");

    let log_path = find_session_log(&sessions).expect("first journal");
    let before = std::fs::read_to_string(&log_path).expect("first turn is durable after exit");
    let first_log = parse_jsonl(&before, "<first journal>").expect("first journal is valid");
    check_notification_self_consistency("first process", &first_log, &first_notifications)
        .expect("first SDK process mirrors its journal");
    check_status_bracket("first process", &first_notifications).expect("first status sequence");

    write_script(second_stream);
    let server = StdioServer::spawn(&binary, &sessions, &profile.sandbox_mode, &script_path)
        .await
        .expect("new SDK process");
    initialize(&server, &cwd, destination)
        .await
        .expect("initialize pro");
    let missing = server
        .request("session/resume", json!({"sessionId":"missing-session"}))
        .await;
    assert!(matches!(
        missing,
        Err(ParityError::Rpc { code: -32603, message })
            if message == "session \"missing-session\" not found"
    ));
    server
        .request(
            "session/resume",
            json!({"sessionId": ROOT_SESSION_ID, "permissionMode": permission["data"]["preset"]}),
        )
        .await
        .expect("resume the existing session in read-only mode");
    let second_receipt = run_turn(&server, second).await;
    assert_ne!(first_receipt, second_receipt);
    let second_notifications = server.notifications();
    server.shutdown().await.expect("second SDK process exits");

    assert_eq!(
        find_session_log(&sessions).expect("resumed journal"),
        log_path
    );
    let after = std::fs::read_to_string(log_path).expect("resumed journal is durable");
    let appended = after
        .strip_prefix(&before)
        .expect("original history is byte-identical");
    let suffix = parse_jsonl(appended, "<appended journal>").expect("resumed events");
    let [preset, sandbox, approval, model, observed @ ..] = suffix.as_slice() else {
        panic!("resume journals its four setup events before the next turn");
    };
    assert_eq!(preset["type"], "permission/preset");
    assert_eq!(sandbox["type"], "sandbox/mode");
    assert_eq!(approval["type"], "approval/policy");
    assert_eq!(model["type"], "model/selection");
    check_event_notifications("resumed process", observed, &second_notifications)
        .expect("resumed SDK process mirrors events after attachment");
    check_status_bracket("resumed process", &second_notifications)
        .expect("resumed status sequence");

    let full_log = parse_jsonl(&after, "<resumed journal>").expect("combined journal");
    assert_eq!(transcript(&full_log), transcript(&oracle));
}

async fn run_turn(server: &StdioServer, turn: &TurnAction) -> String {
    let receipt = prompt(
        server,
        turn.content.as_deref().expect("user prompt"),
        turn.time_zone.as_deref(),
    )
    .await
    .expect("recorded prompt completes");
    settle_turns(server, turn.turn, 1)
        .await
        .expect("terminal and idle notifications");
    receipt
}

fn transcript(log: &[Value]) -> Vec<Value> {
    log.iter()
        .filter_map(|event| {
            let kind = event["type"].as_str()?;
            let data = &event["data"];
            let payload = match kind {
                "permission/preset" | "sandbox/mode" | "approval/policy" | "model/selection"
                | "request/context" | "turn/end" => data.clone(),
                "request/header" => json!({
                    "provider": data["header"]["config"]["provider"],
                    "model": data["header"]["config"]["model"],
                    "reason": data["reason"],
                }),
                "user/message" if data["source"]["kind"] == "user" => data["content"].clone(),
                "assistant/message" => json!({
                    "content": data["message"]["content"],
                    "source": data["message"]["source"],
                }),
                _ => return None,
            };
            Some(json!([kind, payload]))
        })
        .collect()
}
