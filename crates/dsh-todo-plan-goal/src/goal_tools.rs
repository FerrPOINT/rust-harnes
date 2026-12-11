//! The model-facing `get_goal`, `create_goal`, and `update_goal` tools over
//! the persisted same-session goal domain (`packages/goal/tool-goal`), plus
//! the open-turn authority projection and the wrap-up context they defer.
//!
//! Authority is resolved from the committed log instead of the TS agent
//! registry: a call needs an agent scope, an open model turn, and either a
//! direct human message in that turn or the current goal's exact admitted
//! round (TS `goalToolExecution`, `requireDirectHuman`,
//! `completionAuthority`). The live-agent/driver-identity checks
//! (`GOAL_TOOL_DRIVER_REQUIRED` on agent identity, the subagent-origin
//! exclusion) belong to the loop integration and are not ported.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::events::{GoalBlockedReason, GoalPhase, GoalRef, SessionEvent, SessionEventKind};
use dsh_protocol::ids::{GoalId, MessageId};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_tools::{
    Registration, RegistryError, ScopeId, Tool, ToolFailure, ToolRegistry, ToolRunContext,
};
use serde_json::{Map, Value, json};

use crate::error::{GoalError, args_error, harness_failure, phase_str};
use crate::goal::{CreateGoalRequest, EditGoalRequest, GoalService, GoalView};
use crate::goal_fold::goal_message_source;

/// The model-facing tool names.
pub const GET_GOAL_TOOL: &str = "get_goal";
/// `create_goal`.
pub const CREATE_GOAL_TOOL: &str = "create_goal";
/// `update_goal`.
pub const UPDATE_GOAL_TOOL: &str = "update_goal";

/// TS default for `blockedAfterConsecutiveRounds`.
pub const DEFAULT_BLOCKED_AFTER_CONSECUTIVE_ROUNDS: i64 = 3;

const GET_DESCRIPTION: &str =
    "Read the current session goal, including the id and revision that update_goal requires.";

const CREATE_DESCRIPTION: &str = "Create a persisted goal that keeps this session working across automatic continuation rounds. \
     Use it when the direct human request is a long-running objective, even if the user did not \
     say \"goal\"; not for single-turn work.";

const UPDATE_DESCRIPTION: &str = "Update the current goal.";

/// `boundContextSummary` limit of the TS harness.
const CONTEXT_SUMMARY_MAX_CHARS: usize = 120;

/// Goal-tool policy (`Config` of `dsh-tool-goal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoalToolsConfig {
    /// Minimum admitted goal rounds before the model may self-report
    /// `blocked`.
    pub blocked_after_consecutive_rounds: i64,
}

impl Default for GoalToolsConfig {
    fn default() -> Self {
        Self {
            blocked_after_consecutive_rounds: DEFAULT_BLOCKED_AFTER_CONSECUTIVE_ROUNDS,
        }
    }
}

/// Goal identity carried by one goal-sourced message of the open turn (TS
/// `GoalRoundIdentity`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalRoundIdentity {
    /// Goal id.
    pub goal_id: GoalId,
    /// Goal revision.
    pub revision: i64,
    /// Admitted round.
    pub round: i64,
}

/// Authority inputs committed after the open turn's `turn/start` (TS
/// `OpenTurnAuthority`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenTurnAuthority {
    /// Whether a `user/message` with source kind `user` was committed in the
    /// turn.
    pub direct_human: bool,
    /// Distinct identities of the turn's goal-sourced messages, in
    /// first-commit order.
    pub goal_rounds: Vec<GoalRoundIdentity>,
}

/// Fold the open-turn authority inputs from the committed log (TS
/// `goalToolTurnProjectionDefinition` applied over the whole log):
/// `turn/start` resets the inputs, `turn/end` clears them, messages between
/// turns are not recorded. `None` before the first turn and after a
/// `turn/end`.
pub fn open_turn_authority(events: &[SessionEvent]) -> Option<OpenTurnAuthority> {
    let mut state: Option<OpenTurnAuthority> = None;
    for event in events {
        match &event.kind {
            SessionEventKind::TurnStart(_) => state = Some(OpenTurnAuthority::default()),
            SessionEventKind::TurnEnd(_) => state = None,
            SessionEventKind::UserMessage(message) => {
                let Some(authority) = state.as_mut() else {
                    continue;
                };
                match &message.source {
                    MessageSource::User { .. } => authority.direct_human = true,
                    source => {
                        // A loaded goal source without a string id and numeric
                        // revision and round matches no goal; skipping it keeps
                        // the state valid (TS projection behaviour).
                        if let Ok(Some(goal)) = goal_message_source(source)
                            && !authority.goal_rounds.iter().any(|seen| {
                                seen.goal_id == goal.goal_id
                                    && seen.revision == goal.revision
                                    && seen.round == goal.round
                            })
                        {
                            authority.goal_rounds.push(GoalRoundIdentity {
                                goal_id: goal.goal_id,
                                revision: goal.revision,
                                round: goal.round,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    state
}

/// Hard authority granted to one state-changing call (TS
/// `GoalToolAuthority`).
enum GoalToolAuthority {
    DirectHuman,
    GoalRound(GoalView),
}

/// The authenticated call context: the open turn's authority inputs (TS
/// `goalToolExecution`). The live-agent/driver-identity checks are not
/// portable here; the open-turn requirement is.
fn goal_tool_execution(
    ctx: &ToolRunContext<'_>,
    turn: Option<OpenTurnAuthority>,
) -> Result<OpenTurnAuthority, ToolFailure> {
    if ctx.execution().agent().is_none() {
        return Err(harness_failure(
            "goal tools require a calling agent",
            "GOAL_TOOL_AGENT_REQUIRED",
        ));
    }
    turn.ok_or_else(|| {
        harness_failure(
            "goal tools require an open model turn",
            "GOAL_TOOL_DRIVER_REQUIRED",
        )
    })
}

/// Require authority originating in a human message (TS
/// `requireDirectHuman`).
fn require_direct_human(turn: &OpenTurnAuthority) -> Result<(), ToolFailure> {
    if turn.direct_human {
        return Ok(());
    }
    Err(harness_failure(
        "this goal operation requires a direct human turn on a top-level agent",
        "GOAL_TOOL_AUTHORITY_REQUIRED",
    ))
}

/// Whether this turn is the current goal's exact admitted round (TS
/// `isMatchingGoalRound`).
fn is_matching_goal_round(turn: &OpenTurnAuthority, goal: &GoalView) -> bool {
    turn.goal_rounds.iter().any(|round| {
        round.goal_id == goal.goal.id
            && round.revision == goal.goal.revision
            && round.round == goal.rounds_started
    })
}

/// Resolve completion authority from either direct human input or the exact
/// goal round (TS `completionAuthority`).
async fn completion_authority(
    service: &GoalService,
    turn: &OpenTurnAuthority,
) -> Result<GoalToolAuthority, ToolFailure> {
    if turn.direct_human {
        return Ok(GoalToolAuthority::DirectHuman);
    }
    if let Some(goal) = service.get().await.map_err(ToolFailure::from)?
        && is_matching_goal_round(turn, &goal)
    {
        return Ok(GoalToolAuthority::GoalRound(goal));
    }
    Err(harness_failure(
        "complete and blocked require a direct human turn or the current goal round",
        "GOAL_TOOL_AUTHORITY_REQUIRED",
    ))
}

/// Build the exact compare-and-set ref from model arguments (TS `goalRef`).
fn goal_ref(goal_id: &Value, revision: &Value) -> Result<GoalRef, ToolFailure> {
    let id = goal_id.as_str().unwrap_or_default();
    let revision = revision.as_i64().unwrap_or_default();
    if id.is_empty() || id != id.trim() || revision < 1 {
        return Err(harness_failure(
            "goal_id must be non-empty and revision must be a positive safe integer",
            "GOAL_TOOL_INVALID_UPDATE",
        ));
    }
    Ok(GoalRef {
        id: GoalId::new(id),
        revision,
    })
}

/// Whether optional text is meaningful rather than a strict-schema empty
/// filler (TS `hasText`).
fn has_text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// Whether an optional round cap is meaningful rather than a strict-schema
/// zero filler (TS `hasRoundCap`).
fn has_round_cap(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64).filter(|cap| *cap != 0)
}

/// Bound one notice summary to `CONTEXT_SUMMARY_MAX_CHARS` (TS
/// `boundContextSummary`).
pub fn bound_context_summary(summary: &str) -> String {
    if summary.chars().count() <= CONTEXT_SUMMARY_MAX_CHARS {
        return summary.to_string();
    }
    let mut bounded: String = summary
        .chars()
        .take(CONTEXT_SUMMARY_MAX_CHARS - 1)
        .collect();
    bounded.push('…');
    bounded
}

/// The closing-message instruction injected after an autonomous goal round
/// reports `complete` or `blocked` (TS `renderWrapupContext`).
pub fn render_wrapup_context(objective: &str, blocked_reason: Option<&str>) -> Vec<ContentBlock> {
    let heading = format!(
        "Objective: {}\n",
        serde_json::to_string(objective).unwrap_or_else(|_| format!("\"{objective}\""))
    );
    const GROUNDING: &str = "Report only what earlier rounds and tool results in this session actually establish; \
         when a detail is not in the session, say so instead of inventing it. ";
    let text = match blocked_reason {
        None => format!(
            "<goal_complete>\n{heading}The goal is marked complete and this autonomous run is \
             ending. Write the closing message to the user now: state the outcome, summarize \
             what was done and how it was verified, and point to the concrete results (files, \
             commits, or other artifacts). {GROUNDING}Note anything the user should review or do \
             next. Address the user directly. Do not call any more tools in this run; further \
             work waits for the user's next instruction.\n</goal_complete>"
        ),
        Some(reason) => format!(
            "<goal_blocked>\n{heading}Blocked: {}\nThe goal is marked blocked and this \
             autonomous run is ending. Write the closing message to the user now: state what has \
             been completed so far, describe the concrete blocking condition and what you tried, \
             and say exactly what you need from the user to continue. {GROUNDING}Address the \
             user directly. Do not call any more tools in this run; further work waits for the \
             user's next instruction.\n</goal_blocked>",
            serde_json::to_string(reason).unwrap_or_else(|_| format!("\"{reason}\""))
        ),
    };
    vec![ContentBlock::Text { text }]
}

/// The `tool-goal` notice source of a deferred wrap-up context.
fn wrapup_message(objective: &str, action: &str, blocked_reason: Option<&str>) -> UserMessage {
    UserMessage {
        role: UserRole::default(),
        id: MessageId::new(uuid::Uuid::new_v4().to_string()),
        content: render_wrapup_context(objective, blocked_reason),
        source: MessageSource::Unknown(json!({
            "kind": "tool-goal",
            "form": "notice",
            "summary": bound_context_summary(&format!("{action}: {objective}")),
        })),
    }
}

/// The stable compact model result (TS `goalValue`): `activation` is an
/// observation, not replay state.
fn goal_value(goal: Option<&GoalView>) -> Value {
    match goal {
        None => json!({ "goal": null }),
        Some(view) => {
            let mut snapshot = json!({
                "id": view.goal.id,
                "revision": view.goal.revision,
                "objective": view.goal.objective,
                "phase": phase_str(view.goal.phase),
                "roundsStarted": view.rounds_started,
                "maxGoalRounds": view.goal.max_goal_rounds,
            });
            if let Some(reason) = &view.goal.blocked_reason {
                snapshot["blockedReason"] = json!({
                    "code": reason.code,
                    "message": reason.message,
                });
            }
            json!({
                "goal": snapshot,
                "activation": view.activation.as_str(),
            })
        }
    }
}

/// Render the canonical value as the compact JSON text (TS `JSON.stringify`
/// of `goalValue` output — key order is part of the golden corpus).
fn render_goal_value(value: &Value) -> String {
    let Some(goal) = value.get("goal") else {
        return serde_json::to_string(value).unwrap_or_default();
    };
    if goal.is_null() {
        return "{\"goal\":null}".to_string();
    }
    let text_of = |key: &str| {
        serde_json::to_string(goal.get(key).and_then(Value::as_str).unwrap_or_default())
            .unwrap_or_else(|_| "\"\"".to_string())
    };
    let number_of = |key: &str| goal.get(key).and_then(Value::as_i64).unwrap_or_default();
    let mut out = format!(
        "{{\"goal\":{{\"id\":{},\"revision\":{},\"objective\":{},\"phase\":{},\"roundsStarted\":{},\"maxGoalRounds\":{}",
        text_of("id"),
        number_of("revision"),
        text_of("objective"),
        text_of("phase"),
        number_of("roundsStarted"),
        number_of("maxGoalRounds"),
    );
    if let Some(reason) = goal.get("blockedReason") {
        let code = reason
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let message = reason
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        out.push_str(&format!(
            ",\"blockedReason\":{{\"code\":{},\"message\":{}}}",
            serde_json::to_string(code).unwrap_or_else(|_| "\"\"".to_string()),
            serde_json::to_string(message).unwrap_or_else(|_| "\"\"".to_string()),
        ));
    }
    let activation = value
        .get("activation")
        .and_then(Value::as_str)
        .unwrap_or_default();
    out.push_str(&format!(
        "}},\"activation\":{}}}",
        serde_json::to_string(activation).unwrap_or_else(|_| "\"\"".to_string())
    ));
    out
}

fn render_goal_content(_args: &Value, value: &Value) -> Vec<ContentBlock> {
    vec![ContentBlock::Text {
        text: render_goal_value(value),
    }]
}

/// Shared model-facing output of the three goal tools.
fn goal_value_parameters(properties: Value, required: &[&str]) -> Map<String, Value> {
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), properties);
    if !required.is_empty() {
        schema.insert(
            "required".to_string(),
            Value::Array(required.iter().map(|name| json!(name)).collect()),
        );
    }
    schema
}

/// Common root-object check of the goal tools' arguments.
fn object_args(args: &Value) -> Result<&Map<String, Value>, ToolFailure> {
    match args {
        Value::Object(object) => Ok(object),
        _ => Err(args_error(vec![
            "\"arguments\" must be an object".to_string(),
        ])),
    }
}

/// The `get_goal` tool.
pub struct GetGoalTool {
    service: Arc<GoalService>,
    parameters: Map<String, Value>,
}

impl GetGoalTool {
    fn new(service: &Arc<GoalService>) -> Self {
        Self {
            service: Arc::clone(service),
            parameters: goal_value_parameters(json!({}), &[]),
        }
    }
}

#[async_trait]
impl Tool for GetGoalTool {
    fn name(&self) -> &str {
        GET_GOAL_TOOL
    }

    fn description(&self) -> &str {
        GET_DESCRIPTION
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, _args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        goal_tool_execution(
            ctx,
            open_turn_authority(&self.service.log().events().await?),
        )?;
        Ok(goal_value(
            self.service
                .get()
                .await
                .map_err(ToolFailure::from)?
                .as_ref(),
        ))
    }

    fn render(&self, args: &Value, value: &Value) -> Vec<ContentBlock> {
        render_goal_content(args, value)
    }
}

/// The `create_goal` tool.
pub struct CreateGoalTool {
    service: Arc<GoalService>,
    parameters: Map<String, Value>,
}

impl CreateGoalTool {
    fn new(service: &Arc<GoalService>) -> Self {
        Self {
            service: Arc::clone(service),
            parameters: goal_value_parameters(
                json!({
                    "objective": {
                        "type": "string",
                        "description": "The concrete completion objective inferred from the direct human request.",
                    },
                    "max_goal_rounds": {
                        "type": "number",
                        "description": "Optional positive safe-integer limit on automatic continuation rounds.",
                    },
                }),
                &["objective"],
            ),
        }
    }
}

#[async_trait]
impl Tool for CreateGoalTool {
    fn name(&self) -> &str {
        CREATE_GOAL_TOOL
    }

    fn description(&self) -> &str {
        CREATE_DESCRIPTION
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let turn = goal_tool_execution(
            ctx,
            open_turn_authority(&self.service.log().events().await?),
        )?;
        require_direct_human(&turn)?;
        let object = object_args(args)?;
        let objective = match object.get("objective") {
            None => {
                return Err(args_error(vec![
                    "missing required property \"objective\"".to_string(),
                ]));
            }
            Some(value) => match value.as_str() {
                Some(objective) => objective.to_string(),
                None => {
                    return Err(args_error(vec![
                        "\"objective\" must be a string".to_string(),
                    ]));
                }
            },
        };
        let max_goal_rounds = match object.get("max_goal_rounds") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_i64() {
                Some(rounds) => Some(rounds),
                None => {
                    return Err(args_error(vec![
                        "\"max_goal_rounds\" must be a number".to_string(),
                    ]));
                }
            },
        };
        let goal = self
            .service
            .create(CreateGoalRequest {
                objective,
                max_goal_rounds,
            })
            .await
            .map_err(ToolFailure::from)?;
        Ok(goal_value(Some(&goal)))
    }

    fn render(&self, args: &Value, value: &Value) -> Vec<ContentBlock> {
        render_goal_content(args, value)
    }
}

/// The `update_goal` actions (`UPDATE_ACTIONS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateAction {
    Edit,
    Pause,
    Resume,
    Complete,
    Blocked,
}

impl UpdateAction {
    fn parse(value: &Value) -> Result<Self, ToolFailure> {
        match value.as_str() {
            Some("edit") => Ok(Self::Edit),
            Some("pause") => Ok(Self::Pause),
            Some("resume") => Ok(Self::Resume),
            Some("complete") => Ok(Self::Complete),
            Some("blocked") => Ok(Self::Blocked),
            _ => Err(args_error(vec![
                "\"action\" must be one of \"edit\", \"pause\", \"resume\", \"complete\", \"blocked\""
                    .to_string(),
            ])),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Complete => "complete",
            Self::Blocked => "blocked",
        }
    }
}

/// The `update_goal` tool.
pub struct UpdateGoalTool {
    service: Arc<GoalService>,
    blocked_after_consecutive_rounds: i64,
    parameters: Map<String, Value>,
}

impl UpdateGoalTool {
    fn new(service: &Arc<GoalService>, config: GoalToolsConfig) -> Self {
        Self {
            service: Arc::clone(service),
            blocked_after_consecutive_rounds: config.blocked_after_consecutive_rounds,
            parameters: goal_value_parameters(
                json!({
                    "goal_id": {
                        "type": "string",
                        "description": "Exact id returned by get_goal.",
                    },
                    "revision": {
                        "type": "number",
                        "description": "Exact positive revision returned by get_goal.",
                    },
                    "action": {
                        "type": "string",
                        "enum": ["edit", "pause", "resume", "complete", "blocked"],
                        "description": "edit, pause, and resume require a direct top-level human request. complete and blocked are also allowed during an automatic continuation of this goal; blocked is rejected before the configured minimum round count.",
                    },
                    "objective": {
                        "type": "string",
                        "description": "Replacement objective; valid only with action edit.",
                    },
                    "max_goal_rounds": {
                        "type": "number",
                        "description": "Replacement cap; valid only with action edit.",
                    },
                    "blocked_reason": {
                        "type": "string",
                        "description": "Required only with action blocked: the concrete condition that persisted across rounds and blocks progress.",
                    },
                }),
                &["goal_id", "revision", "action"],
            ),
        }
    }

    async fn edit(
        &self,
        object: &Map<String, Value>,
        ref_: &GoalRef,
    ) -> Result<Value, ToolFailure> {
        let goal = self
            .service
            .edit(
                ref_,
                EditGoalRequest {
                    objective: has_text(object.get("objective")).map(str::to_string),
                    max_goal_rounds: has_round_cap(object.get("max_goal_rounds")),
                },
            )
            .await
            .map_err(ToolFailure::from)?;
        Ok(goal_value(Some(&goal)))
    }

    async fn pause_or_resume(
        &self,
        action: UpdateAction,
        ref_: &GoalRef,
    ) -> Result<Value, ToolFailure> {
        let current = self.service.get().await.map_err(ToolFailure::from)?;
        if action == UpdateAction::Resume
            && let Some(current) = &current
            && current.goal.id == ref_.id
            && current.goal.revision == ref_.revision
            && current.goal.phase == GoalPhase::Paused
        {
            return Err(harness_failure(
                "the model cannot resume a paused goal; the user must resume it",
                "GOAL_TOOL_RESUME_PAUSED",
            ));
        }
        let goal = match action {
            UpdateAction::Pause => self.service.pause(ref_).await,
            _ => self.service.resume(ref_).await,
        }
        .map_err(ToolFailure::from)?;
        Ok(goal_value(Some(&goal)))
    }

    async fn complete_or_blocked(
        &self,
        ctx: &ToolRunContext<'_>,
        object: &Map<String, Value>,
        action: UpdateAction,
        ref_: &GoalRef,
        turn: &OpenTurnAuthority,
    ) -> Result<Value, ToolFailure> {
        let authority = completion_authority(&self.service, turn).await?;
        let blocked_reason = object.get("blocked_reason").and_then(Value::as_str);
        if action == UpdateAction::Blocked
            && blocked_reason.is_none_or(|reason| reason.trim().is_empty())
        {
            return Err(harness_failure(
                "blocked_reason is required with action blocked",
                "GOAL_TOOL_INVALID_UPDATE",
            ));
        }
        if let GoalToolAuthority::GoalRound(goal) = &authority
            && action == UpdateAction::Blocked
            && goal.rounds_started < self.blocked_after_consecutive_rounds
        {
            return Err(harness_failure(
                format!(
                    "blocked requires at least {} consecutive goal rounds; current round is {}",
                    self.blocked_after_consecutive_rounds, goal.rounds_started
                ),
                "GOAL_TOOL_BLOCK_THRESHOLD",
            ));
        }
        let goal = match action {
            UpdateAction::Complete => self.service.complete(ref_).await,
            _ => {
                self.service
                    .block(
                        ref_,
                        GoalBlockedReason {
                            code: "model-reported".to_string(),
                            message: blocked_reason.unwrap_or_default().to_string(),
                        },
                    )
                    .await
            }
        }
        .map_err(ToolFailure::from)?;
        if let GoalToolAuthority::GoalRound(_) = authority {
            ctx.defer_context(wrapup_message(
                &goal.goal.objective,
                action.as_str(),
                blocked_reason,
            ));
        }
        Ok(goal_value(Some(&goal)))
    }
}

#[async_trait]
impl Tool for UpdateGoalTool {
    fn name(&self) -> &str {
        UPDATE_GOAL_TOOL
    }

    fn description(&self) -> &str {
        UPDATE_DESCRIPTION
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let turn = goal_tool_execution(
            ctx,
            open_turn_authority(&self.service.log().events().await?),
        )?;
        let object = object_args(args)?;
        for required in ["goal_id", "revision", "action"] {
            if !object.contains_key(required) {
                return Err(args_error(vec![format!(
                    "missing required property \"{required}\""
                )]));
            }
        }
        let ref_ = goal_ref(
            object.get("goal_id").unwrap_or(&Value::Null),
            object.get("revision").unwrap_or(&Value::Null),
        )?;
        let action = UpdateAction::parse(object.get("action").unwrap_or(&Value::Null))?;
        match action {
            UpdateAction::Edit => {
                require_direct_human(&turn)?;
                self.edit(object, &ref_).await
            }
            UpdateAction::Pause | UpdateAction::Resume => {
                require_direct_human(&turn)?;
                self.pause_or_resume(action, &ref_).await
            }
            UpdateAction::Complete | UpdateAction::Blocked => {
                self.complete_or_blocked(ctx, object, action, &ref_, &turn)
                    .await
            }
        }
    }

    fn render(&self, args: &Value, value: &Value) -> Vec<ContentBlock> {
        render_goal_content(args, value)
    }
}

/// The three goal tools over one session's [`GoalService`].
pub struct GoalTools {
    service: Arc<GoalService>,
    config: GoalToolsConfig,
}

impl GoalTools {
    /// Tools over `service` with the deployment's blocked threshold
    /// (validated as the TS `Config` schema validates at load).
    pub fn new(service: Arc<GoalService>, config: GoalToolsConfig) -> Result<Self, GoalError> {
        if config.blocked_after_consecutive_rounds < 1 {
            return Err(GoalError::Config(
                "blockedAfterConsecutiveRounds must be a positive safe integer".to_string(),
            ));
        }
        Ok(Self { service, config })
    }

    /// The backing goal domain service (host API for commands and drivers).
    pub fn service(&self) -> &Arc<GoalService> {
        &self.service
    }

    /// Register `get_goal`, `create_goal`, and `update_goal` in `scope`
    /// (`None` = the global layer), in this order.
    pub fn register(
        &self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
    ) -> Result<Vec<Registration>, RegistryError> {
        Ok(vec![
            registry.register(scope, Arc::new(GetGoalTool::new(&self.service)))?,
            registry.register(scope, Arc::new(CreateGoalTool::new(&self.service)))?,
            registry.register(
                scope,
                Arc::new(UpdateGoalTool::new(&self.service, self.config)),
            )?,
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_bound() {
        let short = "complete: done";
        assert_eq!(bound_context_summary(short), short);
        let long = "x".repeat(200);
        let bounded = bound_context_summary(&long);
        assert_eq!(bounded.chars().count(), 120);
        assert!(bounded.ends_with('…'));
    }

    #[test]
    fn goal_value_null_render() {
        let value = goal_value(None);
        assert_eq!(render_goal_value(&value), "{\"goal\":null}");
    }
}
