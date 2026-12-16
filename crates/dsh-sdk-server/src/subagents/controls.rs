//! Names and control operations within a running subagent tree.

use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use dsh_loop::{Agent, AgentStatus, LoopSession};
use dsh_protocol::events::{
    InboxTarget, SessionEventKind, SubagentCatalogMode, ToolError, TurnEndCancelCause,
};
use dsh_protocol::ids::SessionId;
use dsh_protocol::message::ContentBlock;
use dsh_session::{BranchDiagnostic, list_subagent_descendants};
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::{Group, ROOT_NAME, agent_message, object_schema, tool_failure};

pub(super) fn tools(
    owner: &Arc<Group>,
    agent: &Agent,
    sender_id: SessionId,
    sender_name: &str,
) -> [Arc<dyn Tool>; 3] {
    let group = Arc::downgrade(owner);
    let list = ListAgents {
        group: group.clone(),
        parameters: object_schema(json!({}), &[]),
    };
    let send = SendMessage {
        group,
        sender_id,
        sender_name: sender_name.to_owned(),
        parameters: object_schema(
            json!({
                "agent":{
                    "type":"string",
                    "description":"The name of another agent in your subagent tree, as shown by list_agents.",
                },
                "message":{"type":"string","description":"The message to deliver to the agent."},
            }),
            &["agent", "message"],
        ),
    };
    let wait = WaitAgent {
        session: agent.session(),
        parameters: object_schema(
            json!({"timeout_ms":{
                "type":"integer",
                "description":"Wait in milliseconds, from 10000 through 3600000. Defaults to 30000.",
            }}),
            &[],
        ),
    };
    [Arc::new(list), Arc::new(send), Arc::new(wait)]
}

pub(super) fn interrupt(owner: &Arc<Group>) -> Arc<dyn Tool> {
    Arc::new(InterruptAgent {
        group: Arc::downgrade(owner),
        parameters: object_schema(
            json!({"agent":{"type":"string","description":"The name of a subagent you created."}}),
            &["agent"],
        ),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    agent: String,
    message: String,
}

struct SendMessage {
    group: Weak<Group>,
    sender_id: SessionId,
    sender_name: String,
    parameters: Map<String, Value>,
}

#[async_trait]
impl Tool for SendMessage {
    fn name(&self) -> &str {
        "send_message"
    }

    fn description(&self) -> &str {
        concat!(
            "Send a message to another agent in your subagent tree. ",
            "A working agent receives it at its next step; an idle agent starts a new turn."
        )
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let args: SendArgs = serde_json::from_value(args.clone())
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        if args.message.trim().is_empty() {
            return Err(ToolFailure::new("message must be nonempty"));
        }
        let group = self.group.upgrade().ok_or_else(ToolFailure::aborted)?;
        let closed = group.closed.lock().await;
        if *closed || ctx.cancel_token().is_cancelled() {
            return Err(ToolFailure::aborted());
        }
        let message = agent_message(&self.sender_id, &self.sender_name, &args.message);
        let message_id = message.id.clone();
        group
            .deliver(&self.sender_id, &args.agent, message, ctx.cancel_token())
            .await
            .map_err(tool_failure)?;
        Ok(json!({"messageId":message_id}))
    }

    fn render(&self, args: &Value, _value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: format!(
                "message delivered to agent {}",
                args["agent"].as_str().unwrap_or_default()
            ),
        }]
    }
}

struct InterruptAgent {
    group: Weak<Group>,
    parameters: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InterruptArgs {
    agent: String,
}

#[async_trait]
impl Tool for InterruptAgent {
    fn name(&self) -> &str {
        "interrupt_agent"
    }

    fn description(&self) -> &str {
        "Ask a subagent you created to stop its current work. Use send_message to continue it later."
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let input: InterruptArgs = serde_json::from_value(args.clone())
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        let group = self.group.upgrade().ok_or_else(ToolFailure::aborted)?;
        let closed = group.closed.lock().await;
        if *closed || ctx.cancel_token().is_cancelled() {
            return Err(ToolFailure::aborted());
        }
        let entry = group
            .resolve_child(&input.agent)
            .await
            .map_err(tool_failure)?;
        let child = group.running.borrow().get(&entry.child_id).cloned();
        if ctx.cancel_token().is_cancelled() {
            return Err(ToolFailure::aborted());
        }
        if let Some(child) = child {
            child
                .cancel(TurnEndCancelCause::Parent, true)
                .await
                .map_err(tool_failure)?;
        }
        Ok(json!({"accepted":true}))
    }

    fn render(&self, args: &Value, _value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: format!(
                "interrupt requested for agent {}",
                args["agent"].as_str().unwrap_or_default()
            ),
        }]
    }
}

struct WaitAgent {
    session: LoopSession,
    parameters: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    timeout_ms: Option<u64>,
}

#[async_trait]
impl Tool for WaitAgent {
    fn name(&self) -> &str {
        "wait_agent"
    }

    fn description(&self) -> &str {
        concat!(
            "Wait for input at your next step, including agent messages and completion notices. ",
            "Returns immediately if input is pending."
        )
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let timeout_error = || {
            ToolFailure::with_info(
                "timeout_ms must be an integer from 10000 through 3600000",
                ToolError {
                    name: "AgentWaitError".to_owned(),
                    code: "WAIT_INVALID_TIMEOUT".to_owned(),
                    reason: None,
                },
            )
        };
        let args: WaitArgs = serde_json::from_value(args.clone()).map_err(|_| timeout_error())?;
        let timeout_ms = args.timeout_ms.unwrap_or(30_000);
        if !(10_000..=3_600_000).contains(&timeout_ms) {
            return Err(timeout_error());
        }
        let queued = Arc::new(Notify::new());
        let _inbox = self.session.bus().on_fn({
            let queued = Arc::clone(&queued);
            move |event| {
                if matches!(&event.kind, SessionEventKind::AgentInboxSpliced(data)
                    if data.target == InboxTarget::NextStep && !data.inserted.is_empty())
                {
                    queued.notify_one();
                }
                Box::pin(async { Ok(()) })
            }
        });
        let input = async {
            while self.session.state().await.inbox.queues.next_step.is_empty() {
                queued.notified().await;
            }
        };
        let timed_out = tokio::select! {
            biased;
            _ = ctx.cancel_token().cancelled() => return Err(ToolFailure::aborted()),
            result = tokio::time::timeout(Duration::from_millis(timeout_ms), input) => result.is_err(),
        };
        Ok(json!({"timedOut":timed_out}))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: value.to_string(),
        }]
    }
}

struct ListAgents {
    group: Weak<Group>,
    parameters: Map<String, Value>,
}

#[async_trait]
impl Tool for ListAgents {
    fn name(&self) -> &str {
        "list_agents"
    }

    fn description(&self) -> &str {
        "List your root agent and reachable continuable descendants with their current status."
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        if !args.as_object().is_some_and(Map::is_empty) {
            return Err(ToolFailure::new(
                "list_agents expects an empty input object",
            ));
        }
        let group = self.group.upgrade().ok_or_else(ToolFailure::aborted)?;
        let branches = tokio::select! {
            biased;
            _ = ctx.cancel_token().cancelled() => return Err(ToolFailure::aborted()),
            result = list_subagent_descendants(&group.store, &group.parent_id) => result
                .map_err(|error| ToolFailure::new(error.to_string()))?,
        };
        let running = group.running.borrow();
        let parent_status = if group.parent.status() == AgentStatus::Idle {
            "inactive"
        } else {
            "running"
        };
        let mut rows =
            vec![json!({"name":ROOT_NAME,"status":parent_status,"description":"root agent"})];
        for branch in branches {
            let name = branch
                .path
                .as_deref()
                .unwrap_or(branch.child.child_id.as_str());
            let status = match branch.diagnostic {
                Some(BranchDiagnostic::Corrupt) => "corrupt",
                Some(BranchDiagnostic::Unsupported) => "unsupported",
                Some(BranchDiagnostic::Unavailable) => "unavailable",
                None if running.contains_key(&branch.child.child_id) => "running",
                None if branch.child.mode == SubagentCatalogMode::Continuable => "inactive",
                None => continue,
            };
            let mut row = json!({"name":name,"status":status});
            if branch.diagnostic.is_none()
                && let Some(label) = branch.child.label
            {
                row["description"] = json!(label);
            }
            rows.push(row);
        }
        Ok(Value::Array(rows))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let lines: Vec<_> = value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let name = row["name"].as_str()?;
                let status = row["status"].as_str()?;
                Some(match row["description"].as_str() {
                    Some(description) => format!("{name} [{status}] — {description}"),
                    None => format!("{name} [{status}]"),
                })
            })
            .collect();
        vec![ContentBlock::Text {
            text: lines.join("\n"),
        }]
    }
}
