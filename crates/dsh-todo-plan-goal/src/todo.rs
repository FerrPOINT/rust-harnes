//! The todo capability (`packages/todo/tool-todo`): the model-facing
//! `todo_write` whole-list replacement and the `todos` fold projection.
//!
//! Each accepted call appends a `todo/write` snapshot to the owning session;
//! replay is last-write-wins, and a later `turn/start` clears the list (the
//! finished checklist stays visible through `turn/end`). The stale-list
//! reminder policy (`reminder.ts`) is not ported: it injects model-visible
//! reminders from step observation, which belongs to the agent-loop
//! integration.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::events::{SessionEvent, SessionEventKind, TodoItem, TodoStatus, TodoWriteData};
use dsh_tools::{
    Registration, RegistryError, ScopeId, Tool, ToolFailure, ToolRegistry, ToolRunContext,
};
use serde_json::{Map, Value, json};

use crate::error::args_error;
use crate::session_log::SessionLog;

/// The model-facing tool name (`TODO_WRITE_TOOL_NAME`).
pub const TODO_WRITE_TOOL: &str = "todo_write";

/// The TS unit's persisted-state version.
pub const TODOS_STATE_VERSION: u32 = 2;

const DESCRIPTION_HEAD: &str = "Record and update a task list to plan multi-step work and show progress; skip it for trivial \
     single-step tasks. Add one todo per concrete step before you start. ";

const DESCRIPTION_PARALLEL: &str = "While work remains, keep the todos being worked on `in_progress`, several only when work \
     runs in parallel. ";

const DESCRIPTION_SINGLE: &str = "While work remains, keep exactly one todo `in_progress`. ";

const DESCRIPTION_TAIL: &str = "Mark each todo `completed` as soon as it is done.";

/// Deployment todo policy (`Config` of `tool-todo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TodoConfig {
    /// Whether several todos may be `in_progress` at once. True suits agents
    /// that run work concurrently; false restores the single-active
    /// discipline and a call marking more is rejected.
    pub allow_parallel_in_progress: bool,
}

/// The model-facing description for one activation (TS `describe`): the
/// active-status clause is the only part the parallel policy changes.
fn describe(allow_parallel: bool) -> String {
    let mut description = String::from(DESCRIPTION_HEAD);
    description.push_str(if allow_parallel {
        DESCRIPTION_PARALLEL
    } else {
        DESCRIPTION_SINGLE
    });
    description.push_str(DESCRIPTION_TAIL);
    description
}

/// The `todos` fold (`todos` projection, `stateVersion` 2): the latest whole
/// `todo/write` list, cleared by the next `turn/start`; `None` before the
/// first write or after a later turn begins.
pub fn todos_apply(state: Option<Vec<TodoItem>>, event: &SessionEvent) -> Option<Vec<TodoItem>> {
    match &event.kind {
        SessionEventKind::TodoWrite(data) => Some(data.todos.clone()),
        SessionEventKind::TurnStart(_) => None,
        _ => state,
    }
}

/// The `todo_write` tool bound to one session log.
pub struct TodoWriteTool {
    log: Arc<dyn SessionLog>,
    allow_parallel: bool,
    description: String,
    parameters: Map<String, Value>,
}

impl TodoWriteTool {
    /// The tool with the deployment's parallel policy applied to its
    /// description and validation.
    pub fn new(log: Arc<dyn SessionLog>, config: TodoConfig) -> Self {
        Self {
            log,
            allow_parallel: config.allow_parallel_in_progress,
            description: describe(config.allow_parallel_in_progress),
            parameters: parameters_schema(),
        }
    }

    /// Register `todo_write` in `scope` (`None` = the global layer).
    pub fn register(
        self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
    ) -> Result<Registration, RegistryError> {
        registry.register(scope, Arc::new(self))
    }
}

/// The model-facing parameter schema (`parameters` of the TS definition).
fn parameters_schema() -> Map<String, Value> {
    match json!({
        "type": "object",
        "properties": {
            "todos": {
                "type": "array",
                "description": "The COMPLETE task list, replacing any previous list.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "content": {
                            "type": "string",
                            "description": "What the task is — a short imperative line.",
                        },
                        "status": {
                            "type": "string",
                            "enum": ["pending", "in_progress", "completed"],
                            "description": "pending (not started) | in_progress (now) | completed (done).",
                        },
                    },
                    "required": ["content", "status"],
                },
            },
        },
        "required": ["todos"],
    }) {
        Value::Object(map) => map,
        // The schema literal above is an object by construction.
        _ => Map::new(),
    }
}

/// Parse one raw status string into the enum (TS: schema `enum`).
fn parse_status(index: usize, value: &Value, violations: &mut Vec<String>) -> Option<TodoStatus> {
    match value.as_str() {
        Some("pending") => Some(TodoStatus::Pending),
        Some("in_progress") => Some(TodoStatus::InProgress),
        Some("completed") => Some(TodoStatus::Completed),
        _ => {
            violations.push(format!(
                "todos[{index}].status must be one of \"pending\", \"in_progress\", \"completed\""
            ));
            None
        }
    }
}

/// Validate the raw model arguments against the wire schema the TS registry
/// enforced (`todos` array of strict `{content, status}` objects), then the
/// value constraints the schema cannot express (TS `toTodoList`): trimmed
/// non-empty unique content, and at most one `in_progress` item unless the
/// deployment allows parallel work.
fn to_todo_list(raw: &Value, allow_parallel: bool) -> Result<Vec<TodoItem>, ToolFailure> {
    let mut violations = Vec::new();
    let mut items: Vec<(String, TodoStatus)> = Vec::new();
    match raw {
        Value::Array(entries) => {
            for (index, entry) in entries.iter().enumerate() {
                let Value::Object(object) = entry else {
                    violations.push(format!("todos[{index}] must be an object"));
                    continue;
                };
                for key in object.keys() {
                    if key != "content" && key != "status" {
                        violations.push(format!("todos[{index}] has unknown key \"{key}\""));
                    }
                }
                let content = match object.get("content").and_then(Value::as_str) {
                    Some(content) => Some(content.to_string()),
                    None => {
                        violations.push(format!("todos[{index}].content must be a string"));
                        None
                    }
                };
                let status = match object.get("status") {
                    Some(value) => parse_status(index, value, &mut violations),
                    None => {
                        violations.push(format!("todos[{index}].status must be a string"));
                        None
                    }
                };
                if let (Some(content), Some(status)) = (content, status) {
                    items.push((content, status));
                }
            }
        }
        _ => violations.push("\"todos\" must be an array".to_string()),
    }
    if !violations.is_empty() {
        return Err(args_error(violations));
    }
    let mut todos = Vec::new();
    let mut seen = HashSet::new();
    let mut active = 0_u32;
    for (index, (content, status)) in items.into_iter().enumerate() {
        let content = content.trim().to_string();
        if content.is_empty() {
            return Err(args_error(vec![format!(
                "todos[{index}].content must be a non-empty string"
            )]));
        }
        if !seen.insert(content.clone()) {
            return Err(args_error(vec![format!(
                "todos[{index}].content duplicates {}",
                serde_json::to_string(&content).unwrap_or_else(|_| content.clone())
            )]));
        }
        if status == TodoStatus::InProgress {
            active += 1;
        }
        todos.push(TodoItem { content, status });
    }
    if !allow_parallel && active > 1 {
        return Err(args_error(vec![format!(
            "at most one task may be in_progress (got {active})"
        )]));
    }
    Ok(todos)
}

#[async_trait]
impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        TODO_WRITE_TOOL
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let Value::Object(object) = args else {
            return Err(args_error(vec![
                "\"arguments\" must be an object".to_string(),
            ]));
        };
        let raw = match object.get("todos") {
            Some(raw) => raw.clone(),
            None => {
                return Err(args_error(vec![
                    "missing required property \"todos\"".to_string(),
                ]));
            }
        };
        let todos = to_todo_list(&raw, self.allow_parallel)?;
        if ctx.execution().agent().is_none() {
            // The list is per-agent-session state; a non-agent caller (no
            // owning session) has nowhere to write it. Reject rather than
            // silently no-op.
            return Err(ToolFailure::context_unavailable(
                "todo_write requires an owning agent session",
            ));
        }
        self.log
            .append(SessionEventKind::TodoWrite(TodoWriteData {
                todos: todos.clone(),
            }))
            .await?;
        let count = |status: TodoStatus| todos.iter().filter(|todo| todo.status == status).count();
        Ok(json!({
            "todos": todos,
            "counts": {
                "pending": count(TodoStatus::Pending),
                "inProgress": count(TodoStatus::InProgress),
                "completed": count(TodoStatus::Completed),
            },
        }))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<dsh_protocol::message::ContentBlock> {
        let count = |key: &str| {
            value
                .get("counts")
                .and_then(|counts| counts.get(key))
                .and_then(Value::as_u64)
                .unwrap_or_default()
        };
        vec![dsh_protocol::message::ContentBlock::Text {
            text: format!(
                "Updated todo list: {} pending, {} in progress, {} completed.",
                count("pending"),
                count("inProgress"),
                count("completed")
            ),
        }]
    }
}
