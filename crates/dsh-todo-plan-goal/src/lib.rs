//! dsh-todo-plan-goal — the todo, plan-mode, and goal capabilities of the
//! Rust harness core.
//!
//! Rust port of three TypeScript capabilities of the DeepSeek Harness:
//!
//! - **todo** (`packages/todo/tool-todo`): the model-facing `todo_write`
//!   whole-list replacement, the `todo/write` session event, and its fold
//!   projection.
//! - **plan** (`packages/plan/plan-mode`): plan mode as logged per-agent
//!   state — the `plan/mode` event, its projection over `/plan` command
//!   envelopes, and the `exit_plan_mode` tool presenting the plan for user
//!   review.
//! - **goal** (`packages/goal/goal` + `packages/goal/tool-goal`): the
//!   event-sourced `goal/change` domain with compare-and-set mutations and
//!   process-local continuation activation, plus the model-facing
//!   `get_goal`/`create_goal`/`update_goal` tools with their open-turn
//!   authority rules.
//!
//! All three commit through one session-log boundary ([`SessionLog`]); the
//! integration layer binds it to the live session (`dsh-loop`'s
//! `LoopSession`), and tests use an in-memory log. The single entry point
//! [`TodoPlanGoalTools`] builds the three capabilities over one log and
//! registers their five tools, mirroring the `FsTools`/`ShellTools`
//! composition of the other tool crates.
//!
//! Deliberately not ported (see the crate README): the Cordis plugin
//! mechanics and the Typert remote facade, the `/plan` and `/goal` command
//! handlers with their pending-selection queues, the plan/todo/goal
//! system-prompt sections, the progressive `AgentToolRegistry` tool
//! disclosure, the todo stale-list reminder, the goal-round driver, the
//! live `goal/changed` emissions, and the live-agent/driver identity checks
//! that belong to the agent-loop integration.

mod error;
mod goal;
mod goal_change;
mod goal_fold;
mod goal_tools;
mod plan;
mod session_log;
mod todo;

pub use error::{
    ARGS_ERROR_NAME, GOAL_ERROR_NAME, GoalError, HARNESS_ERROR_NAME, INVALID_ARGS,
    PLAN_MODE_ERROR_NAME, PlanModeError,
};
pub use goal::{
    Clock, CreateGoalRequest, DEFAULT_MAX_GOAL_ROUNDS, EditGoalRequest, GoalActivation,
    GoalService, GoalServiceConfig, GoalView, system_clock,
};
pub use goal_change::{GoalAction, prepare_goal_change};
pub use goal_fold::{
    GOAL_CHANGE_VERSION, GoalFold, GoalMessageRef, GoalProjection, fold_goal, goal_change_ref,
    goal_message_source, replay_failure,
};
pub use goal_tools::{
    CREATE_GOAL_TOOL, DEFAULT_BLOCKED_AFTER_CONSECUTIVE_ROUNDS, GET_GOAL_TOOL, GoalRoundIdentity,
    GoalToolSession, GoalTools, GoalToolsConfig, OpenTurnAuthority, UPDATE_GOAL_TOOL,
    apply_goal_tool_turn, authorize_goal_tool, bound_context_summary, open_turn_authority,
    render_wrapup_context, require_goal_turn,
};
pub use plan::{
    EXIT_PLAN_MODE_TOOL, ExitPlanModeTool, PLAN_STATE_VERSION, PlanReview, PlanReviewer,
    PlanUnitState, PlanView, RunningPlanCommand, plan_apply, plan_fold, plan_init, plan_view,
};
pub use session_log::{SessionLog, SessionLogError};
pub use todo::{TODO_WRITE_TOOL, TODOS_STATE_VERSION, TodoConfig, TodoWriteTool, todos_apply};

use std::sync::Arc;

use dsh_tools::{Registration, RegistryError, ScopeId, ToolRegistry};

/// Deployment configuration of the three capabilities (TS plugin `Config`
/// fields, validated at construction as the TS schemas validate at load).
#[derive(Debug, Clone, Copy)]
pub struct ToolsConfig {
    /// Todo policy (parallel in-progress admission).
    pub todo: TodoConfig,
    /// Goal domain defaults (the create-time round cap).
    pub goal_service: GoalServiceConfig,
    /// Goal tool policy (the blocked self-report threshold).
    pub goal_tools: GoalToolsConfig,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            todo: TodoConfig {
                allow_parallel_in_progress: false,
            },
            goal_service: GoalServiceConfig::default(),
            goal_tools: GoalToolsConfig::default(),
        }
    }
}

/// The todo, plan-mode, and goal capabilities over one session log.
///
/// Build once per session and register into a [`ToolRegistry`]; the returned
/// [`Registration`] handles remove exactly these registrations when dropped.
/// The goal domain is additionally reachable as a host API through
/// [`TodoPlanGoalTools::goals`] (the TS service consumed by commands and
/// drivers).
pub struct TodoPlanGoalTools {
    log: Arc<dyn SessionLog>,
    todo: TodoConfig,
    reviewer: Option<Arc<dyn PlanReviewer>>,
    goal_service: Arc<GoalService>,
    goals: GoalTools,
}

impl TodoPlanGoalTools {
    /// The capabilities over `log`, with the deployment's clock, plan-review
    /// channel, and configuration. Without a `reviewer`, `exit_plan_mode`
    /// still validates but its review step fails as an unavailable context,
    /// as the TS tool does without a user-questions channel.
    pub fn new(
        log: Arc<dyn SessionLog>,
        clock: Clock,
        reviewer: Option<Arc<dyn PlanReviewer>>,
        config: ToolsConfig,
    ) -> Result<Self, GoalError> {
        let service = Arc::new(GoalService::new(
            Arc::clone(&log),
            clock,
            config.goal_service,
        )?);
        let goals = GoalTools::new(service.clone(), config.goal_tools)?;
        Ok(Self {
            log,
            todo: config.todo,
            reviewer,
            goal_service: service,
            goals,
        })
    }

    /// The backing goal domain service (host API for commands and drivers).
    pub fn goals(&self) -> &Arc<GoalService> {
        &self.goal_service
    }

    /// Register `todo_write`, `exit_plan_mode`, `get_goal`, `create_goal`,
    /// and `update_goal` in `scope` (`None` = the global layer), in this
    /// order.
    pub fn register(
        &self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
    ) -> Result<Vec<Registration>, RegistryError> {
        let mut registrations = vec![
            TodoWriteTool::new(Arc::clone(&self.log), self.todo).register(registry, scope)?,
            ExitPlanModeTool::new(Arc::clone(&self.log), self.reviewer.clone())
                .register(registry, scope)?,
        ];
        registrations.extend(self.goals.register(registry, scope)?);
        Ok(registrations)
    }
}
