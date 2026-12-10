//! Deterministic session-title fallback (`session-title/normalize.ts` and the
//! `ensureFallback` path of `session-title/index.ts`).
//!
//! Deviation from TS: the TS service appends the fallback from a deferred
//! task whose exact landing is timing-dependent; this port appends it from a
//! session-event observer the first time a `request/context` commits with a
//! pending fallback, which reproduces the golden trace deterministically
//! (after `request/context`, before the next `assistant/message`).

use std::sync::{Arc, Mutex};

use dsh_events::Subscription;
use dsh_events::domains;
use dsh_protocol::events::{SessionEvent, SessionEventKind, SessionTitleData, SessionTitleSource};
use dsh_protocol::ids::SessionSeq;
use dsh_protocol::message::{ContentBlock, MessageSource};

use crate::session::LoopSession;

/// Fallback title limits (`fallbackMaxWords` / `fallbackMaxBytes`).
#[derive(Debug, Clone, Copy)]
pub struct FallbackTitleConfig {
    /// Maximum whitespace-delimited words.
    pub max_words: usize,
    /// Maximum UTF-8 bytes.
    pub max_bytes: usize,
}

impl Default for FallbackTitleConfig {
    fn default() -> Self {
        Self {
            max_words: 5,
            max_bytes: 40,
        }
    }
}

fn strip_patterns() -> Vec<regex::Regex> {
    [
        // OSC sequences (no look-around: the body is non-BEL/non-ESC chars
        // plus ESC followed by anything but the ST backslash).
        r"(?:\x1B\]|\x9D)(?:[^\x07\x1B]|\x1B[^\x5C])*(?:\x07|\x1B\\|$)",
        // CSI sequences.
        r"(?:\x1B\[|\x9B)[0-?]*[ -/]*[@-~]",
        // Remaining ESC initiators.
        r"\x1B[@-_]",
        // C0/C1 controls except tab/newline/carriage return handling below.
        r"[\x00-\x08\x0B\x0C\x0E-\x1F\x7F-\x9F]",
        // Directional and zero-width marks.
        "[\u{200B}\u{200E}\u{200F}\u{202A}-\u{202E}\u{2060}-\u{2064}\u{2066}-\u{206F}\u{FEFF}]",
    ]
    .iter()
    .map(|pattern| {
        regex::Regex::new(pattern).unwrap_or_else(|error| unreachable!("static regex: {error}"))
    })
    .collect()
}

/// Strip escape sequences, controls, and directional marks; collapse
/// whitespace (`normalizeSessionTitle`'s cleaning half).
pub fn clean_title_text(text: &str) -> String {
    let mut cleaned = text.to_string();
    for pattern in strip_patterns() {
        cleaned = pattern.replace_all(&cleaned, "").into_owned();
    }
    let whitespace =
        regex::Regex::new(r"\s+").unwrap_or_else(|error| unreachable!("static regex: {error}"));
    whitespace.replace_all(&cleaned, " ").trim().to_string()
}

/// Code-point prefix fitting a UTF-8 byte budget (`truncateTitleUtf8`).
pub fn truncate_title_utf8(text: &str, max_bytes: usize) -> String {
    let mut end = text.len();
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        let width = ch.len_utf8();
        if used + width > max_bytes {
            end = index;
            break;
        }
        used += width;
    }
    text[..end].to_string()
}

/// First words of cleaned text within the byte budget
/// (`fallbackSessionTitle`).
pub fn fallback_session_title(text: &str, config: FallbackTitleConfig) -> String {
    let cleaned = clean_title_text(text);
    let words: Vec<&str> = cleaned
        .split(' ')
        .filter(|word| !word.is_empty())
        .take(config.max_words)
        .collect();
    truncate_title_utf8(&words.join(" "), config.max_bytes)
        .trim_end()
        .to_string()
}

/// Extract the title-relevant text of a user-authored message
/// (`sessionTitleUserMessageOf`): text blocks joined with `\n`, normalized
/// non-empty.
fn title_user_text(event: &SessionEvent) -> Option<String> {
    let SessionEventKind::UserMessage(message) = &event.kind else {
        return None;
    };
    if !matches!(message.source, MessageSource::User { .. }) {
        return None;
    }
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!clean_title_text(&text).is_empty()).then_some(text)
}

/// Install the fallback-title observer: the first eligible user message arms
/// it, and the first `request/context` thereafter commits it.
pub fn install_fallback_title(
    session: &LoopSession,
    config: FallbackTitleConfig,
) -> Subscription<domains::Session> {
    let pending: Arc<Mutex<Option<(SessionSeq, String)>>> = Arc::new(Mutex::new(None));
    let session = session.clone();
    session.clone().bus().on_fn(move |event| {
        let session = session.clone();
        let pending = Arc::clone(&pending);
        Box::pin(async move {
            match &event.kind {
                SessionEventKind::UserMessage(_) => {
                    let has_title = session.state().await.title.is_some();
                    let mut guard = pending.lock().unwrap_or_else(|p| p.into_inner());
                    if !has_title
                        && guard.is_none()
                        && let Some(text) = title_user_text(event)
                    {
                        *guard = Some((event.seq, text));
                    }
                }
                SessionEventKind::RequestContext(_) => {
                    let armed = {
                        let mut guard = pending.lock().unwrap_or_else(|p| p.into_inner());
                        guard.take()
                    };
                    if let Some((seq, text)) = armed
                        && session.state().await.title.is_none()
                    {
                        let title = fallback_session_title(&text, config);
                        if !title.is_empty() {
                            session
                                .append(
                                    SessionEventKind::SessionTitle(SessionTitleData {
                                        title,
                                        message_seqs: vec![seq],
                                        source: SessionTitleSource::Fallback,
                                    }),
                                    None,
                                    None,
                                )
                                .await?;
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        })
    })
}
