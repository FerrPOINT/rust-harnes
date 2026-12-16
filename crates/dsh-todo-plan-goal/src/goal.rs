//! The same-session goal domain (`packages/goal/goal`): event-sourced state,
//! compare-and-set mutations, and process-local continuation activation.
//!
//! The service is backed exclusively by the owning session log: every
//! mutation commits a full-snapshot `goal/change` event, and reads fold the
//! committed log through the strict replay rules of [`crate::goal_fold`].
//! One service instance owns one session's goal; a `tokio` mutex serializes
//! the read-modify-write of CAS mutations.
//!
//! Not ported: the Cordis service shell, the Typert remote facade, the live
//! `goal/changed` / `goal/activation-changed` emissions (the session event
//! bus already broadcasts every committed `goal/change`), and the
//! `GOAL_AGENT_NOT_LIVE` check (the agent registry is not part of this
//! crate). The TS `pendingActivation` dance across the synchronous append
//! boundary collapses to "apply the activation edge after the append
//! resolves".

use std::sync::{Arc, Mutex, MutexGuard};

use dsh_protocol::events::{
    GoalBlockedReason, GoalChangeData, GoalRef, GoalSnapshot, SessionEventKind,
};

use crate::error::GoalError;
use crate::goal_change::{GoalAction, prepare_goal_change, validate_cap};
use crate::goal_fold::{GoalProjection, fold_goal};
use crate::session_log::SessionLog;

/// The TS default round cap when a create request omits its own.
pub const DEFAULT_MAX_GOAL_ROUNDS: i64 = 256;

/// Injectable clock: milliseconds since the unix epoch (as `dsh-loop`'s).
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

/// Whether this live process may automatically continue an active goal
/// (`GoalActivation`). Process-local and never persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalActivation {
    /// Automatic continuation is armed.
    Armed,
    /// Automatic continuation is disarmed (session start, pause, terminal
    /// updates).
    Disarmed,
}

impl GoalActivation {
    /// The wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Armed => "armed",
            Self::Disarmed => "disarmed",
        }
    }
}

/// Input whose omitted round cap is resolved by the service configuration
/// (`CreateGoalRequest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateGoalRequest {
    /// Human-requested completion objective.
    pub objective: String,
    /// Optional total round cap.
    pub max_goal_rounds: Option<i64>,
}

/// Fields changed by an edit; at least one must be present
/// (`EditGoalRequest`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EditGoalRequest {
    /// Replacement objective.
    pub objective: Option<String>,
    /// Replacement round cap.
    pub max_goal_rounds: Option<i64>,
}

/// Current goal view, including values derived from the session log and the
/// process-local activation (`GoalView`).
#[derive(Debug, Clone, PartialEq)]
pub struct GoalView {
    /// The durable snapshot.
    pub goal: GoalSnapshot,
    /// Highest admitted round number for this goal.
    pub rounds_started: i64,
    /// Epoch milliseconds of the create mutation.
    pub created_at: i64,
    /// Epoch milliseconds of the latest mutation.
    pub updated_at: i64,
    /// Process-local continuation eligibility.
    pub activation: GoalActivation,
}

/// Deployment defaults for goal creation (`Config` of `dsh-goal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoalServiceConfig {
    /// Total rounds used when a create request omits its own cap.
    pub default_max_goal_rounds: i64,
}

impl Default for GoalServiceConfig {
    fn default() -> Self {
        Self {
            default_max_goal_rounds: DEFAULT_MAX_GOAL_ROUNDS,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Goal service backed exclusively by the owning session log (TS
/// `GoalService`). Cheap to clone around an `Arc`.
pub struct GoalService {
    log: Arc<dyn SessionLog>,
    clock: Clock,
    default_max_goal_rounds: i64,
    activation: Mutex<GoalActivation>,
    mutation: tokio::sync::Mutex<()>,
}

impl GoalService {
    /// The service over one session log. The deployment default is validated
    /// at construction, as the TS `Config` schema does at plugin load.
    pub fn new(
        log: Arc<dyn SessionLog>,
        clock: Clock,
        config: GoalServiceConfig,
    ) -> Result<Self, GoalError> {
        validate_cap(config.default_max_goal_rounds, 0)?;
        Ok(Self {
            log,
            clock,
            default_max_goal_rounds: config.default_max_goal_rounds,
            activation: Mutex::new(GoalActivation::Disarmed),
            mutation: tokio::sync::Mutex::new(()),
        })
    }

    /// The process-local activation (fresh services start disarmed, as a
    /// resumed or forked session does).
    pub fn activation(&self) -> GoalActivation {
        *lock(&self.activation)
    }

    /// The process-local activation edge (TS `setActivation`): lifecycle
    /// owners disarm before unloading a driver and arm when they start a
    /// continuation; session replay restores durable state only, so a
    /// replayed service starts [`GoalActivation::Disarmed`].
    pub fn set_activation(&self, activation: GoalActivation) {
        *lock(&self.activation) = activation;
    }

    /// Remove process-local continuation authority without changing durable
    /// goal phase or revision (TS `disarm`).
    pub fn disarm(&self) {
        self.set_activation(GoalActivation::Disarmed);
    }

    /// The session log this service commits through.
    pub fn log(&self) -> &Arc<dyn SessionLog> {
        &self.log
    }

    /// Read the current durable projection, failing loudly when the log
    /// contradicts the replay contract (TS `GOAL_STATE_CORRUPT`).
    pub async fn projection(&self) -> Result<Option<GoalProjection>, GoalError> {
        let events = self.log.events().await?;
        fold_goal(&events)
    }

    /// Read the current goal (TS `get`), or `None` when no goal is current.
    pub async fn get(&self) -> Result<Option<GoalView>, GoalError> {
        Ok(self
            .projection()
            .await?
            .map(|state| GoalView::from_projection(state, self.activation())))
    }

    /// Create and arm a goal. A completed goal may be replaced.
    pub async fn create(&self, request: CreateGoalRequest) -> Result<GoalView, GoalError> {
        self.mutate(GoalAction::Create(request), None).await
    }

    /// Edit objective and/or round cap without changing phase.
    pub async fn edit(
        &self,
        reference: &GoalRef,
        request: EditGoalRequest,
    ) -> Result<GoalView, GoalError> {
        self.mutate(GoalAction::Edit(request), Some(reference))
            .await
    }

    /// Pause an active goal.
    pub async fn pause(&self, reference: &GoalRef) -> Result<GoalView, GoalError> {
        self.mutate(GoalAction::Pause, Some(reference)).await
    }

    /// Resume and arm a goal while it has remaining budget.
    pub async fn resume(&self, reference: &GoalRef) -> Result<GoalView, GoalError> {
        self.mutate(GoalAction::Resume, Some(reference)).await
    }

    /// Mark a current non-complete goal complete.
    pub async fn complete(&self, reference: &GoalRef) -> Result<GoalView, GoalError> {
        self.mutate(GoalAction::Complete, Some(reference)).await
    }

    /// Mark an active goal blocked.
    pub async fn block(
        &self,
        reference: &GoalRef,
        reason: GoalBlockedReason,
    ) -> Result<GoalView, GoalError> {
        self.mutate(GoalAction::Block(reason), Some(reference))
            .await
    }

    /// Clear the current goal and return the committed tombstone.
    pub async fn clear(&self, reference: &GoalRef) -> Result<GoalRef, GoalError> {
        let GoalChangeData::Clear(change) = self
            .commit_change(GoalAction::Clear, Some(reference))
            .await?
        else {
            unreachable!("clear always creates a tombstone");
        };
        Ok(change.cleared)
    }

    pub(crate) async fn mutate(
        &self,
        action: GoalAction,
        reference: Option<&GoalRef>,
    ) -> Result<GoalView, GoalError> {
        let change = self.commit_change(action, reference).await?;
        let snapshot = match change {
            GoalChangeData::Create(snapshot)
            | GoalChangeData::Edit(snapshot)
            | GoalChangeData::Pause(snapshot)
            | GoalChangeData::Resume(snapshot)
            | GoalChangeData::Complete(snapshot)
            | GoalChangeData::Block(snapshot) => snapshot,
            GoalChangeData::Clear(_) => unreachable!("snapshot mutation cannot clear the goal"),
        };
        Ok(GoalView {
            goal: snapshot.goal,
            rounds_started: snapshot.rounds_started,
            created_at: snapshot.created_at.0,
            updated_at: snapshot.updated_at.0,
            activation: self.activation(),
        })
    }

    async fn commit_change(
        &self,
        action: GoalAction,
        expected: Option<&GoalRef>,
    ) -> Result<GoalChangeData, GoalError> {
        let _guard = self.mutation.lock().await;
        let change = prepare_goal_change(
            self.projection().await?,
            self.activation(),
            action,
            expected,
            (self.clock)(),
            self.default_max_goal_rounds,
        )?;
        let activation = match change {
            GoalChangeData::Create(_) | GoalChangeData::Resume(_) => GoalActivation::Armed,
            GoalChangeData::Edit(_) => self.activation(),
            _ => GoalActivation::Disarmed,
        };
        self.log
            .append(SessionEventKind::GoalChange(change.clone()))
            .await?;
        self.set_activation(activation);
        Ok(change)
    }
}

impl GoalView {
    /// Build a live view from the durable state and the current process's activation.
    pub fn from_projection(projection: GoalProjection, activation: GoalActivation) -> Self {
        Self {
            goal: projection.goal,
            rounds_started: projection.rounds_started,
            created_at: projection.created_at,
            updated_at: projection.updated_at,
            activation,
        }
    }

    /// Whether automatic continuation is currently armed.
    pub fn armed(&self) -> bool {
        self.activation == GoalActivation::Armed
    }
}
