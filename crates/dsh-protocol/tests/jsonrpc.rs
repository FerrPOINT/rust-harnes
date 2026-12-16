//! Unit tests for the JSON-RPC envelopes and method types.

use dsh_protocol::jsonrpc::{
    ApprovalRequestOutcome, ApprovalRequestResult, CommandResult, InitializeParams, JsonRpcError,
    JsonRpcId, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, PromptContentBlock,
    SessionPromptParams, SessionQueryResult, UserQuestionResult, method,
};
use dsh_protocol::message::{ContentBlock, ImageMediaType};
use serde_json::{Value, json};

#[test]
fn request_envelope_round_trip() {
    let params = InitializeParams {
        cwd: "/repo".into(),
        approval_requests: Some(true),
        provider: "deepseek-official".into(),
        model: "deepseek-v4".into(),
        reasoning_effort: None,
        max_tokens: None,
        capabilities: None,
    };
    let request = JsonRpcRequest {
        jsonrpc: Default::default(),
        id: JsonRpcId::Number(1),
        method: method::INITIALIZE.into(),
        params: Some(serde_json::to_value(&params).expect("params serialize")),
    };
    let text = serde_json::to_string(&request).expect("request serializes");
    assert_eq!(
        serde_json::from_str::<Value>(&text).expect("valid JSON"),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"cwd": "/repo", "approvalRequests": true, "provider": "deepseek-official", "model": "deepseek-v4"},
        })
    );
    let parsed: JsonRpcRequest = serde_json::from_str(&text).expect("request parses");
    assert_eq!(parsed, request);
}

#[test]
fn notification_has_no_id() {
    let notification = JsonRpcNotification {
        jsonrpc: Default::default(),
        method: method::SESSION_STATUS.into(),
        params: Some(json!({"sessionId": "s-1", "status": "running"})),
    };
    let value = serde_json::to_value(&notification).expect("notification serializes");
    assert!(value.get("id").is_none());
}

#[test]
fn response_success_and_failure() {
    let success: JsonRpcResponse = serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": 7, "result": {}
    }))
    .expect("success response parses");
    assert!(matches!(success, JsonRpcResponse::Success(_)));

    let failure: JsonRpcResponse = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": "req-9",
        "error": {"code": -32603, "message": "handler exploded"},
    }))
    .expect("failure response parses");
    let JsonRpcResponse::Failure(failure) = failure else {
        panic!("expected a failure response");
    };
    assert_eq!(
        failure.error,
        JsonRpcError {
            code: -32603,
            message: "handler exploded".into(),
            data: None,
        }
    );
}

#[test]
fn prompt_content_block_admits_durable_blocks_and_inline_images() {
    let text: PromptContentBlock =
        serde_json::from_value(json!({"type": "text", "text": "hi"})).expect("text block parses");
    assert!(matches!(
        text,
        PromptContentBlock::Durable(ContentBlock::Text { .. })
    ));

    let durable_image: PromptContentBlock = serde_json::from_value(json!({
        "type": "image",
        "attachment": {
            "attachmentId": "sha256:00",
            "mediaType": "image/png",
            "bytes": 1,
            "width": 1,
            "height": 1,
        },
    }))
    .expect("durable image parses");
    assert!(matches!(
        durable_image,
        PromptContentBlock::Durable(ContentBlock::Image { .. })
    ));

    let inline_image: PromptContentBlock = serde_json::from_value(json!({
        "type": "image",
        "data": "aGVsbG8=",
        "mimeType": "image/png",
    }))
    .expect("inline image parses");
    let PromptContentBlock::InlineImage(image) = inline_image else {
        panic!("expected an inline image");
    };
    assert_eq!(image.mime_type, ImageMediaType::Png);
}

#[test]
fn session_query_result_variants() {
    let prompt: SessionQueryResult =
        serde_json::from_value(json!({"kind": "prompt", "messageId": "m-1"})).expect("parses");
    assert!(matches!(prompt, SessionQueryResult::Prompt { .. }));

    let command: SessionQueryResult = serde_json::from_value(json!({
        "kind": "command",
        "execution": {
            "commandId": "c-1",
            "result": {"kind": "success"},
        },
    }))
    .expect("parses");
    let SessionQueryResult::Command { execution } = command else {
        panic!("expected a command result");
    };
    assert!(matches!(
        execution.result,
        CommandResult::Success { text: None, .. }
    ));
}

#[test]
fn approval_result_and_user_question_result() {
    let result: ApprovalRequestResult =
        serde_json::from_value(json!({"outcome": "allowed-once"})).expect("parses");
    assert_eq!(result.outcome, ApprovalRequestOutcome::AllowedOnce);

    let answered: UserQuestionResult =
        serde_json::from_value(json!({"answers": [{"id": "q1", "selected": ["yes"]}]}))
            .expect("answer parses");
    assert!(matches!(answered, UserQuestionResult::Answer(_)));
    assert!(
        serde_json::from_value::<UserQuestionResult>(json!({"answers": [
            {"id": "q1", "selected": ["yes"], "custom": null}
        ]}))
        .is_err()
    );

    let cancelled: UserQuestionResult =
        serde_json::from_value(json!({"cancelled": true})).expect("cancel parses");
    assert!(matches!(cancelled, UserQuestionResult::Cancelled(_)));
}

#[test]
fn prompt_params_carry_session_id_and_timezone() {
    let params: SessionPromptParams = serde_json::from_value(json!({
        "sessionId": "s-1",
        "contentBlocks": [{"type": "text", "text": "hi"}],
        "timeZone": "UTC",
    }))
    .expect("params parse");
    assert_eq!(params.session_id.as_str(), "s-1");
    assert_eq!(params.time_zone.as_deref(), Some("UTC"));
}
