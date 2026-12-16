//! The loop-owned live session: validated append, durable fold projections,
//! and the committed-state readers the driver consults.
//!
//! One [`LoopSession`] serializes every append through a single lock: the
//! event is built, validated by folding it over a clone of every projection,
//! written to the store, and only then committed to memory and broadcast to
//! observers. A failed validation or store write commits nothing.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use dsh_events::session::SessionEventBus;
use dsh_protocol::events::{
    ApprovalPolicy, ApprovalPolicyData, EpochHeader, PermissionPresetData, RequestContextData,
    SandboxMode, SandboxModeData, SessionEvent, SessionEventKind, SessionTitleData, SurfaceOp,
    ToolError, ToolResultData, WorkspaceEnvironment, WorkspaceRootChangeData,
};
use dsh_protocol::ids::{RetryId, SessionId, SessionSeq, TimestampMs};
use dsh_protocol::message::{ContentBlock, FileAttachmentRef, Message, MessageSource};
use dsh_protocol::session::SessionRecord;
use dsh_session::projection::{InboxProjection, InboxState, Projection};
use dsh_session::{SessionAccess, SessionError, SessionHandle};
use dsh_todo_plan_goal::{SessionLog, SessionLogError};

use crate::error::LoopError;
use crate::model::ModelFold;
use crate::prompt::SectionAdmissions;
use crate::repair::interrupted_turn_closers;
use crate::retry::RetryFold;
use crate::runtime_context::RuntimeRetained;

mod command;
mod deepseek_log;
mod goal;
mod plan;
pub use command::command_whitespace;
use deepseek_log::DeliveryCursor;
pub(crate) use goal::is_goal_round;
pub use goal::{GoalCommand, GoalCommandOutcome, GoalState};
pub use plan::{EXIT_PLAN_MODE, PLAN_REVIEW_APPROVED, PlanModeState};

#[async_trait::async_trait]
impl SessionLog for LoopSession {
    async fn append(&self, kind: SessionEventKind) -> Result<SessionEvent, SessionLogError> {
        LoopSession::append(self, kind, None, None)
            .await
            .map_err(|error| SessionLogError::Append(error.to_string()))
    }

    async fn events(&self) -> Result<Vec<SessionEvent>, SessionLogError> {
        self.committed_records()
            .await
            .map(|records| {
                records
                    .into_iter()
                    .filter_map(|record| match record {
                        SessionRecord::Event(event) => Some(*event),
                        SessionRecord::Header(_) | SessionRecord::Extension(_) => None,
                    })
                    .collect()
            })
            .map_err(|error| SessionLogError::Read(error.to_string()))
    }
}

/// Injectable clock: milliseconds since the unix epoch.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The system clock used when no fixture clock is supplied.
pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0)
    })
}

pub use dsh_compaction::SurfaceNode;

/// Incremental surface fold (`session-store/surface.ts`, message events only;
/// plugin message projections are out of scope for this crate).
#[derive(Debug, Clone, Default)]
pub struct SurfaceFold {
    nodes: Vec<SurfaceNode>,
    tool_results: HashMap<SessionSeq, ToolResultDetails>,
    content_generation: u64,
}

#[derive(Debug, Clone)]
struct ToolResultDetails {
    turn: i64,
    step: i64,
    error: Option<ToolError>,
    meta: Option<serde_json::Value>,
}

impl SurfaceFold {
    /// Fold one event; fails on a surface operation that does not resolve.
    pub fn apply(&mut self, event: &SessionEvent) -> Result<(), LoopError> {
        if let SessionEventKind::ImageOffload(data) = &event.kind {
            if event.surface_op.is_some() {
                return Err(LoopError::projection(
                    "image/offload cannot replace surface nodes",
                ));
            }
            crate::image_offload::project(&mut self.nodes, data)?;
            self.content_generation += 1;
            return Ok(());
        }
        let Some(op) = &event.surface_op else {
            return Ok(());
        };
        let message = event_message(&event.kind).ok_or_else(|| {
            LoopError::projection(format!(
                "event at seq {} carries a surfaceOp but projects no message",
                event.seq.0
            ))
        })?;
        match op {
            SurfaceOp::Append(_) => self.nodes.push(SurfaceNode {
                seq: event.seq,
                message,
            }),
            SurfaceOp::Replace(replace) => {
                let start = self
                    .nodes
                    .iter()
                    .position(|node| node.seq == replace.start_seq)
                    .ok_or_else(|| {
                        LoopError::projection(format!(
                            "surface replace: start seq {} not found in surface",
                            replace.start_seq.0
                        ))
                    })?;
                let end = self
                    .nodes
                    .iter()
                    .position(|node| node.seq == replace.end_seq)
                    .ok_or_else(|| {
                        LoopError::projection(format!(
                            "surface replace: end seq {} not found in surface",
                            replace.end_seq.0
                        ))
                    })?;
                if start > end {
                    return Err(LoopError::projection(format!(
                        "surface replace: start seq {} is after end seq {}",
                        replace.start_seq.0, replace.end_seq.0
                    )));
                }
                for node in &self.nodes[start..=end] {
                    self.tool_results.remove(&node.seq);
                }
                self.nodes.splice(
                    start..=end,
                    [SurfaceNode {
                        seq: event.seq,
                        message,
                    }],
                );
                self.content_generation += 1;
            }
        }
        if let SessionEventKind::ToolResult(data) = &event.kind {
            self.tool_results.insert(
                event.seq,
                ToolResultDetails {
                    turn: data.turn,
                    step: data.step,
                    error: data.error.clone(),
                    meta: data.meta.clone(),
                },
            );
        }
        Ok(())
    }

    pub(crate) fn tool_result(&self, node: &SurfaceNode) -> Option<ToolResultData> {
        let details = self.tool_results.get(&node.seq)?;
        let Message::Tool(message) = &node.message else {
            return None;
        };
        Some(ToolResultData {
            turn: details.turn,
            step: details.step,
            message: message.clone(),
            error: details.error.clone(),
            meta: details.meta.clone(),
        })
    }

    /// Current nodes in model-visible order.
    pub fn nodes(&self) -> &[SurfaceNode] {
        &self.nodes
    }

    /// Monotonic count of committed changes to existing model-visible content.
    pub fn content_generation(&self) -> u64 {
        self.content_generation
    }

    /// System nodes in surface order as `(seq, is_empty)` pairs.
    pub fn system_nodes(&self) -> Vec<(SessionSeq, bool)> {
        self.nodes
            .iter()
            .filter_map(|node| match &node.message {
                Message::System(message) => Some((node.seq, message.content.is_empty())),
                _ => None,
            })
            .collect()
    }

    /// The derived request history (`deriveMessages`): surface messages with
    /// empty-content system/developer/assistant nodes dropped.
    pub fn derive_messages(&self) -> Vec<Message> {
        self.nodes
            .iter()
            .filter_map(|node| match &node.message {
                Message::System(message) if message.content.is_empty() => None,
                Message::Developer(message) if message.content.is_empty() => None,
                Message::Assistant(message) if message.content.is_empty() => None,
                message => Some(message.clone()),
            })
            .collect()
    }
}

/// The message one surface event projects, if any (`deriveEventMessage`).
fn event_message(kind: &SessionEventKind) -> Option<Message> {
    match kind {
        SessionEventKind::SystemMessage(data) => Some(Message::System(data.message.clone())),
        SessionEventKind::DeveloperMessage(data) => Some(Message::Developer(data.message.clone())),
        SessionEventKind::UserMessage(message) => Some(Message::User(message.clone())),
        SessionEventKind::AssistantMessage(data) => Some(Message::Assistant(data.message.clone())),
        SessionEventKind::ToolResult(data) => Some(Message::Tool(data.message.clone())),
        _ => None,
    }
}

/// All durable fold states the loop maintains.
#[derive(Debug, Clone, Default)]
pub struct SessionState {
    /// Pending queues and claim settlement (dsh-session fold unit).
    pub inbox: InboxState,
    /// Model selection fold.
    pub model: ModelFold,
    /// LLM retry series fold.
    pub retry: RetryFold,
    /// Plan selections from commands, reviews, and committed mode transitions.
    pub plan: PlanModeState,
    /// Current objective, replayed progress, and live continuation activation.
    pub goal: GoalState,
    /// Canonical header of the latest `request/header`.
    pub request_header: Option<EpochHeader>,
    /// Route metadata of the latest `request/context`.
    pub request_context: Option<RequestContextData>,
    /// Surface fold.
    pub surface: SurfaceFold,
    /// Committed system-prompt sections.
    pub sections: SectionAdmissions,
    /// Retained runtime-context snapshot.
    pub runtime_context: RuntimeRetained,
    /// Latest recorded session title.
    pub title: Option<SessionTitleData>,
    /// Number of the latest started turn.
    last_turn: i64,
    /// Most recent committed workspace root and its execution environment.
    workspace_root: Option<WorkspaceRootChangeData>,
    sandbox_mode: Option<SandboxMode>,
    approval_policy: Option<ApprovalPolicy>,
    published_catalogs: HashSet<String>,
    file_attachments: HashSet<FileAttachmentRef>,
}

impl SessionState {
    /// Whether a catalog was published, including ones removed by compaction.
    pub fn has_published_catalog(&self, kind: &str) -> bool {
        self.published_catalogs.contains(kind)
    }

    /// Fold one event into every projection (TS folds are pure; failures
    /// refuse the event before commit).
    pub fn apply(&mut self, event: &SessionEvent) -> Result<(), LoopError> {
        self.inbox = InboxProjection::apply(std::mem::take(&mut self.inbox), event)
            .map_err(|error| LoopError::projection(error.0))?;
        self.model.apply(event);
        self.retry.apply(event);
        self.plan.apply(event);
        self.goal.apply(event)?;
        match &event.kind {
            SessionEventKind::RequestHeader(data) => {
                self.request_header = Some(canonical_header(&data.header));
            }
            SessionEventKind::RequestContext(data) => {
                self.request_context = Some(data.clone());
            }
            SessionEventKind::SessionTitle(data) => {
                self.title = Some(data.clone());
            }
            SessionEventKind::TurnStart(data) => {
                self.last_turn = data.turn;
            }
            SessionEventKind::WorkspaceRootChange(data) => {
                self.workspace_root = Some(data.clone());
            }
            SessionEventKind::SandboxMode(data) => {
                self.sandbox_mode = Some(data.mode);
            }
            SessionEventKind::ApprovalPolicy(data) => {
                self.approval_policy = Some(data.policy);
            }
            SessionEventKind::UserMessage(data) => {
                self.admit_file_attachments(&data.content);
                if let MessageSource::Unknown(source) = &data.source
                    && source.get("form").and_then(serde_json::Value::as_str) == Some("catalog")
                    && source
                        .get("entries")
                        .is_some_and(serde_json::Value::is_array)
                    && let Some(kind) = source.get("kind").and_then(serde_json::Value::as_str)
                {
                    self.published_catalogs.insert(kind.to_string());
                }
            }
            SessionEventKind::ToolResult(data) => {
                self.admit_file_attachments(&data.message.content)
            }
            _ => {}
        }
        self.surface.apply(event)?;
        self.sections.apply(event)?;
        self.runtime_context.apply(event);
        Ok(())
    }

    fn admit_file_attachments(&mut self, blocks: &[ContentBlock]) {
        self.file_attachments
            .extend(blocks.iter().filter_map(|block| {
                if let ContentBlock::File { attachment } = block {
                    Some(attachment.clone())
                } else {
                    None
                }
            }));
    }
}

/// Normalize a header to canonical form (`canonicalHeader`): adapter defaults
/// survive only when they mark a field; an empty tool list becomes absent.
pub fn canonical_header(header: &EpochHeader) -> EpochHeader {
    let adapter_defaults = header.adapter_defaults.as_ref().filter(|defaults| {
        defaults.reasoning_effort == Some(true) || defaults.max_tokens == Some(true)
    });
    EpochHeader {
        config: header.config.clone(),
        adapter_defaults: adapter_defaults.cloned(),
        tools: match &header.tools {
            Some(tools) if !tools.is_empty() => Some(tools.clone()),
            _ => None,
        },
    }
}

/// Field-wise equality over canonical headers (`headerEquals`); tool schemas
/// compare in order by canonical JSON.
pub fn header_equals(a: &EpochHeader, b: &EpochHeader) -> bool {
    if a.config != b.config {
        return false;
    }
    let defaults = |header: &EpochHeader| {
        (
            header
                .adapter_defaults
                .as_ref()
                .and_then(|d| d.reasoning_effort),
            header.adapter_defaults.as_ref().and_then(|d| d.max_tokens),
        )
    };
    if defaults(a) != defaults(b) {
        return false;
    }
    let at = a.tools.as_deref().unwrap_or(&[]);
    let bt = b.tools.as_deref().unwrap_or(&[]);
    at.len() == bt.len()
        && at
            .iter()
            .zip(bt.iter())
            .all(|(a, b)| serde_json::to_string(a).ok() == serde_json::to_string(b).ok())
}

struct SessionCore {
    id: SessionId,
    handle: Option<Box<dyn SessionHandle>>,
    closed: bool,
    append_failed: bool,
    origin_directory: Option<String>,
    next_seq: u64,
    state: SessionState,
    delivery: DeliveryCursor,
}

pub(crate) struct EventDraft {
    pub kind: SessionEventKind,
    pub surface_op: Option<SurfaceOp>,
    pub sources: Option<Vec<SessionSeq>>,
}

impl EventDraft {
    pub(crate) fn plain(kind: SessionEventKind) -> Self {
        Self {
            kind,
            surface_op: None,
            sources: None,
        }
    }

    fn into_event(self, seq: u64, clock: &Clock) -> SessionEvent {
        SessionEvent {
            seq: SessionSeq(seq),
            time: TimestampMs(clock()),
            ignorable: None,
            surface_op: self.surface_op,
            source_event_seqs: self.sources,
            kind: self.kind,
        }
    }
}

impl SessionCore {
    async fn record(
        &mut self,
        clock: &Clock,
        kind: SessionEventKind,
        surface_op: Option<SurfaceOp>,
        source_event_seqs: Option<Vec<SessionSeq>>,
    ) -> Result<SessionEvent, LoopError> {
        let event = EventDraft {
            kind,
            surface_op,
            sources: source_event_seqs,
        }
        .into_event(self.next_seq, clock);
        self.commit(std::slice::from_ref(&event)).await?;
        Ok(event)
    }

    async fn commit(&mut self, events: &[SessionEvent]) -> Result<(), LoopError> {
        if self.closed {
            return Err(SessionError::HandleClosed {
                session_id: self.id.as_str().to_owned(),
                operation: "append",
            }
            .into());
        }
        if self.append_failed {
            return Err(SessionError::Corruption(format!(
                "session \"{}\" must be reopened after a failed append",
                self.id
            ))
            .into());
        }
        let mut next = self.state.clone();
        for event in events {
            next.apply(event)?;
        }
        if let Some(handle) = self.handle.as_mut() {
            let records: Vec<_> = events
                .iter()
                .cloned()
                .map(|event| SessionRecord::Event(Box::new(event)))
                .collect();
            if let Err(error) = handle.append(&records).await {
                // A failed append can leave a written prefix of a JSONL batch.
                // Only a new handle can establish the next safe seq.
                self.append_failed = true;
                return Err(error.into());
            }
            for event in events {
                self.delivery.observe(handle.header(), event);
            }
        }
        self.next_seq += events.len() as u64;
        self.state = next;
        Ok(())
    }
}

struct SessionInner {
    core: tokio::sync::Mutex<SessionCore>,
    bus: SessionEventBus<LoopError>,
    clock: Clock,
}

/// A live session the loop drives: durable append plus committed folds.
///
/// Cheap to clone; clones share the store handle and the projections.
pub struct LoopSession {
    inner: Arc<SessionInner>,
}

/// Directory, execution environment and file policy from one committed session state.
pub struct Workspace {
    /// Original project directory.
    pub origin: String,
    /// Effective directory after the last host move.
    pub current: String,
    /// A remote directory is meaningful only in its recorded environment.
    pub environment: Option<WorkspaceEnvironment>,
    /// Effective mode for file tools. Sessions without a recorded grant can read files.
    pub sandbox_mode: SandboxMode,
    /// Standing approval policy for this step.
    pub approval_policy: ApprovalPolicy,
}

impl std::fmt::Debug for LoopSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopSession").finish_non_exhaustive()
    }
}

impl LoopSession {
    /// An in-memory session without a store (unit tests).
    pub fn in_memory(id: SessionId) -> Self {
        Self::in_memory_with_clock(id, system_clock())
    }

    /// An in-memory session with a fixture clock.
    pub fn in_memory_with_clock(id: SessionId, clock: Clock) -> Self {
        Self::build(
            SessionCore {
                id,
                handle: None,
                closed: false,
                append_failed: false,
                origin_directory: None,
                next_seq: 0,
                state: SessionState::default(),
                delivery: DeliveryCursor::default(),
            },
            clock,
        )
    }

    /// Build a session from its claimed log. Recovery records are committed
    /// before the session becomes visible to the agent. The configured
    /// directory applies to headers without an original directory.
    pub async fn from_handle(
        handle: Box<dyn SessionHandle>,
        clock: Clock,
        default_directory: Option<&str>,
    ) -> Result<Self, LoopError> {
        if handle.access() != SessionAccess::Write {
            return Err(LoopError::composition(
                "loop session requires a write handle",
            ));
        }
        let records = handle.read(0, None).await?;
        let mut state = SessionState::default();
        let mut delivery = DeliveryCursor::default();
        for record in &records {
            match record {
                SessionRecord::Event(event) => {
                    state.apply(event)?;
                    delivery.observe(handle.header(), event);
                }
                SessionRecord::Extension(_) => {}
                SessionRecord::Header(_) => {
                    return Err(LoopError::projection("session header in the event stream"));
                }
            }
        }
        let closers = interrupted_turn_closers(&records);
        for event in &closers {
            state.apply(event)?;
        }
        let next_seq = (records.len() + closers.len()) as u64;
        if !closers.is_empty() {
            let closers: Vec<_> = closers
                .into_iter()
                .map(|event| SessionRecord::Event(Box::new(event)))
                .collect();
            handle.append(&closers).await?;
            handle.flush().await?;
        }
        let origin_directory = handle
            .header()
            .cwd
            .clone()
            .or_else(|| default_directory.map(str::to_owned));
        Ok(Self::build(
            SessionCore {
                id: handle.id().clone(),
                handle: Some(handle),
                closed: false,
                append_failed: false,
                origin_directory,
                next_seq,
                state,
                delivery,
            },
            clock,
        ))
    }

    fn build(core: SessionCore, clock: Clock) -> Self {
        Self {
            inner: Arc::new(SessionInner {
                core: tokio::sync::Mutex::new(core),
                bus: SessionEventBus::new(),
                clock,
            }),
        }
    }

    /// The session id.
    pub async fn id(&self) -> SessionId {
        self.inner.core.lock().await.id.clone()
    }

    /// The committed-event observer bus (`session/event`).
    pub fn bus(&self) -> &SessionEventBus<LoopError> {
        &self.inner.bus
    }

    /// The clock that stamps new events.
    pub fn clock(&self) -> Clock {
        Arc::clone(&self.inner.clock)
    }

    /// Standing approval policy recorded in the journal.
    pub async fn approval_policy(&self) -> ApprovalPolicy {
        self.inner
            .core
            .lock()
            .await
            .state
            .approval_policy
            .unwrap_or(ApprovalPolicy::Never)
    }

    /// Apply a local permission preset as one validated journal batch.
    /// Return the old approval policy when the change needs a notice.
    pub async fn apply_permission_preset(
        &self,
        mode: SandboxMode,
        policy: ApprovalPolicy,
    ) -> Result<Option<ApprovalPolicy>, LoopError> {
        let (events, previous_approval) = {
            let mut core = self.inner.core.lock().await;
            if core
                .state
                .workspace_root
                .as_ref()
                .is_some_and(|root| root.environment.is_some())
            {
                return Err(LoopError::composition(
                    "an SSH workspace has a fixed process policy",
                ));
            }
            let sandbox_changed = core.state.sandbox_mode != Some(mode);
            let approval_changed = core.state.approval_policy != Some(policy);
            if !sandbox_changed && !approval_changed {
                return Ok(None);
            }
            let mut kinds = vec![SessionEventKind::PermissionPreset(PermissionPresetData {
                preset: mode.as_str().to_owned(),
            })];
            if sandbox_changed {
                kinds.push(SessionEventKind::SandboxMode(SandboxModeData {
                    mode,
                    source: None,
                }));
            }
            if approval_changed {
                kinds.push(SessionEventKind::ApprovalPolicy(ApprovalPolicyData {
                    policy,
                    source: None,
                }));
            }
            let previous_approval = core.state.approval_policy.unwrap_or(ApprovalPolicy::Never);
            let next_seq = core.next_seq;
            let events = kinds
                .into_iter()
                .enumerate()
                .map(|(index, kind)| {
                    EventDraft::plain(kind).into_event(next_seq + index as u64, &self.inner.clock)
                })
                .collect::<Vec<_>>();
            core.commit(&events).await?;
            (
                events,
                (previous_approval != policy).then_some(previous_approval),
            )
        };
        for event in &events {
            self.broadcast(event).await;
        }
        Ok(previous_approval)
    }

    /// Read the original and current paths with the committed file policy.
    pub async fn workspace(&self) -> Result<Workspace, LoopError> {
        let core = self.inner.core.lock().await;
        let origin = core
            .origin_directory
            .as_deref()
            .ok_or_else(|| LoopError::composition("session has no original working directory"))?;
        let root = core.state.workspace_root.as_ref();
        let current = root.map_or(origin, |root| root.cwd.as_str());
        let environment = root.and_then(|root| root.environment.as_ref());
        let absolute = |path: &str| {
            if environment.is_some() {
                path.starts_with('/') && !path.contains('\0')
            } else {
                Path::new(path).is_absolute()
            }
        };
        if !absolute(origin) || !absolute(current) {
            return Err(LoopError::composition(
                "session working directories must be absolute",
            ));
        }
        Ok(Workspace {
            origin: origin.to_owned(),
            current: current.to_owned(),
            environment: environment.cloned(),
            sandbox_mode: core.state.sandbox_mode.unwrap_or(SandboxMode::ReadOnly),
            approval_policy: core.state.approval_policy.unwrap_or(ApprovalPolicy::Never),
        })
    }

    /// Reject a remote session at a caller which only owns local tools.
    pub async fn local_workspace(&self) -> Result<Workspace, LoopError> {
        let workspace = self.workspace().await?;
        if workspace.environment.is_some() {
            return Err(LoopError::composition(
                "session requires a remote working environment",
            ));
        }
        Ok(workspace)
    }

    /// Append one validated event: fold-check, store, commit, broadcast.
    ///
    /// Observer failures are logged. Validation failure leaves the log intact.
    /// After a store write failure, reopen the handle to recover the log tail.
    pub async fn append(
        &self,
        kind: SessionEventKind,
        surface_op: Option<SurfaceOp>,
        source_event_seqs: Option<Vec<SessionSeq>>,
    ) -> Result<SessionEvent, LoopError> {
        let event = self
            .inner
            .core
            .lock()
            .await
            .record(&self.inner.clock, kind, surface_op, source_event_seqs)
            .await?;
        self.broadcast(&event).await;
        Ok(event)
    }

    /// Commit a replacement computed from an earlier surface in one locked
    /// batch. Unrelated records can advance the log while the model runs.
    pub(crate) async fn replace_surface<Drafts: IntoIterator<Item = EventDraft>>(
        &self,
        surface: &SurfaceFold,
        cancel: &tokio_util::sync::CancellationToken,
        prepare: impl FnOnce(SessionSeq) -> Drafts,
    ) -> Result<Option<SessionSeq>, LoopError> {
        let events = {
            let mut core = self.inner.core.lock().await;
            if cancel.is_cancelled() {
                return Err(LoopError::Aborted);
            }
            let current = &core.state.surface;
            if current.content_generation() != surface.content_generation()
                || !current
                    .nodes()
                    .iter()
                    .map(|node| node.seq)
                    .eq(surface.nodes().iter().map(|node| node.seq))
            {
                return Ok(None);
            }
            let seq = core.next_seq;
            let events: Vec<_> = prepare(SessionSeq(seq))
                .into_iter()
                .enumerate()
                .map(|(index, draft)| draft.into_event(seq + index as u64, &self.inner.clock))
                .collect();
            core.commit(&events).await?;
            events
        };
        for event in &events {
            self.broadcast(event).await;
        }
        Ok(events.first().map(|event| event.seq))
    }

    /// Derive an event and its result from the state it will update. Keep the
    /// state locked through the commit so queue positions stay valid.
    pub(crate) async fn append_from_state<T>(
        &self,
        prepare: impl FnOnce(&SessionState) -> Option<(SessionEventKind, T)>,
    ) -> Result<Option<T>, LoopError> {
        let (event, result) = {
            let mut core = self.inner.core.lock().await;
            let Some((kind, result)) = prepare(&core.state) else {
                return Ok(None);
            };
            let event = core.record(&self.inner.clock, kind, None, None).await?;
            (event, result)
        };
        self.broadcast(&event).await;
        Ok(Some(result))
    }

    async fn broadcast(&self, event: &SessionEvent) {
        if let Err(failures) = self.inner.bus.broadcast(event).await {
            for failure in failures.failures() {
                tracing::warn!(
                    session_seq = event.seq.0,
                    "session observer failed: {failure}"
                );
            }
        }
    }

    /// The number of committed events (the next seq).
    pub async fn len(&self) -> u64 {
        self.inner.core.lock().await.next_seq
    }

    /// Whether no event committed yet.
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Snapshot of the committed folds.
    pub async fn state(&self) -> SessionState {
        self.inner.core.lock().await.state.clone()
    }

    /// Read the durable journal through the same handle that owns live appends.
    pub async fn committed_records(&self) -> Result<Vec<SessionRecord>, LoopError> {
        let core = self.inner.core.lock().await;
        let handle = core.handle.as_ref().ok_or_else(|| {
            LoopError::composition("A durable session handle is required to read the journal")
        })?;
        Ok(handle.read(0, Some(core.next_seq)).await?)
    }

    /// Durable read capabilities reconstructed from this session's log.
    pub async fn file_attachments(&self) -> HashSet<FileAttachmentRef> {
        self.inner.core.lock().await.state.file_attachments.clone()
    }

    pub(crate) async fn last_turn(&self) -> i64 {
        self.inner.core.lock().await.state.last_turn
    }

    /// One recorded retry series of a provider/policy pair.
    pub async fn retry_series(&self, provider: &str, policy_key: &str) -> Option<(i64, RetryId)> {
        let core = self.inner.core.lock().await;
        core.state
            .retry
            .series
            .get(&(provider.to_string(), policy_key.to_string()))
            .map(|series| (series.retry, series.retry_id.clone()))
    }

    /// Durability drain of the backing store, when any.
    pub async fn flush(&self) -> Result<(), LoopError> {
        let core = self.inner.core.lock().await;
        if let Some(handle) = &core.handle {
            handle.flush().await?;
        }
        Ok(())
    }

    /// Close the backing store handle, releasing its write ownership.
    pub async fn close(&self) -> Result<(), LoopError> {
        let mut core = self.inner.core.lock().await;
        core.closed = true;
        if let Some(handle) = core.handle.take() {
            handle.close().await?;
        }
        Ok(())
    }
}

impl Clone for LoopSession {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}
