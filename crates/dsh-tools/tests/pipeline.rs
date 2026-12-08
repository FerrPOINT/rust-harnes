//! Pipeline staging, hook waterfalls, guards, cancellation, and result
//! observers.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use common::{TestTool, boxed, context_message, input, lock, text_of, tool};
use dsh_protocol::events::ToolError;
use dsh_tools::{
    ExecuteWrapper, PostExecuteHook, PostReplacement, PostToolAccept, PostToolDecision,
    PreExecuteHook, PreToolDecision, PreparedToolCall, ResultObserver, ScheduledToolResult,
    TOOL_ABORTED, TOOL_ABORTED_BEFORE_DISPATCH, ToolFailure, ToolGuard, ToolPipeline, ToolRegistry,
    ToolSource, UNKNOWN_TOOL,
};
use serde_json::Value;

fn recording_hook(log: &Arc<Mutex<Vec<String>>>, label: &str) -> PreExecuteHook {
    let log = Arc::clone(log);
    let label = label.to_string();
    Arc::new(move |exec, next| {
        let log = Arc::clone(&log);
        let label = label.clone();
        boxed(async move {
            lock(&log).push(label);
            next.run(exec).await
        })
    })
}

#[tokio::test]
async fn stage_order_is_pre_guard_wrapper_body_post_observer() {
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));

    let mut tool = TestTool::new("alpha", serde_json::Value::String("alpha ok".to_string()));
    tool.log = Some(Arc::clone(&log));
    let tool = Arc::new(tool);
    let _tool = registry.register(None, tool.clone()).unwrap();

    let _pre_global = registry.on_pre_execute(None, recording_hook(&log, "pre:global"));
    let _pre_scope = registry.on_pre_execute(Some(scope), recording_hook(&log, "pre:scope"));

    let guard: ToolGuard = Arc::new({
        let log = Arc::clone(&log);
        move |_| {
            lock(&log).push("guard".to_string());
            None
        }
    });
    let _guard = registry.guard(Some(scope), guard);

    let wrapper: ExecuteWrapper = Arc::new({
        let log = Arc::clone(&log);
        move |exec, next| {
            let log = Arc::clone(&log);
            boxed(async move {
                lock(&log).push("wrap:before".to_string());
                let result = next.run(exec).await;
                lock(&log).push("wrap:after".to_string());
                result
            })
        }
    });
    let _wrapper = registry.wrap_execute(None, wrapper);

    let post: PostExecuteHook = Arc::new({
        let log = Arc::clone(&log);
        move |exec, result, next| {
            let log = Arc::clone(&log);
            boxed(async move {
                lock(&log).push("post".to_string());
                next.run(exec, result).await
            })
        }
    });
    let _post = registry.on_post_execute(None, post);

    let observer: ResultObserver = Arc::new({
        let log = Arc::clone(&log);
        move |_, _| lock(&log).push("observer".to_string())
    });
    let _observer = registry.on_result(None, observer);

    let pipeline = ToolPipeline::new(&registry);
    let mut call = input("alpha");
    call.agent = Some(scope);
    let result = pipeline.run(call).await;

    assert!(!result.is_error());
    assert_eq!(text_of(&result), "alpha ok");
    assert_eq!(
        lock(&log).as_slice(),
        [
            "pre:global",
            "pre:scope",
            "guard",
            "wrap:before",
            "body:alpha",
            "wrap:after",
            "post",
            "observer",
        ]
    );
}

#[tokio::test]
async fn pre_execute_deny_skips_body_but_receives_post_execute() {
    let registry = ToolRegistry::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let tool = tool("alpha");
    let _tool = registry.register(None, tool.clone()).unwrap();

    let deny: PreExecuteHook = Arc::new(move |_, _| {
        boxed(async move {
            PreToolDecision::Deny {
                reason: "policy says no".to_string(),
                info: Some(ToolError {
                    name: "PolicyError".to_string(),
                    code: "POLICY_DENIED".to_string(),
                    reason: None,
                }),
            }
        })
    });
    let _deny = registry.on_pre_execute(None, deny);
    let _post = registry.on_post_execute(None, {
        let log = Arc::clone(&log);
        Arc::new(move |exec, result, next| {
            let log = Arc::clone(&log);
            boxed(async move {
                lock(&log).push("post".to_string());
                next.run(exec, result).await
            })
        })
    });
    let _observer = registry.on_result(None, {
        let log = Arc::clone(&log);
        Arc::new(move |_, _| lock(&log).push("observer".to_string()))
    });

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: policy says no");
    let info = result.error_info().unwrap();
    assert_eq!(info.name, "PolicyError");
    assert_eq!(info.code, "POLICY_DENIED");
    assert_eq!(tool.call_count(), 0, "the body must not run");
    // A denial is a `post-result`: post-execute and observers still run.
    assert_eq!(lock(&log).as_slice(), ["post", "observer"]);
}

#[tokio::test]
async fn guard_denies_after_pre_execute_policy() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    let _tool = registry.register(None, tool.clone()).unwrap();
    let guard: ToolGuard = Arc::new(|_| Some(dsh_tools::ToolGuardDenial::new("guarded away")));
    let _guard = registry.guard(None, guard);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: guarded away");
    assert!(
        result.error_info().is_none(),
        "a bare denial carries no info"
    );
    assert_eq!(tool.call_count(), 0);
}

#[tokio::test]
async fn post_execute_block_turns_feedback_into_an_error() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    tool.behave(common::Behavior {
        defer: vec![context_message("deferred-by-body")],
        ..common::Behavior::default()
    });
    let _tool = registry.register(None, tool.clone()).unwrap();

    let post: PostExecuteHook = Arc::new(move |_, _, _| {
        boxed(async move {
            PostToolDecision::Block {
                feedback: vec![dsh_protocol::message::ContentBlock::Text {
                    text: "try again with valid input".to_string(),
                }],
                info: None,
                additional_contexts: vec![context_message("decision-context")],
            }
        })
    });
    let _post = registry.on_post_execute(None, post);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(result.is_error());
    assert_eq!(text_of(&result), "try again with valid input");
    let error = result.error().unwrap();
    assert_eq!(error.message, "try again with valid input");
    // The body's deferred context is discarded; the decision's survives.
    let contexts = result.additional_contexts();
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].id.as_str(), "decision-context");
}

#[tokio::test]
async fn post_execute_value_replacement_re_renders() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    let _tool = registry.register(None, tool.clone()).unwrap();

    let post: PostExecuteHook = Arc::new(move |_, _, _| {
        boxed(async move {
            PostToolDecision::Accept(PostToolAccept {
                replacement: Some(PostReplacement::Value(Value::String("two".to_string()))),
                additional_contexts: vec![context_message("decision-context")],
            })
        })
    });
    let _post = registry.on_post_execute(None, post);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(!result.is_error());
    assert_eq!(text_of(&result), "two");
    assert_eq!(result.value(), Some(&Value::String("two".to_string())));
    assert!(tool.render_count() >= 2, "the replacement re-renders");
    assert_eq!(result.additional_contexts().len(), 1);
}

#[tokio::test]
async fn post_execute_cannot_replace_the_value_of_a_failed_result() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    tool.behave(common::Behavior {
        failure: Some(ToolFailure::new("body failed")),
        ..common::Behavior::default()
    });
    let _tool = registry.register(None, tool.clone()).unwrap();

    let post: PostExecuteHook = Arc::new(move |_, _, _| {
        boxed(async move {
            PostToolDecision::Accept(PostToolAccept {
                replacement: Some(PostReplacement::Value(Value::Null)),
                additional_contexts: Vec::new(),
            })
        })
    });
    let _post = registry.on_post_execute(None, post);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(result.is_error());
    assert_eq!(
        text_of(&result),
        "Error: tools/post-execute cannot replace the value of a failed result"
    );
}

#[tokio::test]
async fn cancel_before_prepare_bypasses_post_execute() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    let _tool = registry.register(None, tool.clone()).unwrap();

    let post_count = Arc::new(AtomicU64::new(0));
    let observer_count = Arc::new(AtomicU64::new(0));
    let post: PostExecuteHook = Arc::new({
        let post_count = Arc::clone(&post_count);
        move |exec, result, next| {
            let post_count = Arc::clone(&post_count);
            boxed(async move {
                post_count.fetch_add(1, Ordering::SeqCst);
                next.run(exec, result).await
            })
        }
    });
    let _post = registry.on_post_execute(None, post);
    let observer: ResultObserver = Arc::new({
        let observer_count = Arc::clone(&observer_count);
        move |_, _| {
            observer_count.fetch_add(1, Ordering::SeqCst);
        }
    });
    let _observer = registry.on_result(None, observer);

    let pipeline = ToolPipeline::new(&registry);
    let call = input("alpha");
    call.cancel.cancel();
    let result = pipeline.run(call).await;

    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: tool call aborted before dispatch");
    let info = result.error_info().unwrap();
    assert_eq!(info.name, "AbortError");
    assert_eq!(info.code, TOOL_ABORTED_BEFORE_DISPATCH);
    assert_eq!(tool.call_count(), 0);
    assert_eq!(
        post_count.load(Ordering::SeqCst),
        0,
        "a final result bypasses post-execute"
    );
    assert_eq!(
        observer_count.load(Ordering::SeqCst),
        1,
        "observers still run"
    );
    assert_eq!(
        tool.finalize_count.load(Ordering::SeqCst),
        1,
        "finalize_content runs exactly once for every outcome"
    );
}

#[tokio::test]
async fn cancel_after_policy_is_a_post_result() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    let _tool = registry.register(None, tool.clone()).unwrap();

    let post_count = Arc::new(AtomicU64::new(0));
    let cancel_in_pre: PreExecuteHook = Arc::new(move |exec, next| {
        boxed(async move {
            exec.cancel_token().cancel();
            next.run(exec).await
        })
    });
    let _pre = registry.on_pre_execute(None, cancel_in_pre);
    let post: PostExecuteHook = Arc::new({
        let post_count = Arc::clone(&post_count);
        move |exec, result, next| {
            let post_count = Arc::clone(&post_count);
            boxed(async move {
                post_count.fetch_add(1, Ordering::SeqCst);
                next.run(exec, result).await
            })
        }
    });
    let _post = registry.on_post_execute(None, post);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(result.is_error());
    assert_eq!(
        result.error_info().unwrap().code,
        TOOL_ABORTED_BEFORE_DISPATCH
    );
    assert_eq!(tool.call_count(), 0, "the body never started");
    assert_eq!(
        post_count.load(Ordering::SeqCst),
        1,
        "cancellation after policy receives post-execute"
    );
}

#[tokio::test]
async fn cancel_after_body_success_becomes_aborted() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    let _tool = registry.register(None, tool.clone()).unwrap();

    let cancel_in_wrapper: ExecuteWrapper = Arc::new(move |exec, next| {
        boxed(async move {
            let result = next.run(exec).await;
            exec.cancel_token().cancel();
            result
        })
    });
    let _wrapper = registry.wrap_execute(None, cancel_in_wrapper);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: tool call aborted");
    let info = result.error_info().unwrap();
    assert_eq!(info.code, TOOL_ABORTED, "the body was invoked");
    assert_eq!(tool.call_count(), 1);
}

#[tokio::test]
async fn body_failure_after_cancel_keeps_its_message_and_gains_aborted_identity() {
    let registry = ToolRegistry::new();
    let tool = Arc::new(TestTool::new("alpha", Value::Null));
    tool.behave(common::Behavior {
        failure: Some(ToolFailure::new("boom")),
        await_cancel: true,
        ..common::Behavior::default()
    });
    let _tool = registry.register(None, tool.clone()).unwrap();

    let pipeline = ToolPipeline::new(&registry);
    let call = input("alpha");
    let token = call.cancel.clone();
    let canceller = tokio::spawn({
        let tool = Arc::clone(&tool);
        async move {
            while tool.call_count() == 0 {
                tokio::task::yield_now().await;
            }
            token.cancel();
        }
    });
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), pipeline.run(call))
        .await
        .expect("the body settles after cancellation");
    canceller.abort();

    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: boom");
    let info = result.error_info().unwrap();
    assert_eq!(info.name, "AbortError");
    assert_eq!(info.code, TOOL_ABORTED);
}

#[tokio::test]
async fn unknown_tool_runs_policy_and_fails_at_dispatch() {
    let registry = ToolRegistry::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let _pre = registry.on_pre_execute(None, recording_hook(&log, "pre"));
    let _post = registry.on_post_execute(None, {
        let log = Arc::clone(&log);
        Arc::new(move |exec, result, next| {
            let log = Arc::clone(&log);
            boxed(async move {
                lock(&log).push("post".to_string());
                next.run(exec, result).await
            })
        })
    });

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("missing")).await;

    assert!(result.is_error());
    assert_eq!(text_of(&result), "Error: unknown tool \"missing\"");
    let info = result.error_info().unwrap();
    assert_eq!(info.name, "ToolNotFoundError");
    assert_eq!(info.code, UNKNOWN_TOOL);
    assert_eq!(lock(&log).as_slice(), ["pre", "post"]);
}

#[tokio::test]
async fn composition_failure_settles_before_policy_as_misconfigured() {
    let source = ToolRegistry::new();
    let registry = ToolRegistry::new();
    let _include = registry
        .include(None, Arc::new(source.clone()) as Arc<dyn ToolSource>)
        .unwrap();
    let _own = registry.register(None, tool("alpha")).unwrap();
    // The ambiguity appears only after both registrations are valid.
    let _alpha = source.register(None, tool("alpha")).unwrap();

    let log = Arc::new(Mutex::new(Vec::new()));
    let _pre = registry.on_pre_execute(None, recording_hook(&log, "pre"));
    let observer_count = Arc::new(AtomicU64::new(0));
    let observer: ResultObserver = Arc::new({
        let observer_count = Arc::clone(&observer_count);
        move |_, _| {
            observer_count.fetch_add(1, Ordering::SeqCst);
        }
    });
    let _observer = registry.on_result(None, observer);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(result.is_error());
    assert_eq!(
        text_of(&result),
        "Error: tool \"alpha\" cannot run because it is misconfigured in this environment; \
         do not retry it; use another tool or tell the user"
    );
    assert_eq!(
        result.error_info().unwrap().code,
        dsh_tools::INVALID_TOOL_COMPOSITION
    );
    assert!(lock(&log).is_empty(), "a refused call reaches no policy");
    assert_eq!(observer_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn deferred_contexts_precede_the_results_own() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    tool.behave(common::Behavior {
        defer: vec![context_message("deferred-by-body")],
        ..common::Behavior::default()
    });
    let _tool = registry.register(None, tool.clone()).unwrap();

    let post: PostExecuteHook = Arc::new(move |_, _, _| {
        boxed(async move {
            PostToolDecision::Accept(PostToolAccept {
                replacement: None,
                additional_contexts: vec![context_message("decision-context")],
            })
        })
    });
    let _post = registry.on_post_execute(None, post);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(!result.is_error());
    let ids: Vec<_> = result
        .additional_contexts()
        .iter()
        .map(|message| message.id.as_str().to_string())
        .collect();
    assert_eq!(ids, ["deferred-by-body", "decision-context"]);
}

#[tokio::test]
async fn conclude_turn_marks_the_successful_result() {
    let registry = ToolRegistry::new();
    let tool = tool("alpha");
    tool.behave(common::Behavior {
        conclude_turn: true,
        ..common::Behavior::default()
    });
    let _tool = registry.register(None, tool.clone()).unwrap();

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert!(!result.is_error());
    assert!(result.concludes_turn());
}

#[tokio::test]
async fn dispatch_rechecks_the_captured_definition() {
    let registry = ToolRegistry::new();
    let handle = registry.register(None, tool("alpha")).unwrap();

    let pipeline = ToolPipeline::new(&registry);
    let prepared = pipeline.prepare(input("alpha")).await;
    let PreparedToolCall::Dispatch(exec) = prepared else {
        panic!("a registered tool dispatches")
    };

    // The registry no longer offers the captured definition at dispatch time.
    drop(handle);
    let outcome = pipeline.dispatch(&exec).await;
    let ScheduledToolResult::PostExecute(result) = &outcome else {
        panic!("an unknown-tool failure still receives post-execute")
    };
    assert!(result.is_error());
    assert_eq!(result.error_info().unwrap().code, UNKNOWN_TOOL);

    let result = pipeline.complete(&exec, outcome).await;
    assert_eq!(text_of(&result), "Error: unknown tool \"alpha\"");
}

#[tokio::test]
async fn project_content_runs_before_post_and_finalize_runs_last() {
    let registry = ToolRegistry::new();
    let mut tool = TestTool::new("alpha", serde_json::Value::String("alpha ok".to_string()));
    tool.project_suffix = Some("projected".to_string());
    tool.finalize_suffix = Some("finalized".to_string());
    let tool = Arc::new(tool);
    let _tool = registry.register(None, tool.clone()).unwrap();

    let seen_by_post = Arc::new(Mutex::new(String::new()));
    let post: PostExecuteHook = Arc::new({
        let seen = Arc::clone(&seen_by_post);
        move |exec, result, next| {
            let seen = Arc::clone(&seen);
            boxed(async move {
                *lock(&seen) = text_of(result);
                next.run(exec, result).await
            })
        }
    });
    let _post = registry.on_post_execute(None, post);

    let pipeline = ToolPipeline::new(&registry);
    let result = pipeline.run(input("alpha")).await;

    assert_eq!(text_of(&result), "alpha ok\nprojected\nfinalized");
    assert_eq!(
        lock(&seen_by_post).as_str(),
        "alpha ok\nprojected",
        "project_content installs content before post-execute"
    );
    assert_eq!(tool.finalize_count.load(Ordering::SeqCst), 1);
}
