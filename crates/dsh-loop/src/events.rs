//! Live agent event channels (`agent/*`), the Rust shape of the TS
//! `AgentEventDispatch` contract: observation emitters, strictly ordered
//! serial notifications, and interception waterfalls.

use dsh_events::{BoxFuture, agent};
use dsh_llm::retry::ResolvedRetryPolicy;
use dsh_protocol::events::{ModelSelectionData, TurnEndCancelCause};
use dsh_protocol::ids::{SessionId, SessionSeq};
use dsh_protocol::llm::{LlmCallConfig, LlmFailure, StreamChunk};
use dsh_protocol::message::UserMessage;
use tokio_util::sync::CancellationToken;

use crate::error::LoopError;
use crate::session::LoopSession;

/// Externally visible driver status (`agent/status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    /// No active turn or maintenance.
    Idle,
    /// A turn driver owns the session.
    Running,
}

/// Payload of `agent/status`.
#[derive(Debug, Clone)]
pub struct AgentStatusEvent {
    /// The new status.
    pub status: AgentStatus,
}

/// Payload of `agent/inbox/inserted`.
#[derive(Debug, Clone)]
pub struct InboxInsertedEvent {
    /// The message that joined a pending queue.
    pub message: UserMessage,
}

/// Payload of `agent/inbox/claimed`.
#[derive(Debug, Clone)]
pub struct InboxClaimedEvent {
    /// The claimed message.
    pub message: UserMessage,
    /// Turn that owns the claim.
    pub turn: i64,
}

/// Payload of `agent/inbox/discarded`.
#[derive(Debug, Clone)]
pub struct InboxDiscardedEvent {
    /// The message dropped from a pending queue.
    pub message: UserMessage,
}

/// Payload of `agent/error`; the error is reported as display text (the live
/// channel is diagnostic, the durable `turn/end` carries the structure).
#[derive(Debug, Clone)]
pub struct AgentErrorEvent {
    /// Turn that failed.
    pub turn: i64,
    /// Step that failed.
    pub step: i64,
    /// Flattened error chain.
    pub error: String,
}

/// Durable settlement kind of one assistant attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantSettle {
    /// Committed as `assistant/message`.
    Message,
    /// Committed as `assistant/attempt`.
    Attempt,
}

impl AssistantSettle {
    /// The wire event type.
    pub const fn event_type(self) -> &'static str {
        match self {
            Self::Message => "assistant/message",
            Self::Attempt => "assistant/attempt",
        }
    }
}

/// Terminal outcome of one assistant attempt (`AssistantStreamFrame` `end`).
#[derive(Debug, Clone)]
pub enum AssistantStreamOutcome {
    /// The durable event committed.
    Committed {
        /// Which durable event type settled the attempt.
        event_type: AssistantSettle,
        /// Committed sequence.
        seq: SessionSeq,
    },
    /// No durable event could be committed.
    Abandoned,
}

/// One live frame of one assistant attempt (`agent/assistant-stream`).
#[derive(Debug, Clone)]
pub struct AssistantStreamFrame {
    /// Session-local attempt identity (`<session-id>:<counter>`).
    pub attempt_id: String,
    /// Process-local frame revision.
    pub revision: u64,
    /// Owning turn.
    pub turn: i64,
    /// Owning step.
    pub step: i64,
    /// Frame payload.
    pub kind: AssistantStreamFrameKind,
}

/// Frame payload variants.
#[derive(Debug, Clone)]
pub enum AssistantStreamFrameKind {
    /// Opening marker before the first chunk.
    Start,
    /// One delivered chunk.
    Chunk {
        /// Chunk index within the attempt.
        index: u64,
        /// Chunk timestamp.
        time: i64,
        /// The chunk itself.
        chunk: StreamChunk,
    },
    /// Terminal settlement frame.
    End {
        /// Number of chunks the attempt delivered.
        index: u64,
        /// The outcome.
        outcome: AssistantStreamOutcome,
    },
}

/// Payload of the serial `agent/created` notification.
#[derive(Debug, Clone)]
pub struct AgentCreatedEvent {
    /// Session the agent drives.
    pub session_id: SessionId,
}

/// Payload of the serial `agent/turn-stopping` notification.
#[derive(Debug, Clone)]
pub struct TurnStoppingEvent {
    /// The turn about to end.
    pub turn: i64,
    /// Cancellation of the owning activity.
    pub signal: CancellationToken,
}

/// Arguments of the `agent/pre-step` waterfall.
#[derive(Debug, Clone)]
pub struct PreStepArgs {
    /// The driven session.
    pub session: LoopSession,
    /// Owning turn.
    pub turn: i64,
    /// Proposed step.
    pub step: i64,
    /// Cancellation of the owning activity.
    pub signal: CancellationToken,
    /// The claimed input batch.
    pub messages: Vec<UserMessage>,
    /// The selection fixed for this step.
    pub model_selection: ModelSelectionData,
}

/// Decision of the `agent/pre-step` waterfall (`PreStepDecision`).
#[derive(Debug, Clone)]
pub enum PreStepDecision {
    /// Refuse the step; the turn ends blocked.
    Reject,
    /// Enter the step with this batch.
    Enter {
        /// The batch to admit (may differ from the claimed one).
        messages: Vec<UserMessage>,
        /// Whether this step opens a new request series.
        starts_request_series: bool,
    },
}

/// Arguments of the deprecated `agent/request` waterfall.
#[derive(Debug, Clone)]
pub struct RequestArgs {
    /// The driven session.
    pub session: LoopSession,
    /// Owning turn.
    pub turn: i64,
    /// Owning step.
    pub step: i64,
    /// Cancellation of the owning activity.
    pub signal: CancellationToken,
}

/// Arguments of the `agent/request-error` waterfall.
#[derive(Debug, Clone)]
pub struct RequestErrorArgs {
    /// The driven session.
    pub session: LoopSession,
    /// Owning turn.
    pub turn: i64,
    /// Owning step.
    pub step: i64,
    /// Provider route that failed.
    pub provider: String,
    /// The terminal failure of the attempt.
    pub failure: LlmFailure,
    /// Retry policy captured with the prepared call, when one exists.
    pub retry_policy: Option<ResolvedRetryPolicy>,
    /// Cancellation of the owning activity.
    pub signal: CancellationToken,
}

/// Marker result of a `agent/request-error` listener that scheduled a retry
/// (TS `{ kind: 'retry' }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryRequest;

/// The fused live channels of one agent (`AgentEventDispatch`).
///
/// Every channel is cheap to clone; clones share the registry.
pub struct AgentChannels {
    /// `agent/status`.
    pub status: agent::Emitter<AgentStatusEvent, LoopError>,
    /// `agent/inbox/inserted`.
    pub inbox_inserted: agent::Emitter<InboxInsertedEvent, LoopError>,
    /// `agent/inbox/claimed`.
    pub inbox_claimed: agent::Emitter<InboxClaimedEvent, LoopError>,
    /// `agent/inbox/discarded`.
    pub inbox_discarded: agent::Emitter<InboxDiscardedEvent, LoopError>,
    /// `agent/error`.
    pub error: agent::Emitter<AgentErrorEvent, LoopError>,
    /// `agent/assistant-stream`.
    pub assistant_stream: agent::Emitter<AssistantStreamFrame, LoopError>,
    /// `agent/created` — awaited before creation resolves.
    pub created: agent::Serial<AgentCreatedEvent, (), LoopError>,
    /// `agent/turn-stopping` — awaited before a turn boundary closes.
    pub turn_stopping: agent::Serial<TurnStoppingEvent, (), LoopError>,
    /// Drain owned work before a terminal is committed, including failures and cancellation.
    pub turn_ending: agent::Serial<dsh_protocol::events::TurnEndData, (), LoopError>,
    /// `agent/pre-step` interception.
    pub pre_step: agent::Waterfall<PreStepArgs, PreStepDecision, LoopError>,
    /// `agent/request` interception (deprecated upstream; terminal is the seed).
    pub request: agent::Waterfall<RequestArgs, LlmCallConfig, LoopError>,
    /// `agent/request-error` recovery chain.
    pub request_error: agent::Waterfall<RequestErrorArgs, Option<RetryRequest>, LoopError>,
}

impl AgentChannels {
    /// An empty channel set.
    pub fn new() -> Self {
        Self {
            status: agent::Emitter::new(),
            inbox_inserted: agent::Emitter::new(),
            inbox_claimed: agent::Emitter::new(),
            inbox_discarded: agent::Emitter::new(),
            error: agent::Emitter::new(),
            assistant_stream: agent::Emitter::new(),
            created: agent::Serial::new(),
            turn_stopping: agent::Serial::new(),
            turn_ending: agent::Serial::new(),
            pre_step: agent::Waterfall::new(),
            request: agent::Waterfall::new(),
            request_error: agent::Waterfall::new(),
        }
    }
}

impl Default for AgentChannels {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for AgentChannels {
    fn clone(&self) -> Self {
        Self {
            status: self.status.clone(),
            inbox_inserted: self.inbox_inserted.clone(),
            inbox_claimed: self.inbox_claimed.clone(),
            inbox_discarded: self.inbox_discarded.clone(),
            error: self.error.clone(),
            assistant_stream: self.assistant_stream.clone(),
            created: self.created.clone(),
            turn_stopping: self.turn_stopping.clone(),
            turn_ending: self.turn_ending.clone(),
            pre_step: self.pre_step.clone(),
            request: self.request.clone(),
            request_error: self.request_error.clone(),
        }
    }
}

/// Cancellation state of one running activity: the provider-facing token and
/// the tool-facing token share one cause cell (`AbortController` port).
#[derive(Debug)]
pub struct ActivityCancel {
    /// Provider-call cancellation (drives `LlmProvider` calls and retries).
    pub llm: CancellationToken,
    /// Tool-batch cancellation.
    pub tools: dsh_tools::CancelToken,
    cause: std::sync::Mutex<Option<TurnEndCancelCause>>,
}

impl ActivityCancel {
    /// A fresh live activity.
    pub fn new() -> Self {
        Self {
            llm: CancellationToken::new(),
            tools: dsh_tools::CancelToken::new(),
            cause: std::sync::Mutex::new(None),
        }
    }

    /// Abort the activity with a cause (`cancel(cause)`).
    pub fn abort(&self, cause: TurnEndCancelCause) {
        {
            let mut cell = self.cause.lock().unwrap_or_else(|p| p.into_inner());
            if cell.is_some() {
                return;
            }
            *cell = Some(cause);
        }
        self.llm.cancel();
        self.tools.cancel();
    }

    /// The recorded cause, exactly while the activity is aborted
    /// (`abortedCancelCause`).
    pub fn cause(&self) -> Option<TurnEndCancelCause> {
        self.cause.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Whether the activity was aborted.
    pub fn is_aborted(&self) -> bool {
        self.cause().is_some()
    }
}

impl Default for ActivityCancel {
    fn default() -> Self {
        Self::new()
    }
}

/// Helper for `Fn` listeners that only need the event by reference; re-export
/// of the boxed-future alias so callers write less plumbing.
pub type ListenerFuture<'a, T> = BoxFuture<'a, T>;
