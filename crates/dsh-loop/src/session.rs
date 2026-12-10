//! The loop-owned live session: validated append, durable fold projections,
//! and the committed-state readers the driver consults.
//!
//! One [`LoopSession`] serializes every append through a single lock: the
//! event is built, validated by folding it over a clone of every projection,
//! written to the store, and only then committed to memory and broadcast to
//! observers. A failed validation or store write commits nothing.

use std::sync::Arc;

use dsh_events::session::SessionEventBus;
use dsh_protocol::events::{
    EpochHeader, RequestContextData, SessionEvent, SessionEventKind, SessionTitleData, SurfaceOp,
};
use dsh_protocol::ids::{RetryId, SessionId, SessionSeq, TimestampMs};
use dsh_protocol::message::Message;
use dsh_protocol::session::SessionRecord;
use dsh_session::SessionHandle;
use dsh_session::projection::{InboxProjection, InboxState, Projection};

use crate::error::LoopError;
use crate::model::ModelFold;
use crate::prompt::SectionAdmissions;
use crate::retry::RetryFold;
use crate::runtime_context::RuntimeRetained;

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

/// One surface node: the committed event seq and its projected message.
#[derive(Debug, Clone)]
pub struct SurfaceNode {
    /// Owning event seq.
    pub seq: SessionSeq,
    /// Projected message.
    pub message: Message,
}

/// Incremental surface fold (`session-store/surface.ts`, message events only;
/// plugin message projections are out of scope for this crate).
#[derive(Debug, Clone, Default)]
pub struct SurfaceFold {
    nodes: Vec<SurfaceNode>,
    content_generation: u64,
}

impl SurfaceFold {
    /// Fold one event; fails on a surface operation that does not resolve.
    pub fn apply(&mut self, event: &SessionEvent) -> Result<(), LoopError> {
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
        Ok(())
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
}

impl SessionState {
    /// Fold one event into every projection (TS folds are pure; failures
    /// refuse the event before commit).
    pub fn apply(&mut self, event: &SessionEvent) -> Result<(), LoopError> {
        self.inbox = InboxProjection::apply(std::mem::take(&mut self.inbox), event)
            .map_err(|error| LoopError::projection(error.0))?;
        self.model.apply(event);
        self.retry.apply(event);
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
            _ => {}
        }
        self.surface.apply(event)?;
        self.sections.apply(event)?;
        self.runtime_context.apply(event);
        Ok(())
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
    next_seq: u64,
    state: SessionState,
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
        Self::build(id, None, clock)
    }

    /// A session backed by a write handle of a store, with a fixture clock.
    pub fn from_handle(handle: Box<dyn SessionHandle>, clock: Clock) -> Self {
        let id = handle.id().clone();
        Self::build(id, Some(handle), clock)
    }

    fn build(id: SessionId, handle: Option<Box<dyn SessionHandle>>, clock: Clock) -> Self {
        Self {
            inner: Arc::new(SessionInner {
                core: tokio::sync::Mutex::new(SessionCore {
                    id,
                    handle,
                    next_seq: 0,
                    state: SessionState::default(),
                }),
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

    /// Append one validated event: fold-check, store, commit, broadcast.
    ///
    /// Observer failures are logged, never propagated (TS `emit` semantics);
    /// a failed validation or store write leaves no trace.
    pub async fn append(
        &self,
        kind: SessionEventKind,
        surface_op: Option<SurfaceOp>,
        source_event_seqs: Option<Vec<SessionSeq>>,
    ) -> Result<SessionEvent, LoopError> {
        let event = {
            let mut core = self.inner.core.lock().await;
            let event = SessionEvent {
                seq: SessionSeq(core.next_seq),
                time: TimestampMs((self.inner.clock)()),
                ignorable: None,
                surface_op,
                source_event_seqs,
                kind,
            };
            let mut next = core.state.clone();
            next.apply(&event)?;
            if let Some(handle) = core.handle.as_mut() {
                handle
                    .append(&[SessionRecord::Event(Box::new(event.clone()))])
                    .await?;
            }
            core.next_seq += 1;
            core.state = next;
            event
        };
        if let Err(failures) = self.inner.bus.broadcast(&event).await {
            for failure in failures.failures() {
                tracing::warn!(
                    session_seq = event.seq.0,
                    "session observer failed: {failure}"
                );
            }
        }
        Ok(event)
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
