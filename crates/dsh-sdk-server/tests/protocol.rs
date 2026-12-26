//! Protocol validation matrix: every TS error text the SDK server produces,
//! driven through the real transport (wire-level `-32603` assertions).

mod common;

use common::{TestClient, allow_all, initialize_params, rig};
use dsh_loop::session::{LoopSession, system_clock};
use dsh_protocol::events::{SandboxMode, SandboxModeData, SessionEventKind};
use dsh_protocol::ids::{SessionId, TimestampMs, ToolCallId};
use dsh_protocol::llm::{FinishReason, StreamChunk};
use dsh_protocol::message::ContentBlock;
use dsh_protocol::session::{SessionHeader, SessionHeaderType};
use dsh_session::{CreateOptions, JsonlStore, SessionStore};
use serde_json::{Value, json};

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
async fn sdk_cannot_open_or_create_fleet_run_sessions() {
    let rig = rig(vec![]);
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());
    client
        .call_ok("initialize", initialize_params(&rig.workspace))
        .await;

    let id = format!("fleet-run-{}", "a".repeat(64));
    let question = json!({
        "sessionId": id,
        "contentBlocks": [{"type": "text", "text": "hello"}],
    });
    for (method, params) in [
        ("session/prompt", question.clone()),
        ("session/query", question),
        ("session/resume", json!({"sessionId": id})),
        ("session/wait", json!({"sessionId": id})),
        ("session/working-directory/get", json!({"sessionId": id})),
        (
            "session/working-directory/set",
            json!({"sessionId": id, "path": "."}),
        ),
    ] {
        assert_error(
            &client,
            method,
            params,
            "Fleet run sessions require the Fleet run API",
        )
        .await;
    }
    let session_store = dsh_session::JsonlStore::new(&rig.sessions_dir);
    let sessions = dsh_session::SessionStore::list(&session_store)
        .await
        .expect("list sessions");
    assert!(sessions.is_empty(), "rejected requests created no session");
    let cwd = client
        .call_ok(
            "session/working-directory/get",
            json!({"sessionId": "fleet-runner"}),
        )
        .await;
    assert_eq!(cwd, json!({"cwd": rig.workspace}));

    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    client.finish().await;
}

#[tokio::test]
async fn initialize_cannot_adopt_the_mcp_profile_directory() {
    let scratch = tempfile::tempdir().expect("scratch");
    let operator = scratch.path().join("operator");
    let workspace = scratch.path().join("workspace");
    std::fs::create_dir(&operator).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let profile = operator.join("profile.toml");
    std::fs::write(&profile, "# trusted launcher profile").unwrap();
    let composition = dsh_sdk_server::composition::SdkComposition::new(JsonlStore::new(
        scratch.path().join("sessions"),
    ))
    .with_mcp_profile(
        dsh_tools::ToolRegistry::new(),
        None,
        Some(profile.canonicalize().unwrap()),
    )
    .with_provider(std::sync::Arc::new(
        dsh_sdk_server::replay::ReplayProvider::new(Vec::new()),
    ));
    let server = dsh_sdk_server::server::SdkServer::new(composition);
    let (client, task) = TestClient::connect(&server, allow_all());
    assert_error(
        &client,
        "initialize",
        initialize_params(operator.to_str().unwrap()),
        "MCP requires an explicit configuration file outside the workspace",
    )
    .await;
    client
        .call_ok("initialize", initialize_params(workspace.to_str().unwrap()))
        .await;
    client.call_ok("shutdown", json!({})).await;
    task.await.expect("server task joins");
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
        "Image is corrupt or unsupported.",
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

    // Text outside the native command set falls through to the prompt path.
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
async fn sdk_keeps_other_slash_text_on_the_prompt_path() {
    let prompts = [
        "  /feedback fixture remark  ",
        "/permission",
        "/compact extra",
        "/计划\u{0085}design the change",
        "/COMPACT",
    ];
    let rig = rig(prompts.iter().map(|_| finished_stream()).collect());
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());
    client
        .call_ok("initialize", initialize_params(&rig.workspace))
        .await;
    for prompt in prompts {
        let result = client
            .call_ok(
                "session/query",
                json!({
                    "sessionId":"ordinary-slash-text",
                    "contentBlocks":[{"type":"text","text":prompt}],
                }),
            )
            .await;
        assert_eq!(result["kind"], "prompt", "{prompt}");
        client
            .call_ok("session/wait", json!({"sessionId":"ordinary-slash-text"}))
            .await;
    }
    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    client.finish().await;
    let log = common::read_jsonl(&common::find_log(&rig.sessions_dir));
    assert!(!log.iter().any(|row| row["type"] == "command/run"));
    let actual: Vec<_> = log
        .iter()
        .filter(|row| row["type"] == "user/message" && row["data"]["source"]["kind"] == "user")
        .map(|row| row["data"]["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(actual, prompts);
}

#[tokio::test]
async fn resume_validation() {
    let streams = common::golden_streams(&common::golden_lines("text-turn"));
    let rig = rig(streams.clone());
    let workspace = rig.workspace.clone();
    let sessions_dir = rig.sessions_dir.clone();
    let subdir = std::path::Path::new(&workspace).join("nested");
    std::fs::create_dir(&subdir).expect("nested workspace");
    let subdir = subdir.to_string_lossy().replace('\\', "/");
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
        "unknown preset \"plan\" (available: read-only, workspace-write, danger-full-access)",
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
    client
        .call_ok("session/wait", json!({"sessionId": "live"}))
        .await;
    client
        .call_ok(
            "session/working-directory/set",
            json!({"sessionId": "live", "path": "nested"}),
        )
        .await;

    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    client.finish().await;
    drop(rig.server);
    let scratch = rig.scratch;

    let first_log = common::read_jsonl(&common::find_log(&sessions_dir));
    let rig2 = common::rig_at(
        scratch,
        std::path::PathBuf::from(&workspace),
        streams,
        SandboxMode::DangerFullAccess,
    );
    assert_eq!(rig2.sessions_dir, sessions_dir);
    let (client2, server_task2) = TestClient::connect(&rig2.server, allow_all());
    client2
        .call_ok("initialize", initialize_params(&workspace))
        .await;
    assert_eq!(
        client2
            .call_ok(
                "session/resume",
                json!({"sessionId": "live", "permissionMode": "read-only"})
            )
            .await,
        json!({})
    );
    assert_eq!(
        client2
            .call_ok(
                "session/working-directory/get",
                json!({"sessionId": "live"})
            )
            .await,
        json!({"cwd": subdir})
    );
    client2
        .call_ok(
            "session/prompt",
            json!({
                "sessionId": "live",
                "contentBlocks": [{"type": "text", "text": "next prompt"}],
            }),
        )
        .await;
    client2
        .call_ok("session/wait", json!({"sessionId": "live"}))
        .await;
    client2.call_ok("shutdown", json!({})).await;
    server_task2.await.expect("server task joins");
    client2.finish().await;
    let final_log = common::read_jsonl(&common::find_log(&sessions_dir));
    assert!(
        final_log.starts_with(&first_log),
        "resume preserves the committed prefix"
    );
    let resumed_policy = final_log[first_log.len()..]
        .iter()
        .find(|record| record["type"] == "sandbox/mode")
        .expect("resume applies the selected preset");
    assert_eq!(resumed_policy["data"]["mode"], "read-only");
    assert!(
        final_log[first_log.len()..].iter().any(|record| {
            record["type"] == "user/message"
                && record["data"]["source"]["kind"] == "runtime-context"
                && record["data"]["source"]["sections"]
                    .as_array()
                    .is_some_and(|sections| {
                        sections.iter().any(|section| {
                            section["name"] == "working-directory:current"
                                && section["text"]
                                    == format!("Current working directory: {}.", json!(subdir))
                        })
                    })
        }),
        "the resumed prompt uses the directory from the journal"
    );
    let turns: Vec<_> = final_log
        .iter()
        .filter(|record| record["type"] == "turn/end")
        .map(|record| record["data"].clone())
        .collect();
    assert_eq!(
        turns,
        vec![
            json!({"turn": 1, "reason": {"kind": "completed"}}),
            json!({"turn": 2, "reason": {"kind": "completed"}}),
        ]
    );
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
        json!({"sessionId": "wd", "path": "missing-directory"}),
        "working-directory: directory does not exist: \"missing-directory\"",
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
    let other = client
        .call_ok(
            "session/working-directory/get",
            json!({"sessionId": "other"}),
        )
        .await;
    assert_eq!(other, json!({"cwd": rig.workspace}));

    std::fs::remove_dir(&subdir).expect("working directory disappears");
    let recovered = client
        .call_ok("session/working-directory/get", json!({"sessionId": "wd"}))
        .await;
    assert_eq!(recovered, json!({"cwd": rig.workspace}));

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

fn write_stream(id: &str, content: &str) -> Vec<StreamChunk> {
    tool_stream(
        id,
        "write",
        json!({"file_path": "answer.txt", "content": content}),
    )
}

fn tool_stream(id: &str, name: &str, args: Value) -> Vec<StreamChunk> {
    let arguments = args.to_string();
    vec![
        StreamChunk::BlockStart {
            index: 0,
            block_type: "tool-call".to_string(),
        },
        StreamChunk::ToolCallDelta {
            index: 0,
            id: ToolCallId::new(id),
            name: Some(name.to_string()),
            arguments_delta: arguments.clone(),
        },
        StreamChunk::BlockEnd {
            index: 0,
            block: Box::new(ContentBlock::ToolCall {
                id: ToolCallId::new(id),
                name: name.to_string(),
                arguments,
            }),
        },
        StreamChunk::Finish {
            reason: FinishReason::ToolCalls,
            replay_state: None,
        },
    ]
}

fn finished_stream() -> Vec<StreamChunk> {
    vec![
        StreamChunk::BlockStart {
            index: 0,
            block_type: "text".to_string(),
        },
        StreamChunk::TextDelta {
            index: 0,
            text: "Done".to_string(),
        },
        StreamChunk::BlockEnd {
            index: 0,
            block: Box::new(ContentBlock::Text {
                text: "Done".to_string(),
            }),
        },
        StreamChunk::Finish {
            reason: FinishReason::Stop,
            replay_state: None,
        },
    ]
}

#[tokio::test]
async fn file_tools_follow_each_sessions_committed_directory() {
    let rig = rig(vec![
        write_stream("call_first", "first workspace"),
        finished_stream(),
        write_stream("call_second", "second workspace"),
        finished_stream(),
    ]);
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());
    let origin = std::path::Path::new(&rig.workspace);
    std::fs::create_dir(origin.join("alpha")).expect("first directory");
    std::fs::create_dir(origin.join("beta")).expect("second directory");
    client
        .call_ok("initialize", initialize_params(&rig.workspace))
        .await;
    for (session_id, directory) in [("first", "alpha"), ("second", "beta")] {
        client
            .call_ok(
                "session/working-directory/set",
                json!({"sessionId": session_id, "path": directory}),
            )
            .await;
        client.call_ok("session/prompt", json!({"sessionId": session_id, "contentBlocks": [{"type": "text", "text": "Write an answer"}]})).await;
        client
            .call_ok("session/wait", json!({"sessionId": session_id}))
            .await;
    }
    assert_eq!(
        std::fs::read_to_string(origin.join("alpha/answer.txt")).expect("first file"),
        "first workspace"
    );
    assert_eq!(
        std::fs::read_to_string(origin.join("beta/answer.txt")).expect("second file"),
        "second workspace"
    );
    assert!(!origin.join("answer.txt").exists());
    let error = client
        .call_err(
            "session/working-directory/set",
            json!({"sessionId": "first", "path": "../../sessions"}),
        )
        .await;
    assert!(
        error["message"]
            .as_str()
            .expect("error text")
            .contains("escapes the workspace root")
    );
    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server finishes");
    client.finish().await;
}

#[tokio::test]
async fn bash_uses_the_new_sdk_working_directory() {
    let rig = rig(vec![
        tool_stream(
            "old_cwd",
            "bash",
            json!({
                "description": "Write in the first directory",
                "command": "export SHELL_FIXTURE_MARKER=previous; printf first > answer.txt"
            }),
        ),
        finished_stream(),
        tool_stream(
            "new_cwd",
            "bash",
            json!({
                "description": "Write in the second directory",
                "command": "test -z \"$SHELL_FIXTURE_MARKER\" && printf second > answer.txt"
            }),
        ),
        finished_stream(),
    ]);
    let workspace = std::path::Path::new(&rig.workspace);
    std::fs::create_dir(workspace.join("alpha")).expect("alpha directory");
    std::fs::create_dir(workspace.join("beta")).expect("beta directory");
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());
    client
        .call_ok("initialize", initialize_params(&rig.workspace))
        .await;
    for (directory, expected) in [("alpha", "first"), ("beta", "second")] {
        let target = workspace.join(directory);
        client
            .call_ok(
                "session/working-directory/set",
                json!({"sessionId": "move-shell", "path": target}),
            )
            .await;
        client.call_ok(
            "session/prompt",
            json!({"sessionId": "move-shell", "contentBlocks": [{"type": "text", "text": "Write here"}]}),
        ).await;
        client
            .call_ok("session/wait", json!({"sessionId": "move-shell"}))
            .await;
        assert_eq!(
            std::fs::read_to_string(target.join("answer.txt")).expect("Bash file"),
            expected
        );
    }
    assert!(!workspace.join("answer.txt").exists());
    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server finishes");
    client.finish().await;
}

#[tokio::test]
async fn permission_command_blocks_writes_and_survives_resume() {
    let session_id = "permission-switch";
    let rig = rig(vec![write_stream("denied_live", "live"), finished_stream()]);
    let workspace = std::path::PathBuf::from(&rig.workspace);
    let config = initialize_params(&rig.workspace);
    let (client, serving) = TestClient::connect(&rig.server, allow_all());
    client.call_ok("initialize", config.clone()).await;
    let result = client
        .call_ok(
            "session/query",
            json!({
                "sessionId":session_id,"contentBlocks":[{"type":"text","text":"/权限 read-only"}]
            }),
        )
        .await;
    assert_eq!(result["kind"], "command");
    assert_eq!(
        result["execution"]["result"],
        json!({"kind":"success","text":"preset read-only"})
    );
    assert!(client.notifications().iter().any(|message| {
        message["method"] == "session.query.completed"
            && message["params"]["commandId"] == result["execution"]["commandId"]
    }));
    let prompt = json!({
        "sessionId":session_id,"contentBlocks":[{"type":"text","text":"Write a temporary fixture"}]
    });
    let selector = json!({"sessionId":session_id});
    client.call_ok("session/prompt", prompt.clone()).await;
    client.call_ok("session/wait", selector.clone()).await;
    client.call_ok("shutdown", json!({})).await;
    serving.await.expect("SDK finishes");
    client.finish().await;
    assert!(!workspace.join("answer.txt").exists());
    let first_log = common::read_jsonl(&common::find_log(&rig.sessions_dir));
    assert!(first_log.iter().any(|row| row["type"] == "tool/result"
        && row["data"]["message"]["toolCallId"] == "denied_live"
        && row["data"]["message"]["isError"] == true));

    drop(rig.server);
    let restarted = common::rig_at(
        rig.scratch,
        workspace.clone(),
        vec![
            write_stream("denied_after_resume", "resumed"),
            finished_stream(),
        ],
        SandboxMode::DangerFullAccess,
    );
    let (client, serving) = TestClient::connect(&restarted.server, allow_all());
    client.call_ok("initialize", config).await;
    client.call_ok("session/resume", selector.clone()).await;
    client.call_ok("session/prompt", prompt).await;
    client.call_ok("session/wait", selector).await;
    client.call_ok("shutdown", json!({})).await;
    serving.await.expect("restarted SDK finishes");
    client.finish().await;
    assert!(!workspace.join("answer.txt").exists());
    let log = common::read_jsonl(&common::find_log(&restarted.sessions_dir));
    assert!(log.starts_with(&first_log));
    assert!(log.iter().any(|row| row["type"] == "tool/result"
        && row["data"]["message"]["toolCallId"] == "denied_after_resume"
        && row["data"]["message"]["isError"] == true));
}

#[tokio::test]
async fn resumed_read_only_session_keeps_file_write_disabled() {
    let rig = rig(vec![
        write_stream("model_write", "should not write"),
        tool_stream(
            "read_only_shell",
            "bash",
            json!({
                "description": "Attempt to write a temporary fixture",
                "command": "touch ./bash-must-not-write"
            }),
        ),
        finished_stream(),
    ]);
    let store = JsonlStore::new(&rig.sessions_dir);
    let header = SessionHeader {
        record_type: SessionHeaderType::Expected,
        version: dsh_session::CURRENT_FORMAT_VERSION,
        id: SessionId::new("read-only-resume"),
        created_at: TimestampMs(0),
        cwd: Some(rig.workspace.clone()),
        parent_session: None,
        is_seeded: false,
        origin: None,
        delegation_depth: 0,
        agent_preset: None,
    };
    let handle = store
        .create(&header, CreateOptions::default())
        .await
        .expect("session created");
    let session = LoopSession::from_handle(handle, system_clock(), None)
        .await
        .expect("load session");
    session
        .append(
            SessionEventKind::SandboxMode(SandboxModeData {
                mode: SandboxMode::ReadOnly,
                source: None,
            }),
            None,
            None,
        )
        .await
        .expect("record policy");
    session.close().await.expect("close before resuming");

    let (client, server_task) = TestClient::connect(&rig.server, allow_all());
    client
        .call_ok("initialize", initialize_params(&rig.workspace))
        .await;
    client
        .call_ok("session/resume", json!({"sessionId": "read-only-resume"}))
        .await;
    client.call_ok("session/prompt", json!({"sessionId": "read-only-resume", "contentBlocks": [{"type": "text", "text": "Write an answer"}]})).await;
    client
        .call_ok("session/wait", json!({"sessionId": "read-only-resume"}))
        .await;
    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server finishes");
    client.finish().await;

    assert!(
        !std::path::Path::new(&rig.workspace)
            .join("answer.txt")
            .exists()
    );
    assert!(
        !std::path::Path::new(&rig.workspace)
            .join("bash-must-not-write")
            .exists()
    );
    let log = common::read_jsonl(&common::find_log(&rig.sessions_dir));
    let shell_result = &log
        .iter()
        .find(|event| {
            event["type"] == "tool/result"
                && event["data"]["message"]["toolCallId"] == "read_only_shell"
        })
        .expect("durable Bash result")["data"];
    if shell_result["error"].is_null() {
        assert!(
            shell_result["message"]["content"][0]["text"]
                .as_str()
                .expect("shell output")
                .contains("[exit code: 1]")
        );
    } else {
        assert_eq!(shell_result["error"]["code"], "SANDBOX_UNAVAILABLE");
    }
    let request = log
        .iter()
        .find(|line| line["type"] == "request/header")
        .expect("model request recorded");
    let names: Vec<_> = request["data"]["header"]["tools"]
        .as_array()
        .expect("tool schema inventory")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "subagent",
            "list_agents",
            "send_message",
            "wait_agent",
            "interrupt_agent",
            "read",
            "glob",
            "grep",
            "read_image",
            "bash",
            "job_list",
            "job_output",
            "job_kill",
            "skill",
            "ask_user_question",
            "get_goal",
            "create_goal",
            "update_goal",
            "todo_write"
        ]
    );
}

#[tokio::test]
async fn compact_query_records_a_native_result_without_starting_an_ordinary_turn() {
    let rig = rig(vec![
        finished_stream(),
        finished_stream(),
        finished_stream(),
    ]);
    let (client, server_task) = TestClient::connect(&rig.server, allow_all());
    client
        .call_ok("initialize", initialize_params(&rig.workspace))
        .await;
    client
        .call_ok(
            "session/prompt",
            json!({
                "sessionId":"compact-query",
                "contentBlocks":[{"type":"text","text":"old context ".repeat(2_000)}]
            }),
        )
        .await;
    client
        .call_ok("session/wait", json!({"sessionId":"compact-query"}))
        .await;
    let refused = client.call_ok("session/query", json!({
        "sessionId":"compact-query",
        "contentBlocks":[{"type":"image","data":"AQ==","mimeType":"image/png"},{"type":"text","text":"/compact"}]
    })).await;
    assert_eq!(refused["execution"]["result"]["kind"], "error");
    assert_eq!(
        refused["execution"]["result"]["text"],
        "/compact does not accept attachments"
    );
    let compact = client
        .call_ok(
            "session/query",
            json!({
                "sessionId":"compact-query", "contentBlocks":[{"type":"text","text":" \n/压缩\t"}]
            }),
        )
        .await;
    assert_eq!(compact["kind"], "command");
    let execution = &compact["execution"];
    assert_eq!(execution["result"]["kind"], "success");
    let summary_seq = &execution["result"]["sourceEventSeq"];
    assert!(summary_seq.is_number());
    assert!(client.notifications().iter().any(|frame| {
        frame["method"] == "session.query.completed"
            && frame["params"]["commandId"] == execution["commandId"]
            && frame["params"]["finishReason"] == "completed"
            && frame["params"]["finalResponse"] == execution["result"]["text"]
    }));
    let plain = client.call_ok("session/query", json!({
        "sessionId":"compact-query", "contentBlocks":[{"type":"text","text":"/compact extra"}]
    })).await;
    assert_eq!(plain["kind"], "prompt");
    client
        .call_ok("session/wait", json!({"sessionId":"compact-query"}))
        .await;
    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server finishes");
    client.finish().await;

    let log = common::read_jsonl(&common::find_log(&rig.sessions_dir));
    let summary = log
        .iter()
        .find(|line| line["seq"] == *summary_seq)
        .expect("recorded summary");
    assert_eq!(summary["type"], "compaction/summary");
    assert_eq!(summary["data"]["sourceCommandId"], execution["commandId"]);
    assert!(log.iter().any(|line| line["type"] == "command/done"
        && line["data"]["commandId"] == execution["commandId"]
        && line["data"]["sourceEventSeq"] == *summary_seq));
    assert_eq!(
        log.iter()
            .filter(|line| line["type"] == "turn/start")
            .count(),
        2
    );
}

#[tokio::test]
async fn skill_guidance_and_tool_results_survive_sdk_resume() {
    let mut rig = rig(vec![
        tool_stream("load_skill", "skill", json!({"name":"fixture-model"})),
        finished_stream(),
    ]);
    let root = std::path::Path::new(&rig.workspace).join(".agents/skills");
    std::fs::create_dir_all(&root).expect("skill root");
    let model_skill = root.join("fixture-model.md");
    std::fs::write(
        &model_skill,
        "---\nname: fixture-model\ndescription: Model skill\nuser-invocable: false\n---\n\nModel-only instructions.\n",
    )
    .expect("model skill");
    std::fs::write(
        root.join("fixture-owner.md"),
        "---\nname: fixture-owner\ndescription: Owner skill\ndisable-model-invocation: true\n---\n\nUser-only instructions.\n",
    )
    .expect("user skill");

    for (resume, prompt) in [(false, "/fixture-owner /fixture-model"), (true, "Continue")] {
        let (client, server_task) = TestClient::connect(&rig.server, allow_all());
        client
            .call_ok("initialize", initialize_params(&rig.workspace))
            .await;
        if resume {
            client
                .call_ok("session/resume", json!({"sessionId":"skills-test"}))
                .await;
        }
        client
            .call_ok(
                "session/prompt",
                json!({
                    "sessionId":"skills-test", "contentBlocks":[{"type":"text","text":prompt}]
                }),
            )
            .await;
        client
            .call_ok("session/wait", json!({"sessionId":"skills-test"}))
            .await;
        if resume {
            let log = common::read_jsonl(&common::find_log(&rig.sessions_dir));
            let catalogs = log
                .iter()
                .filter(|line| line["data"]["source"]["kind"] == "skill-catalog");
            let catalog_mentions: Vec<_> = catalogs
                .filter(|line| {
                    line["data"]["source"]["entries"]
                        .as_array()
                        .is_some_and(|entries| {
                            entries.iter().any(|entry| entry["name"] == "fixture-model")
                        })
                })
                .collect();
            assert_eq!(
                catalog_mentions.len(),
                1,
                "unchanged catalog reused after resume"
            );
            std::fs::remove_file(&model_skill).expect("remove model skill");
            client.call_ok("session/prompt", json!({
                "sessionId":"skills-test", "contentBlocks":[{"type":"text","text":"Continue again"}]
            })).await;
            client
                .call_ok("session/wait", json!({"sessionId":"skills-test"}))
                .await;
        }
        client.call_ok("shutdown", json!({})).await;
        server_task.await.expect("server finishes");
        client.finish().await;
        if !resume {
            rig = common::rig_at(
                rig.scratch,
                rig.workspace.into(),
                vec![finished_stream(), finished_stream()],
                SandboxMode::DangerFullAccess,
            );
        }
    }

    let log = common::read_jsonl(&common::find_log(&rig.sessions_dir));
    let invocations: Vec<_> = log
        .iter()
        .filter(|line| line["data"]["source"]["kind"] == "skill-invocation")
        .collect();
    assert_eq!(invocations.len(), 1);
    assert_eq!(invocations[0]["data"]["source"]["name"], "fixture-owner");
    assert!(
        invocations[0]["data"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("User-only instructions.")
    );
    let catalogs: Vec<_> = log
        .iter()
        .filter(|line| line["data"]["source"]["kind"] == "skill-catalog")
        .collect();
    assert_eq!(catalogs.len(), 2);
    assert!(catalogs.iter().all(|catalog| {
        !catalog["data"]["source"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "fixture-owner")
    }));
    let update = &catalogs[1]["data"]["source"];
    assert_eq!(update["update"], true);
    assert!(
        !update["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "fixture-model")
    );
    let result = &log
        .iter()
        .find(|line| {
            line["type"] == "tool/result" && line["data"]["message"]["toolCallId"] == "load_skill"
        })
        .expect("durable skill tool result")["data"];
    assert!(result["error"].is_null());
    assert!(
        result["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Model-only instructions.")
    );
}
