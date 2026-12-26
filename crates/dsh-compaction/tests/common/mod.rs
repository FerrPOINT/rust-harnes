//! Shared fixture helpers for the dsh-compaction golden tests.
//!
//! Golden rows are normalized (`contracts/NORMALIZATION.md`): event rows carry
//! no `seq`/`time` (restored as line-index-minus-one and `0`), and
//! `request/header` `data.header.tools` may be a `{{tools}}` placeholder or a
//! bare list of tool names (both normalized to `[]`). The header row is not
//! normalized.
//!
//! Snapshot scenario originals are located through the same convention as
//! dsh-snapshot-parity: `DSH_SNAPSHOTS_ROOT`, else a sibling
//! `deepseek-harness` checkout; a missing checkout skips with a message.

// Every integration test compiles this module independently; each test uses
// only the helpers it needs.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use dsh_protocol::events::{SessionEvent, SessionEventKind, SurfaceOp};
use dsh_protocol::ids::SessionSeq;
use dsh_protocol::message::Message;
use dsh_protocol::session::SessionRecord;
use serde_json::Value;

use dsh_compaction::surface::SurfaceNode;

/// Environment variable overriding the snapshot checkout location.
pub const SNAPSHOTS_ROOT_ENV: &str = "DSH_SNAPSHOTS_ROOT";

/// Why a snapshot scenario test skips.
#[derive(Debug)]
pub struct Skip {
    /// The human-readable reason (printed by the test).
    pub reason: String,
}

/// The repository's golden fixtures directory.
pub fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .expect("fixtures directory must exist")
}

/// The snapshot checkout root: `DSH_SNAPSHOTS_ROOT`, else the sibling
/// `deepseek-harness` checkout of this workspace.
pub fn snapshots_root() -> Result<PathBuf, Skip> {
    if let Some(root) = std::env::var_os(SNAPSHOTS_ROOT_ENV) {
        let root = PathBuf::from(root);
        return require_dir(root);
    }
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    if let Some(root) = workspace
        .and_then(|root| root.parent().map(|parent| parent.join("deepseek-harness")))
        .map(|checkout| checkout.join("snapshots"))
    {
        return require_dir(root);
    }
    Err(Skip {
        reason: format!(
            "no snapshot checkout: set {SNAPSHOTS_ROOT_ENV} or place a deepseek-harness checkout \
             next to the rust-harnes workspace"
        ),
    })
}

/// The `sdk/<scenario>/session.v4.jsonl` of a snapshot checkout.
pub fn snapshot_scenario_log(root: &Path, scenario: &str) -> Result<PathBuf, Skip> {
    let path = root.join("sdk").join(scenario).join("session.v4.jsonl");
    if path.is_file() {
        return Ok(path);
    }
    Err(Skip {
        reason: format!("scenario log {} is missing", path.display()),
    })
}

/// Load one snapshot scenario's events, or the skip reason.
pub fn snapshot_events(scenario: &str) -> Result<Vec<SessionEvent>, Skip> {
    let root = snapshots_root()?;
    let path = snapshot_scenario_log(&root, scenario)?;
    Ok(load_events(&path))
}

fn require_dir(root: PathBuf) -> Result<PathBuf, Skip> {
    if root.join("sdk").is_dir() {
        return Ok(root);
    }
    Err(Skip {
        reason: format!("{} is not a snapshot checkout (no sdk/)", root.display()),
    })
}

/// Applies the `contracts/NORMALIZATION.md` substitutions to one event row.
pub fn normalize_row(value: &mut Value, seq: u64) {
    {
        let object = value.as_object_mut().expect("row is an object");
        object.entry("seq").or_insert_with(|| seq.into());
        object.entry("time").or_insert_with(|| 0.into());
    }
    if value.get("type").and_then(Value::as_str) == Some("request/header")
        && let Some(tools) = value.pointer_mut("/data/header/tools")
    {
        let is_placeholder = matches!(tools, Value::String(_));
        let is_name_list =
            matches!(tools, Value::Array(items) if items.iter().all(Value::is_string));
        if is_placeholder || is_name_list {
            *tools = Value::Array(Vec::new());
        }
    }
}

/// Parse one golden session log into its normalized events (plugin records
/// and the header row are skipped).
pub fn load_events(path: &Path) -> Vec<SessionEvent> {
    let text = std::fs::read_to_string(path).expect("fixture file is readable");
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
        .filter_map(|(index, line)| {
            let mut value: Value = serde_json::from_str(line).expect("fixture row is valid JSON");
            if value.get("type").and_then(Value::as_str) == Some("session") {
                return None;
            }
            normalize_row(&mut value, index.saturating_sub(1) as u64);
            let normalized = serde_json::to_string(&value).expect("normalized row serializes");
            match dsh_protocol::parse_session_record(&normalized)
                .unwrap_or_else(|error| panic!("{}:{}: {error}", path.display(), index + 1))
            {
                SessionRecord::Event(event) => Some(*event),
                SessionRecord::Header(_) | SessionRecord::Extension(_) => None,
            }
        })
        .collect()
}

/// The message one surface event projects (`deriveEventMessage`).
fn event_message(event: &SessionEvent) -> Option<Message> {
    match &event.kind {
        SessionEventKind::SystemMessage(data) => Some(Message::System(data.message.clone())),
        SessionEventKind::DeveloperMessage(data) => Some(Message::Developer(data.message.clone())),
        SessionEventKind::UserMessage(message) => Some(Message::User(message.clone())),
        SessionEventKind::AssistantMessage(data) => Some(Message::Assistant(data.message.clone())),
        SessionEventKind::ToolResult(data) => Some(Message::Tool(data.message.clone())),
        _ => None,
    }
}

/// Fold the surface over the events with `seq < stop_seq` (`session-store`
/// surface fold over a prefix: the state a pre-compaction decision sees).
pub fn surface_before(events: &[SessionEvent], stop_seq: SessionSeq) -> Vec<SurfaceNode> {
    fold_surface(events.iter().filter(|event| event.seq < stop_seq))
}

/// Fold the complete surface of one log.
pub fn surface(events: &[SessionEvent]) -> Vec<SurfaceNode> {
    fold_surface(events.iter())
}

fn fold_surface<'a>(events: impl Iterator<Item = &'a SessionEvent>) -> Vec<SurfaceNode> {
    let mut nodes: Vec<SurfaceNode> = Vec::new();
    for event in events {
        let Some(op) = &event.surface_op else {
            continue;
        };
        let message = event_message(event).expect("surface event projects a message");
        match op {
            SurfaceOp::Append(_) => nodes.push(SurfaceNode::new(event.seq, message)),
            SurfaceOp::Replace(replace) => {
                let start = nodes
                    .iter()
                    .position(|node| node.seq == replace.start_seq)
                    .expect("replace start on surface");
                let end = nodes
                    .iter()
                    .position(|node| node.seq == replace.end_seq)
                    .expect("replace end on surface");
                nodes.splice(start..=end, [SurfaceNode::new(event.seq, message)]);
            }
        }
    }
    nodes
}
