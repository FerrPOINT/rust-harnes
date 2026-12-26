//! The default agent driver over queued turns and step-boundary input
//! (`agent-loop/agent.ts` `ReactLoopAgent`). Every request is derived from the
//! session log.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dsh_compaction::{BasicCompactionConfig, ResolvedConfig, resolve_config};
use dsh_llm::error::{LlmError, codes};
use dsh_llm::provider::{ChunkStream, LlmProvider, LlmRequest, PreparedLlmCall};
use dsh_protocol::command::NativeCommand;
use dsh_protocol::events::{
    AssistantAttemptData, AssistantMessageData, DeveloperMessageData, EpochHeader, InboxTarget,
    ModelSelectionData, RequestContextData, RequestHeaderData, RequestHeaderReason, StepEndData,
    StepStartData, SurfaceOp, SurfaceOpReplace, SystemMessageData, TurnEndCancelCause, TurnEndData,
    TurnEndReason, TurnStartData,
};
use dsh_protocol::ids::{CommandId, MessageId, ReasoningEffortId};
use dsh_protocol::jsonrpc::CommandExecution;
use dsh_protocol::llm::{FinishReason, LlmCallConfig, LlmFailure, StreamChunk, ToolSchema};
use dsh_protocol::message::{
    AssistantMessage, AssistantRole, ContentBlock, DeveloperMessage, DeveloperRole, MessageSource,
    ModelMessageSource, ModelSourceKind, UserMessage,
};
use dsh_tools::{Registration, ScopeId, ToolPipeline, ToolRegistry, ToolStep};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::attempt::AssistantStreamAttempt;
use crate::batch::{
    BatchLog, DEFAULT_MAX_PARALLEL_TOOL_CALLS, ToolBatchCall, ToolBatchInput, execute_tool_batch,
};
use crate::compaction::{CompactionReceipt, Compactor};
use crate::error::LoopError;
use crate::events::{
    ActivityCancel, AgentChannels, AgentCreatedEvent, AgentErrorEvent, AgentStatus,
    AgentStatusEvent, PreStepArgs, PreStepDecision, RequestArgs, RequestErrorArgs,
    TurnStoppingEvent,
};
use crate::image_offload;
use crate::inbox::{ReactLoopInbox, SPLICE_END};
use crate::model::AgentModel;
use crate::prompt::{
    AssembleInput, PromptAssembly, SystemPromptService, SystemUpdateIntent,
    render_context_sections, system_updates,
};
use crate::repair::ToolCallRecovery;
use crate::retry::{RandomSource, install_llm_retry};
use crate::runtime_context::project_runtime_context;
use crate::session::{LoopSession, canonical_header, header_equals, is_goal_round};

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Creation-time route and output controls (`AgentOptions`).
#[derive(Debug, Clone, Default)]
pub struct AgentOptions {
    /// Provider route id.
    pub provider: Option<String>,
    /// Model id.
    pub model: Option<String>,
    /// Reasoning effort id.
    pub reasoning_effort: Option<ReasoningEffortId>,
    /// Output token cap seeded until the first logged header.
    pub max_tokens: Option<i64>,
}

/// Loop-wide configuration (`agentLoop.config`).
#[derive(Debug, Clone, Copy)]
pub struct AgentLoopConfig {
    /// Pool bound for concurrency-safe tool calls.
    pub max_parallel_tool_calls: usize,
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self {
            max_parallel_tool_calls: DEFAULT_MAX_PARALLEL_TOOL_CALLS,
        }
    }
}

/// The factory: providers, tool registry, prompt seam, and configuration
/// shared by every agent it creates (`AgentLoop` service, without the Cordis
/// plugin wrapper).
#[derive(Clone)]
pub struct AgentLoop {
    providers: HashMap<String, Arc<dyn LlmProvider>>,
    registry: ToolRegistry,
    prompt: Arc<dyn SystemPromptService>,
    config: AgentLoopConfig,
    compaction: BasicCompactionConfig,
    attachments: Option<dsh_attachment::AttachmentStore>,
    random: RandomSource,
}

impl AgentLoop {
    /// A loop over one registry and prompt seam.
    pub fn new(registry: ToolRegistry, prompt: Arc<dyn SystemPromptService>) -> Self {
        Self {
            providers: HashMap::new(),
            registry,
            prompt,
            config: AgentLoopConfig::default(),
            compaction: BasicCompactionConfig::default(),
            attachments: None,
            random: default_random(),
        }
    }

    /// Register one provider route, keyed by its `provider_info().id`.
    pub fn with_provider(mut self, provider: Arc<dyn LlmProvider>) -> Self {
        self.providers
            .insert(provider.provider_info().id.clone(), provider);
        self
    }

    /// Tool registrations are scoped within this factory's registry.
    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// Override the loop configuration.
    pub fn with_config(mut self, config: AgentLoopConfig) -> Self {
        self.config = config;
        self
    }

    /// Set the model-specific pressure and summary policy.
    pub fn with_compaction(mut self, config: BasicCompactionConfig) -> Self {
        self.compaction = config;
        self
    }

    /// Resolve file handles against the profile's durable object store.
    pub fn with_attachments(mut self, attachments: dsh_attachment::AttachmentStore) -> Self {
        self.attachments = Some(attachments);
        self
    }

    /// Override the retry jitter randomness (deterministic tests).
    pub fn with_random(mut self, random: RandomSource) -> Self {
        self.random = random;
        self
    }

    /// Create one agent over a session (`create` + `initializeAgent`):
    /// restores an interrupted claim, installs the LLM retry recovery, and
    /// awaits the serial `agent/created` notification before resolving.
    pub async fn create(
        &self,
        session: LoopSession,
        options: AgentOptions,
    ) -> Result<Agent, LoopError> {
        self.create_with_prompt(session, options, Arc::clone(&self.prompt))
            .await
    }

    /// Create an isolated agent using the same providers and execution policy.
    pub async fn create_with_prompt(
        &self,
        session: LoopSession,
        options: AgentOptions,
        prompt: Arc<dyn SystemPromptService>,
    ) -> Result<Agent, LoopError> {
        if let Some(max_tokens) = options.max_tokens
            && (max_tokens <= 0 || max_tokens > MAX_SAFE_INTEGER)
        {
            return Err(LoopError::composition(format!(
                "agent options maxTokens must be a positive safe integer, got {max_tokens}"
            )));
        }
        let channels = AgentChannels::new();
        let compaction = resolve_config(&self.compaction)?;
        let retry_guard = install_llm_retry(&channels, Arc::clone(&self.random));
        let scope = self
            .registry
            .new_scope(None)
            .map_err(|error| LoopError::composition(error.to_string()))?;
        let inbox = ReactLoopInbox::new(session.clone(), channels.clone());
        inbox.restore_interrupted().await?;
        let last_turn = session.last_turn().await;
        let model = AgentModel::new(
            session.clone(),
            options.provider.clone(),
            options.model.clone(),
            options.reasoning_effort.clone(),
        );
        let inner = Arc::new(AgentInner {
            session,
            channels,
            inbox,
            model,
            options: options.clone(),
            providers: self.providers.clone(),
            registry: self.registry.clone(),
            prompt,
            config: self.config,
            compaction,
            attachments: self.attachments.clone(),
            scope,
            phase: Mutex::new(Phase::Idle { last_turn }),
            disposed: AtomicBool::new(false),
            request_header_logged: AtomicBool::new(false),
            request_surface_generation: AtomicU64::new(0),
            attempt_counter: AtomicU64::new(0),
            _retry_guard: Mutex::new(retry_guard),
        });
        inner
            .channels
            .created
            .dispatch(&AgentCreatedEvent {
                session_id: inner.session.id().await,
            })
            .await?;
        let agent = Agent { inner };
        agent.inner.prompt.attach_agent(&agent).await;
        Ok(agent)
    }
}

/// Default jitter randomness: nanosecond-seeded xorshift, process-local.
fn default_random() -> RandomSource {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0x9E3779B97F4A7C15)
        | 1;
    let state = Mutex::new(seed);
    Arc::new(move || {
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        let mut x = *guard;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *guard = x;
        (x >> 11) as f64 / (1u64 << 53) as f64
    })
}

/// Flatten an error chain (`errorChain`).
fn error_chain(error: &LoopError) -> String {
    let mut chain = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        chain.push_str(": ");
        chain.push_str(&cause.to_string());
        source = cause.source();
    }
    chain
}

/// The failure a `turn/end` records for one loop error.
fn failure_of(error: &LoopError) -> LlmFailure {
    match error {
        LoopError::Llm(llm) => llm.failure().clone(),
        other => LlmFailure {
            message: error_chain(other),
            code: codes::UNKNOWN.to_string(),
            status: None,
            provider_retry_after_ms: None,
            request_id: None,
            offload_images: None,
        },
    }
}

struct RunningState {
    cancel: Arc<ActivityCancel>,
    done: watch::Sender<bool>,
    turn: i64,
    step: i64,
    wake_requested: bool,
}

enum Phase {
    Idle {
        last_turn: i64,
    },
    Maintenance {
        cancel: Arc<ActivityCancel>,
        done: watch::Sender<bool>,
        last_turn: i64,
        wake_requested: bool,
    },
    Running(RunningState),
}

impl Phase {
    fn status(&self) -> AgentStatus {
        match self {
            Self::Running(_) => AgentStatus::Running,
            _ => AgentStatus::Idle,
        }
    }

    fn completion(&self) -> Option<&watch::Sender<bool>> {
        match self {
            Self::Running(state) => Some(&state.done),
            Self::Maintenance { done, .. } => Some(done),
            Self::Idle { .. } => None,
        }
    }
}

struct AgentInner {
    session: LoopSession,
    channels: AgentChannels,
    inbox: ReactLoopInbox,
    model: AgentModel,
    options: AgentOptions,
    providers: HashMap<String, Arc<dyn LlmProvider>>,
    registry: ToolRegistry,
    prompt: Arc<dyn SystemPromptService>,
    config: AgentLoopConfig,
    compaction: ResolvedConfig,
    attachments: Option<dsh_attachment::AttachmentStore>,
    scope: ScopeId,
    phase: Mutex<Phase>,
    disposed: AtomicBool,
    request_header_logged: AtomicBool,
    request_surface_generation: AtomicU64,
    attempt_counter: AtomicU64,
    /// Keeps the retry listener registered (`Subscription` is not `Sync`).
    _retry_guard: Mutex<dsh_events::agent::Subscription>,
}

/// The batch a step enters with, prepared at its boundary (`PreparedStep`).
struct PreparedStepEnter {
    messages: Vec<UserMessage>,
    starts_request_series: bool,
    assembly: Arc<dyn PromptAssembly>,
    input: AssembleInput,
    _tool_registrations: Vec<Registration>,
}

enum PreparedStep {
    Reject,
    Enter(Box<PreparedStepEnter>),
}

/// Why `turn_body` exited before the step loop broke.
enum TurnFlow {
    /// The step loop broke normally; the after-turn pending check decides.
    Broke,
    /// An early exit (`blocked` / empty first step) stops the driver.
    Stop,
}

struct PreparedRequest {
    config: LlmCallConfig,
    call: Option<(Arc<dyn LlmProvider>, PreparedLlmCall)>,
}

impl AgentInner {
    fn compactor(&self) -> Compactor<'_> {
        Compactor {
            session: &self.session,
            config: &self.compaction,
            providers: &self.providers,
            attachments: self.attachments.as_ref(),
        }
    }

    fn cancel_of(&self) -> Option<Arc<ActivityCancel>> {
        let phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        match &*phase {
            Phase::Running(state) => Some(Arc::clone(&state.cancel)),
            Phase::Maintenance { cancel, .. } => Some(Arc::clone(cancel)),
            Phase::Idle { .. } => None,
        }
    }

    /// `signal.throwIfAborted()`: the error is contained by the turn/driver
    /// boundary, so its payload only marks the condition.
    fn throw_if_aborted(&self) -> Result<(), LoopError> {
        if self.cancel_of().is_some_and(|cancel| cancel.is_aborted()) {
            return Err(LoopError::Aborted);
        }
        Ok(())
    }

    fn position(&self) -> (i64, i64) {
        let phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        match &*phase {
            Phase::Running(state) => (state.turn, state.step),
            Phase::Maintenance { last_turn, .. } | Phase::Idle { last_turn } => (*last_turn, 0),
        }
    }

    fn set_position(&self, turn: i64, step: i64) {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if let Phase::Running(state) = &mut *phase {
            state.turn = turn;
            state.step = step;
        }
    }

    /// Report one failure at its live boundary (`throwError` without the
    /// throw; callers return the error themselves).
    async fn report_error(&self, error: &LoopError) {
        let (turn, step) = self.position();
        let event = AgentErrorEvent {
            turn,
            step,
            error: error_chain(error),
        };
        if let Err(failures) = self.channels.error.dispatch(&event).await {
            for failure in failures.failures() {
                tracing::warn!("agent/error observer failed: {failure}");
            }
        }
    }

    /// Commit a phase and publish its externally visible status transition.
    fn set_phase(&self, phase: &mut Phase, next: Phase) {
        let status = next.status();
        let previous = std::mem::replace(phase, next);
        if let Some(done) = previous.completion() {
            done.send_replace(true);
        }
        if status != previous.status() {
            let channels = self.channels.clone();
            tokio::spawn(async move {
                let event = AgentStatusEvent { status };
                if let Err(failures) = channels.status.dispatch(&event).await {
                    for failure in failures.failures() {
                        tracing::warn!("agent/status observer failed: {failure}");
                    }
                }
            });
        }
    }

    fn status_of(&self) -> AgentStatus {
        self.phase
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .status()
    }

    /// Start one driver, or latch its wake behind maintenance or an aborted
    /// activity (`wakeDriver`).
    fn wake_driver(self: &Arc<Self>, wake_after_abort: bool) {
        {
            let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
            if self.disposed.load(Ordering::Acquire) {
                return;
            }
            let last_turn = match &mut *phase {
                Phase::Idle { last_turn } => *last_turn,
                Phase::Maintenance {
                    cancel,
                    wake_requested,
                    ..
                } => {
                    if cancel.cause().as_ref() != Some(&TurnEndCancelCause::Disposed) {
                        *wake_requested = true;
                    }
                    return;
                }
                Phase::Running(state) => {
                    let reason = state.cancel.cause();
                    if reason.as_ref() != Some(&TurnEndCancelCause::Disposed) && wake_after_abort {
                        state.wake_requested = true;
                    }
                    return;
                }
            };
            self.set_phase(
                &mut phase,
                Phase::Running(RunningState {
                    cancel: Arc::new(ActivityCancel::new()),
                    done: watch::channel(false).0,
                    turn: last_turn,
                    step: 0,
                    wake_requested: false,
                }),
            );
        }
        let inner = Arc::clone(self);
        tokio::spawn(async move { inner.kick().await });
    }

    /// The driver loop (`kick`): failures are reported at their boundary and
    /// contained here.
    async fn kick(self: Arc<Self>) {
        loop {
            match self.turn().await {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    if !matches!(error, LoopError::Aborted) {
                        self.session.disarm_goal().await;
                    }
                    break;
                }
            }
        }
        let wake_requested = {
            let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
            match &*phase {
                Phase::Running(state) => {
                    let last_turn = state.turn;
                    let wake = state.wake_requested;
                    self.set_phase(&mut phase, Phase::Idle { last_turn });
                    wake
                }
                _ => false,
            }
        };
        if wake_requested
            && (self.inbox.has_pending().await
                || self.session.goal().await.is_some_and(|goal| goal.armed()))
        {
            self.wake_driver(false);
        }
    }

    /// Open one turn before claiming its first proposed step (`turn`).
    async fn turn(self: &Arc<Self>) -> Result<bool, LoopError> {
        let running = matches!(
            &*self.phase.lock().unwrap_or_else(|p| p.into_inner()),
            Phase::Running(_)
        );
        if !running {
            let session_id = self.session.id().await;
            let error = LoopError::composition(format!(
                "agent \"{session_id}\": turn without driver reservation"
            ));
            self.report_error(&error).await;
            return Err(error);
        }
        // An activity aborted before its turn starts records nothing.
        self.throw_if_aborted()?;
        let (turn, _) = self.position();
        let turn = turn + 1;
        if let Err(error) = self
            .session
            .append(
                dsh_protocol::events::SessionEventKind::TurnStart(TurnStartData { turn }),
                None,
                None,
            )
            .await
        {
            self.report_error(&error).await;
            return Err(error);
        }
        self.set_position(turn, 0);
        let mut turn_ends: Option<TurnEndReason> = None;
        let flow = match self.turn_body(turn, &mut turn_ends).await {
            Ok(flow) => flow,
            Err(error) => {
                // A cause is present exactly while the signal is aborted.
                let cause = self.cancel_of().and_then(|cancel| cancel.cause());
                turn_ends = Some(match &cause {
                    None => TurnEndReason::Error {
                        error: failure_of(&error),
                    },
                    Some(cause) => TurnEndReason::Aborted {
                        reason: cause.clone(),
                    },
                });
                // Before `turn/end` settles the claim, the inbox returns it
                // unless the queue was cleared.
                if let Err(return_error) = self.inbox.return_claims().await {
                    self.report_error(&return_error).await;
                    let _ = self.append_turn_end(turn, turn_ends.take()).await;
                    return Err(return_error);
                }
                let _ = self.append_turn_end(turn, turn_ends.take()).await;
                if cause.is_some() {
                    return Err(error);
                }
                self.report_error(&error).await;
                return Err(error);
            }
        };
        self.append_turn_end(turn, turn_ends.take()).await?;
        if matches!(flow, TurnFlow::Stop) {
            return Ok(false);
        }
        if !self.inbox.has_pending().await && !self.session.can_drive_goal().await? {
            return Ok(false);
        }
        {
            let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
            if let Phase::Running(state) = &mut *phase {
                // A fresh controller makes a latch set on the old one stale:
                // the live driver claims the queue itself.
                state.cancel = Arc::new(ActivityCancel::new());
                state.wake_requested = false;
                state.step = 0;
            }
        }
        Ok(true)
    }

    async fn append_turn_end(
        &self,
        turn: i64,
        reason: Option<TurnEndReason>,
    ) -> Result<(), LoopError> {
        let terminal = TurnEndData {
            turn,
            reason: reason.unwrap_or(TurnEndReason::Completed),
        };
        if let Err(error) = self.channels.turn_ending.dispatch(&terminal).await {
            self.report_error(&error).await;
        }
        if let Err(error) = self
            .session
            .append(
                dsh_protocol::events::SessionEventKind::TurnEnd(terminal),
                None,
                None,
            )
            .await
        {
            self.report_error(&error).await;
            return Err(error);
        }
        Ok(())
    }

    /// The step loop of one open turn.
    async fn turn_body(
        self: &Arc<Self>,
        turn: i64,
        turn_ends: &mut Option<TurnEndReason>,
    ) -> Result<TurnFlow, LoopError> {
        let mut target = InboxTarget::NextTurn;
        loop {
            self.throw_if_aborted()?;
            let (_, step) = self.position();
            let step = step + 1;
            let decision = match self.pre_step(target, turn, step).await? {
                PreparedStep::Reject => {
                    *turn_ends = Some(TurnEndReason::Blocked);
                    return Ok(TurnFlow::Stop);
                }
                PreparedStep::Enter(enter) => enter,
            };
            if turn_ends.is_some() && decision.messages.is_empty() {
                break;
            }
            // A removed waking message or an enter decision rewritten to empty
            // still owns the initial turn boundary, but it spends no model call.
            let (_, current_step) = self.position();
            if current_step == 0 && decision.messages.is_empty() {
                *turn_ends = Some(TurnEndReason::Completed);
                return Ok(TurnFlow::Broke);
            }
            self.throw_if_aborted()?;
            self.session
                .append(
                    dsh_protocol::events::SessionEventKind::StepStart(StepStartData { turn, step }),
                    None,
                    None,
                )
                .await?;
            self.set_position(turn, step);
            let recovery = Arc::new(Mutex::new(ToolCallRecovery::new()));
            let recovery_guard = self.session.bus().on_fn({
                let recovery = Arc::clone(&recovery);
                move |event| {
                    let recovery = Arc::clone(&recovery);
                    let event = event.clone();
                    Box::pin(async move {
                        recovery
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .observe(&event);
                        Ok(())
                    })
                }
            });
            let step_result = self.step(&decision).await;
            drop(recovery_guard);
            let step_end = match step_result {
                Ok(step_end) => step_end,
                Err(error) => {
                    let planned = recovery.lock().unwrap_or_else(|p| p.into_inner()).results();
                    for result in planned {
                        if let Err(recovery_error) = self
                            .session
                            .append(
                                dsh_protocol::events::SessionEventKind::ToolResult(result.data),
                                Some(SurfaceOp::Append(dsh_protocol::events::AppendOp::Expected)),
                                result.source_event_seqs,
                            )
                            .await
                        {
                            let combined = LoopError::composition(format!(
                                "step failed and its pending tool results could not be recorded: \
                                 {recovery_error}"
                            ));
                            let _ =
                                self.session
                                    .append(
                                        dsh_protocol::events::SessionEventKind::StepEnd(
                                            StepEndData { turn, step },
                                        ),
                                        None,
                                        None,
                                    )
                                    .await;
                            self.report_error(&combined).await;
                            return Err(combined);
                        }
                    }
                    let _ = self
                        .session
                        .append(
                            dsh_protocol::events::SessionEventKind::StepEnd(StepEndData {
                                turn,
                                step,
                            }),
                            None,
                            None,
                        )
                        .await?;
                    return Err(error);
                }
            };
            self.session
                .append(
                    dsh_protocol::events::SessionEventKind::StepEnd(StepEndData { turn, step }),
                    None,
                    None,
                )
                .await?;
            // max-tokens is sticky: a later completed step must not downgrade
            // the turn outcome.
            if !matches!(turn_ends, Some(TurnEndReason::MaxTokens)) {
                *turn_ends = step_end;
            }
            self.throw_if_aborted()?;
            if turn_ends.is_some() && self.inbox.next_step().await.is_empty() {
                let signal = self.cancel_of().map(|cancel| cancel.llm.clone());
                self.channels
                    .turn_stopping
                    .dispatch(&TurnStoppingEvent {
                        turn,
                        signal: signal.unwrap_or_default(),
                    })
                    .await?;
                self.throw_if_aborted()?;
            }
            if turn_ends.is_some() && self.inbox.next_step().await.is_empty() {
                break;
            }
            target = InboxTarget::NextStep;
        }
        Ok(TurnFlow::Broke)
    }

    /// Claim the step batch and run the pre-step interception (`preStep`).
    async fn pre_step(
        &self,
        target: InboxTarget,
        turn: i64,
        step: i64,
    ) -> Result<PreparedStep, LoopError> {
        let Some(cancel) = self.cancel_of() else {
            let session_id = self.session.id().await;
            return Err(LoopError::composition(format!(
                "agent \"{session_id}\": pre-step outside running phase"
            )));
        };
        self.throw_if_aborted()?;
        let plan_notice = self.session.apply_plan_selection().await?;
        let mut claimed = self.inbox.claim(target, turn).await?;
        if target == InboxTarget::NextTurn && claimed.is_empty() {
            claimed.extend(self.session.goal_round().await);
        }
        claimed.extend(plan_notice);
        let selection = match self.model.current().await {
            Some(selection) => selection,
            None => {
                let session_id = self.session.id().await;
                return Err(LoopError::composition(format!(
                    "agent \"{session_id}\" has no provider/model: set AgentOptions.provider and \
                     AgentOptions.model or record a model selection"
                )));
            }
        };
        if let Err(error) = self.compactor().pressure(turn, &cancel.llm).await {
            if matches!(
                error,
                LoopError::Aborted | LoopError::Session(_) | LoopError::Projection(_)
            ) {
                return Err(error);
            }
            tracing::warn!(%error, "step compaction failed; continuing the turn");
        }
        self.throw_if_aborted()?;
        let accepts_images = self
            .providers
            .get(&selection.provider)
            .is_some_and(|provider| provider.supports_image_input(&selection.model));
        let bindings = self
            .prompt
            .bind_step_tools(
                &self.session,
                &self.registry,
                self.scope,
                &selection.model,
                accepts_images,
            )
            .await?;
        let tool_step = ToolStep::capture(&self.registry, self.scope)
            .map(|step| {
                step.with_image_input(&selection.model, accepts_images, self.attachments.as_ref())
            })
            .and_then(|step| match bindings.program {
                Some(program) => step.with_program(program),
                None => Ok(step),
            })
            .map(Arc::new)
            .map_err(|error| LoopError::composition(error.to_string()))?;
        let input = AssembleInput {
            session: self.session.clone(),
            agent_scope: self.scope,
            model_selection: selection.clone(),
            tool_step: Arc::clone(&tool_step),
            workspace: bindings.workspace,
            signal: cancel.llm.clone(),
        };
        let assembly = self.prompt.assemble(&input).await?;
        self.throw_if_aborted()?;
        let mut args = PreStepArgs {
            session: self.session.clone(),
            turn,
            step,
            signal: cancel.llm.clone(),
            messages: claimed.clone(),
            model_selection: selection.clone(),
        };
        let terminal_session = self.session.clone();
        let terminal_assembly = Arc::clone(&assembly);
        let decision = self
            .channels
            .pre_step
            .dispatch(&mut args, move |args: &mut PreStepArgs| {
                let session = terminal_session.clone();
                let assembly = Arc::clone(&terminal_assembly);
                let mut messages = std::mem::take(&mut args.messages);
                Box::pin(async move {
                    let sections = render_context_sections(assembly.as_ref());
                    let retained = session.state().await.runtime_context;
                    if let Some(context) = project_runtime_context(&retained, &sections) {
                        messages.push(context);
                    }
                    Ok(PreStepDecision::Enter {
                        messages,
                        starts_request_series: false,
                    })
                })
            })
            .await?;
        self.throw_if_aborted()?;
        match decision {
            PreStepDecision::Reject => Ok(PreparedStep::Reject),
            PreStepDecision::Enter {
                messages,
                starts_request_series,
            } => Ok(PreparedStep::Enter(Box::new(PreparedStepEnter {
                messages,
                starts_request_series,
                assembly,
                input,
                _tool_registrations: bindings.registrations,
            }))),
        }
    }

    /// Execute one model step and its tool batch (`step`).
    async fn step(&self, decision: &PreparedStepEnter) -> Result<Option<TurnEndReason>, LoopError> {
        self.throw_if_aborted()?;
        let (turn, step) = self.position();
        let session_id = self.session.id().await;
        let mut first_attempt = true;
        let mut overflow_retries = 0;
        let mut refresh_guidance = false;
        loop {
            let prepared = self
                .prepare_request(turn, step, &decision.input.model_selection)
                .await?;
            if first_attempt && let Some((_, call)) = &prepared.call {
                self.compactor()
                    .model_switch(
                        call,
                        decision.assembly.tools(),
                        turn,
                        &decision.input.signal,
                    )
                    .await?;
            }
            let guidance = if first_attempt || refresh_guidance {
                let accepted = if first_attempt {
                    decision.messages.as_slice()
                } else {
                    &[]
                };
                tokio::select! {
                    biased;
                    _ = decision.input.signal.cancelled() => return Err(LoopError::Aborted),
                    additional = self.prompt.step_messages(&decision.input, accepted) => additional?,
                }
            } else {
                Vec::new()
            };
            refresh_guidance = false;
            // `refreshContext` deviation: the accepted assembly is reused
            // (providers are not re-evaluated per attempt in this port).
            let sections = render_context_sections(decision.assembly.as_ref());
            let context = {
                let retained = self.session.state().await.runtime_context;
                project_runtime_context(&retained, &sections)
            };
            self.throw_if_aborted()?;
            let starts_request_series = first_attempt && decision.starts_request_series;
            let mut context_admitted = false;
            // A retry writes only the rebuild that an intervening compaction requires.
            let updates = {
                let state = self.session.state().await;
                system_updates(
                    &state.sections,
                    decision.assembly.sections(),
                    !first_attempt,
                    state.surface.nodes().is_empty(),
                    &state.surface.system_nodes(),
                )
            };
            for update in updates {
                let (surface_op, sources) = match update.intent {
                    SystemUpdateIntent::Append => (
                        Some(SurfaceOp::Append(dsh_protocol::events::AppendOp::Expected)),
                        None,
                    ),
                    SystemUpdateIntent::Replace { start, end } => (
                        Some(SurfaceOp::Replace(SurfaceOpReplace {
                            op: dsh_protocol::events::ReplaceOp::Expected,
                            start_seq: start,
                            end_seq: end,
                        })),
                        Some(vec![start]),
                    ),
                };
                self.session
                    .append(
                        dsh_protocol::events::SessionEventKind::SystemMessage(SystemMessageData {
                            turn,
                            step,
                            message: update.message,
                        }),
                        surface_op,
                        sources,
                    )
                    .await?;
            }
            if first_attempt {
                for message in &decision.messages {
                    if crate::runtime_context::is_runtime_context_message(message) {
                        if let Some(context) = &context
                            && !context_admitted
                        {
                            self.session
                                .append(
                                    dsh_protocol::events::SessionEventKind::UserMessage(
                                        context.clone(),
                                    ),
                                    Some(SurfaceOp::Append(
                                        dsh_protocol::events::AppendOp::Expected,
                                    )),
                                    None,
                                )
                                .await?;
                            context_admitted = true;
                        }
                    } else if is_goal_round(message) {
                        if !self.session.admit_goal_round(message).await? {
                            return Ok(Some(TurnEndReason::Interrupted));
                        }
                    } else {
                        self.session
                            .append(
                                dsh_protocol::events::SessionEventKind::UserMessage(
                                    message.clone(),
                                ),
                                Some(SurfaceOp::Append(dsh_protocol::events::AppendOp::Expected)),
                                None,
                            )
                            .await?;
                    }
                }
            }
            if let Some(context) = &context
                && !context_admitted
            {
                self.session
                    .append(
                        dsh_protocol::events::SessionEventKind::UserMessage(context.clone()),
                        Some(SurfaceOp::Append(dsh_protocol::events::AppendOp::Expected)),
                        None,
                    )
                    .await?;
            }
            for message in guidance {
                self.session
                    .append(
                        dsh_protocol::events::SessionEventKind::UserMessage(message),
                        Some(SurfaceOp::Append(dsh_protocol::events::AppendOp::Expected)),
                        None,
                    )
                    .await?;
            }
            first_attempt = false;
            let request = self
                .build_request(
                    &prepared.config,
                    prepared.call.as_ref(),
                    decision.assembly.tools(),
                    turn,
                    step,
                    starts_request_series,
                )
                .await?;
            let config = prepared.config.clone();
            let retry_policy = prepared
                .call
                .as_ref()
                .map(|(_, call)| call.retry_policy().clone());
            let attempt_number = self.attempt_counter.fetch_add(1, Ordering::Relaxed) + 1;
            let mut live = AssistantStreamAttempt::new(
                session_id.as_str(),
                attempt_number,
                turn,
                step,
                self.session.clock(),
                self.channels.clone(),
            );
            let provider_failure = match self.stream_attempt(&mut live, prepared, request).await {
                Ok(failure) => failure,
                Err(error) => {
                    if !live.ended() {
                        live.abandon().await;
                    }
                    return Err(error);
                }
            };
            let finish = live.finish();
            if let FinishReason::Error { failure } | FinishReason::Aborted { failure } = finish {
                let event = self
                    .session
                    .append(
                        dsh_protocol::events::SessionEventKind::AssistantAttempt(
                            AssistantAttemptData {
                                turn,
                                step,
                                stream: live.stream(),
                            },
                        ),
                        None,
                        None,
                    )
                    .await;
                let event = match event {
                    Ok(event) => event,
                    Err(error) => {
                        live.abandon().await;
                        return Err(error);
                    }
                };
                live.mark_committed(crate::events::AssistantSettle::Attempt, event.seq)
                    .await;
                let signal = self
                    .cancel_of()
                    .map(|cancel| cancel.llm.clone())
                    .unwrap_or_default();
                if let Some(count) = image_offload::required_count(&failure)
                    && image_offload::commit(
                        &self.session,
                        &self.session.state().await.surface,
                        None,
                        count,
                        &signal,
                    )
                    .await?
                {
                    refresh_guidance = true;
                    continue;
                }
                if failure.code == codes::CONTEXT_WINDOW_EXCEEDED {
                    match self
                        .compactor()
                        .recover_overflow(turn, overflow_retries, &signal)
                        .await
                    {
                        Ok(true) => {
                            overflow_retries += 1;
                            refresh_guidance = true;
                            continue;
                        }
                        Ok(false) => {}
                        Err(
                            error @ (LoopError::Aborted
                            | LoopError::Session(_)
                            | LoopError::Projection(_)),
                        ) => {
                            return Err(error);
                        }
                        Err(error) => {
                            tracing::warn!(%error, "overflow compaction failed; preserving the request error")
                        }
                    }
                }
                let mut args = RequestErrorArgs {
                    session: self.session.clone(),
                    turn,
                    step,
                    provider: config.provider.clone(),
                    failure: failure.clone(),
                    retry_policy,
                    signal,
                };
                let action = self
                    .channels
                    .request_error
                    .dispatch(&mut args, |_args| Box::pin(async move { Ok(None) }))
                    .await?;
                self.throw_if_aborted()?;
                if action.is_none() {
                    return Err(LoopError::Llm(
                        provider_failure.unwrap_or_else(|| LlmError::from_failure(failure)),
                    ));
                }
                continue;
            }

            let replay_state = live
                .replay_state()
                .and_then(|envelope| serde_json::to_value(envelope).ok());
            let message = AssistantMessage {
                role: AssistantRole::Expected,
                id: MessageId::new(uuid::Uuid::new_v4().to_string()),
                content: live.blocks()?,
                source: ModelMessageSource {
                    kind: ModelSourceKind::Expected,
                    provider: config.provider.clone(),
                    model: config.model.clone(),
                    replay_state,
                },
            };
            let event = self
                .session
                .append(
                    dsh_protocol::events::SessionEventKind::AssistantMessage(
                        AssistantMessageData {
                            turn,
                            step,
                            message: message.clone(),
                            stream: live.stream(),
                            usage: live.usage(),
                            interrupted: None,
                        },
                    ),
                    Some(SurfaceOp::Append(dsh_protocol::events::AppendOp::Expected)),
                    None,
                )
                .await;
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    live.abandon().await;
                    return Err(error);
                }
            };
            live.mark_committed(crate::events::AssistantSettle::Message, event.seq)
                .await;
            if matches!(finish, FinishReason::MaxTokens) {
                return Ok(Some(TurnEndReason::MaxTokens));
            }
            let tool_calls: Vec<ToolBatchCall> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                    } => Some(ToolBatchCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    }),
                    _ => None,
                })
                .collect();
            if tool_calls.is_empty() {
                return Ok(Some(TurnEndReason::Completed));
            }
            let pipeline = ToolPipeline::new(&self.registry);
            let result = execute_tool_batch(
                &pipeline,
                ToolBatchInput {
                    calls: tool_calls,
                    cancel: self
                        .cancel_of()
                        .map(|cancel| cancel.tools.clone())
                        .unwrap_or_default(),
                    agent_scope: Some(self.scope),
                    tool_step: Some(Arc::clone(&decision.input.tool_step)),
                    max_parallel: self.config.max_parallel_tool_calls,
                    log: Some(BatchLog {
                        session: self.session.clone(),
                        turn,
                        step,
                    }),
                },
            )
            .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => return Err(error),
            };
            for context in &result.additional_contexts {
                let length = self.inbox.next_step().await.len();
                self.inbox
                    .splice(
                        InboxTarget::NextStep,
                        length as i64,
                        0,
                        vec![context.clone()],
                    )
                    .await?;
            }
            return Ok(if result.concluded {
                Some(TurnEndReason::Completed)
            } else {
                None
            });
        }
    }

    /// Run one provider stream into the attempt with the TS settlement
    /// semantics (the `try`/`catch` around the `for await` of `step`).
    async fn stream_attempt(
        &self,
        live: &mut AssistantStreamAttempt,
        prepared: PreparedRequest,
        request: LlmRequest,
    ) -> Result<Option<LlmError>, LoopError> {
        let Some((provider, call)) = prepared.call else {
            // Terminal dispatch still requires an adapter (`NO_ADAPTER`).
            return Err(LoopError::Llm(LlmError::new(
                format!(
                    "no LLM adapter registered for provider \"{}\"",
                    prepared.config.provider
                ),
                codes::NO_ADAPTER,
            )));
        };
        let signal = self
            .cancel_of()
            .map(|cancel| cancel.llm.clone())
            .unwrap_or_default();
        let call = call.with_session_log(Arc::new(self.session.clone()));
        let mut stream: ChunkStream = provider.stream(call, request, signal.clone());
        self.throw_if_aborted()?;
        live.start().await;
        loop {
            self.throw_if_aborted()?;
            let Some(item) = stream.next().await else {
                break;
            };
            match item {
                Ok(chunk) => live.push(chunk).await?,
                Err(error) => {
                    self.throw_if_aborted()?;
                    let failure = error.failure();
                    let reason = if error.code() == codes::ABORTED {
                        FinishReason::Aborted { failure }
                    } else {
                        FinishReason::Error { failure }
                    };
                    // Adapter iteration errors use the same durable attempt and
                    // recovery path as failures already expressed as finish chunks.
                    live.push(StreamChunk::Finish {
                        reason,
                        replay_state: None,
                    })
                    .await?;
                    return Ok(Some(error));
                }
            }
        }
        self.throw_if_aborted()?;
        Ok(None)
    }

    /// Resolve request config for the step's selection and bind its adapter
    /// (`prepareRequest`).
    async fn prepare_request(
        &self,
        turn: i64,
        step: i64,
        selection: &ModelSelectionData,
    ) -> Result<PreparedRequest, LoopError> {
        // A loop instance seeds output controls from its options until it logs
        // its own header; later steps re-resolve marked defaults.
        let controls = if self.request_header_logged.load(Ordering::Acquire) {
            let header = self.session.state().await.request_header.ok_or_else(|| {
                LoopError::composition("request header fold lost the logged header")
            })?;
            let mut config = header.config;
            if let Some(defaults) = &header.adapter_defaults {
                if defaults.reasoning_effort == Some(true) {
                    config.reasoning_effort = None;
                }
                if defaults.max_tokens == Some(true) {
                    config.max_tokens = None;
                }
            }
            config
        } else {
            LlmCallConfig {
                provider: String::new(),
                model: String::new(),
                reasoning_effort: None,
                temperature: None,
                max_tokens: self.options.max_tokens,
                stop: None,
            }
        };
        let seed = LlmCallConfig {
            provider: selection.provider.clone(),
            model: selection.model.clone(),
            reasoning_effort: selection.reasoning_effort.clone(),
            temperature: controls.temperature,
            max_tokens: controls.max_tokens,
            stop: controls.stop,
        };
        let signal = self
            .cancel_of()
            .map(|cancel| cancel.llm.clone())
            .unwrap_or_default();
        let mut args = RequestArgs {
            session: self.session.clone(),
            turn,
            step,
            signal: signal.clone(),
        };
        let proposed = self
            .channels
            .request
            .dispatch(&mut args, move |_args| {
                let seed = seed.clone();
                Box::pin(async move { Ok(seed) })
            })
            .await?;
        self.throw_if_aborted()?;
        let session_id = self.session.id().await;
        if proposed.provider != selection.provider || proposed.model != selection.model {
            return Err(LoopError::composition(format!(
                "agent \"{session_id}\": agent/request proposed \"{}/{}\" after step preparation \
                 fixed \"{}/{}\"; use agent.model.select() before step preparation",
                proposed.provider, proposed.model, selection.provider, selection.model
            )));
        }
        if proposed.reasoning_effort != selection.reasoning_effort {
            return Err(LoopError::composition(format!(
                "agent \"{session_id}\": agent/request proposed a different reasoning effort after \
                 step preparation fixed the selection; use agent.model.select() before step \
                 preparation"
            )));
        }
        match self.providers.get(&proposed.provider) {
            // Middleware may serve an unregistered route; terminal dispatch
            // still requires an adapter (NO_ADAPTER at stream time).
            None => Ok(PreparedRequest {
                config: proposed,
                call: None,
            }),
            Some(provider) => match provider.prepare_call(&proposed, signal).await {
                Ok(call) => Ok(PreparedRequest {
                    config: call.config().clone(),
                    call: Some((Arc::clone(provider), call)),
                }),
                Err(error) if error.code() == codes::NO_ADAPTER => Ok(PreparedRequest {
                    config: proposed,
                    call: None,
                }),
                Err(error) => Err(LoopError::Llm(error)),
            },
        }
    }

    /// Log the resolved envelope and derive the request from the admitted
    /// surface (`buildRequest`).
    async fn build_request(
        &self,
        config: &LlmCallConfig,
        prepared: Option<&(Arc<dyn LlmProvider>, PreparedLlmCall)>,
        tools: &[ToolSchema],
        turn: i64,
        step: i64,
        starts_request_series: bool,
    ) -> Result<LlmRequest, LoopError> {
        let state = self.session.state().await;
        let surface_generation = state.surface.content_generation();
        let header = canonical_header(&EpochHeader {
            config: config.clone(),
            adapter_defaults: prepared.map(|(_, call)| call.adapter_defaults().clone()),
            tools: if tools.is_empty() {
                None
            } else {
                Some(tools.to_vec())
            },
        });
        let baseline = state.request_header.clone();
        let starts_series = starts_request_series
            || self.request_surface_generation.load(Ordering::Acquire) != surface_generation;
        let mut header_seq = None;
        if !self.request_header_logged.swap(true, Ordering::AcqRel) {
            // Compaction during the first resumed pre-step must still mark a
            // new series.
            let reason = if baseline.is_none() {
                RequestHeaderReason::Initial
            } else {
                RequestHeaderReason::Resume
            };
            let event = self
                .session
                .append(
                    dsh_protocol::events::SessionEventKind::RequestHeader(RequestHeaderData {
                        header: header.clone(),
                        reason,
                        starts_series: starts_series.then_some(true),
                    }),
                    None,
                    None,
                )
                .await?;
            header_seq = Some(event.seq);
        } else if baseline
            .as_ref()
            .is_none_or(|baseline| !header_equals(baseline, &header))
        {
            let event = self
                .session
                .append(
                    dsh_protocol::events::SessionEventKind::RequestHeader(RequestHeaderData {
                        header: header.clone(),
                        reason: RequestHeaderReason::Change,
                        starts_series: starts_series.then_some(true),
                    }),
                    None,
                    None,
                )
                .await?;
            header_seq = Some(event.seq);
        } else if starts_series {
            self.session
                .append(
                    dsh_protocol::events::SessionEventKind::RequestHeader(RequestHeaderData {
                        header: header.clone(),
                        reason: RequestHeaderReason::Series,
                        starts_series: None,
                    }),
                    None,
                    None,
                )
                .await?;
        }
        if let (Some(baseline), Some(seq)) = (&baseline, header_seq) {
            let previous_names: std::collections::HashSet<&str> = baseline
                .tools
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|tool| tool.name.as_str())
                .collect();
            let current_names: std::collections::HashSet<&str> =
                tools.iter().map(|tool| tool.name.as_str()).collect();
            let mut content: Vec<ContentBlock> = tools
                .iter()
                .filter(|tool| !previous_names.contains(tool.name.as_str()))
                .map(|tool| ContentBlock::ToolAddition {
                    tool_name: tool.name.clone(),
                })
                .collect();
            let additions = content.len();
            content.extend(
                baseline
                    .tools
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .filter(|tool| !current_names.contains(tool.name.as_str()))
                    .map(|tool| ContentBlock::ToolRemoval {
                        tool_name: tool.name.clone(),
                    }),
            );
            if !content.is_empty() {
                self.session
                    .append(
                        dsh_protocol::events::SessionEventKind::DeveloperMessage(
                            DeveloperMessageData {
                                turn,
                                step,
                                message: DeveloperMessage {
                                    role: DeveloperRole::Expected,
                                    id: MessageId::new(uuid::Uuid::new_v4().to_string()),
                                    content,
                                    source: MessageSource::Unknown(serde_json::json!({
                                        "kind": "tool-registry"
                                    })),
                                },
                                header_seq: (additions > 0).then_some(seq),
                            },
                        ),
                        Some(SurfaceOp::Append(dsh_protocol::events::AppendOp::Expected)),
                        None,
                    )
                    .await?;
            }
        }
        self.request_surface_generation
            .store(surface_generation, Ordering::Release);

        let request_context = RequestContextData {
            provider: config.provider.clone(),
            model: config.model.clone(),
            context_window: prepared.and_then(|(_, call)| call.context_window()),
            system_prompt_update: None,
        };
        let changed = match &state.request_context {
            None => true,
            Some(previous) => {
                previous.provider != request_context.provider
                    || previous.model != request_context.model
                    || previous.context_window != request_context.context_window
                    || previous.system_prompt_update != request_context.system_prompt_update
            }
        };
        if changed {
            self.session
                .append(
                    dsh_protocol::events::SessionEventKind::RequestContext(request_context),
                    None,
                    None,
                )
                .await?;
        }
        self.throw_if_aborted()?;

        let mut messages = self.session.state().await.surface.derive_messages();
        for message in &mut messages {
            if let std::borrow::Cow::Owned(projected) =
                dsh_attachment::project_file_handles(message, self.attachments.as_ref())
            {
                *message = projected;
            }
        }
        Ok(LlmRequest {
            messages,
            system: None,
            tools: header.tools.clone(),
            session_id: Some(self.session.id().await),
            purpose: None,
        })
    }
}

/// A created agent handle (`Agent`). Cheap to clone; clones share the driver.
pub struct Agent {
    inner: Arc<AgentInner>,
}

/// An observer's handle that neither owns the driver nor revives a disposed agent.
pub struct WeakAgent(std::sync::Weak<AgentInner>);

impl WeakAgent {
    /// Obtain the original agent while it is available for input.
    pub fn upgrade(&self) -> Option<Agent> {
        let inner = self.0.upgrade()?;
        (!inner.disposed.load(Ordering::Acquire)).then_some(Agent { inner })
    }
}

impl Clone for Agent {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Agent {
    /// Let a background capability report back without retaining the agent.
    pub fn downgrade(&self) -> WeakAgent {
        WeakAgent(Arc::downgrade(&self.inner))
    }
    /// The driven session.
    pub fn session(&self) -> LoopSession {
        self.inner.session.clone()
    }

    /// The live channels (`agent/*`).
    pub fn channels(&self) -> &AgentChannels {
        &self.inner.channels
    }

    /// Registry scope owning this agent's tool executions.
    pub fn scope(&self) -> ScopeId {
        self.inner.scope
    }

    /// The inbox facade.
    pub fn inbox(&self) -> &ReactLoopInbox {
        &self.inner.inbox
    }

    /// The model facade.
    pub fn model(&self) -> &AgentModel {
        &self.inner.model
    }

    /// The externally visible driver status.
    pub fn status(&self) -> AgentStatus {
        self.inner.status_of()
    }

    /// Queue one message (`send`): waking input cannot join an aborted
    /// activity, so it starts the next turn.
    pub async fn send(
        &self,
        message: UserMessage,
        target: InboxTarget,
        wakeup: bool,
    ) -> Result<(), LoopError> {
        // Captured before the insertion so a reentrant cancel from a splice
        // observer cannot reclassify it.
        let waking_after_abort = wakeup
            && match &*self.inner.phase.lock().unwrap_or_else(|p| p.into_inner()) {
                Phase::Running(state) => state.cancel.is_aborted(),
                Phase::Maintenance { cancel, .. } => cancel.is_aborted(),
                Phase::Idle { .. } => false,
            };
        let resolved = if waking_after_abort {
            InboxTarget::NextTurn
        } else {
            target
        };
        self.inner
            .inbox
            .splice(resolved, SPLICE_END, 0, vec![message])
            .await?;
        if wakeup {
            self.inner.wake_driver(waking_after_abort);
        }
        Ok(())
    }

    /// Queue a prompt for the next turn and wake the driver.
    pub async fn followup(&self, message: UserMessage) -> Result<(), LoopError> {
        self.send(message, InboxTarget::NextTurn, true).await
    }

    /// Wake the driver for the input already present in the recovered journal.
    pub fn wake_pending(&self) {
        self.inner.wake_driver(false);
    }

    /// Begin automatic work for the session's armed goal.
    pub fn wake_goal(&self) {
        self.inner.wake_driver(true);
    }

    /// Queue input for the next step boundary and wake the driver.
    pub async fn steer(&self, message: UserMessage) -> Result<(), LoopError> {
        self.send(message, InboxTarget::NextStep, true).await
    }

    /// Queue input for the next step boundary without waking.
    pub async fn inject(&self, message: UserMessage) -> Result<(), LoopError> {
        self.send(message, InboxTarget::NextStep, false).await
    }

    /// Abort active work (`cancel`); unless `keep_inbox`, pending input is
    /// discarded first — and the abort happens even when discarding fails.
    pub async fn cancel(
        &self,
        cause: TurnEndCancelCause,
        keep_inbox: bool,
    ) -> Result<(), LoopError> {
        self.inner.session.disarm_goal().await;
        let clear_error = if keep_inbox {
            None
        } else {
            self.inner.inbox.clear().await.err()
        };
        {
            let mut phase = self.inner.phase.lock().unwrap_or_else(|p| p.into_inner());
            match &mut *phase {
                Phase::Running(state) => {
                    if !keep_inbox {
                        state.wake_requested = false;
                    }
                    state.cancel.abort(cause);
                }
                Phase::Maintenance {
                    cancel,
                    wake_requested,
                    ..
                } => {
                    if !keep_inbox {
                        *wake_requested = false;
                    }
                    cancel.abort(cause);
                }
                Phase::Idle { .. } => {}
            }
        }
        match clear_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Wait until no activity runs (`whenIdle`).
    pub async fn when_idle(&self) {
        loop {
            let completion = {
                let phase = self.inner.phase.lock().unwrap_or_else(|p| p.into_inner());
                phase.completion().map(watch::Sender::subscribe)
            };
            let Some(mut receiver) = completion else {
                return;
            };
            if *receiver.borrow() {
                continue;
            }
            let _ = receiver.changed().await;
        }
    }

    /// Compact the eligible history of an idle session. The source command
    /// id links the checkpoint to a command invocation when present.
    pub async fn compact(
        &self,
        source_command_id: Option<CommandId>,
    ) -> Result<Option<CompactionReceipt>, LoopError> {
        let inner = Arc::clone(&self.inner);
        self.run_maintenance(move |cancel| {
            Box::pin(async move { inner.compactor().manual(source_command_id, &cancel).await })
        })
        .await
    }

    /// Handle the native `/compact` command, including its durable result.
    pub async fn compact_command(
        &self,
        name: &str,
        has_attachments: bool,
    ) -> Result<CommandExecution, LoopError> {
        if has_attachments {
            return self
                .inner
                .session
                .reject_command(
                    NativeCommand::Compact,
                    name,
                    "",
                    format!("/{name} does not accept attachments"),
                )
                .await;
        }
        let command_id = CommandId::new(uuid::Uuid::new_v4().to_string());
        let id = command_id.clone();
        let inner = Arc::clone(&self.inner);
        let command_name = name.to_owned();
        match self
            .run_maintenance(move |cancel| {
                Box::pin(async move {
                    inner
                        .compactor()
                        .command(id, &command_name, Some(&cancel))
                        .await
                })
            })
            .await
        {
            Err(LoopError::MaintenanceBusy(_)) => {
                self.inner.compactor().command(command_id, name, None).await
            }
            result => result,
        }
    }

    /// Run maintenance from the idle state (`runMaintenance`).
    pub async fn run_maintenance<T, F>(&self, job: F) -> Result<T, LoopError>
    where
        F: FnOnce(CancellationToken) -> dsh_events::BoxFuture<'static, Result<T, LoopError>>,
    {
        let reservation = {
            let mut phase = self.inner.phase.lock().unwrap_or_else(|p| p.into_inner());
            if let Phase::Idle { last_turn } = *phase
                && !self.inner.disposed.load(Ordering::Acquire)
            {
                let cancel = Arc::new(ActivityCancel::new());
                self.inner.set_phase(
                    &mut phase,
                    Phase::Maintenance {
                        cancel: Arc::clone(&cancel),
                        done: watch::channel(false).0,
                        last_turn,
                        wake_requested: false,
                    },
                );
                Some((cancel, last_turn))
            } else {
                None
            }
        };
        let Some((cancel, last_turn)) = reservation else {
            let session_id = self.inner.session.id().await;
            return Err(LoopError::MaintenanceBusy(session_id));
        };
        let result = job(cancel.llm.clone()).await;
        let (wake_requested, cause) = {
            let mut phase = self.inner.phase.lock().unwrap_or_else(|p| p.into_inner());
            let (wake, cause) = match &*phase {
                Phase::Maintenance {
                    cancel,
                    wake_requested,
                    ..
                } => (*wake_requested, cancel.cause()),
                _ => (false, None),
            };
            self.inner.set_phase(&mut phase, Phase::Idle { last_turn });
            (wake, cause)
        };
        if cause.as_ref() != Some(&TurnEndCancelCause::Disposed)
            && wake_requested
            && self.inner.inbox.has_pending().await
        {
            self.inner.wake_driver(false);
        }
        result
    }

    /// Tear the driver down: dispose, wait for active work, drain and close
    /// the session store handle.
    pub async fn shutdown(&self) -> Result<(), LoopError> {
        self.inner.disposed.store(true, Ordering::Release);
        let cancelled = self.cancel(TurnEndCancelCause::Disposed, true).await;
        self.when_idle().await;
        self.inner.prompt.close_agent(self).await;
        let flushed = self.inner.session.flush().await;
        let closed = self.inner.session.close().await;
        cancelled.and(flushed).and(closed)
    }
}
