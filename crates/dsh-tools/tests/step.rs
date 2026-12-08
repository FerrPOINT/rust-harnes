//! `ToolStep` freeze semantics: capture order, schema projection, and the
//! dispatch-time behaviour of calls admitted by a frozen step.

mod common;

use std::sync::Arc;

use common::{input, text_of, tool};
use dsh_tools::{ToolPipeline, ToolRegistry, ToolStep, UNKNOWN_TOOL};

#[test]
fn capture_preserves_registration_order_and_projects_schemas() {
    let registry = ToolRegistry::new();
    let _b = registry.register(None, tool("beta")).unwrap();
    let _a = registry.register(None, tool("alpha")).unwrap();
    let scope = registry.new_scope(None).unwrap();
    let _c = registry.register(Some(scope), tool("gamma")).unwrap();

    let step = ToolStep::capture(&registry, scope).unwrap();
    let names: Vec<_> = step
        .declarations()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    // Global entries first (registration order), then the scope's own.
    assert_eq!(names, ["beta", "alpha", "gamma"]);
    assert_eq!(step.scope(), scope);

    let schemas = step.schemas();
    assert_eq!(schemas.len(), 3);
    assert_eq!(schemas[0].name, "beta");
    assert_eq!(schemas[0].description, "beta tool");
    assert!(schemas[0].parameters.is_empty());
    assert_eq!(schemas[0].defer_loading, None);
}

#[tokio::test]
async fn a_step_runs_the_same_captured_definition_repeatedly() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    let _tool = registry.register(None, tool.clone()).unwrap();
    let scope = registry.new_scope(None).unwrap();
    let step = Arc::new(ToolStep::capture(&registry, scope).unwrap());

    let pipeline = ToolPipeline::new(&registry);
    for _ in 0..2 {
        let mut call = input("alpha");
        call.agent = Some(scope);
        call.tool_step = Some(Arc::clone(&step));
        let result = pipeline.run(call).await;
        assert!(!result.is_error());
    }
    assert_eq!(tool.call_count(), 2);
}

#[tokio::test]
async fn a_replaced_definition_fails_the_steps_calls_as_unknown_tool() {
    let registry = ToolRegistry::new();
    let original = tool("alpha");
    let handle = registry.register(None, original.clone()).unwrap();
    let scope = registry.new_scope(None).unwrap();
    let step = Arc::new(ToolStep::capture(&registry, scope).unwrap());

    // Replace the tool between the model's request and the call.
    drop(handle);
    let _replacement = registry.register(None, tool("alpha")).unwrap();

    let pipeline = ToolPipeline::new(&registry);
    let mut call = input("alpha");
    call.agent = Some(scope);
    call.tool_step = Some(Arc::clone(&step));
    let result = pipeline.run(call).await;

    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: unknown tool \"alpha\"");
    assert_eq!(result.error_info().unwrap().code, UNKNOWN_TOOL);
}

#[tokio::test]
async fn a_removed_definition_fails_the_steps_calls_as_unknown_tool() {
    let registry = ToolRegistry::new();
    let handle = registry.register(None, tool("alpha")).unwrap();
    let scope = registry.new_scope(None).unwrap();
    let step = Arc::new(ToolStep::capture(&registry, scope).unwrap());

    drop(handle);

    let pipeline = ToolPipeline::new(&registry);
    let mut call = input("alpha");
    call.agent = Some(scope);
    call.tool_step = Some(step);
    let result = pipeline.run(call).await;

    assert!(result.is_error());
    assert_eq!(result.error_info().unwrap().code, UNKNOWN_TOOL);
}

#[tokio::test]
async fn a_tool_added_after_capture_is_not_declared() {
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let step = Arc::new(ToolStep::capture(&registry, scope).unwrap());
    let _late = registry.register(None, tool("late")).unwrap();

    assert!(step.declared("late").is_none());

    let pipeline = ToolPipeline::new(&registry);
    let mut call = input("late");
    call.agent = Some(scope);
    call.tool_step = Some(step);
    let result = pipeline.run(call).await;

    assert!(result.is_error());
    assert_eq!(result.error_info().unwrap().code, UNKNOWN_TOOL);
}

#[tokio::test]
async fn without_a_step_the_call_resolves_the_current_entries() {
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let step = ToolStep::capture(&registry, scope).unwrap();
    let _late = registry.register(None, tool("late")).unwrap();

    assert!(step.declared("late").is_none());

    // A call outside the step sees the tool added after the capture.
    let pipeline = ToolPipeline::new(&registry);
    let mut call = input("late");
    call.agent = Some(scope);
    let result = pipeline.run(call).await;
    assert!(!result.is_error());
}
