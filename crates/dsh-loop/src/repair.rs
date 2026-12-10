//! Pending tool-result recovery for a failed live step
//! (`session/repair.ts` `ToolCallRecovery`, interrupted cause only; fork-seed
//! closers belong to the future fork port).

use dsh_protocol::events::{SessionEvent, SessionEventKind, ToolError, ToolResultData};
use dsh_protocol::ids::{MessageId, SessionSeq, TimestampMs, ToolCallId};
use dsh_protocol::message::{ContentBlock, ToolMessageSource, ToolResultMessage, ToolRole};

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
