//! Pending tool-result recovery for live failures and interrupted session logs.

use dsh_protocol::command::NativeCommand;
use dsh_protocol::events::{
    AppendOp, CommandDoneData, CommandDoneKind, CompactionEndData, CompactionStartData,
    SessionEvent, SessionEventKind, StepEndData, SurfaceOp, ToolError, ToolResultData, TurnEndData,
    TurnEndReason,
};
use dsh_protocol::ids::{CommandId, MessageId, SessionSeq, TimestampMs, ToolCallId};
use dsh_protocol::message::{
    ContentBlock, MessageSource, ToolMessageSource, ToolResultMessage, ToolRole,
};
use dsh_protocol::session::SessionRecord;

use crate::compaction::compact_result_text;

/// Recovery code for an assistant tool request that never reached a recorded
/// call start.
pub const TOOL_NOT_STARTED: &str = "TOOL_NOT_STARTED";

/// Recovery code for a recorded tool call whose completed outcome was not
/// durably recorded.
pub const TOOL_OUTCOME_UNKNOWN: &str = "TOOL_OUTCOME_UNKNOWN";

/// Wording for a call whose start was recorded (`CLOSER_TEXT.interrupted`).
pub const INTERRUPTED_STARTED_TEXT: &str = "The tool call was interrupted after it was recorded, \
     but no result was durably recorded. Its outcome is unknown. Decide whether to retry from the \
     tool semantics: retry only if the operation is read-only or idempotent; if it may have side \
     effects, first verify external state or ask the user. Do not retry blindly.";

/// Wording for a call that never reached a recorded start.
pub const INTERRUPTED_NOT_STARTED_TEXT: &str = "The tool call was interrupted before the Harness \
     recorded it as started. Retry it if it is still needed.";

/// Close the interrupted tail using the last committed time and sequence.
pub(crate) fn interrupted_turn_closers(records: &[SessionRecord]) -> Vec<SessionEvent> {
    let mut open_turn = None;
    let mut open_step = None;
    let mut recovery = ToolCallRecovery::new();
    let mut compactions: Vec<(CompactionStartData, bool)> = Vec::new();
    let mut commands: Vec<PendingCompactionCommand> = Vec::new();
    for record in records {
        let event = match record {
            SessionRecord::Event(event) => event,
            SessionRecord::Extension(_) => {
                recovery.last = record.coordinates();
                continue;
            }
            SessionRecord::Header(_) => continue,
        };
        recovery.observe(event);
        match &event.kind {
            SessionEventKind::TurnStart(data) => {
                open_turn = Some(data.turn);
                open_step = None;
            }
            SessionEventKind::TurnEnd(_) => {
                open_turn = None;
                open_step = None;
            }
            SessionEventKind::StepStart(data) => open_step = Some(data.step),
            SessionEventKind::StepEnd(_) => open_step = None,
            SessionEventKind::CommandRun(data)
                if NativeCommand::from_invocation(data) == Some(NativeCommand::Compact) =>
            {
                commands.push(PendingCompactionCommand {
                    id: data.command_id.clone(),
                    summary: None,
                    checkpoint: false,
                });
            }
            SessionEventKind::CommandDone(data) => {
                commands.retain(|command| command.id != data.command_id);
            }
            SessionEventKind::CompactionStart(data) => compactions.push((data.clone(), false)),
            SessionEventKind::CompactionSummary(data) => {
                if let Some(id) = &data.source_command_id
                    && let Some(command) = commands.iter_mut().find(|command| &command.id == id)
                {
                    command.summary = Some((
                        event.seq,
                        data.shadowed_seqs.len(),
                        u64::try_from(data.shadowed_token_count).unwrap_or_default(),
                    ));
                }
            }
            SessionEventKind::CompactionEnd(data) => {
                compactions.retain(|(start, _)| start.compaction_id != data.compaction_id);
                if data.error.is_some()
                    && let Some(id) = &data.source_command_id
                    && let Some(command) = commands.iter_mut().find(|command| &command.id == id)
                {
                    command.checkpoint = false;
                }
            }
            SessionEventKind::UserMessage(message)
                if matches!(event.surface_op, Some(SurfaceOp::Replace(_)))
                    && dsh_compaction::is_compact_checkpoint_source(&message.source) =>
            {
                if let MessageSource::Unknown(source) = &message.source
                    && let Some(id) = source
                        .get("compactionId")
                        .and_then(serde_json::Value::as_str)
                    && let Some((start, checkpoint)) = compactions
                        .iter_mut()
                        .find(|(start, _)| start.compaction_id.as_str() == id)
                {
                    *checkpoint = true;
                    if let Some(id) = &start.source_command_id
                        && let Some(command) = commands.iter_mut().find(|command| &command.id == id)
                    {
                        command.checkpoint = true;
                    }
                }
            }
            _ => {}
        }
    }

    let Some((last_seq, time)) = recovery.last else {
        return Vec::new();
    };
    let mut next_seq = last_seq.0 + 1;
    let mut closer = |kind, surface_op, source_event_seqs| {
        let event = SessionEvent {
            seq: SessionSeq(next_seq),
            time,
            ignorable: None,
            surface_op,
            source_event_seqs,
            kind,
        };
        next_seq += 1;
        event
    };
    let mut events: Vec<_> = compactions
        .into_iter()
        .map(|(start, checkpoint)| {
            closer(
                SessionEventKind::CompactionEnd(CompactionEndData {
                    compaction_id: start.compaction_id,
                    source_command_id: start.source_command_id,
                    turn: start.turn,
                    error: (!checkpoint).then(|| {
                        "compaction was interrupted before its checkpoint committed".to_owned()
                    }),
                }),
                None,
                None,
            )
        })
        .collect();
    events.extend(commands.into_iter().map(|command| {
        let result = if let Some((summary_seq, items, tokens)) =
            command.summary.filter(|_| command.checkpoint)
        {
            CommandDoneData {
                command_id: command.id,
                kind: CommandDoneKind::Success,
                text: Some(compact_result_text(items, tokens)),
                source_event_seq: Some(summary_seq),
            }
        } else {
            CommandDoneData {
                command_id: command.id,
                kind: CommandDoneKind::Error,
                text: Some(
                    "Compaction was interrupted before its checkpoint committed.".to_owned(),
                ),
                source_event_seq: None,
            }
        };
        closer(SessionEventKind::CommandDone(result), None, None)
    }));
    let Some(turn) = open_turn else { return events };
    events.extend(recovery.results().into_iter().map(|result| {
        closer(
            SessionEventKind::ToolResult(result.data),
            Some(SurfaceOp::Append(AppendOp::Expected)),
            result.source_event_seqs,
        )
    }));
    if let Some(step) = open_step {
        events.push(closer(
            SessionEventKind::StepEnd(StepEndData { turn, step }),
            None,
            None,
        ));
    }
    events.push(closer(
        SessionEventKind::TurnEnd(TurnEndData {
            turn,
            reason: TurnEndReason::Interrupted,
        }),
        None,
        None,
    ));
    events
}

struct PendingCompactionCommand {
    id: CommandId,
    summary: Option<(SessionSeq, usize, u64)>,
    checkpoint: bool,
}

#[derive(Debug, Clone, Copy)]
struct PendingCall {
    turn: i64,
    step: i64,
    call_seq: Option<SessionSeq>,
}

/// A planned synthetic `tool/result`: data plus its optional source link.
#[derive(Debug, Clone)]
pub struct PlannedToolResult {
    /// The event payload.
    pub data: ToolResultData,
    /// `sourceEventSeqs` of the event (the recorded `tool/call`).
    pub source_event_seqs: Option<Vec<SessionSeq>>,
}

/// Track unanswered assistant tool requests from one session's committed
/// events. Observe from the start of the owned step and recover before the
/// step closes (`ToolCallRecovery` with the `interrupted` cause).
#[derive(Debug, Default)]
pub struct ToolCallRecovery {
    pending: Vec<(ToolCallId, PendingCall)>,
    last: Option<(SessionSeq, TimestampMs)>,
}

impl ToolCallRecovery {
    /// An empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Consume the next committed event; closed steps and turn boundaries
    /// discard pending requests.
    pub fn observe(&mut self, event: &SessionEvent) {
        self.last = Some((event.seq, event.time));
        match &event.kind {
            SessionEventKind::TurnStart(_)
            | SessionEventKind::TurnEnd(_)
            | SessionEventKind::StepEnd(_) => self.pending.clear(),
            SessionEventKind::AssistantMessage(data) => {
                for block in &data.message.content {
                    if let ContentBlock::ToolCall { id, .. } = block {
                        let entry = PendingCall {
                            turn: data.turn,
                            step: data.step,
                            call_seq: None,
                        };
                        match self.pending.iter_mut().find(|(call_id, _)| call_id == id) {
                            Some((_, slot)) => *slot = entry,
                            None => self.pending.push((id.clone(), entry)),
                        }
                    }
                }
            }
            SessionEventKind::ToolCall(data) => {
                if let Some((_, entry)) = self
                    .pending
                    .iter_mut()
                    .find(|(call_id, _)| *call_id == data.call_id)
                {
                    entry.call_seq = Some(event.seq);
                }
            }
            SessionEventKind::ToolResult(data) => {
                let call_id = &data.message.source.call_id;
                if matches!(
                    event.surface_op,
                    Some(dsh_protocol::events::SurfaceOp::Append(_))
                ) && let Some(position) = self.pending.iter().position(|(pending_id, entry)| {
                    pending_id == call_id && entry.turn == data.turn && entry.step == data.step
                }) {
                    self.pending.remove(position);
                }
            }
            _ => {}
        }
    }

    /// Build conservative error results in assistant order without changing
    /// tracked state (`results()`). Sequences follow the latest observed
    /// event; the caller commits them in order right after.
    pub fn results(&self) -> Vec<PlannedToolResult> {
        let Some((last_seq, _)) = self.last else {
            return Vec::new();
        };
        let mut seq = last_seq.0 + 1;
        let mut results = Vec::new();
        for (call_id, entry) in &self.pending {
            let started = entry.call_seq.is_some();
            let message = ToolResultMessage {
                role: ToolRole::Expected,
                id: MessageId::new(format!("interrupted-tool-result-{call_id}-{seq}")),
                content: vec![ContentBlock::Text {
                    text: if started {
                        INTERRUPTED_STARTED_TEXT.to_string()
                    } else {
                        INTERRUPTED_NOT_STARTED_TEXT.to_string()
                    },
                }],
                source: ToolMessageSource {
                    kind: dsh_protocol::message::ToolSourceKind::Expected,
                    call_id: call_id.clone(),
                },
                tool_call_id: call_id.clone(),
                is_error: Some(true),
            };
            let error = if started {
                ToolError {
                    name: "ToolOutcomeUnknownError".to_string(),
                    code: TOOL_OUTCOME_UNKNOWN.to_string(),
                    reason: None,
                }
            } else {
                ToolError {
                    name: "ToolNotStartedError".to_string(),
                    code: TOOL_NOT_STARTED.to_string(),
                    reason: None,
                }
            };
            results.push(PlannedToolResult {
                data: ToolResultData {
                    turn: entry.turn,
                    step: entry.step,
                    message,
                    error: Some(error),
                    meta: None,
                },
                source_event_seqs: entry.call_seq.map(|call_seq| vec![call_seq]),
            });
            seq += 1;
        }
        results
    }
}
