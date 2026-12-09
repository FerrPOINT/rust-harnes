//! The `turnOutline` projection unit, ported from TS
//! `session-turn-outline/projection.ts` (`stateVersion` 2): a pure fold of
//! `turn/start` boundaries, first human prompts, and final assistant responses
//! into the whole-log turn outline the chat rail renders.
//!
//! `turn/start` — not the prompt `user/message` — anchors each entry because
//! its seq is the load-through target for a jump. Previews mirror the rail's
//! loaded-turn previews (space-joined text blocks, collapsed whitespace, an
//! ellipsis when clipped).

use dsh_protocol::events::{SessionEvent, SessionEventKind};
use dsh_protocol::ids::SessionSeq;
use dsh_protocol::message::{ContentBlock, MessageSource};
use serde::{Deserialize, Serialize};

use super::ProjectionError;

/// Prompt budget: one rail-card line, ASCII worst case included (TS
/// `PROMPT_PREVIEW_LIMIT`).
pub const PROMPT_PREVIEW_LIMIT: usize = 50;

/// Response budget: three rail-card lines (TS `RESPONSE_PREVIEW_LIMIT`).
pub const RESPONSE_PREVIEW_LIMIT: usize = 120;

/// The TS unit's persisted-state version.
pub const STATE_VERSION: u32 = 2;

/// One outline entry of a turn (TS `TurnOutlineEntry`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnOutlineEntry {
    /// Turn number.
    pub turn: i64,
    /// Seq of the anchoring `turn/start` event.
    pub seq: SessionSeq,
    /// Prompt preview (budget [`PROMPT_PREVIEW_LIMIT`]).
    pub prompt: String,
    /// Response preview (budget [`RESPONSE_PREVIEW_LIMIT`]).
    pub response: String,
}

/// Fold state: committed entries plus the newest response draft (TS
/// `TurnOutlineState`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TurnOutlineState {
    /// Committed turn entries, strictly increasing by turn.
    pub turns: Vec<TurnOutlineEntry>,
    /// Newest text-bearing assistant-message preview; commits at `turn/end`.
    pub draft: String,
}

/// The initial state before any event (TS `init`).
pub fn init() -> TurnOutlineState {
    TurnOutlineState::default()
}

/// Fold one typed v4 event (TS `apply`).
pub fn apply(
    state: TurnOutlineState,
    event: &SessionEvent,
) -> Result<TurnOutlineState, ProjectionError> {
    let mut state = state;
    match &event.kind {
        SessionEventKind::TurnStart(data) => {
            // Order guard: a boundary that does not advance the turn number
            // keeps the outline sorted, and a retried turn's previews land on
            // the standing entry.
            let last_turn = state.turns.last().map(|entry| entry.turn);
            if last_turn.is_none_or(|turn| data.turn > turn) {
                state.turns.push(TurnOutlineEntry {
                    turn: data.turn,
                    seq: event.seq,
                    prompt: String::new(),
                    response: String::new(),
                });
                state.draft = String::new();
            }
        }
        SessionEventKind::UserMessage(message) => {
            // Only the newest turn can still be waiting for its opening human
            // prompt; later human messages in the same turn (steering) keep
            // the first preview.
            if !matches!(message.source, MessageSource::User { .. }) {
                return Ok(state);
            }
            let Some(last) = state.turns.last_mut() else {
                return Ok(state);
            };
            if !last.prompt.is_empty() {
                return Ok(state);
            }
            let prompt = preview(&message.content, PROMPT_PREVIEW_LIMIT);
            if !prompt.is_empty() {
                last.prompt = prompt;
            }
        }
        SessionEventKind::AssistantMessage(data) => {
            // Newest text-bearing message wins; the buffer commits at turn/end.
            let draft = preview(&data.message.content, RESPONSE_PREVIEW_LIMIT);
            if !draft.is_empty() && draft != state.draft {
                state.draft = draft;
            }
        }
        SessionEventKind::TurnEnd(_) => {
            if state.draft.is_empty() {
                return Ok(state);
            }
            let draft = std::mem::take(&mut state.draft);
            if let Some(last) = state.turns.last_mut()
                && last.response != draft
            {
                last.response = draft;
            }
        }
        _ => {}
    }
    Ok(state)
}

/// Space-join text blocks, collapse whitespace, and cap at `limit` with a
/// trailing ellipsis when clipped (TS `preview`).
fn preview(content: &[ContentBlock], limit: usize) -> String {
    let mut text = String::new();
    let mut unread = false;
    for block in content {
        let ContentBlock::Text { text: block_text } = block else {
            continue;
        };
        if utf16_len(&text) >= limit * 2 {
            unread = true;
            break;
        }
        // Per-block bound: the fold runs on every message event, so a single
        // multi-megabyte block must not be concatenated whole for a preview
        // this short.
        let chunk = clip_utf16(block_text, limit * 2);
        if text.is_empty() {
            text.push_str(chunk);
        } else {
            text.push(' ');
            text.push_str(chunk);
        }
        if chunk.len() != block_text.len() {
            unread = true;
            break;
        }
    }
    let normalized = collapse_whitespace(&text);
    if utf16_len(&normalized) > limit - 1 {
        let clipped = clip_utf16(&normalized, limit - 1);
        format!("{}…", trim_js_end(clipped))
    } else if unread {
        format!("{normalized}…")
    } else {
        normalized
    }
}

/// Length in UTF-16 code units (JS `String.prototype.length`).
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Slice at a char boundary not past `max_units` UTF-16 code units. TS slices
/// UTF-16 units directly and may cut inside a surrogate pair; this port keeps
/// whole chars (README deviation).
fn clip_utf16(text: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (index, ch) in text.char_indices() {
        if units + ch.len_utf16() > max_units {
            return &text[..index];
        }
        units += ch.len_utf16();
    }
    text
}

/// The JS `\s` character set (TS regex semantics), including U+FEFF.
fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\x0b' | '\x0c' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `text.replace(/\s+/g, ' ').trim()` over the JS whitespace set.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut started = false;
    let mut in_whitespace = false;
    for ch in text.chars() {
        if is_js_whitespace(ch) {
            if started && !in_whitespace {
                out.push(' ');
                in_whitespace = true;
            }
        } else {
            out.push(ch);
            started = true;
            in_whitespace = false;
        }
    }
    if in_whitespace {
        // The trailing run collapsed to a single pushed space.
        out.pop();
    }
    out
}

/// JS `String.prototype.trimEnd` over the JS whitespace set.
fn trim_js_end(text: &str) -> &str {
    text.trim_end_matches(is_js_whitespace)
}
