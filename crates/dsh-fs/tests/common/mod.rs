//! Shared helpers for the dsh-fs test suite: workspace seeding, the golden
//! `tool/result` loader with `{{cwd}}` substitution, and the envelope
//! comparison every golden test performs.

// Each test binary links this module separately; not every binary uses every
// helper.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use dsh_protocol::events::{SessionEventKind, ToolResultData};
use dsh_protocol::ids::ToolCallId;
use dsh_protocol::session::{SessionRecord, parse_session_record};
use dsh_tools::ToolExecutionResult;
use serde_json::Value;

/// Environment variable overriding the snapshot checkout location.
pub const SNAPSHOTS_ROOT_ENV: &str = "DSH_SNAPSHOTS_ROOT";

/// Why a scenario test skips.
pub struct Skip {
    /// The human-readable reason (printed by the test).
    pub reason: String,
}

/// The snapshot checkout root: `DSH_SNAPSHOTS_ROOT`, else the sibling
/// `deepseek-harness` checkout of this workspace.
pub fn snapshots_root() -> Result<PathBuf, Skip> {
    let root = std::env::var_os(SNAPSHOTS_ROOT_ENV)
        .map(PathBuf::from)
        .or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .map(|workspace| workspace.join("deepseek-harness").join("snapshots"))
        });
    match root {
        Some(root) if root.join("session").is_dir() => Ok(root),
        Some(root) => Err(Skip {
            reason: format!("{} has no session/ corpus", root.display()),
        }),
        None => Err(Skip {
            reason: format!(
                "no snapshot checkout: set {SNAPSHOTS_ROOT_ENV} or place a deepseek-harness checkout \
                 next to the rust-harnes workspace"
            ),
        }),
    }
}

/// Seed one workspace file (creating parent directories).
pub fn seed(workspace: &Path, relative: &str, content: &str) {
    let path = workspace.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("seed directory is creatable");
    }
    fs::write(path, content).expect("seed file is writable");
}

/// Replace the `{{cwd}}` token with the workspace display root everywhere in
/// the fixture row (message text, meta values, error payloads).
fn substitute_tokens(value: &mut Value, root_display: &str) {
    match value {
        Value::String(text) => *text = text.replace("{{cwd}}", root_display),
        Value::Array(items) => {
            for item in items {
                substitute_tokens(item, root_display);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                substitute_tokens(item, root_display);
            }
        }
        _ => {}
    }
}

/// The `tool/result` payload of the fixture row answering `call_id`, with
/// `{{cwd}}` resolved against the test workspace root.
pub fn golden_tool_result(path: &Path, call_id: &str, root_display: &str) -> ToolResultData {
    let text = fs::read_to_string(path).expect("fixture file is readable");
    let (index, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("\"tool/result\"") && line.contains(call_id))
        .unwrap_or_else(|| panic!("{}: no tool/result row for {call_id}", path.display()));
    let mut value: Value = serde_json::from_str(line).expect("fixture line is valid JSON");
    substitute_tokens(&mut value, root_display);
    let object = value.as_object_mut().expect("a row is an object");
    object
        .entry("seq")
        .or_insert_with(|| Value::from(index as u64));
    object.entry("time").or_insert_with(|| Value::from(0));
    let normalized = serde_json::to_string(&value).expect("normalized row serializes");
    let record = parse_session_record(&normalized)
        .unwrap_or_else(|error| panic!("{}: failed to parse: {error}", path.display()));
    match record {
        SessionRecord::Event(event) => match event.kind {
            SessionEventKind::ToolResult(data) => data,
            other => panic!("{}: expected tool/result, got {other:?}", path.display()),
        },
        other => panic!("{}: expected an event row, got {other:?}", path.display()),
    }
}

/// The durable projection of `result` equals the golden payload: the message
/// (with the writer-assigned id from the golden row), the structured error,
/// and the metadata.
pub fn assert_golden_envelope(
    golden: &ToolResultData,
    result: &ToolExecutionResult,
    call_id: &str,
) {
    let message = result.to_result_message(&ToolCallId::new(call_id), golden.message.id.clone());
    assert_eq!(
        serde_json::to_value(&golden.message).expect("golden message serializes"),
        serde_json::to_value(&message).expect("message serializes"),
    );
    assert_eq!(golden.error, result.error_info().cloned());
    assert_eq!(golden.meta.as_ref(), result.meta());
}

/// The model-facing text of a result (exactly one text block in this crate's
/// golden corpus).
pub fn result_text(result: &ToolExecutionResult) -> String {
    let blocks = result.content();
    assert_eq!(blocks.len(), 1, "the golden corpus records one text block");
    match &blocks[0] {
        dsh_protocol::message::ContentBlock::Text { text } => text.clone(),
        other => panic!("expected a text block, got {other:?}"),
    }
}

/// Replace the locator of a `... stored at: <locator>. ...` spill footer with
/// a token, so random spill directories compare equal across runs.
pub fn normalize_stored_at(text: &str, marker: &str) -> String {
    let Some(start) = text.find(marker) else {
        return text.to_string();
    };
    let head = &text[..start + marker.len()];
    let tail = &text[start + marker.len()..];
    let Some(end) = tail.find(' ') else {
        return text.to_string();
    };
    format!("{head}{{{{{marker}}}}}{}", &tail[end..])
}
