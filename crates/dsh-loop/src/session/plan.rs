//! Durable plan selections and the command/step boundaries that apply them.

use std::collections::{HashMap, HashSet};

use dsh_protocol::command::NativeCommand;
use dsh_protocol::events::{
    CommandDoneData, CommandDoneKind, PlanModeData, SessionEvent, SessionEventKind,
};
use dsh_protocol::ids::{CommandId, MessageId, ToolCallId};
use dsh_protocol::jsonrpc::{CommandExecution, CommandResult};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use serde_json::json;

use super::{EventDraft, LoopSession};
use crate::error::LoopError;

/// The model tool that submits a plan for review.
pub const EXIT_PLAN_MODE: &str = "exit_plan_mode";
/// Tool-owned result metadata recording an accepted review.
pub const PLAN_REVIEW_APPROVED: &str = "planReviewApproved";

#[derive(Debug, Clone, Copy)]
struct Selection {
    active: bool,
    narrate: bool,
}

/// Session projection of plan-mode facts.
#[derive(Debug, Clone, Default)]
pub struct PlanModeState {
    /// Currently committed mode.
    pub active: bool,
    /// The exit tool stays declared once the session has entered plan mode.
    pub entered: bool,
    last_request: Option<bool>,
    turn_open: bool,
    commands: HashMap<CommandId, bool>,
    reviews: HashSet<ToolCallId>,
    pending: Option<Selection>,
}

impl PlanModeState {
    pub(super) fn apply(&mut self, event: &SessionEvent) {
        match &event.kind {
            SessionEventKind::CommandRun(command)
                if NativeCommand::from_invocation(command) == Some(NativeCommand::Plan) =>
            {
                if let Some(args) = &command.args {
                    self.commands.insert(
                        command.command_id.clone(),
                        args.trim_matches(super::command_whitespace) != "off",
                    );
                }
            }
            SessionEventKind::CommandDone(command) => {
                if let Some(active) = self.commands.remove(&command.command_id)
                    && command.kind == CommandDoneKind::Success
                {
                    self.pending = (active != self.active).then_some(Selection {
                        active,
                        narrate: true,
                    });
                }
            }
            SessionEventKind::TurnStart(_) => self.turn_open = true,
            SessionEventKind::TurnEnd(_) => {
                self.turn_open = false;
                self.reviews.clear();
            }
            SessionEventKind::ToolCall(call) if call.name == EXIT_PLAN_MODE => {
                self.reviews.insert(call.call_id.clone());
            }
            SessionEventKind::ToolResult(result) => {
                if self.reviews.remove(&result.message.tool_call_id)
                    && result.message.is_error != Some(true)
                    && self.active
                    && result
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get(PLAN_REVIEW_APPROVED))
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                {
                    self.pending = Some(Selection {
                        active: false,
                        narrate: false,
                    });
                }
            }
            SessionEventKind::PlanMode(mode) => {
                self.active = mode.active;
                self.entered |= mode.active;
                self.pending = None;
            }
            SessionEventKind::RequestHeader(_) => self.last_request = Some(self.active),
            _ => {}
        }
    }

    fn notice(&self, active: bool) -> Option<UserMessage> {
        self.last_request.filter(|last| *last != active)?;
        let text = if active {
            "The user switched this session to plan mode."
        } else {
            "The user switched this session back to the default mode."
        };
        Some(UserMessage {
            role: UserRole::Expected,
            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
            content: vec![ContentBlock::Text {
                text: text.to_owned(),
            }],
            source: MessageSource::Unknown(json!({
                "kind":"plan-mode",
                "form":"notice",
                "summary":text,
            })),
        })
    }

    fn command_result(&self, active: bool, has_attachments: bool) -> (CommandResult, bool) {
        if !active && has_attachments {
            return (
                CommandResult::Error {
                    text: "Attachments cannot accompany /plan off.".into(),
                },
                false,
            );
        }
        let selected = self.pending.map_or(self.active, |pending| pending.active);
        let committed = !self.turn_open && self.active != active;
        let text = if active {
            if committed {
                "Plan mode on. Use /plan off to leave."
            } else {
                "Entering plan mode (applies from the next step). Use /plan off to leave."
            }
        } else if committed {
            "Plan mode off."
        } else if self.active {
            "Leaving plan mode (applies from the next step)."
        } else if selected {
            "Plan mode entry cancelled."
        } else {
            "Plan mode is already inactive."
        };
        (
            CommandResult::Success {
                text: Some(text.into()),
                source_event_seq: None,
            },
            committed,
        )
    }
}

impl LoopSession {
    /// Record a native plan command and any immediate mode change as one batch.
    /// A returned notice is queued by the caller for the next model step.
    pub async fn plan_command(
        &self,
        name: &str,
        args: &str,
        has_attachments: bool,
    ) -> Result<(CommandExecution, Option<UserMessage>), LoopError> {
        let command_id = CommandId::new(uuid::Uuid::new_v4().to_string());
        let active = args.trim_matches(super::command_whitespace) != "off";
        let (events, result, notice) = {
            let mut core = self.inner.core.lock().await;
            let plan = &core.state.plan;
            let (result, committed) = plan.command_result(active, has_attachments);
            let notice = if committed { plan.notice(active) } else { None };
            let mut kinds = vec![SessionEventKind::CommandRun(
                NativeCommand::Plan.invocation(command_id.clone(), name, args),
            )];
            if committed {
                kinds.push(SessionEventKind::PlanMode(PlanModeData { active }));
            }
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
            (events, result, notice)
        };
        for event in events {
            self.broadcast(&event).await;
        }
        self.flush().await?;
        Ok((CommandExecution { command_id, result }, notice))
    }

    pub(crate) async fn apply_plan_selection(&self) -> Result<Option<UserMessage>, LoopError> {
        self.append_from_state(|state| {
            let selection = state.plan.pending?;
            let notice = if selection.narrate {
                state.plan.notice(selection.active)
            } else {
                None
            };
            Some((
                SessionEventKind::PlanMode(PlanModeData {
                    active: selection.active,
                }),
                notice,
            ))
        })
        .await
        .map(Option::flatten)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dsh_protocol::ids::{SessionSeq, TimestampMs};

    #[test]
    fn replay_uses_the_definition_id_when_a_command_name_is_reused() {
        let mut state = PlanModeState::default();
        let mut apply = |kind| {
            state.apply(&SessionEvent {
                seq: SessionSeq(0),
                time: TimestampMs(0),
                ignorable: None,
                surface_op: None,
                source_event_seqs: None,
                kind,
            });
        };
        let command = CommandId::new("shadowed");
        apply(SessionEventKind::CommandRun(
            NativeCommand::Permission.invocation(command.clone(), "plan", " read-only"),
        ));
        apply(SessionEventKind::CommandDone(CommandDoneData {
            command_id: command,
            kind: CommandDoneKind::Success,
            text: None,
            source_event_seq: None,
        }));
        assert!(state.pending.is_none());

        let command = CommandId::new("renamed");
        let record = NativeCommand::Plan.invocation(command.clone(), "design", " Draft the plan");
        let record = serde_json::from_value(serde_json::to_value(record).unwrap()).unwrap();
        for kind in [
            SessionEventKind::CommandRun(record),
            SessionEventKind::CommandDone(CommandDoneData {
                command_id: command,
                kind: CommandDoneKind::Success,
                text: None,
                source_event_seq: None,
            }),
        ] {
            state.apply(&SessionEvent {
                seq: SessionSeq(0),
                time: TimestampMs(0),
                ignorable: None,
                surface_op: None,
                source_event_seqs: None,
                kind,
            });
        }
        assert!(state.pending.is_some_and(|selection| selection.active));
    }
}
