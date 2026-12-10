//! Protocol validation matrix: every TS error text the SDK server produces,
//! driven through the real transport (wire-level `-32603` assertions).

mod common;

use common::{TestClient, allow_all, initialize_params, rig};
use serde_json::json;

/// Assert the wire error: always `-32603` with the exact TS message.
async fn assert_error(client: &TestClient, method: &str, params: serde_json::Value, text: &str) {
    let error = client.call_err(method, params).await;
    assert_eq!(error["code"], json!(-32603), "{method} error code");
    assert_eq!(error["message"], json!(text), "{method} error text");
}

#[tokio::test]
async fn unknown_method_and_uninitialized_guards() {
    let rig = rig(vec![]);
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());

    assert_error(
        &client,
        "bogus/method",
        json!({}),
        "unknown DeepSeek Harness SDK runtime method: bogus/method",
    )
    .await;
    // Valid params reach the method handlers, whose first guard is the
    // initialized check (dispatcher-level params validation precedes it).
    let initialized_guard_cases: [(&str, serde_json::Value); 6] = [
        (
            "session/prompt",
            json!({"sessionId": "s", "contentBlocks": [{"type": "text", "text": "hi"}]}),
        ),
        (
            "session/query",
            json!({"sessionId": "s", "contentBlocks": [{"type": "text", "text": "hi"}]}),
        ),
        ("session/resume", json!({"sessionId": "s"})),
        ("session/wait", json!({"sessionId": "s"})),
        ("session/working-directory/get", json!({"sessionId": "s"})),
        (
            "session/working-directory/set",
            json!({"sessionId": "s", "path": "/tmp"}),
        ),
    ];
    for (method, params) in initialized_guard_cases {
        assert_error(&client, method, params, "SDK server is not initialized").await;
    }

    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    client.finish().await;
}

#[tokio::test]
async fn initialize_validation() {
    let rig = rig(vec![]);
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());

    // Flag checks precede the route fields (TS validation order).
    assert_error(
        &client,
        "initialize",
        json!({"approvalRequests": "yes"}),
        "initialize approvalRequests must be a boolean",
    )
    .await;
    assert_error(
        &client,
        "initialize",
        json!({"reasoningEffort": ""}),
        "initialize reasoningEffort must be a non-empty string",
    )
    .await;
    for max_tokens in [
        json!(0),
        json!(-5),
        json!(9_007_199_254_740_992i64),
        json!("512"),
    ] {
        assert_error(
            &client,
            "initialize",
            json!({"maxTokens": max_tokens}),
            "initialize maxTokens must be a positive safe integer",
        )
        .await;
    }
    assert_error(
        &client,
        "initialize",
        json!({}),
        "initialize cwd must be a string",
    )
    .await;
    assert_error(
        &client,
        "initialize",
        json!({"cwd": 5}),
        "initialize cwd must be a string",
    )
    .await;
    assert_error(
        &client,
        "initialize",
        json!({"cwd": &rig.workspace}),
        "initialize provider must be a string",
    )
    .await;
    assert_error(
        &client,
        "initialize",
        json!({"cwd": &rig.workspace, "provider": "deepseek-official"}),
        "initialize model must be a string",
    )
    .await;
    assert_error(
        &client,
        "initialize",
        json!({"cwd": &rig.workspace, "provider": "bogus", "model": "m"}),
        "no adapter registered for provider \"bogus\"",
    )
    .await;

    let result = client
        .call_ok("initialize", initialize_params(&rig.workspace))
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
    // Reinitialization replaces the configuration and answers the same.
    let again = client
        .call_ok("initialize", initialize_params(&rig.workspace))
        .await;
    assert_eq!(again, result);

    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    client.finish().await;
}

#[tokio::test]
async fn prompt_and_query_validation() {
    let rig = rig(vec![]);
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());
    client
        .call_ok("initialize", initialize_params(&rig.workspace))
        .await;

    assert_error(
        &client,
        "session/prompt",
        json!({"timeZone": 5}),
        "session/prompt timeZone must be a string",
    )
    .await;
    assert_error(
        &client,
        "session/prompt",
        json!({}),
        "session/prompt requires a sessionId string",
    )
    .await;
    assert_error(
        &client,
        "session/prompt",
        json!({"sessionId": "s"}),
        "session/prompt requires a contentBlocks array",
    )
    .await;
    assert_error(
        &client,
        "session/prompt",
        json!({
            "sessionId": "s",
            "contentBlocks": [{"type": "text", "text": "hi"}],
            "timeZone": "Mars",
        }),
        "timeZone must be UTC or a valid IANA Area/Location name: \"Mars\"",
    )
    .await;
    assert_error(
        &client,
        "session/prompt",
        json!({
            "sessionId": "s",
            "contentBlocks": [{"type": "image", "data": "aGk=", "mimeType": "image/png"}],
        }),
        "SDK image prompt requires an attachment store",
    )
    .await;

    let query_requirements =
        "session/query requires a non-empty sessionId and contentBlocks, with an optional timeZone";
    assert_error(&client, "session/query", json!({}), query_requirements).await;
    assert_error(
        &client,
        "session/query",
        json!({"sessionId": "s", "contentBlocks": [{"type": "text", "text": "hi"}], "extra": 1}),
        query_requirements,
    )
    .await;
    assert_error(
        &client,
        "session/query",
        json!({"sessionId": "s", "contentBlocks": [{"type": "text", "text": "hi"}], "timeZone": 7}),
        "session/query timeZone must be a string",
    )
    .await;
    assert_error(
        &client,
        "session/query",
        json!({"sessionId": "s", "contentBlocks": []}),
        "session/query requires a non-empty contentBlocks array",
    )
    .await;
    assert_error(
        &client,
        "session/query",
        json!({"sessionId": "s", "contentBlocks": [42]}),
        "SDK content blocks require a string type",
    )
    .await;
    assert_error(
        &client,
        "session/query",
        json!({"sessionId": "s", "contentBlocks": [{"type": "text"}]}),
        "SDK text blocks require only type and string text",
    )
    .await;
    assert_error(
        &client,
        "session/query",
        json!({"sessionId": "s", "contentBlocks": [{"type": "text", "text": "hi", "extra": 1}]}),
        "SDK text blocks require only type and string text",
    )
    .await;
    assert_error(
        &client,
        "session/query",
        json!({
            "sessionId": "s",
            "contentBlocks": [{"type": "image", "data": "aGk=", "mimeType": "image/tiff"}],
        }),
        "SDK encoded images require string data, a supported mimeType and an optional string name",
    )
    .await;
    assert_error(
        &client,
        "session/query",
        json!({"sessionId": "s", "contentBlocks": [{"type": "image"}]}),
        "SDK image blocks require encoded data or a durable attachment reference",
    )
    .await;
    assert_error(
        &client,
        "session/query",
        json!({"sessionId": "s", "contentBlocks": [{"type": "text", "text": "   "}]}),
        "session/query requires non-blank text or non-text content",
    )
    .await;

    // A valid query falls back to a prompt (no commands service in the port).
    // The replay provider has no streams, so the turn itself fails later; the
    // receipt is already committed.
    let result = client
        .call_ok(
            "session/query",
            json!({"sessionId": "s", "contentBlocks": [{"type": "text", "text": "hi"}]}),
        )
        .await;
    assert_eq!(result["kind"], json!("prompt"));
    assert!(result["messageId"].as_str().is_some());

    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    client.finish().await;
}

#[tokio::test]
async fn resume_validation() {
    let rig = rig(vec![]);
    let workspace = rig.workspace.clone();
    let sessions_dir = rig.sessions_dir.clone();
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());
    client
        .call_ok("initialize", initialize_params(&workspace))
        .await;

    assert_error(
        &client,
        "session/resume",
        json!({}),
        "session/resume requires a non-empty sessionId string",
    )
    .await;
    assert_error(
        &client,
        "session/resume",
        json!({"sessionId": ""}),
        "session/resume requires a non-empty sessionId string",
    )
    .await;
    assert_error(
        &client,
        "session/resume",
        json!({"sessionId": "x", "bogus": 1}),
        "unknown session/resume parameter \"bogus\"; expected sessionId and optional permissionMode",
    )
    .await;
    assert_error(
        &client,
        "session/resume",
        json!({"sessionId": "x", "permissionMode": ""}),
        "session/resume permissionMode must be a non-empty string",
    )
    .await;
    // permissionMode validation precedes the store lookup (TS order).
    assert_error(
        &client,
        "session/resume",
        json!({"sessionId": "x", "permissionMode": "plan"}),
        "session/resume permissionMode requires the permission-presets service",
    )
    .await;
    assert_error(
        &client,
        "session/resume",
        json!({"sessionId": "missing"}),
        "session \"missing\" not found",
    )
    .await;

    // An open session cannot be resumed.
    client
        .call_ok(
            "session/prompt",
            json!({
                "sessionId": "live",
                "contentBlocks": [{"type": "text", "text": "hi"}],
            }),
        )
        .await;
    assert_error(
        &client,
        "session/resume",
        json!({"sessionId": "live"}),
        "SDK session is already open or opening: live",
    )
    .await;

    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    client.finish().await;
    drop(rig.server);
    let scratch = rig.scratch;

    // A persisted-but-not-open session reaches the port boundary: restoration
    // is not implemented in dsh-loop, so the refusal is loud.
    let rig2 = common::rig_at(scratch, std::path::PathBuf::from(&workspace), vec![]);
    assert_eq!(rig2.sessions_dir, sessions_dir);
    let (client2, server_task2) = TestClient::connect(&rig2.server, allow_all());
    client2
        .call_ok("initialize", initialize_params(&workspace))
        .await;
    assert_error(
        &client2,
        "session/resume",
        json!({"sessionId": "live"}),
        "session/resume is not available in this port: dsh-loop does not restore persisted \
         sessions (session \"live\")",
    )
    .await;
    client2.call_ok("shutdown", json!({})).await;
    server_task2.await.expect("server task joins");
    client2.finish().await;
}

#[tokio::test]
async fn wait_and_working_directory() {
    let rig = rig(vec![]);
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());
    client
        .call_ok("initialize", initialize_params(&rig.workspace))
        .await;

    assert_error(
        &client,
        "session/wait",
        json!({}),
        "session/wait requires a sessionId string",
    )
    .await;
    assert_error(
        &client,
        "session/wait",
        json!({"sessionId": "ghost"}),
        "unknown SDK session: ghost",
    )
    .await;

    assert_error(
        &client,
        "session/working-directory/get",
        json!({}),
        "working-directory requests require a non-empty sessionId",
    )
    .await;
    assert_error(
        &client,
        "session/working-directory/set",
        json!({"sessionId": "wd"}),
        "working-directory set requires a path string",
    )
    .await;
    assert_error(
        &client,
        "session/working-directory/set",
        json!({"sessionId": "wd", "path": ""}),
        "working-directory: path must not be empty",
    )
    .await;
    assert_error(
        &client,
        "session/working-directory/set",
        json!({"sessionId": "wd", "path": "/definitely/not/a/directory"}),
        "working-directory: directory does not exist: \"/definitely/not/a/directory\"",
    )
    .await;

    // An unknown id lazily creates the session at the configured cwd.
    let result = client
        .call_ok("session/working-directory/get", json!({"sessionId": "wd"}))
        .await;
    assert_eq!(result, json!({"cwd": rig.workspace}));

    // A relative path resolves against the current directory.
    let subdir = std::path::Path::new(&rig.workspace).join("sub");
    std::fs::create_dir_all(&subdir).expect("subdir");
    let subdir = subdir.to_string_lossy().replace('\\', "/");
    let result = client
        .call_ok(
            "session/working-directory/set",
            json!({"sessionId": "wd", "path": "sub"}),
        )
        .await;
    assert_eq!(result, json!({"cwd": subdir}));
    let result = client
        .call_ok("session/working-directory/get", json!({"sessionId": "wd"}))
        .await;
    assert_eq!(result, json!({"cwd": subdir}));

    // After shutdown the server rejects new work (direct dispatch: the
    // transport is already closed by the shutdown answer).
    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    let error = rig
        .server
        .handle_request(
            "session/prompt",
            &json!({"sessionId": "wd", "contentBlocks": [{"type": "text", "text": "hi"}]})
                .as_object()
                .expect("object")
                .clone(),
        )
        .await
        .expect_err("shutting down");
    assert_eq!(error.to_string(), "SDK server is shutting down");
    client.finish().await;
}
