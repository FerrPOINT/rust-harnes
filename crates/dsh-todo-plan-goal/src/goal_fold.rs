//! Pure replay fold of durable goal changes (`packages/goal/goal/fold.ts`).
//!
//! The strict decoder's structural checks are subsumed by the typed contract
//! (`dsh_protocol::events::GoalChangeData` deserializes only contract-shaped
//! payloads); this fold keeps the value and transition rules the type system
//! cannot express: normalized objectives and block reasons, exact revision
//! arithmetic, preserved counters and timestamps, and the round admission of
//! goal-sourced `user/message` events.

use std::collections::HashSet;

use dsh_protocol::events::{
    GoalBlockedReason, GoalChangeData, GoalPhase, GoalRef, GoalSnapshot, SessionEvent,
    SessionEventKind,
};
use dsh_protocol::ids::GoalId;
use dsh_protocol::message::MessageSource;

use crate::error::GoalError;

/// The durable goal change record version (`GOAL_CHANGE_VERSION`).
pub const GOAL_CHANGE_VERSION: u64 = 1;

/// The current durable goal with its replay counters (TS `GoalProjection`).
#[derive(Debug, Clone, PartialEq)]
pub struct GoalProjection {
    /// Current durable goal snapshot (the CAS ref for mutations rides on it).
    pub goal: GoalSnapshot,
    /// Highest admitted round number for this goal.
    pub rounds_started: i64,
    /// Epoch milliseconds of the create mutation.
    pub created_at: i64,
    /// Epoch milliseconds of the latest mutation.
    pub updated_at: i64,
}

/// The change record version (`1` for every writer of this contract).
fn change_version(change: &GoalChangeData) -> u64 {
    match change {
        GoalChangeData::Create(c)
        | GoalChangeData::Edit(c)
        | GoalChangeData::Pause(c)
        | GoalChangeData::Resume(c)
        | GoalChangeData::Complete(c)
        | GoalChangeData::Block(c) => c.version,
        GoalChangeData::Clear(c) => c.version,
    }
}

/// Wrap a fold refusal with the session position, as the TS projection
/// registry renders it (`goal replay failed at session event {seq}: ...`).
pub fn replay_failure(seq: u64, reason: impl Into<String>) -> GoalError {
    GoalError::StateCorrupt(format!(
        "goal replay failed at session event {seq}: {}",
        reason.into()
    ))
}

/// The TS lower-kebab-case rule `/^[a-z][a-z0-9]*(?:-[a-z0-9]+)*$/`.
pub(crate) fn is_lower_kebab_case(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    let mut segment_has_alnum = true;
    for c in chars {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            segment_has_alnum = true;
        } else if c == '-' {
            if !segment_has_alnum {
                return false;
            }
            segment_has_alnum = false;
        } else {
            return false;
        }
    }
    segment_has_alnum
}

/// Validate one snapshot's value rules (TS `decodeSnapshot`).
fn check_snapshot(goal: &GoalSnapshot) -> Result<(), String> {
    if goal.id.as_str().is_empty() {
        return Err("goal change goal.id must be a non-empty string".to_string());
    }
    if goal.revision < 1 {
        return Err("goal change goal.revision must be a positive safe integer".to_string());
    }
    if goal.objective.trim().is_empty() || goal.objective != goal.objective.trim() {
        return Err("goal change goal.objective must be non-empty and normalized".to_string());
    }
    if goal.max_goal_rounds < 1 {
        return Err("goal change goal.maxGoalRounds must be a positive safe integer".to_string());
    }
    match (&goal.phase, &goal.blocked_reason) {
        (GoalPhase::Blocked, Some(reason)) => check_block_reason(reason)?,
        (GoalPhase::Blocked, None) => {
            return Err(
                "goal change goal for phase blocked must have exactly blockedReason,id,maxGoalRounds,objective,phase,revision fields"
                    .to_string(),
            );
        }
        (_, Some(_)) => {
            return Err(format!(
                "goal change goal for phase {} must have exactly id,maxGoalRounds,objective,phase,revision fields",
                crate::error::phase_str(goal.phase)
            ));
        }
        (_, None) => {}
    }
    Ok(())
}

/// Validate one blocker explanation (TS `decodeBlockReason`).
fn check_block_reason(reason: &GoalBlockedReason) -> Result<(), String> {
    if !is_lower_kebab_case(&reason.code) {
        return Err("goal change goal.blockedReason.code must be lower-kebab-case".to_string());
    }
    if reason.message.trim().is_empty() || reason.message != reason.message.trim() {
        return Err(
            "goal change goal.blockedReason.message must be non-empty and normalized".to_string(),
        );
    }
    Ok(())
}

/// Require two snapshots to retain fields that only `edit` may replace.
fn require_same_definition(
    current: &GoalSnapshot,
    next: &GoalSnapshot,
    operation: &str,
) -> Result<(), String> {
    if next.objective != current.objective || next.max_goal_rounds != current.max_goal_rounds {
        return Err(format!(
            "goal {operation} cannot change objective or maxGoalRounds"
        ));
    }
    Ok(())
}

/// Require one exact next revision of the current goal.
fn require_next_revision(
    current: &GoalSnapshot,
    next: &GoalRef,
    operation: &str,
) -> Result<(), String> {
    if next.id != current.id || next.revision != current.revision + 1 {
        return Err(format!(
            "goal {operation} must advance the current goal by one revision"
        ));
    }
    Ok(())
}

/// The revision identity carried by a snapshot or tombstone (TS
/// `goalChangeRef`).
pub fn goal_change_ref(change: &GoalChangeData) -> GoalRef {
    match change {
        GoalChangeData::Clear(clear) => clear.cleared.clone(),
        GoalChangeData::Create(change)
        | GoalChangeData::Edit(change)
        | GoalChangeData::Pause(change)
        | GoalChangeData::Resume(change)
        | GoalChangeData::Complete(change)
        | GoalChangeData::Block(change) => GoalRef {
            id: change.goal.id.clone(),
            revision: change.goal.revision,
        },
    }
}

/// The shared fields of one snapshot change (operation name, snapshot, and
/// carried counters/timestamps).
fn snapshot_change(
    change: &GoalChangeData,
) -> Option<(&'static str, &GoalSnapshot, i64, i64, i64)> {
    match change {
        GoalChangeData::Create(c) => Some((
            "create",
            &c.goal,
            c.rounds_started,
            c.created_at.0,
            c.updated_at.0,
        )),
        GoalChangeData::Edit(c) => Some((
            "edit",
            &c.goal,
            c.rounds_started,
            c.created_at.0,
            c.updated_at.0,
        )),
        GoalChangeData::Pause(c) => Some((
            "pause",
            &c.goal,
            c.rounds_started,
            c.created_at.0,
            c.updated_at.0,
        )),
        GoalChangeData::Resume(c) => Some((
            "resume",
            &c.goal,
            c.rounds_started,
            c.created_at.0,
            c.updated_at.0,
        )),
        GoalChangeData::Complete(c) => Some((
            "complete",
            &c.goal,
            c.rounds_started,
            c.created_at.0,
            c.updated_at.0,
        )),
        GoalChangeData::Block(c) => Some((
            "block",
            &c.goal,
            c.rounds_started,
            c.created_at.0,
            c.updated_at.0,
        )),
        GoalChangeData::Clear(_) => None,
    }
}

/// Validate one non-create snapshot operation against the preceding
/// projection (TS `validateSnapshotTransition`).
fn validate_snapshot_transition(
    state: &GoalFold,
    operation: &'static str,
    next: &GoalSnapshot,
    rounds_started: i64,
    created_at: i64,
    updated_at: i64,
    current: &GoalSnapshot,
) -> Result<(), String> {
    require_next_revision(current, &snapshot_ref(next), operation)?;
    let Some(state_updated_at) = state.updated_at else {
        return Err("current goal fold lacks updatedAt".to_string());
    };
    if Some(created_at) != state.created_at
        || updated_at < state_updated_at
        || rounds_started != state.rounds_started
    {
        return Err(format!(
            "goal {operation} does not preserve the current counters and timestamps"
        ));
    }
    match operation {
        "edit" => {
            if next.phase != current.phase || next.blocked_reason != current.blocked_reason {
                return Err("goal edit cannot change phase or blocked reason".to_string());
            }
        }
        "pause" => {
            require_same_definition(current, next, operation)?;
            if current.phase != GoalPhase::Active || next.phase != GoalPhase::Paused {
                return Err("goal pause has an invalid phase transition".to_string());
            }
        }
        "resume" => {
            require_same_definition(current, next, operation)?;
            let resumable = matches!(
                current.phase,
                GoalPhase::Active | GoalPhase::Paused | GoalPhase::Blocked
            );
            if !resumable
                || next.phase != GoalPhase::Active
                || state.rounds_started >= next.max_goal_rounds
            {
                return Err(
                    "goal resume has an invalid phase transition or exhausted round budget"
                        .to_string(),
                );
            }
        }
        "complete" => {
            require_same_definition(current, next, operation)?;
            if current.phase == GoalPhase::Complete || next.phase != GoalPhase::Complete {
                return Err("goal complete has an invalid phase transition".to_string());
            }
        }
        "block" => {
            require_same_definition(current, next, operation)?;
            if current.phase != GoalPhase::Active || next.phase != GoalPhase::Blocked {
                return Err("goal block has an invalid phase transition".to_string());
            }
        }
        _ => return Err(format!("unknown goal snapshot operation {operation}")),
    }
    Ok(())
}

/// A snapshot's own ref, for the transition check (TS `goalChangeRef`).
fn snapshot_ref(goal: &GoalSnapshot) -> GoalRef {
    GoalRef {
        id: goal.id.clone(),
        revision: goal.revision,
    }
}

/// Goal identity carried by one goal-sourced `user/message` (TS
/// `GoalMessageSource`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalMessageRef {
    /// Stable goal identity.
    pub goal_id: GoalId,
    /// Goal revision the message belongs to.
    pub revision: i64,
    /// Positive admitted continuation round.
    pub round: i64,
}

/// Narrow a message source payload to a valid goal source (TS `goalSource`):
/// `None` for non-goal sources; invalid goal-shaped sources fail loudly.
pub fn goal_message_source(source: &MessageSource) -> Result<Option<GoalMessageRef>, String> {
    let MessageSource::Unknown(value) = source else {
        return Ok(None);
    };
    if value.get("kind").and_then(|kind| kind.as_str()) != Some("goal") {
        return Ok(None);
    }
    let goal_id = value.get("goalId").and_then(|id| id.as_str());
    let revision = value.get("revision").and_then(|v| v.as_i64());
    let round = value.get("round").and_then(|v| v.as_i64());
    match (goal_id, revision, round) {
        (Some(id), Some(revision), Some(round))
            if !id.is_empty() && revision >= 1 && round >= 1 =>
        {
            Ok(Some(GoalMessageRef {
                goal_id: GoalId::new(id),
                revision,
                round,
            }))
        }
        _ => Err("goal message source is invalid".to_string()),
    }
}

/// Mutable replay accumulator (TS `GoalFoldState`).
#[derive(Debug, Default)]
pub struct GoalFold {
    goal: Option<GoalSnapshot>,
    rounds_started: i64,
    created_at: Option<i64>,
    updated_at: Option<i64>,
    last_ref: Option<GoalRef>,
    seen_goal_ids: HashSet<String>,
}

impl GoalFold {
    /// An empty replay accumulator (TS `emptyGoalFoldState`).
    pub fn new() -> Self {
        Self::default()
    }

    /// The current durable projection, or `None` before the first create and
    /// after a clear tombstone.
    pub fn current(&self) -> Option<GoalProjection> {
        Some(GoalProjection {
            goal: self.goal.clone()?,
            rounds_started: self.rounds_started,
            created_at: self.created_at?,
            updated_at: self.updated_at?,
        })
    }

    /// The latest mutation ref, including a clear tombstone (TS
    /// `FoldedGoal.lastRef`).
    pub fn last_ref(&self) -> Option<&GoalRef> {
        self.last_ref.as_ref()
    }

    /// Validate and apply one decoded change (TS `applyGoalChange`). Errors
    /// carry the raw TS fold message; callers wrap with [`replay_failure`].
    pub fn apply_change(&mut self, change: &GoalChangeData) -> Result<(), String> {
        if change_version(change) != GOAL_CHANGE_VERSION {
            return Err(format!(
                "unsupported goal change version {}",
                change_version(change)
            ));
        }
        let ref_ = goal_change_ref(change);
        if let GoalChangeData::Clear(clear) = change {
            let Some(current) = &self.goal else {
                return Err("goal clear requires a current goal".to_string());
            };
            require_next_revision(current, &clear.cleared, "clear")?;
            let Some(updated_at) = self.updated_at else {
                return Err("current goal fold lacks updatedAt".to_string());
            };
            if clear.cleared_at.0 < updated_at {
                return Err(
                    "goal clear timestamp cannot precede the current goal update".to_string(),
                );
            }
            self.goal = None;
            self.rounds_started = 0;
            self.created_at = None;
            self.updated_at = None;
            self.last_ref = Some(ref_);
            return Ok(());
        }
        let Some((operation, goal, rounds_started, created_at, updated_at)) =
            snapshot_change(change)
        else {
            return Err("goal change operation is invalid".to_string());
        };
        check_snapshot(goal)?;
        if updated_at < created_at {
            return Err("goal change updatedAt cannot precede createdAt".to_string());
        }
        if operation == "create" {
            let current_allows = self
                .goal
                .as_ref()
                .is_none_or(|current| current.phase == GoalPhase::Complete);
            if goal.revision != 1
                || goal.phase != GoalPhase::Active
                || rounds_started != 0
                || !current_allows
                || self.seen_goal_ids.contains(goal.id.as_str())
            {
                return Err(
                    "goal create requires a fresh active revision-one goal with zero rounds"
                        .to_string(),
                );
            }
            self.seen_goal_ids.insert(goal.id.as_str().to_string());
        } else {
            let Some(current) = self.goal.clone() else {
                return Err(format!("goal {operation} requires a current goal"));
            };
            validate_snapshot_transition(
                self,
                operation,
                goal,
                rounds_started,
                created_at,
                updated_at,
                &current,
            )?;
        }
        self.goal = Some(goal.clone());
        self.rounds_started = rounds_started;
        self.created_at = Some(created_at);
        self.updated_at = Some(updated_at);
        self.last_ref = Some(ref_);
        Ok(())
    }

    /// Apply one session event to the strict durable goal fold (TS
    /// `applyGoalEvent`). The error message is the raw TS fold text.
    pub fn apply(&mut self, event: &SessionEvent) -> Result<(), String> {
        match &event.kind {
            SessionEventKind::GoalChange(change) => self.apply_change(change),
            SessionEventKind::UserMessage(message) => {
                let Some(source) = goal_message_source(&message.source)? else {
                    return Ok(());
                };
                let admitted = match &self.goal {
                    Some(current) => {
                        current.phase == GoalPhase::Active
                            && source.goal_id == current.id
                            && source.revision == current.revision
                            && source.round == self.rounds_started + 1
                            && source.round <= current.max_goal_rounds
                    }
                    None => false,
                };
                if !admitted {
                    return Err(format!(
                        "goal round at session event {} is not the next admitted round of the active goal",
                        event.seq.0
                    ));
                }
                self.rounds_started = source.round;
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Fold current goal state from a contiguous session event log (TS
/// `foldGoal`), with failures wrapped by [`replay_failure`].
pub fn fold_goal(events: &[SessionEvent]) -> Result<Option<GoalProjection>, GoalError> {
    let mut fold = GoalFold::new();
    for event in events {
        fold.apply(event)
            .map_err(|message| replay_failure(event.seq.0, message))?;
    }
    Ok(fold.current())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kebab_case_rule() {
        assert!(is_lower_kebab_case("model-reported"));
        assert!(is_lower_kebab_case("a"));
        assert!(is_lower_kebab_case("a-b2-c"));
        assert!(!is_lower_kebab_case("Model"));
        assert!(!is_lower_kebab_case("-lead"));
        assert!(!is_lower_kebab_case("trail-"));
        assert!(!is_lower_kebab_case("double--dash"));
        assert!(!is_lower_kebab_case(""));
        assert!(!is_lower_kebab_case("with_underscore"));
    }
}
