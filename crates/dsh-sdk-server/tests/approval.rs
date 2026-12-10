//! Approval flow: a fixture tool gated by an `ask` pre-execute hook, resolved
//! through the SDK client's `approval/request` answers (allowed-once,
//! rejected, cancelled, disabled, invalid).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{TestClient, initialize_params, rig};
use dsh_protocol::llm::{FinishReason, StreamChunk};
use dsh_protocol::message::{ContentBlock, TokenUsage};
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
    vec![
        StreamChunk::BlockStart {
            index: 0,
            block_type: "tool-call".to_string(),
        },
        StreamChunk::ToolCallDelta {
            index: 0,
            id: dsh_protocol::ids::ToolCallId::new("call_approval_1"),
            name: Some("guarded".to_string()),
            arguments_delta: "{}".to_string(),
        },
        StreamChunk::BlockEnd {
            index: 0,
            block: Box::new(ContentBlock::ToolCall {
                id: dsh_protocol::ids::ToolCallId::new("call_approval_1"),
                name: "guarded".to_string(),
                arguments: "{}".to_string(),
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
