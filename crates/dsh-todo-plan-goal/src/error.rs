//! Typed failures of the todo/plan/goal capabilities.
//!
//! [`GoalError`] carries the `GOAL_*` codes of `@deepseek-ai/dsh-goal`
//! (`packages/goal/goal`), [`PlanModeError`] the `PLAN_*` codes of
//! `@deepseek-ai/dsh-plan-mode` (`packages/plan/plan-mode`). Tool-argument
//! violations become the `ToolArgsError`/`INVALID_ARGS` identity of
//! `packages/core/tools`; tool-level authority failures the `HarnessError`
//! identity of `@deepseek-ai/dsh-tool-goal`. Durable `tool/result` events
//! persist exactly these `name`/`code` pairs, and golden fixtures compare
//! them verbatim.

use dsh_protocol::events::{GoalPhase, ToolError as ToolErrorInfo};
use dsh_tools::ToolFailure;

use crate::session_log::SessionLogError;

/// Error name recorded for invalid model arguments (`ToolArgsError`).
pub const ARGS_ERROR_NAME: &str = "ToolArgsError";
/// Code of `ToolArgsError` (`INVALID_ARGS`).
pub const INVALID_ARGS: &str = "INVALID_ARGS";
/// Error name recorded for goal-domain failures (`GoalError`).
pub const GOAL_ERROR_NAME: &str = "GoalError";
/// Error name recorded for plan-mode failures (`PlanModeError`).
pub const PLAN_MODE_ERROR_NAME: &str = "PlanModeError";
/// Error name recorded for tool-level goal authority failures
/// (`HarnessError` thrown directly by `@deepseek-ai/dsh-tool-goal`).
pub const HARNESS_ERROR_NAME: &str = "HarnessError";

/// `ToolArgsError`: violations of the parameter schema and of the value
/// constraints the schema cannot express, as one `invalid arguments: ...`
/// failure (TS `packages/core/tools/src/schema.ts`).
pub fn args_error(violations: Vec<String>) -> ToolFailure {
    ToolFailure::with_info(
        format!("invalid arguments: {}", violations.join("; ")),
        ToolErrorInfo {
            name: ARGS_ERROR_NAME.to_string(),
            code: INVALID_ARGS.to_string(),
            reason: None,
        },
    )
}

/// `HarnessError` failure identity of the goal tools' authority checks
/// (`packages/goal/tool-goal`).
pub fn harness_failure(message: impl Into<String>, code: &str) -> ToolFailure {
    ToolFailure::with_info(
        message,
        ToolErrorInfo {
            name: HARNESS_ERROR_NAME.to_string(),
            code: code.to_string(),
            reason: None,
        },
    )
}

/// The wire spelling of a goal phase (TS string literal).
pub(crate) fn phase_str(phase: GoalPhase) -> &'static str {
    match phase {
        GoalPhase::Active => "active",
        GoalPhase::Paused => "paused",
        GoalPhase::Blocked => "blocked",
        GoalPhase::Complete => "complete",
    }
}

/// Goal-domain failure with its stable `GOAL_*` code (TS `GoalError`).
#[derive(Debug, thiserror::Error)]
pub enum GoalError {
    /// No current goal (TS `GOAL_NOT_FOUND`).
    #[error("no current goal")]
    NotFound,
    /// A non-complete goal is already current (TS `GOAL_ALREADY_EXISTS`).
    #[error("goal \"{id}\" already exists with phase \"{phase}\"")]
    AlreadyExists {
        /// Id of the current goal.
        id: String,
        /// Phase of the current goal.
        phase: &'static str,
    },
    /// The compare-and-set ref does not name the current revision (TS
    /// `GOAL_STALE_REVISION`).
    #[error(
        "stale goal ref \"{id}\" revision {revision}; current is \"{current_id}\" revision {current_revision}"
    )]
    StaleRevision {
        /// Ref id supplied by the caller.
        id: String,
        /// Ref revision supplied by the caller.
        revision: i64,
        /// Id of the current goal.
        current_id: String,
        /// Revision of the current goal.
        current_revision: i64,
    },
    /// Objective missing or blank after normalization (TS
    /// `GOAL_INVALID_OBJECTIVE`).
    #[error("goal objective must be a non-empty string")]
    InvalidObjective,
    /// Round cap not a positive safe integer (TS `GOAL_INVALID_MAX_ROUNDS`).
    #[error("maxGoalRounds must be a positive safe integer")]
    InvalidMaxRounds,
    /// Block reason without a lower-kebab-case code and a non-empty message
    /// (TS `GOAL_INVALID_BLOCK_REASON`).
    #[error("goal block reason requires a lower-kebab-case code and a non-empty message")]
    InvalidBlockReason,
    /// Edit without a single replacement field (TS `GOAL_INVALID_EDIT`).
    #[error("goal edit requires objective and/or maxGoalRounds")]
    InvalidEdit,
    /// Phase transition the operation does not admit (TS
    /// `GOAL_INVALID_TRANSITION`).
    #[error("cannot {operation} goal \"{id}\" from phase \"{phase}\"; expected {expected}")]
    InvalidTransition {
        /// Attempted operation.
        operation: &'static str,
        /// Id of the current goal.
        id: String,
        /// Phase of the current goal.
        phase: &'static str,
        /// Admitted phases, joined with ` or ` (TS `allowed.join(' or ')`).
        expected: String,
    },
    /// Resume of an already active and armed goal (TS
    /// `GOAL_INVALID_TRANSITION`).
    #[error("goal \"{0}\" is already active and armed")]
    AlreadyArmed(String),
    /// Resume without remaining round budget (TS `GOAL_INVALID_TRANSITION`).
    #[error(
        "goal \"{id}\" exhausted {max_rounds} goal rounds; increase maxGoalRounds before resuming"
    )]
    RoundsExhausted {
        /// Id of the current goal.
        id: String,
        /// Configured round cap.
        max_rounds: i64,
    },
    /// The persisted log contradicts the goal replay contract (TS
    /// `GOAL_STATE_CORRUPT`).
    #[error("{0}")]
    StateCorrupt(String),
    /// The owning session log rejected the read or the durable append.
    #[error("{0}")]
    Log(#[from] SessionLogError),
    /// Invalid deployment configuration (TS throws `TypeError` at load).
    #[error("{0}")]
    Config(String),
}

impl GoalError {
    /// The stable machine-routable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "GOAL_NOT_FOUND",
            Self::AlreadyExists { .. } => "GOAL_ALREADY_EXISTS",
            Self::StaleRevision { .. } => "GOAL_STALE_REVISION",
            Self::InvalidObjective => "GOAL_INVALID_OBJECTIVE",
            Self::InvalidMaxRounds => "GOAL_INVALID_MAX_ROUNDS",
            Self::InvalidBlockReason => "GOAL_INVALID_BLOCK_REASON",
            Self::InvalidEdit => "GOAL_INVALID_EDIT",
            Self::InvalidTransition { .. }
            | Self::AlreadyArmed(_)
            | Self::RoundsExhausted { .. } => "GOAL_INVALID_TRANSITION",
            Self::StateCorrupt(_) => "GOAL_STATE_CORRUPT",
            Self::Log(_) => "GOAL_SESSION_LOG",
            Self::Config(_) => "GOAL_INVALID_CONFIG",
        }
    }
}

impl From<GoalError> for ToolFailure {
    fn from(error: GoalError) -> Self {
        let info = ToolErrorInfo {
            name: GOAL_ERROR_NAME.to_string(),
            code: error.code().to_string(),
            reason: None,
        };
        ToolFailure::with_info(error.to_string(), info)
    }
}

impl From<SessionLogError> for ToolFailure {
    /// A failed durable write is a host failure without a classified
    /// identity, exactly as a throwing TS `Session.append` propagates.
    fn from(error: SessionLogError) -> Self {
        ToolFailure::new(error.to_string())
    }
}

/// Plan-mode failure with its stable `PLAN_*` code (TS `PlanModeError`).
#[derive(Debug, thiserror::Error)]
pub enum PlanModeError {
    /// The caller's committed state is not plan mode (TS `PLAN_NOT_ACTIVE`).
    #[error("exit_plan_mode is only available in plan mode")]
    NotActive,
    /// The user chose to keep planning; the message carries their feedback
    /// when they supplied any (TS `PLAN_REVISION_REQUESTED`).
    #[error("{0}")]
    RevisionRequested(String),
}

impl PlanModeError {
    /// `PLAN_REVISION_REQUESTED` with the TS message shape: bare instruction
    /// without feedback, feedback quoted when the user supplied it.
    pub fn revision_requested(feedback: &str) -> Self {
        let message = if feedback.is_empty() {
            "The user chose to keep planning; revise the plan and present it again.".to_string()
        } else {
            format!("The user chose to keep planning; their feedback: {feedback}")
        };
        Self::RevisionRequested(message)
    }

    /// The stable machine-routable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotActive => "PLAN_NOT_ACTIVE",
            Self::RevisionRequested(_) => "PLAN_REVISION_REQUESTED",
        }
    }
}

impl From<PlanModeError> for ToolFailure {
    fn from(error: PlanModeError) -> Self {
        let info = ToolErrorInfo {
            name: PLAN_MODE_ERROR_NAME.to_string(),
            code: error.code().to_string(),
            reason: None,
        };
        ToolFailure::with_info(error.to_string(), info)
    }
}
