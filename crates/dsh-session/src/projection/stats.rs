//! The `sessionStats` projection unit, ported from TS
//! `session-stats/projection.ts` (`stateVersion` 1): a pure fold of step
//! boundaries, embedded streams, tool pairs, and assembled assistant messages
//! into whole-log counts and wall times.
//!
//! `step/end` — not `assistant/message` — is the counted step event because it
//! is the step lifecycle authority. Model time is `step/start` →
//! `assistant/message`, first token is the first token delta and survives an
//! in-step `llm/retry`, decode spans first token → assembled message on steps
//! that also report output tokens, and tool time pairs `tool/call` →
//! `tool/result` by callId.

use std::collections::BTreeMap;

use dsh_protocol::events::{SessionEvent, SessionEventKind};
use dsh_protocol::llm::{AssistantStreamRecord, StreamChunk};
use serde::{Deserialize, Serialize};

use super::ProjectionError;

/// The TS unit's persisted-state version.
pub const STATE_VERSION: u32 = 1;

/// The open step's boundary facts; absent outside a step or after its message
/// assembled (TS `openStep`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenStep {
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
    /// `step/start` event time.
    pub start_time: i64,
    /// Recorded first-token time, when one has landed.
    pub first_token_time: Option<i64>,
}

/// Fold state: the whole-log totals plus the in-flight boundaries they accrue
/// from (TS `SessionStatsState`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionStatsState {
    /// Distinct turns with at least one closed step so far.
    pub turns: u64,
    /// Closed steps so far.
    pub steps: u64,
    /// Summed model wall time over message-assembling steps, ms.
    pub llm_ms: u64,
    /// Summed matched tool call→result wall time, ms.
    pub tool_ms: u64,
    /// Summed first-token latency over `ttft_steps`, ms.
    pub ttft_ms: u64,
    /// Steps carrying a recorded first token.
    pub ttft_steps: u64,
    /// Summed decode wall time over usage-reporting steps, ms.
    pub decode_ms: u64,
    /// Summed provider output tokens over the same steps.
    pub decode_tokens: u64,
    /// Turn of the last counted `step/end`.
    pub last_turn: Option<i64>,
    /// The open step's boundary facts.
    pub open_step: Option<OpenStep>,
    /// Dispatch times of tool calls whose result has not landed, by callId.
    pub pending_calls: BTreeMap<String, i64>,
}

/// The initial state before any event (TS `init`).
pub fn init() -> SessionStatsState {
    SessionStatsState::default()
}

/// Fold one typed v4 event (TS `apply`).
pub fn apply(
    state: SessionStatsState,
    event: &SessionEvent,
) -> Result<SessionStatsState, ProjectionError> {
    let mut state = state;
    match &event.kind {
        SessionEventKind::StepStart(data) => {
            state.open_step = Some(OpenStep {
                turn: data.turn,
                step: data.step,
                start_time: event.time.0,
                first_token_time: None,
            });
        }
        SessionEventKind::AssistantAttempt(data) => {
            let first = first_token_time(&data.stream);
            let Some(open) = &mut state.open_step else {
                return Ok(state);
            };
            if open.turn != data.turn || open.step != data.step {
                return Ok(state);
            }
            if open.first_token_time.is_none() && first.is_some() {
                open.first_token_time = first;
            }
        }
        SessionEventKind::AssistantMessage(data) => {
            let Some(open) = state.open_step.take() else {
                return Ok(state);
            };
            if open.turn != data.turn || open.step != data.step {
                state.open_step = Some(open);
                return Ok(state);
            }
            // One assembled message per step: closing the boundary means a
            // defensive duplicate cannot accrue twice.
            let first_token = open
                .first_token_time
                .or_else(|| first_token_time(&data.stream));
            state.llm_ms += (event.time.0 - open.start_time).max(0) as u64;
            if let Some(first) = first_token {
                state.ttft_ms += (first - open.start_time).max(0) as u64;
                state.ttft_steps += 1;
                // Provider-reported completion tokens, guarded like the TS
                // window fold guards node usage.
                if let Some(usage) = &data.usage
                    && usage.output_tokens >= 0
                {
                    state.decode_ms += (event.time.0 - first).max(0) as u64;
                    state.decode_tokens += usage.output_tokens as u64;
                }
            }
        }
        SessionEventKind::ToolCall(data) => {
            state
                .pending_calls
                .insert(data.call_id.as_str().to_string(), event.time.0);
        }
        SessionEventKind::ToolResult(data) => {
            let call_id = data.message.source.call_id.as_str();
            if let Some(dispatched) = state.pending_calls.remove(call_id) {
                state.tool_ms += (event.time.0 - dispatched).max(0) as u64;
            }
        }
        SessionEventKind::StepEnd(data) => {
            if state.last_turn != Some(data.turn) {
                state.turns += 1;
            }
            state.steps += 1;
            state.last_turn = Some(data.turn);
            state.open_step = None;
        }
        SessionEventKind::TurnEnd(_) => {
            // A call whose result never landed belongs to a cancelled or
            // failed turn; results always land within their turn, so drop the
            // leftovers instead of growing persisted state forever.
            state.pending_calls.clear();
        }
        _ => {}
    }
    Ok(state)
}

/// Time of the first token in one compact stream, per the TS `isTokenDelta`:
/// a non-empty text, reasoning, or Tool-call arguments fragment, and every
/// name-bearing Tool-call delta (TS `assistantStreamFirstTokenTime`, copied
/// here because its TS owner package is the separate `dsh-llm` crate — see
/// the crate README).
fn first_token_time(stream: &[AssistantStreamRecord]) -> Option<i64> {
    for record in stream {
        let time = match record {
            AssistantStreamRecord::Chunk { time, chunk } => {
                if is_token_delta(chunk) {
                    Some(*time)
                } else {
                    None
                }
            }
            AssistantStreamRecord::TextChunks {
                time0, dt, texts, ..
            }
            | AssistantStreamRecord::ReasoningChunks {
                time0, dt, texts, ..
            } => run_first_token_time(*time0, dt, texts),
            AssistantStreamRecord::ToolCallChunks {
                time0,
                dt,
                args,
                name,
                ..
            } => {
                // A name-bearing Tool-call run starts at its first member.
                if name.is_some() {
                    Some(*time0)
                } else {
                    run_first_token_time(*time0, dt, args)
                }
            }
        };
        if time.is_some() {
            return time;
        }
    }
    None
}

/// Whether one chunk carries the model's first output token for latency
/// measurement (TS `isTokenDelta`).
fn is_token_delta(chunk: &StreamChunk) -> bool {
    match chunk {
        StreamChunk::TextDelta { text, .. } | StreamChunk::ReasoningDelta { text, .. } => {
            !text.is_empty()
        }
        StreamChunk::ToolCallDelta {
            arguments_delta,
            name,
            ..
        } => !arguments_delta.is_empty() || name.is_some(),
        _ => false,
    }
}

/// Time of the first non-empty member of one packed run, with member times
/// reconstructed from `dt` gaps (TS `runFirstTokenTime` without the
/// name-bearing Tool-call shortcut).
fn run_first_token_time(time0: i64, dt: &[i64], fragments: &[String]) -> Option<i64> {
    let mut time = time0;
    for (index, fragment) in fragments.iter().enumerate() {
        if index > 0 {
            // TS reads `dt[index - 1]` with a blind cast; a shorter `dt` is
            // already a typed-contract violation, so a missing gap reads as 0
            // here instead of NaN there (README deviation).
            time += dt.get(index - 1).copied().unwrap_or(0);
        }
        if !fragment.is_empty() {
            return Some(time);
        }
    }
    None
}
