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
    GoalBlockedReason, GoalChangeData, GoalChangeKind, GoalClearChange, GoalPhase, GoalRef,
    GoalSnapshot, GoalSnapshotChange, SessionEventKind,
};
use dsh_protocol::ids::{GoalId, TimestampMs};

use crate::error::{GoalError, phase_str};
use crate::goal_fold::{GoalProjection, fold_goal, is_lower_kebab_case};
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
        resolve_max_goal_rounds(config.default_max_goal_rounds)?;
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
        Ok(self.view(self.projection().await?))
    }

    /// Create and arm a goal. A completed goal may be replaced; every other
    /// current phase must be cleared or resumed instead.
    pub async fn create(&self, request: CreateGoalRequest) -> Result<GoalView, GoalError> {
        let objective = resolve_objective(&request.objective)?;
        let max_goal_rounds = resolve_max_goal_rounds(
            request
                .max_goal_rounds
                .unwrap_or(self.default_max_goal_rounds),
        )?;
        let _guard = self.mutation.lock().await;
        let current = self.projection().await?;
        if let Some(current) = &current
            && current.goal.phase != GoalPhase::Complete
        {
            return Err(GoalError::AlreadyExists {
                id: current.goal.id.to_string(),
                phase: phase_str(current.goal.phase),
            });
        }
        let now = (self.clock)();
        let goal = GoalSnapshot {
            id: GoalId::new(format!("goal-{}", uuid::Uuid::new_v4())),
            revision: 1,
            objective,
            phase: GoalPhase::Active,
            blocked_reason: None,
            max_goal_rounds,
        };
        self.commit_snapshot("create", goal, 0, now, now, GoalActivation::Armed)
            .await
    }

    /// Edit objective and/or round cap without changing phase (TS `edit`).
    pub async fn edit(
        &self,
        ref_: &GoalRef,
        request: EditGoalRequest,
    ) -> Result<GoalView, GoalError> {
        let _guard = self.mutation.lock().await;
        let current = self.expect_current(ref_).await?;
        if request.objective.is_none() && request.max_goal_rounds.is_none() {
            return Err(GoalError::InvalidEdit);
        }
        let goal = GoalSnapshot {
            revision: current.goal.revision + 1,
            objective: match &request.objective {
                Some(objective) => resolve_objective(objective)?,
                None => current.goal.objective.clone(),
            },
            max_goal_rounds: match request.max_goal_rounds {
                Some(rounds) => resolve_max_goal_rounds(rounds)?,
                None => current.goal.max_goal_rounds,
            },
            ..current.goal.clone()
        };
        self.commit_current(&current, "edit", goal, self.activation())
            .await
    }

    /// Pause an active goal and disarm automatic continuation (TS `pause`).
    pub async fn pause(&self, ref_: &GoalRef) -> Result<GoalView, GoalError> {
        self.transition(
            ref_,
            "pause",
            &[GoalPhase::Active],
            GoalPhase::Paused,
            GoalActivation::Disarmed,
        )
        .await
    }

    /// Resume and arm a stopped goal, or rearm an active goal after a
    /// session-start edge, while its round budget still has capacity (TS
    /// `resume`).
    pub async fn resume(&self, ref_: &GoalRef) -> Result<GoalView, GoalError> {
        let _guard = self.mutation.lock().await;
        let current = self.expect_current(ref_).await?;
        let resumable = matches!(
            current.goal.phase,
            GoalPhase::Active | GoalPhase::Paused | GoalPhase::Blocked
        );
        if !resumable {
            return Err(self.transition_error(
                &current.goal,
                "resume",
                &[GoalPhase::Active, GoalPhase::Paused, GoalPhase::Blocked],
            ));
        }
        if current.goal.phase == GoalPhase::Active && self.activation() == GoalActivation::Armed {
            return Err(GoalError::AlreadyArmed(current.goal.id.to_string()));
        }
        if current.rounds_started >= current.goal.max_goal_rounds {
            return Err(GoalError::RoundsExhausted {
                id: current.goal.id.to_string(),
                max_rounds: current.goal.max_goal_rounds,
            });
        }
        let goal = with_phase(&current.goal, GoalPhase::Active);
        self.commit_current(&current, "resume", goal, GoalActivation::Armed)
            .await
    }

    /// Mark a current non-complete goal complete and disarm it (TS
    /// `complete`).
    pub async fn complete(&self, ref_: &GoalRef) -> Result<GoalView, GoalError> {
        self.transition(
            ref_,
            "complete",
            &[GoalPhase::Active, GoalPhase::Paused, GoalPhase::Blocked],
            GoalPhase::Complete,
            GoalActivation::Disarmed,
        )
        .await
    }

    /// Mark an active goal blocked and disarm it (TS `block`).
    pub async fn block(
        &self,
        ref_: &GoalRef,
        reason: GoalBlockedReason,
    ) -> Result<GoalView, GoalError> {
        let _guard = self.mutation.lock().await;
        let current = self.expect_current(ref_).await?;
        if current.goal.phase != GoalPhase::Active {
            return Err(self.transition_error(&current.goal, "block", &[GoalPhase::Active]));
        }
        let goal = GoalSnapshot {
            blocked_reason: Some(resolve_block_reason(reason)?),
            ..with_phase(&current.goal, GoalPhase::Blocked)
        };
        self.commit_current(&current, "block", goal, GoalActivation::Disarmed)
            .await
    }

    /// Clear the current goal while retaining a durable tombstone and history
    /// (TS `clear`). Returns the tombstone ref whose revision is one past the
    /// cleared snapshot.
    pub async fn clear(&self, ref_: &GoalRef) -> Result<GoalRef, GoalError> {
        let _guard = self.mutation.lock().await;
        let current = self.expect_current(ref_).await?;
        let tombstone = GoalRef {
            id: current.goal.id.clone(),
            revision: current.goal.revision + 1,
        };
        let change = GoalChangeData::Clear(GoalClearChange {
            kind: GoalChangeKind::default(),
            version: crate::goal_fold::GOAL_CHANGE_VERSION,
            cleared: tombstone.clone(),
            cleared_at: TimestampMs(self.next_mutation_time(&current)),
        });
        self.commit(change, GoalActivation::Disarmed).await?;
        Ok(tombstone)
    }

    /// Reject stale or missing current-state refs (TS `expectCurrent`).
    async fn expect_current(&self, ref_: &GoalRef) -> Result<GoalProjection, GoalError> {
        let Some(current) = self.projection().await? else {
            return Err(GoalError::NotFound);
        };
        if ref_.id != current.goal.id || ref_.revision != current.goal.revision {
            return Err(GoalError::StaleRevision {
                id: ref_.id.to_string(),
                revision: ref_.revision,
                current_id: current.goal.id.to_string(),
                current_revision: current.goal.revision,
            });
        }
        Ok(current)
    }

    /// Shared validated phase transition (TS `transition`).
    async fn transition(
        &self,
        ref_: &GoalRef,
        operation: &'static str,
        allowed: &[GoalPhase],
        phase: GoalPhase,
        activation: GoalActivation,
    ) -> Result<GoalView, GoalError> {
        let _guard = self.mutation.lock().await;
        let current = self.expect_current(ref_).await?;
        if !allowed.contains(&current.goal.phase) {
            return Err(self.transition_error(&current.goal, operation, allowed));
        }
        let goal = with_phase(&current.goal, phase);
        self.commit_current(&current, operation, goal, activation)
            .await
    }

    /// Render a stable invalid-transition error (TS `transitionError`).
    fn transition_error(
        &self,
        current: &GoalSnapshot,
        operation: &'static str,
        allowed: &[GoalPhase],
    ) -> GoalError {
        GoalError::InvalidTransition {
            operation,
            id: current.id.to_string(),
            phase: phase_str(current.phase),
            expected: allowed
                .iter()
                .map(|phase| phase_str(*phase))
                .collect::<Vec<_>>()
                .join(" or "),
        }
    }

    /// Commit a mutation that retains the current goal's derived
    /// counters/timestamps (TS `commitCurrent`).
    async fn commit_current(
        &self,
        current: &GoalProjection,
        operation: &'static str,
        goal: GoalSnapshot,
        activation: GoalActivation,
    ) -> Result<GoalView, GoalError> {
        // The fold validates the committed change against the pre-mutation
        // projection, so the carried counters/timestamps must round-trip.
        let updated_at = self.next_mutation_time(current);
        self.commit_snapshot(
            operation,
            goal,
            current.rounds_started,
            current.created_at,
            updated_at,
            activation,
        )
        .await
    }

    /// Clamp a current goal's next timestamp across backward wall-clock
    /// movement (TS `nextMutationTime`).
    fn next_mutation_time(&self, current: &GoalProjection) -> i64 {
        (self.clock)().max(current.updated_at)
    }

    /// Build and commit one full-snapshot mutation (TS `commitSnapshot`).
    async fn commit_snapshot(
        &self,
        operation: &'static str,
        goal: GoalSnapshot,
        rounds_started: i64,
        created_at: i64,
        updated_at: i64,
        activation: GoalActivation,
    ) -> Result<GoalView, GoalError> {
        let payload = GoalSnapshotChange {
            kind: GoalChangeKind::default(),
            version: crate::goal_fold::GOAL_CHANGE_VERSION,
            goal: goal.clone(),
            rounds_started,
            created_at: TimestampMs(created_at),
            updated_at: TimestampMs(updated_at),
        };
        let change = match operation {
            "create" => GoalChangeData::Create(payload),
            "edit" => GoalChangeData::Edit(payload),
            "pause" => GoalChangeData::Pause(payload),
            "resume" => GoalChangeData::Resume(payload),
            "complete" => GoalChangeData::Complete(payload),
            _ => GoalChangeData::Block(payload),
        };
        self.commit(change, activation).await?;
        Ok(GoalView {
            goal,
            rounds_started,
            created_at,
            updated_at,
            activation: self.activation(),
        })
    }

    /// Commit one mutation into the goal log (TS `commit`): the activation
    /// edge applies only after the durable append resolves.
    async fn commit(
        &self,
        change: GoalChangeData,
        activation: GoalActivation,
    ) -> Result<(), GoalError> {
        self.log
            .append(SessionEventKind::GoalChange(change))
            .await?;
        self.set_activation(activation);
        Ok(())
    }

    /// Build a detached current view (TS `view`).
    fn view(&self, projection: Option<GoalProjection>) -> Option<GoalView> {
        projection.map(|projection| GoalView {
            goal: projection.goal,
            rounds_started: projection.rounds_started,
            created_at: projection.created_at,
            updated_at: projection.updated_at,
            activation: self.activation(),
        })
    }
}

/// Build a new revision with one replacement phase (TS `withPhase`).
fn with_phase(current: &GoalSnapshot, phase: GoalPhase) -> GoalSnapshot {
    GoalSnapshot {
        id: current.id.clone(),
        revision: current.revision + 1,
        objective: current.objective.clone(),
        phase,
        blocked_reason: None,
        max_goal_rounds: current.max_goal_rounds,
    }
}

/// Validate a caller-visible positive safe-integer round cap (TS
/// `resolveMaxGoalRounds`).
fn resolve_max_goal_rounds(value: i64) -> Result<i64, GoalError> {
    if value < 1 {
        return Err(GoalError::InvalidMaxRounds);
    }
    Ok(value)
}

/// Validate and normalize an objective at the domain boundary (TS
/// `resolveObjective`).
fn resolve_objective(value: &str) -> Result<String, GoalError> {
    if value.trim().is_empty() {
        return Err(GoalError::InvalidObjective);
    }
    Ok(value.trim().to_string())
}

/// Validate and detach one policy-owned blocker explanation (TS
/// `resolveBlockReason`).
fn resolve_block_reason(reason: GoalBlockedReason) -> Result<GoalBlockedReason, GoalError> {
    if !is_lower_kebab_case(&reason.code) || reason.message.trim().is_empty() {
        return Err(GoalError::InvalidBlockReason);
    }
    Ok(GoalBlockedReason {
        code: reason.code,
        message: reason.message.trim().to_string(),
    })
}
