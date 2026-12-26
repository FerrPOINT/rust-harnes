//! Durable goal state and live authority for same-session continuation.

use dsh_protocol::command::NativeCommand;
use dsh_protocol::events::{
    CommandDoneData, CommandDoneKind, GoalBlockedReason, GoalChangeData, GoalPhase, GoalRef,
    SessionEvent, SessionEventKind, SurfaceOp, TurnEndReason,
};
use dsh_protocol::ids::{CommandId, GoalId, MessageId, TimestampMs};
use dsh_protocol::jsonrpc::{CommandExecution, CommandResult};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_tools::ToolFailure;
use serde_json::json;

use dsh_todo_plan_goal::{
    CreateGoalRequest, DEFAULT_MAX_GOAL_ROUNDS, EditGoalRequest, GoalAction, GoalActivation,
    GoalFold, GoalToolSession, GoalView, OpenTurnAuthority, apply_goal_tool_turn,
    authorize_goal_tool, goal_message_source, prepare_goal_change, require_goal_turn,
};

use super::{EventDraft, LoopSession, command_whitespace};
use crate::error::LoopError;

const USAGE: &str = "Usage: /goal [<objective>|clear|edit <objective>|pause|resume]";

/// Parsed argument to the native goal command.
pub struct GoalCommand<'a>(GoalCommandKind<'a>);

#[derive(Debug, thiserror::Error)]
enum CommandGoalError {
    #[error("{0}")]
    Usage(&'static str),
    #[error(transparent)]
    Domain(dsh_todo_plan_goal::GoalError),
}

enum GoalCommandKind<'a> {
    Show,
    Create(&'a str),
    Edit(&'a str),
    Pause,
    Resume,
    Clear,
}

impl<'a> GoalCommand<'a> {
    /// Parse controls while preserving the original objective text.
    pub fn parse(args: &'a str) -> Self {
        let text = args.trim_matches(command_whitespace);
        let separator = text.find(command_whitespace).unwrap_or(text.len());
        let (word, rest) = text.split_at(separator);
        Self(match text.to_ascii_lowercase().as_str() {
            "" => GoalCommandKind::Show,
            "pause" => GoalCommandKind::Pause,
            "resume" => GoalCommandKind::Resume,
            "clear" => GoalCommandKind::Clear,
            _ if word.eq_ignore_ascii_case("edit") => {
                GoalCommandKind::Edit(rest.trim_matches(command_whitespace))
            }
            _ => GoalCommandKind::Create(text),
        })
    }

    /// Objective-bearing commands may carry reference attachments.
    pub fn accepts_attachments(&self) -> bool {
        match self.0 {
            GoalCommandKind::Create(_) => true,
            GoalCommandKind::Edit(objective) => !objective.is_empty(),
            _ => false,
        }
    }
}

/// Durable command response and its effect on live work.
pub struct GoalCommandOutcome {
    /// Command result sent to the SDK client.
    pub execution: CommandExecution,
    /// Identity of the goal whose rounds this command starts.
    pub started: Option<GoalId>,
    /// Whether to stop a running goal round.
    pub stop_round: bool,
}

/// Durable goal facts and the process-local activation edge.
#[derive(Debug, Clone, Default)]
pub struct GoalState {
    fold: GoalFold,
    armed: bool,
    turn: Option<OpenTurnAuthority>,
}

/// Whether one proposed input is attributed to the goal driver.
pub(crate) fn is_goal_round(message: &UserMessage) -> bool {
    matches!(&message.source, MessageSource::Unknown(value) if value["kind"] == "goal")
}

impl GoalState {
    fn command_change(
        &self,
        command: GoalCommand<'_>,
        now: TimestampMs,
    ) -> Result<Option<(&'static str, GoalChangeData)>, CommandGoalError> {
        let (title, action) = match command.0 {
            GoalCommandKind::Show => return Ok(None),
            GoalCommandKind::Create(text) => (
                "Goal created",
                GoalAction::Create(CreateGoalRequest {
                    objective: text.into(),
                    max_goal_rounds: None,
                }),
            ),
            GoalCommandKind::Edit("") => {
                return Err(CommandGoalError::Usage("Usage: /goal edit <objective>"));
            }
            GoalCommandKind::Edit(text)
                if self
                    .fold
                    .current()
                    .as_ref()
                    .is_some_and(|goal| goal.goal.phase == GoalPhase::Complete) =>
            {
                (
                    "Goal created",
                    GoalAction::Create(CreateGoalRequest {
                        objective: text.into(),
                        max_goal_rounds: None,
                    }),
                )
            }
            GoalCommandKind::Edit(text) => (
                "Goal updated",
                GoalAction::Edit(EditGoalRequest {
                    objective: Some(text.into()),
                    max_goal_rounds: None,
                }),
            ),
            GoalCommandKind::Pause => ("Goal paused", GoalAction::Pause),
            GoalCommandKind::Resume => ("Goal resumed", GoalAction::Resume),
            GoalCommandKind::Clear => ("Goal cleared.", GoalAction::Clear),
        };
        self.change(action, None, now)
            .map(|change| Some((title, change)))
            .map_err(CommandGoalError::Domain)
    }

    fn activation(&self) -> GoalActivation {
        if self.armed {
            GoalActivation::Armed
        } else {
            GoalActivation::Disarmed
        }
    }

    fn view(&self) -> Option<GoalView> {
        self.fold
            .current()
            .map(|projection| GoalView::from_projection(projection, self.activation()))
    }

    pub(super) fn apply(&mut self, event: &SessionEvent) -> Result<(), LoopError> {
        self.fold.apply(event).map_err(LoopError::projection)?;
        apply_goal_tool_turn(&mut self.turn, event);
        match &event.kind {
            SessionEventKind::TurnEnd(data)
                if !matches!(
                    data.reason,
                    TurnEndReason::Completed | TurnEndReason::Interrupted
                ) =>
            {
                self.armed = false
            }
            SessionEventKind::GoalChange(change) => self.update_activation(change),
            _ => {}
        }
        Ok(())
    }

    fn update_activation(&mut self, change: &GoalChangeData) {
        if matches!(
            change,
            GoalChangeData::Create(_)
                | GoalChangeData::Pause(_)
                | GoalChangeData::Complete(_)
                | GoalChangeData::Block(_)
                | GoalChangeData::Clear(_)
        ) {
            self.armed = false;
        }
    }

    fn change(
        &self,
        action: GoalAction,
        expected: Option<&GoalRef>,
        now: TimestampMs,
    ) -> Result<GoalChangeData, dsh_todo_plan_goal::GoalError> {
        prepare_goal_change(
            self.fold.current(),
            self.activation(),
            action,
            expected,
            now.0,
            DEFAULT_MAX_GOAL_ROUNDS,
        )
    }
}

impl LoopSession {
    /// Read the current goal and its live activation.
    pub async fn goal(&self) -> Option<GoalView> {
        self.inner.core.lock().await.state.goal.view()
    }

    /// Commit the human command and any state change in one journal batch.
    pub async fn goal_command(
        &self,
        name: &str,
        args: &str,
        has_attachments: bool,
    ) -> Result<GoalCommandOutcome, LoopError> {
        let command = GoalCommand::parse(args);
        let command_id = CommandId::new(uuid::Uuid::new_v4().to_string());
        let (events, result, started, stop_round) = {
            let mut core = self.inner.core.lock().await;
            let state = &core.state.goal;
            let empty_clear =
                matches!(command.0, GoalCommandKind::Clear) && state.fold.current().is_none();
            let change = if has_attachments && !command.accepts_attachments() {
                Err(CommandGoalError::Usage(
                    "Attachments only accompany a goal objective: /goal <objective> or /goal edit <objective>.",
                ))
            } else if empty_clear {
                Ok(None)
            } else {
                state.command_change(command, TimestampMs((self.inner.clock)()))
            };
            let mut kinds = vec![SessionEventKind::CommandRun(
                NativeCommand::Goal.invocation(command_id.clone(), name, args),
            )];
            let mut started = None;
            let mut stop_round = false;
            let result = match change {
                Err(error) => CommandResult::Error {
                    text: error.to_string(),
                },
                Ok(None) if empty_clear => CommandResult::Success {
                    text: Some("No goal to clear.".into()),
                    source_event_seq: None,
                },
                Ok(None) => CommandResult::Success {
                    text: Some(state.view().map_or_else(
                        || format!("No goal is currently set.\n{USAGE}"),
                        |view| render_goal("Goal", &view),
                    )),
                    source_event_seq: None,
                },
                Ok(Some((title, change))) => {
                    let mut next = state.clone();
                    next.fold
                        .apply_change(&change)
                        .map_err(LoopError::projection)?;
                    next.update_activation(&change);
                    if matches!(
                        change,
                        GoalChangeData::Create(_) | GoalChangeData::Resume(_)
                    ) {
                        started = next
                            .fold
                            .current()
                            .as_ref()
                            .map(|goal| goal.goal.id.clone());
                        next.armed = true;
                    }
                    stop_round = matches!(change, GoalChangeData::Pause(_))
                        && state
                            .turn
                            .as_ref()
                            .is_some_and(|turn| !turn.goal_rounds.is_empty());
                    kinds.push(SessionEventKind::GoalChange(change));
                    CommandResult::Success {
                        text: Some(
                            next.view()
                                .map_or_else(|| title.to_owned(), |goal| render_goal(title, &goal)),
                        ),
                        source_event_seq: None,
                    }
                }
            };
            let (kind, text) = match &result {
                CommandResult::Success { text, .. } => (CommandDoneKind::Success, text.clone()),
                CommandResult::Error { text } => (CommandDoneKind::Error, Some(text.clone())),
            };
            kinds.push(SessionEventKind::CommandDone(CommandDoneData {
                command_id: command_id.clone(),
                kind,
                text,
                source_event_seq: None,
            }));
            let events = kinds
                .into_iter()
                .enumerate()
                .map(|(index, kind)| {
                    EventDraft::plain(kind)
                        .into_event(core.next_seq + index as u64, &self.inner.clock)
                })
                .collect::<Vec<_>>();
            core.commit(&events).await?;
            core.state.goal.armed |= started.is_some();
            (events, result, started, stop_round)
        };
        for event in events {
            self.broadcast(&event).await;
        }
        self.flush().await?;
        Ok(GoalCommandOutcome {
            execution: CommandExecution { command_id, result },
            started,
            stop_round,
        })
    }

    /// Disarm automatic work without changing a durable goal phase.
    pub(crate) async fn disarm_goal(&self) {
        self.inner.core.lock().await.state.goal.armed = false;
    }

    pub(crate) async fn can_drive_goal(&self) -> Result<bool, LoopError> {
        let blocked = self
            .append_from_state(|state| {
                let goal = state.goal.fold.current()?;
                if !state.goal.armed || goal.rounds_started < goal.goal.max_goal_rounds {
                    return None;
                }
                let change = state
                    .goal
                    .change(
                        GoalAction::Block(GoalBlockedReason {
                            code: "round-limit".into(),
                            message: format!(
                                "Goal reached its configured limit of {} rounds.",
                                goal.goal.max_goal_rounds
                            ),
                        }),
                        None,
                        TimestampMs((self.inner.clock)()),
                    )
                    .ok()?;
                Some((SessionEventKind::GoalChange(change), ()))
            })
            .await?;
        if blocked.is_some() {
            self.flush().await?;
        }
        Ok(self.inner.core.lock().await.state.goal.armed)
    }

    pub(crate) async fn goal_round(&self) -> Option<UserMessage> {
        let core = self.inner.core.lock().await;
        let state = &core.state;
        let goal = state.goal.fold.current()?;
        if !state.goal.armed
            || goal.rounds_started >= goal.goal.max_goal_rounds
            || !state.inbox.queues.next_turn.is_empty()
            || !state.inbox.queues.next_step.is_empty()
        {
            return None;
        }
        let round = goal.rounds_started + 1;
        let objective = json!(goal.goal.objective);
        Some(UserMessage {
            role: UserRole::Expected,
            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
            source: MessageSource::Unknown(json!({
                "kind":"goal", "goalId":goal.goal.id, "revision":goal.goal.revision, "round":round
            })),
            content: vec![ContentBlock::Text {
                text: format!(
                    "<goal_round>\nObjective: {objective}\nRound: {round}/{}\n\nContinue working toward the objective in this same session. Treat the current workspace, tool results, and durable session state as authoritative; inspect them instead of assuming earlier narration is still current. Make concrete progress and verify the result. Before claiming completion, gather evidence that the whole objective is achieved, read the current goal, and mark it complete. If work remains, leave the goal active for the next round. Follow the configured goal-tool policy before reporting a blocker.\n</goal_round>",
                    goal.goal.max_goal_rounds
                ),
            }],
        })
    }

    pub(crate) async fn admit_goal_round(&self, message: &UserMessage) -> Result<bool, LoopError> {
        let Some(round) = goal_message_source(&message.source).map_err(LoopError::projection)?
        else {
            return Ok(false);
        };
        let event = {
            let mut core = self.inner.core.lock().await;
            let state = &core.state;
            if !state.goal.armed
                || !state.goal.fold.expects_round(&round)
                || !state.inbox.queues.next_turn.is_empty()
                || !state.inbox.queues.next_step.is_empty()
            {
                return Ok(false);
            }
            core.record(
                &self.inner.clock,
                SessionEventKind::UserMessage(message.clone()),
                Some(SurfaceOp::Append(dsh_protocol::events::AppendOp::Expected)),
                None,
            )
            .await?
        };
        self.flush().await?;
        self.broadcast(&event).await;
        Ok(true)
    }
}

#[async_trait::async_trait]
impl GoalToolSession for LoopSession {
    async fn read_goal(&self) -> Result<Option<GoalView>, ToolFailure> {
        let core = self.inner.core.lock().await;
        require_goal_turn(core.state.goal.turn.as_ref())?;
        Ok(core.state.goal.view())
    }

    async fn write_goal(
        &self,
        action: GoalAction,
        expected: Option<GoalRef>,
        blocked_after: i64,
    ) -> Result<(GoalView, bool), ToolFailure> {
        let session_error = |error: LoopError| ToolFailure::new(error.to_string());
        let (event, view, autonomous) = {
            let mut core = self.inner.core.lock().await;
            let state = &core.state.goal;
            let autonomous = authorize_goal_tool(
                state.turn.as_ref(),
                state.view().as_ref(),
                &action,
                expected.as_ref(),
                blocked_after,
            )?;
            let change =
                state.change(action, expected.as_ref(), TimestampMs((self.inner.clock)()))?;
            let arm = matches!(
                change,
                GoalChangeData::Create(_) | GoalChangeData::Resume(_)
            );
            let event = core
                .record(
                    &self.inner.clock,
                    SessionEventKind::GoalChange(change),
                    None,
                    None,
                )
                .await
                .map_err(session_error)?;
            core.state.goal.armed |= arm;
            let view = core
                .state
                .goal
                .view()
                .ok_or_else(|| ToolFailure::new("goal tool mutation produced no goal"))?;
            (event, view, autonomous)
        };
        self.flush().await.map_err(session_error)?;
        self.broadcast(&event).await;
        Ok((view, autonomous))
    }
}

fn render_goal(title: &str, view: &GoalView) -> String {
    let phase = match view.goal.phase {
        GoalPhase::Active => "active",
        GoalPhase::Paused => "paused",
        GoalPhase::Blocked => "blocked",
        GoalPhase::Complete => "complete",
    };
    let blocker = view
        .goal
        .blocked_reason
        .as_ref()
        .map_or_else(String::new, |reason| {
            format!("Blocker: {}: {}\n", reason.code, reason.message)
        });
    let activation = view.activation.as_str();
    let commands = match view.goal.phase {
        GoalPhase::Active if view.armed() => "/goal edit <objective>, /goal pause, /goal clear",
        GoalPhase::Complete => "/goal <objective>, /goal clear",
        _ => "/goal edit <objective>, /goal resume, /goal clear",
    };
    format!(
        "{title}\nStatus: {phase}\n{blocker}Objective: {}\nRounds: {}/{}\nActivation: {activation}\n\nCommands: {commands}",
        view.goal.objective, view.rounds_started, view.goal.max_goal_rounds
    )
}
