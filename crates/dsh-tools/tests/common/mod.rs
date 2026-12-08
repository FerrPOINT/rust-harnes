//! Shared test utilities: a scriptable tool, hook builders, and assertions.
#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use dsh_protocol::events::ApprovalOutcome;
use dsh_protocol::ids::{MessageId, ToolCallId};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_tools::{
    ApprovalRequest, ApprovalService, BoxFuture, Tool, ToolExecutionInput, ToolExecutionResult,
    ToolFailure, ToolRunContext,
};
use serde_json::{Map, Value};

/// Box an async block as a hook future, tying its lifetime to the captures.
pub fn boxed<'a, T, F>(future: F) -> BoxFuture<'a, T>
where
    F: std::future::Future<Output = T> + Send + 'a,
{
    Box::pin(future)
}

/// Body behaviour of a [`TestTool`].
#[derive(Clone)]
pub struct Behavior {
    /// Canonical value the body returns.
    pub value: Value,
    /// Failure the body returns instead of the value.
    pub failure: Option<ToolFailure>,
    /// The body waits for caller cancellation before returning its outcome.
    pub await_cancel: bool,
    /// Contexts the body defers.
    pub defer: Vec<UserMessage>,
    /// The body concludes the current turn.
    pub conclude_turn: bool,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            value: Value::Null,
            failure: None,
            await_cancel: false,
            defer: Vec::new(),
            conclude_turn: false,
        }
    }
}

/// A scriptable tool: records `execute` arguments and `render` calls, returns
/// the configured outcome, and renders the canonical value as one text block.
pub struct TestTool {
    name: String,
    description: String,
    parameters: Map<String, Value>,
    defer_loading: bool,
    /// Configured body behaviour.
    pub behavior: Mutex<Behavior>,
    /// Arguments of every `execute` call.
    pub calls: Mutex<Vec<Value>>,
    /// `render` invocation count.
    pub renders: AtomicU64,
    /// `finalize_content` invocation count.
    pub finalize_count: AtomicU64,
    /// When set, `finalize_content` appends a text block with this suffix.
    pub finalize_suffix: Option<String>,
    /// `project_content` invocation count.
    pub project_count: AtomicU64,
    /// When set, `project_content` appends a text block with this suffix.
    pub project_suffix: Option<String>,
    /// Fixed presentation metadata.
    pub meta: Option<Value>,
    /// Shared ordered event log the body appends `body:{name}` to, when set.
    pub log: Option<Arc<Mutex<Vec<String>>>>,
}

impl TestTool {
    /// A tool named `name` whose body returns `value`.
    pub fn new(name: &str, value: Value) -> Self {
        Self {
            name: name.to_string(),
            description: format!("{name} tool"),
            parameters: Map::new(),
            defer_loading: false,
            behavior: Mutex::new(Behavior {
                value,
                ..Behavior::default()
            }),
            calls: Mutex::new(Vec::new()),
            renders: AtomicU64::new(0),
            finalize_count: AtomicU64::new(0),
            finalize_suffix: None,
            project_count: AtomicU64::new(0),
            project_suffix: None,
            meta: None,
            log: None,
        }
    }

    /// Set the body behaviour.
    pub fn behave(&self, behavior: Behavior) {
        *lock(&self.behavior) = behavior;
    }

    /// The `execute` call count.
    pub fn call_count(&self) -> usize {
        lock(&self.calls).len()
    }

    /// The `render` invocation count.
    pub fn render_count(&self) -> u64 {
        self.renders.load(Ordering::SeqCst)
    }
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[async_trait]
impl Tool for TestTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    fn defer_loading(&self) -> bool {
        self.defer_loading
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        lock(&self.calls).push(args.clone());
        if let Some(log) = &self.log {
            lock(log).push(format!("body:{}", self.name));
        }
        let behavior = lock(&self.behavior).clone();
        for context in behavior.defer {
            ctx.defer_context(context);
        }
        if behavior.conclude_turn {
            ctx.conclude_turn();
        }
        if behavior.await_cancel {
            ctx.cancel_token().cancelled().await;
        }
        match behavior.failure {
            Some(failure) => Err(failure),
            None => Ok(behavior.value),
        }
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        self.renders.fetch_add(1, Ordering::SeqCst);
        let text = match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        vec![ContentBlock::Text { text }]
    }

    fn presentation_meta(&self, _args: &Value, _value: &Value) -> Option<Value> {
        self.meta.clone()
    }

    fn project_content(
        &self,
        _exec: &dsh_tools::ToolExecution,
        result: &ToolExecutionResult,
    ) -> Option<Vec<ContentBlock>> {
        self.project_count.fetch_add(1, Ordering::SeqCst);
        self.project_suffix.as_ref().map(|suffix| {
            let mut content = result.content().to_vec();
            content.push(ContentBlock::Text {
                text: suffix.clone(),
            });
            content
        })
    }

    fn finalize_content(
        &self,
        _exec: &dsh_tools::ToolExecution,
        result: &ToolExecutionResult,
    ) -> Option<Vec<ContentBlock>> {
        self.finalize_count.fetch_add(1, Ordering::SeqCst);
        self.finalize_suffix.as_ref().map(|suffix| {
            let mut content = result.content().to_vec();
            content.push(ContentBlock::Text {
                text: suffix.clone(),
            });
            content
        })
    }
}

/// A tool named `name` whose body returns `"<name> ok"`.
pub fn tool(name: &str) -> Arc<TestTool> {
    Arc::new(TestTool::new(name, Value::String(format!("{name} ok"))))
}

/// Identity comparison between a registry-returned tool and a `TestTool`.
pub fn ptr_eq_tool(got: &Arc<dyn Tool>, expected: &Arc<TestTool>) -> bool {
    let expected: Arc<dyn Tool> = expected.clone();
    Arc::ptr_eq(got, &expected)
}

/// A minimal root, agent-less call input.
pub fn input(name: &str) -> ToolExecutionInput {
    ToolExecutionInput::new(
        ToolCallId::new(format!("call_{name}")),
        name,
        Value::Object(Map::new()),
    )
}

/// A deferred user context message with a marker id.
pub fn context_message(id: &str) -> UserMessage {
    UserMessage {
        role: UserRole::default(),
        id: MessageId::new(id),
        content: vec![ContentBlock::Text {
            text: format!("context {id}"),
        }],
        source: MessageSource::User {
            client_time_zone: None,
            rpc_id: None,
        },
    }
}

/// The concatenated text of all text blocks of a result.
pub fn text_of(result: &ToolExecutionResult) -> String {
    result
        .content()
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// An approval service returning a fixed outcome and recording requests.
pub struct FixedApproval {
    pub outcome: ApprovalOutcome,
    pub requests: Mutex<Vec<ApprovalRequest>>,
}

impl FixedApproval {
    pub fn new(outcome: ApprovalOutcome) -> Self {
        Self {
            outcome,
            requests: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl ApprovalService for FixedApproval {
    async fn request(&self, request: &ApprovalRequest) -> ApprovalOutcome {
        lock(&self.requests).push(request.clone());
        self.outcome
    }
}
