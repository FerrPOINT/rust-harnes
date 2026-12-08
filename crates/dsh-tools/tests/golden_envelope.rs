//! Golden `tool/result` envelopes replayed against the pipeline: the exact
//! model-facing content, structured error identity, and metadata recorded by
//! the TS harness fixtures must match what this pipeline produces.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use common::{FixedApproval, TestTool, boxed, tool};
use dsh_protocol::events::{ApprovalOutcome, SessionEventKind, ToolError, ToolResultData};
use dsh_protocol::ids::{MessageId, ToolCallId};
use dsh_protocol::session::{SessionRecord, parse_session_record};
use dsh_tools::{
    PreExecuteHook, PreToolDecision, ToolExecutionInput, ToolExecutionResult, ToolPipeline,
    ToolRegistry,
};
use serde_json::{Value, json};

fn fixtures_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .expect("fixtures directory must exist")
}

/// The `tool/result` payload of the fixture row answering `call_id`.
fn golden_tool_result(relative: &str, call_id: &str) -> ToolResultData {
    let path = fixtures_root().join(relative);
    let text = fs::read_to_string(&path).expect("fixture file is readable");
    let (index, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("\"tool/result\"") && line.contains(call_id))
        .unwrap_or_else(|| panic!("{relative}: no tool/result row for {call_id}"));
    let mut value: Value = serde_json::from_str(line).expect("fixture line is valid JSON");
    let object = value.as_object_mut().expect("a row is an object");
    object
        .entry("seq")
        .or_insert_with(|| Value::from(index as u64));
    object.entry("time").or_insert_with(|| Value::from(0));
    let normalized = serde_json::to_string(&value).expect("normalized row serializes");
    let record = parse_session_record(&normalized)
        .unwrap_or_else(|error| panic!("{relative}: failed to parse: {error}"));
    match record {
        SessionRecord::Event(event) => match event.kind {
            SessionEventKind::ToolResult(data) => data,
            other => panic!("{relative}: expected tool/result, got {other:?}"),
        },
        other => panic!("{relative}: expected an event row, got {other:?}"),
    }
}

/// The durable projection of `result` equals the golden payload: the message
/// (with the writer-assigned id), the structured error, and the metadata.
fn assert_golden_envelope(
    golden: &ToolResultData,
    result: &ToolExecutionResult,
    call_id: &str,
    message_id: &str,
) {
    let message = result.to_result_message(&ToolCallId::new(call_id), MessageId::new(message_id));
    assert_eq!(
        serde_json::to_value(&golden.message).expect("golden message serializes"),
        serde_json::to_value(&message).expect("message serializes"),
    );
    assert_eq!(golden.error, result.error_info().cloned());
    assert_eq!(golden.meta.as_ref(), result.meta());
}

/// `fixtures/session/hook-cc-pretool-ask`: an `ask` hook, a rejection, and
/// the resulting `ApprovalError`/`APPROVAL_REJECTED` envelope.
#[tokio::test]
async fn rejected_approval_matches_the_golden_envelope() {
    let call_id = "call_00_6k0oGSliVHxGSgqBmMEO4311";
    let golden = golden_tool_result("session/hook-cc-pretool-ask/session.v4.jsonl", call_id);

    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let _tool = registry.register(None, tool("bash")).unwrap();
    let ask: PreExecuteHook = Arc::new(|_, _| {
        boxed(async move {
            PreToolDecision::Ask {
                reason: Some("bash requires manual approval in this session".to_string()),
            }
        })
    });
    let _ask = registry.on_pre_execute(None, ask);
    let approval = FixedApproval::new(ApprovalOutcome::Rejected);

    let pipeline = ToolPipeline::with_approval(&registry, &approval);
    let mut call = ToolExecutionInput::new(
        ToolCallId::new(call_id),
        "bash",
        json!({"command": "echo HELLO", "description": "Echo HELLO"}),
    );
    call.agent = Some(scope);
    let result = pipeline.run(call).await;

    assert!(result.is_error());
    assert_golden_envelope(&golden, &result, call_id, "{{message:5}}");
}

/// `fixtures/sdk/tool-error-details`: a pre-execute denial whose structured
/// identity keeps the transport-raw reason verbatim.
#[tokio::test]
async fn pre_execute_denial_matches_the_golden_envelope() {
    let call_id = "denied-native";
    let golden = golden_tool_result("sdk/tool-error-details/session.v4.jsonl", call_id);

    let registry = ToolRegistry::new();
    let tool = tool("bash");
    let _tool = registry.register(None, tool.clone()).unwrap();
    let deny: PreExecuteHook = Arc::new(|_, _| {
        boxed(async move {
            PreToolDecision::Deny {
                reason: "Auto review rejected tool \"bash\"; its body was not executed".to_string(),
                info: Some(ToolError {
                    name: "AutoReviewDeniedError".to_string(),
                    code: "AUTO_REVIEW_DENIED".to_string(),
                    reason: Some("  transport raw\r\nreason  ".to_string()),
                }),
            }
        })
    });
    let _deny = registry.on_pre_execute(None, deny);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline
        .run(ToolExecutionInput::new(
            ToolCallId::new(call_id),
            "bash",
            json!({"command": "echo AUTO_DENIED"}),
        ))
        .await;

    assert!(result.is_error());
    assert_eq!(tool.call_count(), 0, "a denied body was not executed");
    assert_golden_envelope(&golden, &result, call_id, "{{message:6}}");
}

/// `fixtures/session/tool-call-turn`: a successful call with presentation
/// metadata.
#[tokio::test]
async fn successful_call_matches_the_golden_envelope() {
    let call_id = "call_00_Rn2Mz1y8uZN62ukEXiNO2077";
    let golden = golden_tool_result("session/tool-call-turn/session.v4.jsonl", call_id);

    let registry = ToolRegistry::new();
    let mut tool = TestTool::new("bash", Value::String("SNAPSHOT_OK\n".to_string()));
    tool.meta = Some(json!({"cwd": "{{cwd}}"}));
    let _tool = registry.register(None, std::sync::Arc::new(tool)).unwrap();

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline
        .run(ToolExecutionInput::new(
            ToolCallId::new(call_id),
            "bash",
            json!({"command": "echo SNAPSHOT_OK", "description": "Run echo SNAPSHOT_OK"}),
        ))
        .await;

    assert!(!result.is_error());
    assert_golden_envelope(&golden, &result, call_id, "{{message:5}}");
}
