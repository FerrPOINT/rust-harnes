//! Prepare the one goal change admitted by the current projection.

use dsh_protocol::events::{
    GoalBlockedReason, GoalChangeData, GoalClearChange, GoalPhase, GoalRef, GoalSnapshot,
    GoalSnapshotChange,
};
use dsh_protocol::ids::{GoalId, TimestampMs};

use crate::error::{GoalError, phase_str};
use crate::goal::{CreateGoalRequest, EditGoalRequest, GoalActivation};
use crate::goal_fold::{GOAL_CHANGE_VERSION, GoalProjection, is_lower_kebab_case};

/// One requested goal mutation.
pub enum GoalAction {
    /// Create an active objective.
    Create(CreateGoalRequest),
    /// Revise its definition.
    Edit(EditGoalRequest),
    /// Suspend continuation.
    Pause,
    /// Rearm continuation.
    Resume,
    /// Record achievement.
    Complete,
    /// Record a concrete blocking condition.
    Block(GoalBlockedReason),
    /// Retain the tombstone and remove the current objective.
    Clear,
}

/// Validate a compare-and-set mutation and return the event for the owning journal.
pub fn prepare_goal_change(
    current: Option<GoalProjection>,
    activation: GoalActivation,
    action: GoalAction,
    expected: Option<&GoalRef>,
    now: i64,
    default_max_rounds: i64,
) -> Result<GoalChangeData, GoalError> {
    use GoalPhase::{Active, Blocked, Complete, Paused};
    if let GoalAction::Create(request) = action {
        let objective = normalize_objective(request.objective)?;
        let cap = validate_cap(request.max_goal_rounds.unwrap_or(default_max_rounds), 0)?;
        if let Some(current) = &current
            && current.goal.phase != Complete
        {
            return Err(GoalError::AlreadyExists {
                id: current.goal.id.to_string(),
                phase: phase_str(current.goal.phase),
            });
        }
        return Ok(GoalChangeData::Create(GoalSnapshotChange {
            kind: Default::default(),
            version: GOAL_CHANGE_VERSION,
            goal: GoalSnapshot {
                id: GoalId::new(format!("goal-{}", uuid::Uuid::new_v4())),
                revision: 1,
                objective,
                phase: Active,
                max_goal_rounds: cap,
                blocked_reason: None,
            },
            rounds_started: 0,
            created_at: TimestampMs(now),
            updated_at: TimestampMs(now),
        }));
    }
    let current = current.ok_or(GoalError::NotFound)?;
    let old = &current.goal;
    if let Some(expected) = expected
        && (expected.id != old.id || expected.revision != old.revision)
    {
        return Err(GoalError::StaleRevision {
            id: expected.id.to_string(),
            revision: expected.revision,
            current_id: old.id.to_string(),
            current_revision: old.revision,
        });
    }
    let mut snapshot = GoalSnapshotChange {
        kind: Default::default(),
        version: GOAL_CHANGE_VERSION,
        goal: old.clone(),
        rounds_started: current.rounds_started,
        created_at: TimestampMs(current.created_at),
        updated_at: TimestampMs(now.max(current.updated_at)),
    };
    let goal = &mut snapshot.goal;
    goal.revision += 1;
    match action {
        GoalAction::Edit(request) => {
            if request.objective.is_none() && request.max_goal_rounds.is_none() {
                return Err(GoalError::InvalidEdit);
            }
            if let Some(objective) = request.objective {
                goal.objective = normalize_objective(objective)?;
            }
            if let Some(cap) = request.max_goal_rounds {
                goal.max_goal_rounds = validate_cap(cap, current.rounds_started)?;
            }
            Ok(GoalChangeData::Edit(snapshot))
        }
        GoalAction::Pause => {
            require_phase(old, "pause", &[Active])?;
            goal.phase = Paused;
            Ok(GoalChangeData::Pause(snapshot))
        }
        GoalAction::Resume => {
            require_phase(old, "resume", &[Active, Paused, Blocked])?;
            if old.phase == Active && activation == GoalActivation::Armed {
                return Err(GoalError::AlreadyArmed(goal.id.to_string()));
            }
            if current.rounds_started >= goal.max_goal_rounds {
                return Err(GoalError::RoundsExhausted {
                    id: goal.id.to_string(),
                    max_rounds: goal.max_goal_rounds,
                });
            }
            goal.phase = Active;
            goal.blocked_reason = None;
            Ok(GoalChangeData::Resume(snapshot))
        }
        GoalAction::Complete => {
            require_phase(old, "complete", &[Active, Paused, Blocked])?;
            goal.phase = Complete;
            goal.blocked_reason = None;
            Ok(GoalChangeData::Complete(snapshot))
        }
        GoalAction::Block(mut reason) => {
            require_phase(old, "block", &[Active])?;
            reason.message = reason.message.trim().to_owned();
            if !is_lower_kebab_case(&reason.code) || reason.message.is_empty() {
                return Err(GoalError::InvalidBlockReason);
            }
            goal.phase = Blocked;
            goal.blocked_reason = Some(reason);
            Ok(GoalChangeData::Block(snapshot))
        }
        GoalAction::Clear => Ok(GoalChangeData::Clear(GoalClearChange {
            kind: Default::default(),
            version: GOAL_CHANGE_VERSION,
            cleared: GoalRef {
                id: goal.id.clone(),
                revision: goal.revision,
            },
            cleared_at: snapshot.updated_at,
        })),
        GoalAction::Create(_) => unreachable!("creation handled before loading the current goal"),
    }
}

fn require_phase(
    goal: &GoalSnapshot,
    operation: &'static str,
    allowed: &[GoalPhase],
) -> Result<(), GoalError> {
    if allowed.contains(&goal.phase) {
        return Ok(());
    }
    Err(GoalError::InvalidTransition {
        operation,
        id: goal.id.to_string(),
        phase: phase_str(goal.phase),
        expected: allowed
            .iter()
            .map(|phase| phase_str(*phase))
            .collect::<Vec<_>>()
            .join(" or "),
    })
}

fn normalize_objective(objective: String) -> Result<String, GoalError> {
    let objective = objective.trim();
    if objective.is_empty() {
        return Err(GoalError::InvalidObjective);
    }
    Ok(objective.to_owned())
}

pub(crate) fn validate_cap(cap: i64, rounds: i64) -> Result<i64, GoalError> {
    if !(1..=9_007_199_254_740_991).contains(&cap) || cap < rounds {
        return Err(GoalError::InvalidMaxRounds);
    }
    Ok(cap)
}
