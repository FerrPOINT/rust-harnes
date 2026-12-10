//! The headless profile: one task, one fresh session, one run to quiescence
//! — the port of the TS `@deepseek-ai/dsh-headless` runner
//! (`packages/bundle/headless/src/index.ts` and `json-stream.ts`).
//!
//! Stdout carries either the final assistant text (default) or the
//! newline-delimited run event projection (`--json`); provider reasoning goes
//! to stderr in text mode. The exit code is 0 exactly when the terminal turn
//! completed, as the TS runner decides.
//!
//! Not ported (see the crate README): `--session-id` adoption (dsh-loop does
//! not restore persisted sessions), permission/approval flags (the ported
//! composition has no approval service), and the `--json` payload bounding.

use std::sync::{Arc, Mutex, MutexGuard};

use dsh_llm::assistant_stream::stream_usage;
use dsh_llm::deepseek::{DEFAULT_PROVIDER_ID, DeepSeekProvider};
use dsh_loop::AgentStatus;
use dsh_loop::driver::{AgentLoop, AgentOptions};
use dsh_loop::events::{AgentErrorEvent, AssistantStreamFrame, AssistantStreamFrameKind};
use dsh_loop::session::{LoopSession, system_clock};
use dsh_loop::title::{FallbackTitleConfig, install_fallback_title};
use dsh_protocol::events::{
    ApprovalPolicy, ApprovalPolicyData, PermissionPresetData, SandboxMode, SandboxModeData,
    SessionEvent, SessionEventKind, SurfaceOp, TurnEndReason,
};
use dsh_protocol::ids::{MessageId, SessionId, TimestampMs};
use dsh_protocol::llm::StreamChunk;
use dsh_protocol::message::{ContentBlock, MessageSource, TokenUsage, UserMessage, UserRole};
use dsh_protocol::session::{SessionHeader, SessionHeaderType};
use dsh_sdk_server::prompt::{CwdRegistry, SdkSystemPrompt};
use dsh_sdk_server::working_directory::WorkingDirectory;
use dsh_session::{CreateOptions, JsonlStore, SessionStore};
use dsh_tools::ToolRegistry;
use serde_json::{Value, json};

use crate::cli::HeadlessInvocation;
use crate::config::ResolvedConfig;
use crate::error::CliError;

/// The permission preset every headless session starts with (the SDK
/// composition's `DEFAULT_PRESET`; the headless bundle grants workspace-write
/// through a sandbox policy the ported runtime does not ship).
const DEFAULT_PRESET: &str = "danger-full-access";

fn lock<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Write one stdout line; a closed pipe ends the output, not the run.
fn write_line(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout().lock(), "{line}");
}

/// The fold of one owned run interval (TS `RunOutcome`).
#[derive(Default)]
struct Outcome {
    /// Whether the interval opened a turn; earlier events are not the run.
    started: bool,
    /// The last committed assistant text of the run.
    text: String,
    /// The terminal turn reason.
    reason: Option<TurnEndReason>,
}

/// One live agent failure not yet superseded by a durable terminal.
struct RecordedFailure {
    error: String,
    at_seq: u64,
}

/// Usage accumulated across one step's attempts (TS `StepUsageState`).
struct StepUsage {
    usage: Option<TokenUsage>,
    complete: bool,
}

impl StepUsage {
    fn new() -> Self {
        Self {
            usage: None,
            complete: true,
        }
    }

    /// Fold one attempt's usage sample; a missing sample makes the step total
    /// unknowable, so the step omits usage rather than publish a partial sum.
    fn add(&mut self, next: Option<TokenUsage>) {
        let Some(next) = next else {
            self.complete = false;
            return;
        };
        let sum = |a: Option<i64>, b: Option<i64>| a.zip(b).map(|(a, b)| a + b);
        self.usage = Some(match self.usage.take() {
            None => next,
            Some(total) => TokenUsage {
                input_tokens: total.input_tokens + next.input_tokens,
                output_tokens: total.output_tokens + next.output_tokens,
                total_tokens: sum(total.total_tokens, next.total_tokens),
                cache_read_tokens: sum(total.cache_read_tokens, next.cache_read_tokens),
                cache_write_tokens: sum(total.cache_write_tokens, next.cache_write_tokens),
                reasoning_tokens: sum(total.reasoning_tokens, next.reasoning_tokens),
            },
        });
    }
}

/// The shared run state: the outcome fold, the live failure record, the
/// seq-ordering buffer, and the per-step usage accumulation.
struct RunState {
    outcome: Outcome,
    failure: Option<RecordedFailure>,
    /// The first seq owned by this run (set when the task is submitted).
    first_seq: u64,
    /// Seq the projection has emitted up to (exclusive).
    next_seq: Option<u64>,
    /// Out-of-order projections waiting for their predecessors.
    pending: std::collections::BTreeMap<u64, Vec<String>>,
    step_usage: StepUsage,
    json: bool,
}

impl RunState {
    /// Fold one committed event and return the projection lines it emits.
    fn observe(&mut self, event: &SessionEvent) -> Vec<String> {
        // A durable terminal supersedes an earlier live failure report.
        if let SessionEventKind::TurnEnd(_) = &event.kind
            && let Some(failure) = &self.failure
            && event.seq.0 >= failure.at_seq
        {
            self.failure = None;
        }
        if event.seq.0 >= self.first_seq {
            self.fold_outcome(event);
        }
        let mut lines = Vec::new();
        if self.json {
            self.project(event, &mut lines);
        }
        lines
    }

    /// The outcome fold (TS `summarize`): only the final turn establishes
    /// completion.
    fn fold_outcome(&mut self, event: &SessionEvent) {
        match &event.kind {
            SessionEventKind::TurnStart(_) => {
                self.outcome.started = true;
                self.outcome.reason = None;
            }
            _ if !self.outcome.started => {}
            SessionEventKind::AssistantMessage(data) => {
                let text: String = data
                    .message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                if !text.is_empty() {
                    self.outcome.text = text;
                }
            }
            SessionEventKind::TurnEnd(data) => {
                self.outcome.reason = Some(data.reason.clone());
            }
            _ => {}
        }
    }

    /// The `--json` projection of one event (TS `projectJsonRun`'s
    /// `onSessionEvent`, without payload bounding).
    fn project(&mut self, event: &SessionEvent, lines: &mut Vec<String>) {
        match &event.kind {
            SessionEventKind::TurnStart(data) => lines.push(
                json!({ "type": "status", "phase": "turn_start", "turn": data.turn }).to_string(),
            ),
            SessionEventKind::StepStart(data) => lines.push(
                json!({ "type": "status", "phase": "step_start", "turn": data.turn, "step": data.step })
                    .to_string(),
            ),
            SessionEventKind::AssistantAttempt(data) => {
                // A retried attempt's billed tokens live only in its stream.
                self.step_usage.add(stream_usage(&data.stream));
            }
            SessionEventKind::AssistantMessage(data) => {
                self.step_usage
                    .add(data.usage.clone().or_else(|| stream_usage(&data.stream)));
                for block in &data.message.content {
                    match block {
                        ContentBlock::Reasoning { text } => {
                            lines.push(json!({ "type": "thinking", "text": text }).to_string());
                        }
                        ContentBlock::Text { text } => {
                            lines.push(json!({ "type": "text", "text": text }).to_string());
                        }
                        _ => {}
                    }
                }
            }
            SessionEventKind::StepEnd(data) => {
                let step_usage = std::mem::replace(&mut self.step_usage, StepUsage::new());
                let mut line =
                    json!({ "type": "status", "phase": "step_end", "turn": data.turn, "step": data.step });
                if step_usage.complete
                    && let Some(usage) = step_usage.usage
                    && let Ok(usage) = serde_json::to_value(usage)
                {
                    line["usage"] = usage;
                }
                lines.push(line.to_string());
            }
            SessionEventKind::TurnEnd(data) => {
                let reason =
                    serde_json::to_value(&data.reason).unwrap_or(Value::Null);
                lines.push(
                    json!({ "type": "status", "phase": "turn_end", "turn": data.turn, "reason": reason })
                        .to_string(),
                );
            }
            SessionEventKind::ToolCall(data) => {
                let input = parse_arguments(&data.arguments);
                lines.push(
                    json!({ "type": "tool_call", "callId": data.call_id.as_str(), "tool": data.name, "input": input })
                        .to_string(),
                );
            }
            SessionEventKind::ToolResult(data) => {
                // Only surface-appended results are this run's output.
                if !matches!(event.surface_op, Some(SurfaceOp::Append(_))) {
                    return;
                }
                let result: String = data
                    .message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                let mut line = json!({
                    "type": "tool_result",
                    "callId": data.message.tool_call_id.as_str(),
                    "status": if data.message.is_error == Some(true) { "error" } else { "completed" },
                    "result": result,
                });
                if let Some(error) = &data.error
                    && let Ok(error) = serde_json::to_value(error)
                {
                    line["error"] = error;
                }
                lines.push(line.to_string());
            }
            _ => {}
        }
    }

    /// Buffer one event's lines and drain the ready prefix in commit order:
    /// concurrent producers (the title installer races the driver) can commit
    /// out of order, while the TS runtime projects single-threaded.
    fn push(&mut self, event: &SessionEvent) -> Vec<String> {
        let lines = self.observe(event);
        let mut next = *self.next_seq.get_or_insert(event.seq.0);
        self.pending.insert(event.seq.0, lines);
        let mut ready = Vec::new();
        while let Some((&first, _)) = self.pending.first_key_value() {
            if first != next {
                break;
            }
            let (_, mut lines) = self.pending.pop_first().unwrap_or_default();
            ready.append(&mut lines);
            next = first + 1;
        }
        self.next_seq = Some(next);
        ready
    }
}

/// Parse raw tool-call arguments as the executor does: empty input is `{}`,
/// invalid JSON stays text.
fn parse_arguments(raw: &str) -> Value {
    if raw.is_empty() {
        return json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

/// The stderr reasoning stream of the text mode (TS `streamReasoning`).
#[derive(Default)]
struct ReasoningStream {
    open: bool,
    ends_with_newline: bool,
}

impl ReasoningStream {
    fn new() -> Self {
        Self {
            open: false,
            ends_with_newline: true,
        }
    }

    fn close(&mut self) {
        use std::io::Write;
        if !self.open {
            return;
        }
        if !self.ends_with_newline {
            let _ = writeln!(std::io::stderr().lock());
        }
        self.open = false;
        self.ends_with_newline = true;
    }

    /// Project one live assistant-stream frame to stderr.
    fn observe(&mut self, frame: &AssistantStreamFrame) {
        use std::io::Write;
        match &frame.kind {
            AssistantStreamFrameKind::Start | AssistantStreamFrameKind::End { .. } => self.close(),
            AssistantStreamFrameKind::Chunk { chunk, .. } => match chunk {
                StreamChunk::ReasoningDelta { text, .. } => {
                    if text.is_empty() {
                        return;
                    }
                    if !self.open {
                        let _ = writeln!(std::io::stderr().lock(), "dsh-rs: reasoning:");
                        self.open = true;
                    }
                    let _ = write!(std::io::stderr().lock(), "{text}");
                    self.ends_with_newline = text.ends_with('\n');
                }
                StreamChunk::BlockStart { block_type, .. } => {
                    if block_type != "reasoning" {
                        self.close();
                    }
                }
                StreamChunk::BlockEnd { block, .. } => {
                    if !matches!(block.as_ref(), ContentBlock::Reasoning { .. }) {
                        self.close();
                    }
                }
                StreamChunk::Usage { .. } => {}
                _ => self.close(),
            },
        }
    }
}

/// Run one task through one agent and return the process exit code.
pub async fn run(
    config: &ResolvedConfig,
    invocation: &HeadlessInvocation,
) -> Result<i32, CliError> {
    let cwd = config.working_directory.to_string_lossy().into_owned();
    let session_id = SessionId::new(format!("session-{}", uuid::Uuid::new_v4()));
    let store = JsonlStore::new(&config.sessions_dir);
    let header = SessionHeader {
        record_type: SessionHeaderType::Expected,
        version: dsh_session::CURRENT_FORMAT_VERSION,
        id: session_id.clone(),
        created_at: TimestampMs((system_clock())()),
        cwd: Some(cwd.clone()),
        parent_session: None,
        is_seeded: false,
        origin: None,
        delegation_depth: 0,
        agent_preset: None,
    };
    let handle = store.create(&header, CreateOptions::default()).await?;
    let session = LoopSession::from_handle(handle, system_clock());
    // The three setup events of the ported composition (as `SdkServer`
    // records them); they precede the observers, so the projection opens with
    // the `session` line, not with policy noise.
    session
        .append(
            SessionEventKind::PermissionPreset(PermissionPresetData {
                preset: DEFAULT_PRESET.to_string(),
            }),
            None,
            None,
        )
        .await?;
    session
        .append(
            SessionEventKind::SandboxMode(SandboxModeData {
                mode: SandboxMode::DangerFullAccess,
                source: None,
            }),
            None,
            None,
        )
        .await?;
    session
        .append(
            SessionEventKind::ApprovalPolicy(ApprovalPolicyData {
                policy: ApprovalPolicy::Never,
                source: None,
            }),
            None,
            None,
        )
        .await?;
    let title_guard = install_fallback_title(&session, FallbackTitleConfig::default());

    let cwd_registry = CwdRegistry::default();
    lock(&cwd_registry).insert(
        session_id.as_str().to_string(),
        Arc::new(WorkingDirectory::new(cwd.clone())),
    );
    let prompt = Arc::new(SdkSystemPrompt::new(cwd_registry));
    let provider = Arc::new(DeepSeekProvider::new(config.deepseek.clone())?);
    let agent_loop = AgentLoop::new(ToolRegistry::new(), prompt).with_provider(provider);
    let agent = agent_loop
        .create(
            session.clone(),
            AgentOptions {
                provider: Some(DEFAULT_PROVIDER_ID.to_string()),
                model: Some(config.model.clone()),
                reasoning_effort: config
                    .reasoning_effort
                    .map(|effort| dsh_protocol::ids::ReasoningEffortId::new(effort.as_str())),
                max_tokens: config.max_tokens,
            },
        )
        .await?;

    let state = Arc::new(Mutex::new(RunState {
        outcome: Outcome::default(),
        failure: None,
        first_seq: session.len().await,
        next_seq: None,
        pending: std::collections::BTreeMap::new(),
        step_usage: StepUsage::new(),
        json: invocation.json,
    }));

    if invocation.json {
        write_line(
            &json!({ "type": "session", "sessionId": session_id.as_str(), "cwd": cwd }).to_string(),
        );
    }
    let reasoning = Arc::new(Mutex::new(ReasoningStream::new()));
    let event_guard = session.bus().on_fn({
        let state = Arc::clone(&state);
        move |event| {
            let state = Arc::clone(&state);
            let event = event.clone();
            Box::pin(async move {
                let lines = lock(&state).push(&event);
                for line in lines {
                    write_line(&line);
                }
                Ok(())
            })
        }
    });
    let stream_guard = agent.channels().assistant_stream.on_fn({
        let reasoning = Arc::clone(&reasoning);
        let json = invocation.json;
        move |frame| {
            let reasoning = Arc::clone(&reasoning);
            let frame = frame.clone();
            Box::pin(async move {
                if !json {
                    lock(&reasoning).observe(&frame);
                }
                Ok(())
            })
        }
    });
    let error_guard = agent.channels().error.on_fn({
        let state = Arc::clone(&state);
        let session = session.clone();
        move |event: &AgentErrorEvent| {
            let state = Arc::clone(&state);
            let session = session.clone();
            let error = event.error.clone();
            Box::pin(async move {
                lock(&state).failure = Some(RecordedFailure {
                    error,
                    at_seq: session.len().await,
                });
                Ok(())
            })
        }
    });

    let run_result = drive(&agent, &session, &invocation.task).await;
    lock(&reasoning).close();
    let settle = settle(&state, &session_id, invocation.json, run_result);
    // Teardown runs even when the run failed; a teardown failure of a failed
    // run is logged behind the original error.
    let teardown = agent
        .shutdown()
        .await
        .map_err(|error| CliError::Runtime(format!("agent teardown failed: {error}")));
    drop((event_guard, stream_guard, error_guard, title_guard));
    match (settle, teardown) {
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(teardown)) => {
            tracing::warn!("{teardown}");
            Err(error)
        }
        (Ok(code), Ok(())) => Ok(code),
        (Ok(_), Err(teardown)) => Err(teardown),
    }
}

/// Submit the task and wait for the agent to settle (`agent.followup` + the
/// idle wait of `SdkServer::wait`).
async fn drive(agent: &dsh_loop::Agent, session: &LoopSession, task: &str) -> Result<(), CliError> {
    let message = UserMessage {
        role: UserRole::Expected,
        id: MessageId::new(uuid::Uuid::new_v4().to_string()),
        content: vec![ContentBlock::Text {
            text: task.to_string(),
        }],
        source: MessageSource::User {
            client_time_zone: None,
            rpc_id: None,
        },
    };
    agent.followup(message).await?;
    loop {
        agent.when_idle().await;
        let idle_len = session.len().await;
        if agent.status() == AgentStatus::Idle && session.len().await == idle_len {
            break;
        }
    }
    session.flush().await?;
    Ok(())
}

/// Evaluate the settled run: a recorded live failure rejects; otherwise the
/// terminal output is written and the turn reason decides the exit code.
fn settle(
    state: &Mutex<RunState>,
    session_id: &SessionId,
    json: bool,
    run_result: Result<(), CliError>,
) -> Result<i32, CliError> {
    run_result?;
    let (failure, text, reason) = {
        let state = lock(state);
        (
            state.failure.as_ref().map(|failure| failure.error.clone()),
            state.outcome.text.clone(),
            state.outcome.reason.clone(),
        )
    };
    if let Some(error) = failure {
        if json {
            write_line(&json!({ "type": "error", "message": error.clone() }).to_string());
        }
        return Err(CliError::Runtime(error));
    }
    if json {
        let reason = reason
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        write_line(
            &json!({ "type": "final", "sessionId": session_id.as_str(), "reason": reason, "text": text })
                .to_string(),
        );
    } else {
        write_line(&text);
    }
    if let Some(TurnEndReason::Error { error }) = &reason {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr().lock(),
            "dsh-rs: {}: {}",
            error.code,
            error.message
        );
    }
    Ok(if matches!(reason, Some(TurnEndReason::Completed)) {
        0
    } else {
        1
    })
}
