//! Compaction checkpoint source (`@deepseek-ai/dsh-compaction`
//! `checkpoint.ts`): the correlated constructor and predicate every backend
//! uses for its replacement user message.
//!
//! `MessageSource` is merge-extensible in the contract; the checkpoint source
//! is one such plugin kind, carried as the preserved-unknown variant.

use dsh_protocol::ids::{CommandId, CompactionId};
use dsh_protocol::message::MessageSource;

/// The `kind` tag of a compaction checkpoint message source
/// (`COMPACT_CHECKPOINT_MARKER`).
pub const COMPACT_CHECKPOINT_KIND: &str = "compact-checkpoint";

/// Create a checkpoint source correlated with one compaction transaction
/// (`compactCheckpointSource`).
pub fn compact_checkpoint_source(
    compaction_id: &CompactionId,
    source_command_id: Option<&CommandId>,
) -> MessageSource {
    let mut value = serde_json::json!({
        "kind": COMPACT_CHECKPOINT_KIND,
        "compactionId": compaction_id,
    });
    if let Some(command_id) = source_command_id {
        value["sourceCommandId"] = serde_json::json!(command_id);
    }
    MessageSource::Unknown(value)
}

/// Test whether a persisted message source identifies a compaction checkpoint
/// (`isCompactCheckpointSource`).
pub fn is_compact_checkpoint_source(source: &MessageSource) -> bool {
    let MessageSource::Unknown(value) = source else {
        return false;
    };
    value.get("kind").and_then(serde_json::Value::as_str) == Some(COMPACT_CHECKPOINT_KIND)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_correlated_source_and_recognizes_it() {
        let source =
            compact_checkpoint_source(&CompactionId::new("c-1"), Some(&CommandId::new("cmd-1")));
        assert!(is_compact_checkpoint_source(&source));
        let MessageSource::Unknown(value) = &source else {
            panic!("checkpoint source is a plugin-kind source");
        };
        assert_eq!(
            value,
            &serde_json::json!({
                "kind": "compact-checkpoint",
                "compactionId": "c-1",
                "sourceCommandId": "cmd-1",
            })
        );

        let without_command = compact_checkpoint_source(&CompactionId::new("c-2"), None);
        let MessageSource::Unknown(value) = &without_command else {
            panic!("checkpoint source is a plugin-kind source");
        };
        assert_eq!(value.get("sourceCommandId"), None);
        assert!(is_compact_checkpoint_source(&without_command));

        let user_source = MessageSource::User {
            client_time_zone: None,
            rpc_id: None,
        };
        assert!(!is_compact_checkpoint_source(&user_source));
    }
}
