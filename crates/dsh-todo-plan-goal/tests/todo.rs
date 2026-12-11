//! The todo capability: the `todo_write` golden replay of
//! `fixtures/session/todo-write`, the `todos` fold, and the argument
//! validation of `packages/todo/tool-todo`.

mod common;

use std::sync::Arc;

use common::{
    MemLog, Rig, assert_golden_envelope, fixtures_root, golden_event, golden_tool_call,
    golden_tool_result, load_events, text_of, turn_start,
};
use dsh_todo_plan_goal::{SessionLog, TODO_WRITE_TOOL, TodoConfig, TodoWriteTool, todos_apply};
use serde_json::json;

const FIXTURE: &str = "session/todo-write/session.v4.jsonl";
const CALL_ID: &str = "call_00_UHvM5RrwIkjNJ9xh3S735164";

fn parallel_config() -> TodoConfig {
    TodoConfig {
        allow_parallel_in_progress: true,
    }
}

fn strict_config() -> TodoConfig {
    TodoConfig {
        allow_parallel_in_progress: false,
    }
}

/// The recorded `todo_write` call replays byte-identically: the model-facing
/// counts text, the envelope, and the committed `todo/write` event.
#[tokio::test]
async fn todo_write_replays_the_golden_fixture() {
    let path = fixtures_root().join(FIXTURE);
    let (name, arguments) = golden_tool_call(&path, CALL_ID);
    assert_eq!(name, TODO_WRITE_TOOL);

    let log = Arc::new(MemLog::new());
    let rig = Rig::new();
    let _tool = TodoWriteTool::new(log.clone(), parallel_config())
        .register(&rig.registry, None)
        .expect("todo_write registers");

    let result = rig.run(CALL_ID, TODO_WRITE_TOOL, arguments).await;

    assert!(!result.is_error());
    assert_eq!(
        text_of(&result),
        "Updated todo list: 1 pending, 2 in progress, 0 completed."
    );
    assert_golden_envelope(&golden_tool_result(&path, CALL_ID), &result);
    let value = result.value().expect("a success carries its value");
    assert_eq!(
        value["counts"],
        json!({"pending": 1, "inProgress": 2, "completed": 0})
    );

    // Exactly one `todo/write` event, identical to the golden row.
    let events = log.snapshot();
    assert_eq!(events.len(), 1, "one call commits one todo/write");
    let golden = golden_event(&path, "\"type\":\"todo/write\"", "read the code");
    assert_eq!(events[0].kind, golden.kind);
}

/// The `todos` fold over the recorded log keeps the latest list through
/// `turn/end`; the next `turn/start` clears it.
#[tokio::test]
async fn todos_fold_replays_the_fixture_and_clears_on_turn_start() {
    let path = fixtures_root().join(FIXTURE);
    let events = load_events(&path);
    let state = events.iter().fold(None, todos_apply);
    let todos = state.expect("the fixture records one todo list");
    assert_eq!(todos.len(), 3);
    assert_eq!(todos[0].content, "read the code");

    let log = MemLog::new();
    let next_turn = log
        .append(turn_start(2))
        .await
        .expect("the in-memory log appends");
    assert_eq!(todos_apply(Some(todos), &next_turn), None);
}

/// Value violations the schema cannot express fail as one
/// `ToolArgsError`/`INVALID_ARGS` (TS `toTodoList`).
#[tokio::test]
async fn todo_write_rejects_invalid_lists() {
    let cases = [
        (
            json!({"todos": [
                {"content": "read the code", "status": "pending"},
                {"content": "read the code", "status": "completed"},
            ]}),
            "todos[1].content duplicates \"read the code\"",
        ),
        (
            json!({"todos": [{"content": "   ", "status": "pending"}]}),
            "todos[0].content must be a non-empty string",
        ),
        (
            json!({"todos": [
                {"content": "a", "status": "in_progress"},
                {"content": "b", "status": "in_progress"},
            ]}),
            "at most one task may be in_progress (got 2)",
        ),
        (json!({}), "missing required property \"todos\""),
        (
            json!({"todos": [{"content": "a"}]}),
            "todos[0].status must be a string",
        ),
        (
            json!({"todos": [{"content": "a", "status": "pending", "extra": 1}]}),
            "todos[0] has unknown key \"extra\"",
        ),
    ];
    for (arguments, detail) in cases {
        let log = Arc::new(MemLog::new());
        let rig = Rig::new();
        let _tool = TodoWriteTool::new(log.clone(), strict_config())
            .register(&rig.registry, None)
            .expect("todo_write registers");
        let result = rig.run("call_bad", TODO_WRITE_TOOL, arguments).await;
        assert!(result.is_error(), "{detail} must fail");
        let info = result.error_info().expect("a failure carries its identity");
        assert_eq!(info.name, "ToolArgsError");
        assert_eq!(info.code, "INVALID_ARGS");
        assert_eq!(
            text_of(&result),
            format!("Error: invalid arguments: {detail}")
        );
        assert!(log.snapshot().is_empty(), "a rejected call commits nothing");
    }
}

/// The parallel policy admits several `in_progress` items; the strict policy
/// rejects them (both description clauses differ, as the TS `describe`).
#[tokio::test]
async fn todo_write_applies_the_parallel_policy() {
    let arguments = json!({"todos": [
        {"content": "a", "status": "in_progress"},
        {"content": "b", "status": "in_progress"},
    ]});

    let parallel = Rig::new();
    let _tool = TodoWriteTool::new(Arc::new(MemLog::new()), parallel_config())
        .register(&parallel.registry, None)
        .expect("todo_write registers");
    let result = parallel
        .run("call_p", TODO_WRITE_TOOL, arguments.clone())
        .await;
    assert!(!result.is_error());
    assert_eq!(
        text_of(&result),
        "Updated todo list: 0 pending, 2 in progress, 0 completed."
    );

    let strict = Rig::new();
    let _tool = TodoWriteTool::new(Arc::new(MemLog::new()), strict_config())
        .register(&strict.registry, None)
        .expect("todo_write registers");
    let result = strict.run("call_s", TODO_WRITE_TOOL, arguments).await;
    assert!(result.is_error());
}

/// A non-agent caller has no owning session to write the list into.
#[tokio::test]
async fn todo_write_requires_an_agent_scope() {
    let rig = Rig::new();
    let _tool = TodoWriteTool::new(Arc::new(MemLog::new()), strict_config())
        .register(&rig.registry, None)
        .expect("todo_write registers");
    let result = rig
        .run_agentless(
            "call_root",
            TODO_WRITE_TOOL,
            json!({"todos": [{"content": "a", "status": "pending"}]}),
        )
        .await;
    assert!(result.is_error());
    let info = result.error_info().expect("a failure carries its identity");
    assert_eq!(info.name, "ToolContextUnavailableError");
    assert_eq!(info.code, "TOOL_CONTEXT_UNAVAILABLE");
}
