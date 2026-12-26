//! Approval flow: a fixture tool gated by an `ask` pre-execute hook, resolved
//! through the SDK client's `approval/request` answers (allowed-once,
//! rejected, cancelled, disabled, invalid).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{TestClient, initialize_params, rig, rig_with_mode};
use dsh_loop::session::{LoopSession, system_clock};
use dsh_protocol::events::{ApprovalPolicy, ApprovalPolicyData, SandboxMode, SessionEventKind};
use dsh_protocol::ids::{SessionId, TimestampMs};
use dsh_protocol::llm::{FinishReason, StreamChunk};
use dsh_protocol::message::{ContentBlock, TokenUsage};
use dsh_protocol::session::{SessionHeader, SessionHeaderType};
use dsh_session::{CreateOptions, JsonlStore, SessionStore};
use dsh_tools::{PreToolDecision, Tool, ToolRegistry, ToolRunContext};
use serde_json::{Map, Value, json};

/// The fixture tool: counts executions; never fails.
struct Guarded {
    runs: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Tool for Guarded {
    fn name(&self) -> &str {
        "guarded"
    }

    fn description(&self) -> &str {
        "A tool that requires approval in tests."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static PARAMETERS: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        PARAMETERS.get_or_init(|| {
            json!({"type": "object", "properties": {}})
                .as_object()
                .expect("object")
                .clone()
        })
    }

    async fn execute(
        &self,
        _args: &Value,
        _ctx: &ToolRunContext<'_>,
    ) -> Result<Value, dsh_tools::ToolFailure> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "ran": true }))
    }

    fn render(&self, _args: &Value, _value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: "guarded ran".to_string(),
        }]
    }
}

/// First model call: one tool call to `guarded`.
fn tool_call_stream() -> Vec<StreamChunk> {
    tool_stream("guarded", "call_approval_1", json!({}))
}

fn tool_stream(name: &str, id: &str, args: Value) -> Vec<StreamChunk> {
    let arguments = args.to_string();
    let call_id = dsh_protocol::ids::ToolCallId::new(id);
    vec![
        StreamChunk::BlockStart {
            index: 0,
            block_type: "tool-call".to_string(),
        },
        StreamChunk::ToolCallDelta {
            index: 0,
            id: call_id.clone(),
            name: Some(name.to_string()),
            arguments_delta: arguments.clone(),
        },
        StreamChunk::BlockEnd {
            index: 0,
            block: Box::new(ContentBlock::ToolCall {
                id: call_id,
                name: name.to_string(),
                arguments,
            }),
        },
        StreamChunk::Usage {
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                total_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
            },
        },
        StreamChunk::Finish {
            reason: FinishReason::ToolCalls,
            replay_state: None,
        },
    ]
}

fn escalated_bash() -> Vec<StreamChunk> {
    tool_stream(
        "bash",
        "elevated",
        json!({
            "command": "printf approved > elevated.txt",
            "description": "Write the approved fixture",
            "sandbox_permissions": "danger-full-access",
            "justification": "This fixture needs one write."
        }),
    )
}

#[tokio::test]
async fn bash_approval_controls_only_the_audited_call() {
    for (outcome, approved) in [
        ("allowed-once", true),
        ("rejected", false),
        ("cancelled", false),
    ] {
        let rig = rig_with_mode(
            vec![
                escalated_bash(),
                tool_stream(
                    "bash",
                    "standing",
                    json!({
                        "command": "printf leaked > standing.txt",
                        "description": "Test the standing permissions"
                    }),
                ),
                text_stream(),
            ],
            SandboxMode::ReadOnly,
        );
        let workspace = std::path::Path::new(&rig.workspace);
        let approved_file = workspace.join("elevated.txt");
        let check_before_answer = approved_file.clone();
        let (client, server_task) = TestClient::connect(
            &rig.server,
            Arc::new(move |_| {
                assert!(!check_before_answer.exists(), "Bash ran before approval");
                json!({"outcome": outcome})
            }),
        );
        let mut initialize = initialize_params(&rig.workspace);
        initialize["approvalRequests"] = json!(true);
        client.call_ok("initialize", initialize).await;
        client
            .call_ok(
                "session/prompt",
                json!({
                    "sessionId": "bash-approval",
                    "contentBlocks": [{"type": "text", "text": "Test a single approved command."}]
                }),
            )
            .await;
        client
            .call_ok("session/wait", json!({"sessionId": "bash-approval"}))
            .await;
        let requests = client.approval_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["toolName"], "bash");
        assert_eq!(requests[0]["callId"], "elevated");
        let reason = requests[0]["reason"].as_str().expect("audited reason");
        assert!(reason.contains("escalate sandbox to danger-full-access"));
        assert!(reason.contains("printf approved > elevated.txt"));
        assert!(reason.contains(&rig.workspace));
        assert_eq!(approved_file.exists(), approved);
        assert!(!workspace.join("standing.txt").exists());
        client.call_ok("shutdown", json!({})).await;
        server_task.await.expect("server task joins");
        client.finish().await;

        let records = common::read_jsonl(&common::find_log(&rig.sessions_dir));
        let position = |kind| {
            records
                .iter()
                .position(|event| event["type"] == kind)
                .expect("recorded event")
        };
        let asked = position("approval/asked");
        let decided = position("approval/decided");
        let result = position("tool/result");
        assert!(position("tool/call") < asked && asked < decided && decided < result);
        assert_eq!(records[asked]["data"]["id"], records[decided]["data"]["id"]);
        assert_eq!(records[decided]["data"]["outcome"], outcome);
        assert_eq!(records[result]["data"]["message"]["toolCallId"], "elevated");
        assert_eq!(records[result]["data"]["error"].is_null(), approved);
        let modes: Vec<_> = records
            .iter()
            .filter(|event| event["type"] == "sandbox/mode")
            .filter_map(|event| event["data"]["mode"].as_str())
            .collect();
        assert_eq!(modes, ["read-only"]);
    }
}

#[tokio::test]
async fn bash_resume_keeps_a_recorded_never_ask_policy() {
    let rig = rig_with_mode(vec![escalated_bash(), text_stream()], SandboxMode::ReadOnly);
    let store = JsonlStore::new(&rig.sessions_dir);
    let header = SessionHeader {
        record_type: SessionHeaderType::Expected,
        version: dsh_session::CURRENT_FORMAT_VERSION,
        id: SessionId::new("never-ask"),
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
        .expect("session");
    let session = LoopSession::from_handle(handle, system_clock(), None)
        .await
        .expect("journal");
    session
        .append(
            SessionEventKind::ApprovalPolicy(ApprovalPolicyData {
                policy: ApprovalPolicy::Never,
                source: None,
            }),
            None,
            None,
        )
        .await
        .expect("standing approval policy");
    session.close().await.expect("close saved session");

    let (client, server_task) = TestClient::connect(&rig.server, common::allow_all());
    let mut initialize = initialize_params(&rig.workspace);
    initialize["approvalRequests"] = json!(true);
    client.call_ok("initialize", initialize).await;
    client
        .call_ok("session/resume", json!({"sessionId": "never-ask"}))
        .await;
    client
        .call_ok(
            "session/prompt",
            json!({
                "sessionId": "never-ask",
                "contentBlocks": [{"type": "text", "text": "Test a saved approval policy."}]
            }),
        )
        .await;
    client
        .call_ok("session/wait", json!({"sessionId": "never-ask"}))
        .await;
    assert!(client.approval_requests().is_empty());
    assert!(
        !std::path::Path::new(&rig.workspace)
            .join("elevated.txt")
            .exists()
    );
    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    client.finish().await;
    let records = common::read_jsonl(&common::find_log(&rig.sessions_dir));
    let result = records
        .iter()
        .find(|event| event["type"] == "tool/result")
        .expect("Bash result");
    assert_eq!(result["data"]["error"]["code"], "INVALID_ARGS");
    assert!(
        !records
            .iter()
            .any(|event| event["type"] == "approval/asked")
    );
}

/// Second model call: the closing text.
fn text_stream() -> Vec<StreamChunk> {
    vec![
        StreamChunk::BlockStart {
            index: 0,
            block_type: "text".to_string(),
        },
        StreamChunk::TextDelta {
            index: 0,
            text: "Done.".to_string(),
        },
        StreamChunk::BlockEnd {
            index: 0,
            block: Box::new(ContentBlock::Text {
                text: "Done.".to_string(),
            }),
        },
        StreamChunk::Usage {
            usage: TokenUsage {
                input_tokens: 20,
                output_tokens: 2,
                total_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
            },
        },
        StreamChunk::Finish {
            reason: FinishReason::Stop,
            replay_state: None,
        },
    ]
}

/// Register the guarded tool and the asking hook (after the server's bridge,
/// so the bridge observes the ask through the waterfall). The returned
/// registrations must outlive the scenario (dropping unregisters).
fn install_guarded(
    registry: &ToolRegistry,
    runs: Arc<AtomicUsize>,
) -> (dsh_tools::Registration, dsh_tools::Registration) {
    let tool = registry
        .register(None, Arc::new(Guarded { runs }))
        .expect("register guarded");
    let hook = registry.on_pre_execute(
        None,
        Arc::new(|exec, next| {
            Box::pin(async move {
                if exec.name() == "guarded" {
                    return PreToolDecision::Ask {
                        reason: Some("test policy requires a human".to_string()),
                    };
                }
                next.run(exec).await
            })
        }),
    );
    (tool, hook)
}

struct ApprovalRun {
    log_text: String,
    approval_requests: Vec<Value>,
    runs: usize,
}

/// Drive one prompt through the approval flow and collect the persisted log.
async fn run_approval(enable: bool, answer: Value) -> ApprovalRun {
    let rig = rig(vec![tool_call_stream(), text_stream()]);
    let runs = Arc::new(AtomicUsize::new(0));
    let _registrations = install_guarded(&rig.registry, Arc::clone(&runs));
    let answerer: common::ApprovalAnswerer = Arc::new(move |_| answer.clone());
    let (client, server_task) = TestClient::connect(&rig.server, answerer);

    let mut initialize = initialize_params(&rig.workspace);
    if enable {
        initialize["approvalRequests"] = json!(true);
    }
    client.call_ok("initialize", initialize).await;
    client
        .call_ok(
            "session/prompt",
            json!({
                "sessionId": "s1",
                "contentBlocks": [{"type": "text", "text": "Run the guarded tool."}],
            }),
        )
        .await;
    client
        .call_ok("session/wait", json!({"sessionId": "s1"}))
        .await;

    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    let approval_requests = client.approval_requests();
    client.finish().await;

    let log = common::find_log(rig.scratch.path());
    let log_text = std::fs::read_to_string(log).expect("log reads");
    ApprovalRun {
        log_text,
        approval_requests,
        runs: runs.load(Ordering::SeqCst),
    }
}

#[tokio::test]
async fn allowed_once_executes_the_tool() {
    let run = run_approval(true, json!({"outcome": "allowed-once"})).await;
    assert_eq!(run.runs, 1, "the approved tool ran");
    assert_eq!(run.approval_requests.len(), 1, "one approval request");
    let params = &run.approval_requests[0];
    assert_eq!(params["sessionId"], json!("s1"));
    assert_eq!(params["toolName"], json!("guarded"));
    assert_eq!(params["callId"], json!("call_approval_1"));
    assert_eq!(params["reason"], json!("test policy requires a human"));
    let request_header = run
        .log_text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("valid session record"))
        .find(|event| event["type"] == "request/header")
        .expect("model request header is recorded");
    let tools = request_header["data"]["header"]["tools"]
        .as_array()
        .expect("tool schema reaches the model request");
    assert!(tools.iter().any(|tool| tool["name"] == "guarded"));
    assert!(tools.iter().any(|tool| tool["name"] == "read"));
    assert!(
        run.log_text.contains("\"approval/asked\""),
        "approval/asked recorded:\n{}",
        run.log_text
    );
    assert!(
        run.log_text.contains("\"allowed-once\""),
        "approval/decided allowed-once recorded:\n{}",
        run.log_text
    );
}

#[tokio::test]
async fn overlapping_calls_with_the_same_id_use_their_own_session_approval() {
    let rig = rig(vec![
        tool_call_stream(),
        tool_call_stream(),
        text_stream(),
        text_stream(),
    ]);
    let runs = Arc::new(AtomicUsize::new(0));
    let first_call = Arc::new(tokio::sync::Notify::new());
    let both_calls = Arc::new(tokio::sync::Barrier::new(2));
    let _hold_after_call_is_logged = rig.registry.on_pre_execute(
        None,
        Arc::new({
            let first_call = Arc::clone(&first_call);
            move |exec, next| {
                let first_call = Arc::clone(&first_call);
                let both_calls = Arc::clone(&both_calls);
                Box::pin(async move {
                    first_call.notify_one();
                    both_calls.wait().await;
                    next.run(exec).await
                })
            }
        }),
    );
    let _registrations = install_guarded(&rig.registry, Arc::clone(&runs));
    let (client, server_task) = TestClient::connect(
        &rig.server,
        Arc::new(|params| {
            if params["sessionId"] == "first" {
                json!({"outcome": "allowed-once"})
            } else {
                json!({"outcome": "rejected"})
            }
        }),
    );
    let mut initialize = initialize_params(&rig.workspace);
    initialize["approvalRequests"] = json!(true);
    client.call_ok("initialize", initialize).await;
    for session_id in ["first", "second"] {
        client
            .call_ok(
                "session/prompt",
                json!({
                    "sessionId": session_id,
                    "contentBlocks": [{"type": "text", "text": "Run the guarded tool."}],
                }),
            )
            .await;
        if session_id == "first" {
            tokio::time::timeout(Duration::from_secs(3), first_call.notified())
                .await
                .expect("first tool call is waiting");
        }
    }
    for session_id in ["first", "second"] {
        tokio::time::timeout(
            Duration::from_secs(3),
            client.call_ok("session/wait", json!({"sessionId": session_id})),
        )
        .await
        .expect("both sessions settle independently");
    }
    let requests = client.approval_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request["callId"] == "call_approval_1")
    );
    let mut session_ids: Vec<_> = requests
        .iter()
        .map(|request| request["sessionId"].as_str().expect("session id"))
        .collect();
    session_ids.sort_unstable();
    assert_eq!(session_ids, ["first", "second"]);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    client.call_ok("shutdown", json!({})).await;
    server_task.await.expect("server task joins");
    client.finish().await;
}

#[tokio::test]
async fn shutdown_cancels_an_unanswered_approval() {
    let rig = rig(vec![tool_call_stream()]);
    let runs = Arc::new(AtomicUsize::new(0));
    let _registrations = install_guarded(&rig.registry, Arc::clone(&runs));
    let records = cancel_waiting_approval(&rig).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_cancelled(&records);
}

#[tokio::test]
async fn shutdown_cancels_bash_before_elevation() {
    let rig = rig_with_mode(vec![escalated_bash()], SandboxMode::ReadOnly);
    let records = cancel_waiting_approval(&rig).await;
    assert!(
        !std::path::Path::new(&rig.workspace)
            .join("elevated.txt")
            .exists()
    );
    assert_cancelled(&records);
}

async fn cancel_waiting_approval(rig: &common::TestRig) -> Vec<Value> {
    let (peer, mut out) = dsh_sdk_server::JsonRpcPeer::new(rig.server.request_handler());
    rig.server.attach_peer(peer.clone());

    let mut initialize = initialize_params(&rig.workspace);
    initialize["approvalRequests"] = json!(true);
    rig.server
        .handle_request("initialize", initialize.as_object().expect("object"))
        .await
        .expect("initialize");
    let prompt = json!({
        "sessionId": "s1",
        "contentBlocks": [{"type": "text", "text": "Run the guarded tool."}],
    });
    rig.server
        .handle_request("session/prompt", prompt.as_object().expect("object"))
        .await
        .expect("prompt");
    let request_id = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(frame) = out.recv().await {
            let frame: Value = serde_json::from_str(&frame).expect("JSON-RPC frame");
            if frame["method"] == "approval/request" {
                return frame["id"].clone();
            }
        }
        panic!("SDK peer closed before requesting approval");
    })
    .await
    .expect("approval request sent");
    tokio::time::timeout(Duration::from_secs(3), rig.server.shutdown())
        .await
        .expect("shutdown settles without an approval response")
        .expect("shutdown");
    peer.process_incoming(
        &json!({
            "jsonrpc": "2.0", "id": request_id, "result": {"outcome": "allowed-once"},
        })
        .to_string(),
    );
    rig.server.detach_peer(&peer);
    peer.close();
    common::read_jsonl(&common::find_log(&rig.sessions_dir))
}

fn assert_cancelled(records: &[Value]) {
    assert!(records.iter().any(|record| {
        record["type"] == "approval/decided" && record["data"]["outcome"] == "cancelled"
    }));
}

#[tokio::test]
async fn rejected_denies_with_the_pipeline_text() {
    let run = run_approval(true, json!({"outcome": "rejected"})).await;
    assert_eq!(run.runs, 0, "the rejected tool never ran");
    assert!(
        run.log_text
            .contains("the user rejected tool \\\"guarded\\\""),
        "denial reason recorded:\n{}",
        run.log_text
    );
    assert!(
        run.log_text.contains("\"rejected\""),
        "approval/decided rejected recorded"
    );
}

#[tokio::test]
async fn cancelled_denies_with_the_pipeline_text() {
    let run = run_approval(true, json!({"outcome": "cancelled"})).await;
    assert_eq!(run.runs, 0, "the cancelled tool never ran");
    assert!(
        run.log_text
            .contains("approval for tool \\\"guarded\\\" was cancelled"),
        "denial reason recorded:\n{}",
        run.log_text
    );
}

#[tokio::test]
async fn disabled_approvals_fall_through_to_the_pipeline() {
    let runs = run_approval(false, json!({"outcome": "allowed-once"})).await;
    assert_eq!(runs.runs, 0, "the tool never ran");
    assert!(
        runs.approval_requests.is_empty(),
        "no approval request without approvalRequests"
    );
    // The pipeline denies an unanswered ask with its APPROVAL_UNAVAILABLE
    // identity, carrying the hook's reason (its default text applies only to
    // reason-less asks).
    assert!(
        runs.log_text.contains("APPROVAL_UNAVAILABLE"),
        "the pipeline's APPROVAL_UNAVAILABLE identity:\n{}",
        runs.log_text
    );
    assert!(
        runs.log_text
            .contains("Error: test policy requires a human"),
        "the hook's reason is the denial text:\n{}",
        runs.log_text
    );
}

#[tokio::test]
async fn invalid_answers_deny_with_the_typeerror_text() {
    let run = run_approval(true, json!({"outcome": "bogus"})).await;
    assert_eq!(run.runs, 0, "the tool never ran");
    assert!(
        run.log_text.contains(
            "approval/request response requires an allowed-once, rejected, or cancelled outcome"
        ),
        "the TS TypeError text denies the call:\n{}",
        run.log_text
    );
}
