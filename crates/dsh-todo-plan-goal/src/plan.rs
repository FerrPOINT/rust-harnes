//! The plan capability (`packages/plan/plan-mode`): plan mode as logged
//! per-agent collaboration state — the `plan/mode` event, its fold
//! projection, and the `exit_plan_mode` tool that presents the completed
//! plan for user review.
//!
//! Not ported (they belong to the command, system-prompt, and pre-step
//! layers, not to this crate): the `/plan` command handler, the
//! pending-selection queue committed at the next accepted pre-step, the
//! `plan:policy`/`plan:status` prompt sections, the progressive per-agent
//! tool disclosure (`AgentToolRegistry`), and the `PLAN_REVIEW_INTERRUPTED`
//! failure (no plugin-fiber reload exists here). The approved exit commits
//! `plan/mode { active: false }` immediately instead of at the next pre-step.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::command::NativeCommand;
use dsh_protocol::events::{CommandDoneKind, PlanModeData, SessionEvent, SessionEventKind};
use dsh_protocol::ids::CommandId;
use dsh_tools::{
    Registration, RegistryError, ScopeId, Tool, ToolFailure, ToolRegistry, ToolRunContext,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{PlanModeError, args_error};
use crate::session_log::SessionLog;

/// The model-facing exit tool's name (`EXIT_PLAN_MODE`).
pub const EXIT_PLAN_MODE_TOOL: &str = "exit_plan_mode";

/// The TS unit's persisted-state version.
pub const PLAN_STATE_VERSION: u32 = 5;

const EXIT_DESCRIPTION: &str = "Use only in plan mode. Present your plan for the user's review and, on approval, leave plan \
     mode. The user may approve (carry out the plan from your next step) or keep planning — \
     their feedback comes back in the tool result; revise and present again.";

const APPROVED_TEXT: &str =
    "Plan approved — plan mode exited; carry out the plan starting with your next step.";
const DISMISSED_TEXT: &str =
    "The user dismissed the plan review to reply in their own words; plan mode remains active.";

/// The latest `plan` command awaiting its paired settlement (TS
/// `PlanUnitState.running`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunningPlanCommand {
    /// Id of the running `/plan` command.
    pub command_id: CommandId,
    /// The selection the command targets.
    pub wanted: bool,
}

/// Host state folded from logged plan selections and the committed mode
/// (TS `PlanUnitState`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanUnitState {
    /// Logged plan mode.
    pub active: bool,
    /// The selection's target mode; `None` when no selection is outstanding.
    pub wanted: Option<bool>,
    /// The latest plan command awaiting its paired settlement.
    pub running: Option<RunningPlanCommand>,
    /// Whether a logged `plan/mode` has ever activated plan mode in this
    /// session.
    pub entered: bool,
}

/// The projection's wire value (TS `PlanProjection`): `active` is the logged
/// state in force; `pending` is true while a selection targets a state other
/// than `active`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanView {
    /// Logged plan mode.
    pub active: bool,
    /// A selection targeting the other state is outstanding.
    pub pending: bool,
}

/// The initial state before any event (TS `init`).
pub fn plan_init() -> PlanUnitState {
    PlanUnitState::default()
}

/// Fold one event into the plan state (TS `planProjectionDefinition.apply`,
/// `stateVersion` 5).
pub fn plan_apply(state: PlanUnitState, event: &SessionEvent) -> PlanUnitState {
    match &event.kind {
        SessionEventKind::CommandRun(data)
            if NativeCommand::from_invocation(data) == Some(NativeCommand::Plan) =>
        {
            let Some(args) = &data.args else {
                return state;
            };
            let wanted = args.trim() != "off";
            PlanUnitState {
                running: Some(RunningPlanCommand {
                    command_id: data.command_id.clone(),
                    wanted,
                }),
                ..state
            }
        }
        SessionEventKind::CommandDone(data) => match &state.running {
            Some(running) if running.command_id == data.command_id => {
                let wanted =
                    if data.kind == CommandDoneKind::Success && running.wanted != state.active {
                        Some(running.wanted)
                    } else {
                        None
                    };
                PlanUnitState {
                    wanted,
                    running: None,
                    ..state
                }
            }
            _ => state,
        },
        SessionEventKind::PlanMode(data) => PlanUnitState {
            active: data.active,
            wanted: None,
            entered: state.entered || data.active,
            ..state
        },
        _ => state,
    }
}

/// Fold the committed log into the plan state.
pub fn plan_fold(events: &[SessionEvent]) -> PlanUnitState {
    events.iter().fold(plan_init(), plan_apply)
}

/// The wire view of one folded state (TS `planProjectionDefinition.wire.view`).
pub fn plan_view(state: &PlanUnitState) -> PlanView {
    let wanted = state
        .running
        .as_ref()
        .map(|running| running.wanted)
        .or(state.wanted);
    PlanView {
        active: state.active,
        pending: wanted.is_some_and(|wanted| wanted != state.active),
    }
}

/// The review decision of the deployment's user-interaction channel (TS
/// `userQuestions.ask` reduced to its three outcomes for `plan-review`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanReview {
    /// The user approved; leave plan mode.
    Approved,
    /// The user chose to keep planning; `feedback` carries their custom words
    /// (empty when they gave none).
    KeepPlanning {
        /// The user's own feedback, empty when absent.
        feedback: String,
    },
    /// The user dismissed the review to reply in their own words; the turn
    /// ends here (TS `ASK_CANCELLED` → `concludeTurn` + `{ approved: false }`).
    Dismissed,
}

/// The deployment-owned review channel of `exit_plan_mode` (TS
/// `ctx.userQuestions`).
#[async_trait]
pub trait PlanReviewer: Send + Sync {
    /// Present the complete markdown plan for review.
    async fn review(&self, plan: &str) -> PlanReview;
}

/// The `exit_plan_mode` tool bound to one session log.
pub struct ExitPlanModeTool {
    log: Arc<dyn SessionLog>,
    reviewer: Option<Arc<dyn PlanReviewer>>,
    parameters: Map<String, Value>,
}

impl ExitPlanModeTool {
    /// The exit tool over `log`; without a `reviewer` the review step fails
    /// as an unavailable context, as the TS tool does without a
    /// user-questions channel.
    pub fn new(log: Arc<dyn SessionLog>, reviewer: Option<Arc<dyn PlanReviewer>>) -> Self {
        let parameters = match json!({
            "type": "object",
            "properties": {
                "plan": {
                    "type": "string",
                    "description": "The complete plan, as markdown, starting with a # heading that names it.",
                },
            },
            "required": ["plan"],
        }) {
            Value::Object(map) => map,
            // The schema literal above is an object by construction.
            _ => Map::new(),
        };
        Self {
            log,
            reviewer,
            parameters,
        }
    }

    /// Register `exit_plan_mode` in `scope` (`None` = the global layer).
    pub fn register(
        self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
    ) -> Result<Registration, RegistryError> {
        registry.register(scope, Arc::new(self))
    }
}

/// The TS heading check `/^#\s+\S/` against the trimmed plan.
fn starts_with_heading(plan: &str) -> bool {
    let trimmed = plan.trim();
    let Some(rest) = trimmed.strip_prefix('#') else {
        return false;
    };
    rest.chars().next().is_some_and(char::is_whitespace)
        && rest
            .trim_start()
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace())
}

#[async_trait]
impl Tool for ExitPlanModeTool {
    fn name(&self) -> &str {
        EXIT_PLAN_MODE_TOOL
    }

    fn description(&self) -> &str {
        EXIT_DESCRIPTION
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        if ctx.execution().agent().is_none() {
            return Err(ToolFailure::context_unavailable(format!(
                "{EXIT_PLAN_MODE_TOOL} requires a calling agent"
            )));
        }
        let Value::Object(object) = args else {
            return Err(args_error(vec![
                "\"arguments\" must be an object".to_string(),
            ]));
        };
        let plan = match object.get("plan") {
            None => {
                return Err(args_error(vec![
                    "missing required property \"plan\"".to_string(),
                ]));
            }
            Some(value) => match value.as_str() {
                Some(plan) => plan.to_string(),
                None => {
                    return Err(args_error(vec!["\"plan\" must be a string".to_string()]));
                }
            },
        };
        // Admission outlives plan mode and follows the selected state, so
        // check the committed state.
        let state = plan_fold(&self.log.events().await?);
        if !state.active {
            return Err(PlanModeError::NotActive.into());
        }
        if !starts_with_heading(&plan) {
            return Err(args_error(vec![format!(
                "{EXIT_PLAN_MODE_TOOL} requires a non-empty markdown plan starting with a # heading"
            )]));
        }
        let Some(reviewer) = &self.reviewer else {
            return Err(ToolFailure::context_unavailable(
                "no user-questions channel is available to review the plan; ask the user to \
                 switch the session mode instead",
            ));
        };
        match reviewer.review(&plan).await {
            // A dismissed review is not a failed one: the user took the turn
            // back to say something the two options do not cover, so the turn
            // ends here instead of spending a model request on waiting.
            PlanReview::Dismissed => {
                ctx.conclude_turn();
                Ok(json!({ "approved": false }))
            }
            PlanReview::KeepPlanning { feedback } => {
                Err(PlanModeError::revision_requested(&feedback).into())
            }
            PlanReview::Approved => {
                self.log
                    .append(SessionEventKind::PlanMode(PlanModeData { active: false }))
                    .await?;
                Ok(json!({ "approved": true }))
            }
        }
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<dsh_protocol::message::ContentBlock> {
        let approved = value
            .get("approved")
            .and_then(Value::as_bool)
            .unwrap_or_default();
        vec![dsh_protocol::message::ContentBlock::Text {
            text: if approved {
                APPROVED_TEXT
            } else {
                DISMISSED_TEXT
            }
            .to_string(),
        }]
    }
}
