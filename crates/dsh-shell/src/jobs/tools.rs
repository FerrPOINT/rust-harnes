//! Model-facing controls for an agent's own background jobs.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dsh_protocol::events::{InboxTarget, JobCause, SessionEventKind};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage};
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::{Job, Jobs, lock};
use crate::args_error;

#[derive(Clone, Copy)]
enum Operation {
    List,
    Output,
    Kill,
}

struct JobTool {
    jobs: Arc<Jobs>,
    operation: Operation,
    parameters: Map<String, Value>,
}

pub(crate) fn definitions(jobs: Arc<Jobs>) -> [Arc<dyn Tool>; 3] {
    [Operation::List, Operation::Output, Operation::Kill].map(|operation| {
        let mut properties = Map::new();
        let mut required = Vec::new();
        if !matches!(operation, Operation::List) {
            properties.insert("job_id".into(), json!({
                "type":"string","description":"Job id returned by the tool that started the background work.",
            }));
            required.push("job_id");
        }
        match operation {
            Operation::Output => {
                properties.insert("wait".into(), json!({
                    "type":"boolean","description":"Wait for completion or the read timeout. The command keeps running on timeout.",
                }));
                properties.insert("timeout_ms".into(), json!({
                    "type":"number","description":"Maximum wait duration in milliseconds when wait is true.",
                }));
            }
            Operation::Kill => {
                properties.insert("reason".into(), json!({
                    "type":"string","description":"Optional short reason recorded in the job result.",
                }));
            }
            Operation::List => {}
        }
        Arc::new(JobTool {
            jobs: jobs.clone(),
            operation,
            parameters: Map::from_iter([
                ("type".into(), json!("object")),
                ("properties".into(), Value::Object(properties)),
                ("required".into(), json!(required)),
                ("additionalProperties".into(), json!(false)),
            ]),
        }) as Arc<dyn Tool>
    })
}

pub(super) fn status_line(view: &Value) -> String {
    let status = view["status"].as_str().unwrap_or_default();
    if let Some(detail) = view["detail"].as_str() {
        format!("[status: {status}, {detail}]")
    } else {
        format!("[status: {status}]")
    }
}

#[async_trait]
impl Tool for JobTool {
    fn name(&self) -> &str {
        match self.operation {
            Operation::List => "job_list",
            Operation::Output => "job_output",
            Operation::Kill => "job_kill",
        }
    }

    fn description(&self) -> &str {
        match self.operation {
            Operation::List => "List your running and finished background jobs.",
            Operation::Output => "Read output from a background job since the previous read.",
            Operation::Kill => "Request cancellation of a running background job.",
        }
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        matches!(self.operation, Operation::List)
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        if ctx.cancel_token().is_cancelled() {
            return Err(ToolFailure::aborted());
        }
        if matches!(self.operation, Operation::List) {
            return Ok(Value::Array(
                lock(&self.jobs.entries)
                    .iter()
                    .map(|job| job.view())
                    .collect(),
            ));
        }
        let id = args["job_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                args_error(vec![
                    "invalid job_id: expected a non-empty string".to_owned(),
                ])
            })?;
        let job = self.jobs.find(id)?;
        match self.operation {
            Operation::Output => {
                let wait = args
                    .get("wait")
                    .map_or(Some(false), Value::as_bool)
                    .ok_or_else(|| {
                        args_error(vec!["invalid wait: expected a boolean".to_owned()])
                    })?;
                let timeout = args
                    .get("timeout_ms")
                    .map_or(Some(30_000.0), Value::as_f64)
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .ok_or_else(|| {
                        args_error(vec![
                            "invalid timeout_ms: expected a positive number".to_owned(),
                        ])
                    })?;
                if wait {
                    return self
                        .wait_and_read(
                            &job,
                            ctx,
                            Duration::from_secs_f64(timeout.min(600_000.0) / 1000.0),
                        )
                        .await;
                }
                Ok(job.read_output(&mut lock(&job.state), false))
            }
            Operation::Kill => {
                let reason = args
                    .get("reason")
                    .map(|value| {
                        value.as_str().map(str::to_owned).ok_or_else(|| {
                            args_error(vec!["invalid reason: expected a string".to_owned()])
                        })
                    })
                    .transpose()?;
                let outcome = if job.stop(JobCause::Kill, reason) {
                    "cancellation-requested"
                } else {
                    "already-finished"
                };
                Ok(json!({"outcome":outcome,"job":job.view()}))
            }
            Operation::List => unreachable!("listing is handled before job lookup"),
        }
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let text = match self.operation {
            Operation::List => {
                let rows = value.as_array().map(Vec::as_slice).unwrap_or_default();
                if rows.is_empty() {
                    "(no background jobs)".to_owned()
                } else {
                    rows.iter()
                        .map(|row| {
                            format!(
                                "{} [{}] {} — {}",
                                field(row, "id"),
                                field(row, "kind"),
                                field(row, "status"),
                                field(row, "label"),
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            Operation::Output => {
                let output = field(value, "text");
                let output = if output.is_empty() {
                    "(no new output)"
                } else {
                    output.trim_end_matches('\n')
                };
                format!("{output}\n{}", status_line(&value["job"]))
            }
            Operation::Kill => {
                let id = field(&value["job"], "id");
                if value["outcome"] == "already-finished" {
                    format!(
                        "job {id} had already finished {}",
                        status_line(&value["job"])
                    )
                } else {
                    format!("requested cancellation of job {id}")
                }
            }
        };
        vec![ContentBlock::Text { text }]
    }
}

fn field<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

/// Keep a job's completion notice quiet while the model is collecting it.
struct Waiter<'a> {
    job: &'a Job,
    released: bool,
}

impl Waiter<'_> {
    fn read(mut self, steered: bool) -> Value {
        let mut state = lock(&self.job.state);
        // A running read must release its claim before settlement can inspect it.
        state.waiters -= 1;
        self.released = true;
        self.job.read_output(&mut state, steered)
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        if !self.released {
            lock(&self.job.state).waiters -= 1;
        }
    }
}

impl JobTool {
    async fn wait_and_read(
        &self,
        job: &Job,
        ctx: &ToolRunContext<'_>,
        timeout: Duration,
    ) -> Result<Value, ToolFailure> {
        lock(&job.state).waiters += 1;
        let waiter = Waiter {
            job,
            released: false,
        };
        let mut done = job.done.subscribe();
        let guidance = Arc::new(Notify::new());
        let _inbox = self.jobs.session.bus().on_fn({
            let guidance = Arc::clone(&guidance);
            move |event| {
                if matches!(&event.kind, SessionEventKind::AgentInboxSpliced(data)
                    if data.target == InboxTarget::NextStep && has_user_steer(&data.inserted))
                {
                    guidance.notify_one();
                }
                Box::pin(async { Ok(()) })
            }
        });
        let already_steered =
            has_user_steer(&self.jobs.session.state().await.inbox.queues.next_step);
        let steered = tokio::select! {
            biased;
            _ = ctx.cancel_token().cancelled() => return Err(ToolFailure::aborted()),
            _ = done.wait_for(|done| *done) => false,
            _ = async { if !already_steered { guidance.notified().await; } } => true,
            _ = tokio::time::sleep(timeout) => false,
        };
        Ok(waiter.read(steered))
    }
}

fn has_user_steer(messages: &[UserMessage]) -> bool {
    messages
        .iter()
        .any(|message| matches!(message.source, MessageSource::User { .. }))
}
