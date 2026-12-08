//! The approval seam: `ask` decisions, outcome mapping, and degradation when
//! no service, agent, or channel can answer.

mod common;

use std::sync::Arc;

use common::{FixedApproval, boxed, input, lock, text_of, tool};
use dsh_protocol::events::ApprovalOutcome;
use dsh_tools::{
    APPROVAL_CANCELLED, APPROVAL_REJECTED, APPROVAL_UNAVAILABLE, PreExecuteHook, PreToolDecision,
    ToolPipeline, ToolRegistry,
};

fn asking_hook(reason: Option<&str>) -> PreExecuteHook {
    let reason = reason.map(str::to_string);
    Arc::new(move |_, _| {
        let reason = reason.clone();
        boxed(async move { PreToolDecision::Ask { reason } })
    })
}

#[tokio::test]
async fn allowed_once_runs_the_body_and_records_the_request() {
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let tool = tool("bash");
    let _tool = registry.register(None, tool.clone()).unwrap();
    let _ask = registry.on_pre_execute(
        None,
        asking_hook(Some("bash requires manual approval in this session")),
    );
    let approval = FixedApproval::new(ApprovalOutcome::AllowedOnce);

    let pipeline = ToolPipeline::with_approval(&registry, &approval);
    let mut call = input("bash");
    call.agent = Some(scope);
    let result = pipeline.run(call).await;

    assert!(!result.is_error());
    assert_eq!(text_of(&result), "bash ok");
    assert_eq!(tool.call_count(), 1);

    let requests = lock(&approval.requests);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool_name, "bash");
    assert_eq!(requests[0].call_id.as_str(), "call_bash");
    assert_eq!(
        requests[0].reason.as_deref(),
        Some("bash requires manual approval in this session")
    );
    assert!(!requests[0].cancel.is_cancelled());
}

#[tokio::test]
async fn rejection_denies_with_the_routable_identity() {
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let tool = tool("bash");
    let _tool = registry.register(None, tool.clone()).unwrap();
    let _ask = registry.on_pre_execute(None, asking_hook(Some("needs a human")));
    let approval = FixedApproval::new(ApprovalOutcome::Rejected);

    let pipeline = ToolPipeline::with_approval(&registry, &approval);
    let mut call = input("bash");
    call.agent = Some(scope);
    let result = pipeline.run(call).await;

    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: the user rejected tool \"bash\"");
    let info = result.error_info().unwrap();
    assert_eq!(info.name, "ApprovalError");
    assert_eq!(info.code, APPROVAL_REJECTED);
    assert_eq!(tool.call_count(), 0, "a rejected body never runs");
}

#[tokio::test]
async fn cancelled_approval_denies_with_cancelled_identity() {
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let _tool = registry.register(None, tool("bash")).unwrap();
    let _ask = registry.on_pre_execute(None, asking_hook(None));
    let approval = FixedApproval::new(ApprovalOutcome::Cancelled);

    let pipeline = ToolPipeline::with_approval(&registry, &approval);
    let mut call = input("bash");
    call.agent = Some(scope);
    let result = pipeline.run(call).await;

    assert!(result.is_error());
    assert_eq!(
        text_of(&result),
        "Error: approval for tool \"bash\" was cancelled"
    );
    assert_eq!(result.error_info().unwrap().code, APPROVAL_CANCELLED);
}

#[tokio::test]
async fn unavailable_channel_denies_with_unavailable_identity() {
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let _tool = registry.register(None, tool("bash")).unwrap();
    let _ask = registry.on_pre_execute(None, asking_hook(None));
    let approval = FixedApproval::new(ApprovalOutcome::Unavailable);

    let pipeline = ToolPipeline::with_approval(&registry, &approval);
    let mut call = input("bash");
    call.agent = Some(scope);
    let result = pipeline.run(call).await;

    assert!(result.is_error());
    assert_eq!(
        text_of(&result),
        "Error: tool \"bash\" requires approval, but no approval channel is available"
    );
    assert_eq!(result.error_info().unwrap().code, APPROVAL_UNAVAILABLE);
}

#[tokio::test]
async fn ask_without_a_service_degrades_to_deny() {
    let registry = ToolRegistry::new();
    let _tool = registry.register(None, tool("bash")).unwrap();

    // Without an ask reason, the degradation names the missing support.
    let _ask = registry.on_pre_execute(None, asking_hook(None));
    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("bash")).await;
    assert!(result.is_error());
    assert_eq!(
        text_of(&result),
        "Error: tool \"bash\" requires approval (not yet supported)"
    );
    assert_eq!(result.error_info().unwrap().code, APPROVAL_UNAVAILABLE);
}

#[tokio::test]
async fn ask_without_a_service_keeps_the_hooks_reason() {
    let registry = ToolRegistry::new();
    let _tool = registry.register(None, tool("bash")).unwrap();
    let _ask = registry.on_pre_execute(None, asking_hook(Some("policy demands a human")));

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("bash")).await;
    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: policy demands a human");
    assert_eq!(result.error_info().unwrap().code, APPROVAL_UNAVAILABLE);
}

#[tokio::test]
async fn ask_without_an_agent_degrades_to_deny() {
    let registry = ToolRegistry::new();
    let _tool = registry.register(None, tool("bash")).unwrap();
    let _ask = registry.on_pre_execute(None, asking_hook(None));
    let approval = FixedApproval::new(ApprovalOutcome::AllowedOnce);

    let pipeline = ToolPipeline::with_approval(&registry, &approval);
    // No agent on the call: nothing to route the approval through.
    let result = pipeline.run(input("bash")).await;

    assert!(result.is_error());
    assert_eq!(
        text_of(&result),
        "Error: tool \"bash\" requires approval, but the call has no agent to route it through"
    );
    assert_eq!(result.error_info().unwrap().code, APPROVAL_UNAVAILABLE);
    assert!(
        lock(&approval.requests).is_empty(),
        "the service is never asked without an agent"
    );
}

#[tokio::test]
async fn guards_still_apply_after_an_allowed_approval() {
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let tool = tool("bash");
    let _tool = registry.register(None, tool.clone()).unwrap();
    let _ask = registry.on_pre_execute(None, asking_hook(None));
    let _guard = registry.guard(
        Some(scope),
        Arc::new(|_| Some(dsh_tools::ToolGuardDenial::new("scope is read-only"))),
    );
    let approval = FixedApproval::new(ApprovalOutcome::AllowedOnce);

    let pipeline = ToolPipeline::with_approval(&registry, &approval);
    let mut call = input("bash");
    call.agent = Some(scope);
    let result = pipeline.run(call).await;

    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: scope is read-only");
    assert_eq!(tool.call_count(), 0);
}
