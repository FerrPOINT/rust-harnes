//! Durable admission state for the dynamic runtime-context snapshot
//! (`agent-loop/runtime-context.ts`).

use dsh_protocol::events::{SessionEvent, SessionEventKind, SurfaceOp};
use dsh_protocol::ids::{MessageId, SessionSeq};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use serde::{Deserialize, Serialize};

/// The `source.kind` this projection owns.
pub const RUNTIME_CONTEXT_SOURCE_KIND: &str = "runtime-context";

/// The snapshot written when every contribution disappeared (`CLEARED`).
pub const CLEARED_SNAPSHOT: &str = "<system-reminder>\nCurrent runtime context: none. Earlier \
     runtime-context snapshots no longer apply.\n</system-reminder>";

/// One named contribution of a runtime-context snapshot
/// (`ContextSnapshotSection`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnapshotSection {
    /// Contributing subsystem.
    pub name: String,
    /// Rendered text.
    pub text: String,
}

/// Whether one user message carries this projection's source kind.
pub fn is_runtime_context_message(message: &UserMessage) -> bool {
    matches!(&message.source, MessageSource::Unknown(value)
        if value.get("kind").and_then(serde_json::Value::as_str) == Some(RUNTIME_CONTEXT_SOURCE_KIND))
}

/// The structured contributions of an owned snapshot message, when present.
fn sections_of(message: &UserMessage) -> Option<Vec<ContextSnapshotSection>> {
    let MessageSource::Unknown(value) = &message.source else {
        return None;
    };
    if value.get("form").and_then(serde_json::Value::as_str) != Some("snapshot") {
        return None;
    }
    serde_json::from_value(value.get("sections")?.clone()).ok()
}

/// Last retained snapshot: `Never` before the first one, `Cleared` after a
/// replacement shadowed it.
#[derive(Debug, Clone, Default)]
pub enum RuntimeRetained {
    /// No snapshot was ever committed.
    #[default]
    Never,
    /// A snapshot is retained on the surface.
    Retained {
        /// Owning event seq.
        seq: SessionSeq,
        /// Its structured contributions, when recorded.
        sections: Option<Vec<ContextSnapshotSection>>,
    },
    /// A snapshot existed but was shadowed by a replacement.
    Cleared,
}

impl RuntimeRetained {
    /// Fold one committed event.
    pub fn apply(&mut self, event: &SessionEvent) {
        if let SessionEventKind::UserMessage(message) = &event.kind
            && is_runtime_context_message(message)
        {
            *self = Self::Retained {
                seq: event.seq,
                sections: sections_of(message),
            };
            return;
        }
        if let Self::Retained { seq, .. } = self
            && matches!(event.surface_op, Some(SurfaceOp::Replace(_)))
            && event
                .source_event_seqs
                .as_ref()
                .is_some_and(|sources| sources.contains(seq))
        {
            *self = Self::Cleared;
        }
    }
}

fn escape_reminder_closers(body: &str) -> String {
    let pattern = regex::Regex::new(r"(?i)</system-reminder\s*>")
        .unwrap_or_else(|_| unreachable!("static regex compiles"));
    pattern
        .replace_all(body, |caps: &regex::Captures<'_>| {
            format!("<\\{}", &caps[0][1..])
        })
        .into_owned()
}

/// Create an uncommitted reminder only when the retained value differs
/// (`RuntimeContextProjection.project`).
pub fn project_runtime_context(
    retained: &RuntimeRetained,
    sections: &[ContextSnapshotSection],
) -> Option<UserMessage> {
    let previous = match retained {
        RuntimeRetained::Never => None,
        RuntimeRetained::Retained { sections, .. } => sections.as_ref(),
        RuntimeRetained::Cleared => None,
    };
    let was_never = matches!(retained, RuntimeRetained::Never);
    if was_never && sections.is_empty() {
        return None;
    }
    if let Some(previous) = previous
        && serde_json::to_value(previous).ok() == serde_json::to_value(sections).ok()
    {
        return None;
    }
    let intro = if was_never {
        "The following information describes your current session:"
    } else {
        "The following information describes your current session. It replaces earlier versions \
         of this context, including any retained in conversation summaries."
    };
    let body = escape_reminder_closers(
        &sections
            .iter()
            .map(|section| section.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
    );
    let snapshot = if sections.is_empty() {
        CLEARED_SNAPSHOT.to_string()
    } else {
        format!("<system-reminder>\n{intro}\n\n{body}\n</system-reminder>")
    };
    Some(UserMessage {
        role: UserRole::Expected,
        id: MessageId::new(uuid::Uuid::new_v4().to_string()),
        content: vec![ContentBlock::Text { text: snapshot }],
        source: MessageSource::Unknown(serde_json::json!({
            "kind": RUNTIME_CONTEXT_SOURCE_KIND,
            "form": "snapshot",
            "sections": sections,
        })),
    })
}
