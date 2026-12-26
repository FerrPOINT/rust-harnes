//! Managed Bash commands owned by a single live agent and logged in its Session.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use dsh_loop::driver::{Agent, WeakAgent};
use dsh_loop::events::TurnStoppingEvent;
use dsh_loop::{LoopSession, system_clock};
use dsh_protocol::events::{
    InboxTarget, JobCause, JobRegisteredData, JobSettledData, JobStatus, JobToolCall,
    SessionEventKind, ToolError,
};
use dsh_protocol::ids::{FLEET_RUN_PREFIX, JobId, MessageId, TimestampMs};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_tools::{CancelToken, ToolFailure, ToolRunContext};
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};

use crate::ShellContext;
use crate::request::ShellExecSpec;
use crate::shell::{LiveCapture, OutputObserver, ShellBinding, ShellExecutor, ShellRunResult};
use crate::tool::{NAME, finished_result};

mod tools;
pub(crate) use tools::definitions;

// Upstream jobs-local's default concurrent budget per owner.
const CONCURRENT_JOBS: usize = 10;

pub(crate) enum RunMode {
    Background,
    Foreground { reuse_shell: bool },
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) struct Jobs {
    agent: WeakAgent,
    session: LoopSession,
    entries: Mutex<Vec<Arc<Job>>>,
    closed: tokio::sync::Mutex<bool>,
    changed: Notify,
    hooks: Mutex<Vec<Box<dyn std::any::Any + Send>>>,
}

impl Jobs {
    pub(crate) async fn attach(agent: &Agent) -> Arc<Self> {
        let session = agent.session();
        let fleet = session.id().await.as_str().starts_with(FLEET_RUN_PREFIX);
        let jobs = Arc::new(Self {
            agent: agent.downgrade(),
            session,
            entries: Mutex::new(Vec::new()),
            closed: tokio::sync::Mutex::new(false),
            changed: Notify::new(),
            hooks: Mutex::new(Vec::new()),
        });
        if fleet {
            jobs.attach_fleet_hooks(agent);
        }
        jobs
    }

    fn attach_fleet_hooks(self: &Arc<Self>, agent: &Agent) {
        let waiting = agent.channels().turn_stopping.on_fn({
            let jobs = Arc::downgrade(self);
            move |event: &TurnStoppingEvent| {
                let jobs = jobs.clone();
                let signal = event.signal.clone();
                Box::pin(async move {
                    if let Some(jobs) = jobs.upgrade() {
                        let input = Arc::new(Notify::new());
                        let _inbox = jobs.session.bus().on_fn({
                            let input = Arc::clone(&input);
                            move |event| {
                                if matches!(&event.kind, SessionEventKind::AgentInboxSpliced(data)
                                    if data.target == InboxTarget::NextStep && !data.inserted.is_empty())
                                {
                                    input.notify_one();
                                }
                                Box::pin(async { Ok(()) })
                            }
                        });
                        while jobs.has_running()
                            && jobs.session.state().await.inbox.queues.next_step.is_empty()
                        {
                            tokio::select! {
                                biased;
                                _ = signal.cancelled() => break,
                                _ = jobs.changed.notified() => {}
                                _ = input.notified() => {}
                            }
                        }
                    }
                    Ok(None)
                })
            }
        });
        let ending = agent.channels().turn_ending.on_fn({
            let jobs = Arc::downgrade(self);
            move |_| {
                let jobs = jobs.clone();
                Box::pin(async move {
                    if let Some(jobs) = jobs.upgrade() {
                        jobs.shutdown().await;
                    }
                    Ok(None)
                })
            }
        });
        lock(&self.hooks).extend([
            Box::new(waiting) as Box<dyn std::any::Any + Send>,
            Box::new(ending),
        ]);
    }

    pub(crate) fn has_running(&self) -> bool {
        lock(&self.entries).iter().any(|job| !*job.done.borrow())
    }

    pub(crate) async fn shutdown(&self) {
        let jobs: Vec<_> = {
            let mut closed = self.closed.lock().await;
            *closed = true;
            lock(&self.entries)
                .iter()
                .filter(|job| !*job.done.borrow())
                .cloned()
                .collect()
        };
        for job in &jobs {
            job.stop(JobCause::Teardown, None);
        }
        for job in jobs {
            let _ = job.done.subscribe().wait_for(|done| *done).await;
        }
    }

    pub(crate) async fn run(
        self: &Arc<Self>,
        shell_ctx: Arc<ShellContext>,
        spec: ShellExecSpec,
        binding: ShellBinding,
        mode: RunMode,
        ctx: &ToolRunContext<'_>,
    ) -> Result<Value, ToolFailure> {
        let job = self.register(&spec, ctx).await?;
        let cwd = spec
            .requested_workdir
            .as_ref()
            .unwrap_or(&binding.cwd)
            .display()
            .to_string();
        let timeout_ms = spec.timeout_ms;
        let scope = ctx.execution().agent();
        let reuse_shell = matches!(mode, RunMode::Foreground { reuse_shell: true });
        let detach_now = matches!(mode, RunMode::Background);
        let shell = if reuse_shell {
            shell_ctx.shells.get(scope)
        } else {
            Arc::new(tokio::sync::Mutex::new(ShellExecutor::default()))
        };
        let (result, mut finished) = tokio::sync::oneshot::channel();
        let owner = Arc::clone(self);
        let command_job = Arc::clone(&job);
        let command_shell = Arc::clone(&shell);
        let command_ctx = Arc::clone(&shell_ctx);
        if ctx.cancel_token().is_cancelled() {
            job.stop(JobCause::Kill, Some("tool call aborted".to_owned()));
        }
        tokio::spawn(async move {
            let mut shell = command_shell.lock().await;
            let outcome = shell
                .run(
                    &spec,
                    &binding,
                    &command_ctx.runner,
                    &command_job.cancel,
                    &command_ctx.spill_dir(),
                    Some(LiveCapture {
                        streams: [command_job.observer(false), command_job.observer(true)],
                        started_in: &command_job.started_in,
                        #[cfg(not(windows))]
                        isolated: detach_now,
                    }),
                )
                .await;
            let ending = command_job.finish(&outcome);
            let detached = detach_now || lock(&command_job.state).promoted;
            if detached || !reuse_shell {
                shell.kill().await;
            }
            drop(shell);
            owner.settle(command_job, ending, detached).await;
            let _ = result.send(outcome);
        });
        if detach_now {
            return Ok(json!({"kind":"background","jobId":job.registered.job_id,"cwd":cwd}));
        }

        let cancellation = ctx.cancel_token();
        tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                job.stop(JobCause::Kill, Some("tool call aborted".to_owned()));
                let _ = finished.await;
                return Err(ToolFailure::aborted());
            }
            outcome = &mut finished => return foreground_outcome(outcome),
            () = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {}
        }
        match job.expire() {
            WaitExpired::Promoted { cwd, output } => {
                if reuse_shell {
                    shell_ctx.shells.detach(scope, &shell);
                }
                Ok(json!({
                    "kind":"promoted","jobId":job.registered.job_id,"cwd":cwd,
                    "timeoutMs":timeout_ms,"output":output,
                }))
            }
            WaitExpired::Starting => {
                let _ = finished.await;
                Ok(json!({
                    "kind":"foreground","cwd":cwd,"exitCode":null,"signal":null,
                    "timedOut":true,"aborted":false,"timeoutMs":timeout_ms,
                    "stdout":{"text":"","truncated":false},
                    "stderr":{"text":"","truncated":false},
                }))
            }
            WaitExpired::Settled => foreground_outcome(finished.await),
        }
    }

    async fn register(
        &self,
        spec: &ShellExecSpec,
        ctx: &ToolRunContext<'_>,
    ) -> Result<Arc<Job>, ToolFailure> {
        let closed = self.closed.lock().await;
        if *closed || ctx.cancel_token().is_cancelled() {
            return Err(ToolFailure::aborted());
        }
        if lock(&self.entries)
            .iter()
            .filter(|job| !*job.done.borrow())
            .count()
            >= CONCURRENT_JOBS
        {
            return Err(job_error(
                "JOB_LIMIT_REACHED",
                "Too many active background jobs",
            ));
        }
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        let registered = JobRegisteredData {
            job_id: JobId::new(format!("{NAME}-{}", &uuid[..16])),
            owner: self.session.id().await,
            kind: NAME.to_owned(),
            label: spec.command.clone(),
            started_at: TimestampMs((system_clock())()),
            tool_call: Some(JobToolCall {
                call_id: ctx.execution().call_id().clone(),
                root_call_id: ctx.execution().root_call_id().clone(),
            }),
        };
        self.record(SessionEventKind::JobRegistered(registered.clone()))
            .await
            .map_err(|error| job_error("JOB_UNAVAILABLE", error))?;
        let job = Arc::new(Job::new(registered, spec.max_output_bytes));
        lock(&self.entries).push(Arc::clone(&job));
        Ok(job)
    }

    async fn record(&self, event: SessionEventKind) -> Result<(), String> {
        self.session
            .append(event, None, None)
            .await
            .map_err(|error| error.to_string())?;
        self.session
            .flush()
            .await
            .map_err(|error| error.to_string())
    }

    async fn settle(&self, job: Arc<Job>, ending: JobSettledData, detached: bool) {
        if let Err(error) = self.record(SessionEventKind::JobSettled(ending)).await {
            tracing::warn!(%error, id = %job.registered.job_id, "could not record background job result");
        }
        // Publish the terminal state after the journal fact was written.
        let notice = {
            let state = lock(&job.state);
            detached && state.stop.is_none() && state.waiters == 0 && !state.terminal_collected
        };
        let closed = *self.closed.lock().await;
        if notice
            && !closed
            && let Some(agent) = self.agent.upgrade()
        {
            let view = job.view();
            let summary = format!(
                "{NAME} job {} finished {}",
                job.registered.job_id,
                tools::status_line(&view)
            );
            let input = UserMessage {
                role: UserRole::Expected,
                id: MessageId::new(uuid::Uuid::new_v4().to_string()),
                content: vec![ContentBlock::Text {
                    text: format!("background {summary}. Read its output with job_output."),
                }],
                source: MessageSource::Unknown(
                    json!({"kind":"tool-jobs","form":"notice","summary":summary}),
                ),
            };
            if let Err(error) = agent.steer(input).await {
                tracing::warn!(%error, id = %job.registered.job_id, "could not notify the job owner");
            }
        }
        job.done.send_replace(true);
        if !detached {
            lock(&self.entries).retain(|entry| !Arc::ptr_eq(entry, &job));
        }
        self.changed.notify_one();
    }

    fn find(&self, id: &str) -> Result<Arc<Job>, ToolFailure> {
        lock(&self.entries)
            .iter()
            .find(|job| job.registered.job_id.as_str() == id)
            .cloned()
            .ok_or_else(|| {
                job_error(
                    "JOB_NOT_FOUND",
                    format!("Unknown background job {id:?} for this session"),
                )
            })
    }
}

fn foreground_outcome(
    outcome: Result<
        Result<ShellRunResult, crate::ShellError>,
        tokio::sync::oneshot::error::RecvError,
    >,
) -> Result<Value, ToolFailure> {
    let result = outcome.map_err(|error| job_error("JOB_UNAVAILABLE", error.to_string()))??;
    finished_result(result)
}

fn job_error(code: &str, message: impl Into<String>) -> ToolFailure {
    ToolFailure::with_info(
        message,
        ToolError {
            name: "JobError".to_owned(),
            code: code.to_owned(),
            reason: None,
        },
    )
}

struct Job {
    registered: JobRegisteredData,
    state: Mutex<State>,
    started_in: OnceLock<String>,
    cancel: CancelToken,
    done: watch::Sender<bool>,
    cap: usize,
}

#[derive(Default)]
struct State {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    lost: bool,
    spill: Vec<String>,
    stop: Option<(JobCause, Option<String>)>,
    terminal: Option<JobSettledData>,
    terminal_collected: bool,
    waiters: usize,
    promoted: bool,
}

enum WaitExpired {
    Settled,
    Starting,
    Promoted { cwd: String, output: String },
}

impl Job {
    fn new(registered: JobRegisteredData, cap: usize) -> Self {
        Self {
            registered,
            state: Mutex::new(State::default()),
            started_in: OnceLock::new(),
            cancel: CancelToken::new(),
            done: watch::channel(false).0,
            cap,
        }
    }

    fn observer(self: &Arc<Self>, stderr: bool) -> OutputObserver {
        let job = Arc::clone(self);
        Arc::new(move |bytes| {
            let mut state = lock(&job.state);
            let stream = if stderr {
                &mut state.stderr
            } else {
                &mut state.stdout
            };
            stream.extend_from_slice(bytes);
            if stream.len() > job.cap {
                stream.drain(..stream.len() - job.cap);
                state.lost = true;
            }
        })
    }

    fn stop(&self, cause: JobCause, reason: Option<String>) -> bool {
        let mut state = lock(&self.state);
        if state.terminal.is_some() {
            return false;
        }
        if state.stop.is_none() {
            state.stop = Some((cause, reason));
            self.cancel.cancel();
        }
        true
    }

    fn expire(&self) -> WaitExpired {
        let mut state = lock(&self.state);
        if state.terminal.is_some() {
            return WaitExpired::Settled;
        }
        let Some(cwd) = self.started_in.get() else {
            if state.stop.is_none() {
                state.stop = Some((
                    JobCause::Kill,
                    Some("timed out during preparation".to_owned()),
                ));
                self.cancel.cancel();
            }
            return WaitExpired::Starting;
        };
        state.promoted = true;
        WaitExpired::Promoted {
            cwd: cwd.clone(),
            output: Self::take_output(&mut state),
        }
    }

    fn finish(&self, result: &Result<ShellRunResult, crate::ShellError>) -> JobSettledData {
        let mut state = lock(&self.state);
        let (status, cause, detail, producer_reported) = match result {
            Ok(result) => {
                state.spill.extend(
                    [
                        result.stdout.spill_path.clone(),
                        result.stderr.spill_path.clone(),
                    ]
                    .into_iter()
                    .flatten(),
                );
                if result.aborted {
                    let (cause, reason) = state.stop.clone().unwrap_or((JobCause::Kill, None));
                    (
                        JobStatus::Killed,
                        cause,
                        reason.unwrap_or_else(|| "killed before exit".to_owned()),
                        true,
                    )
                } else {
                    let exit = result.exit_code.unwrap_or_default();
                    let mut detail = format!("exit code: {exit}");
                    if let Some(mode) = result.sandbox_denial {
                        detail.push_str(&format!(", sandbox denied under {}", mode.as_str()));
                    }
                    (JobStatus::Completed, JobCause::Producer, detail, true)
                }
            }
            Err(crate::ShellError::Sandbox(dsh_sandbox::SandboxError::Aborted))
                if state.stop.is_some() =>
            {
                let (cause, reason) = state.stop.clone().unwrap_or((JobCause::Kill, None));
                (
                    JobStatus::Killed,
                    cause,
                    reason.unwrap_or_else(|| "killed before exit".to_owned()),
                    false,
                )
            }
            Err(error) => (
                JobStatus::Failed,
                JobCause::Producer,
                error.to_string(),
                false,
            ),
        };
        let settled = JobSettledData {
            job_id: self.registered.job_id.clone(),
            owner: self.registered.owner.clone(),
            kind: self.registered.kind.clone(),
            label: self.registered.label.clone(),
            started_at: self.registered.started_at,
            tool_call: self.registered.tool_call.clone(),
            finished_at: TimestampMs((system_clock())()),
            status,
            cause,
            producer_reported,
            detail: Some(detail),
        };
        state.terminal = Some(settled.clone());
        settled
    }

    fn view(&self) -> Value {
        self.snapshot(&lock(&self.state))
    }

    fn snapshot(&self, state: &State) -> Value {
        let status = match state.terminal.as_ref().map(|job| job.status) {
            Some(JobStatus::Completed) => "completed",
            Some(JobStatus::Killed) => "killed",
            Some(JobStatus::Failed) => "failed",
            None if state.stop.is_some() => "stopping",
            None => "running",
        };
        let mut view = json!({
            "id":self.registered.job_id,"kind":self.registered.kind,
            "label":self.registered.label,"startedAt":self.registered.started_at,
            "status":status,
        });
        if let Some(terminal) = &state.terminal {
            view["finishedAt"] = json!(terminal.finished_at);
            view["detail"] = json!(terminal.detail);
        }
        view
    }

    fn read_output(&self, state: &mut State, steered: bool) -> Value {
        let text = Self::take_output(state);
        let mut job = self.snapshot(state);
        if state.terminal.is_some() {
            state.terminal_collected = true;
        } else if steered {
            job["detail"] = json!("user steered");
        }
        json!({"text":text,"job":job})
    }

    fn take_output(state: &mut State) -> String {
        let finished = state.terminal.is_some();
        let mut text = take_text(&mut state.stdout, finished);
        let stderr = take_text(&mut state.stderr, finished);
        if !stderr.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("[stderr]\n");
            text.push_str(&stderr);
        }
        if std::mem::take(&mut state.lost) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            let location = if state.spill.is_empty() {
                "(unavailable)".to_owned()
            } else {
                state.spill.join(", ")
            };
            text.push_str(&format!(
                "[some output was dropped from memory; full output: {location}]"
            ));
        }
        text
    }
}

/// Keep an unfinished UTF-8 character for the next read, regardless of which
/// result advances the job's cursor.
fn take_text(bytes: &mut Vec<u8>, finished: bool) -> String {
    let tail = if finished {
        0
    } else {
        bytes.utf8_chunks().last().map_or(0, |chunk| {
            let invalid = chunk.invalid();
            if std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none()) {
                invalid.len()
            } else {
                0
            }
        })
    };
    let end = bytes.len() - tail;
    let text = String::from_utf8_lossy(&bytes[..end]).into_owned();
    bytes.drain(..end);
    text
}
