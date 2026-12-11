//! Shared helpers for the dsh-todo-plan-goal test suite: an in-memory
//! session log, the session-fixture JSONL loader with golden row extraction,
//! and a pipeline runner bound to one agent scope.

// Each test binary links this module separately; not every binary uses every
// helper.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use dsh_protocol::events::{GoalPhase, SessionEvent, SessionEventKind, ToolResultData};
use dsh_protocol::ids::{MessageId, SessionSeq, TimestampMs, ToolCallId};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_protocol::session::{SessionRecord, parse_session_record};
use dsh_todo_plan_goal::{
    GET_GOAL_TOOL, GoalActivation, SessionLog, SessionLogError, TodoPlanGoalTools, ToolsConfig,
    UPDATE_GOAL_TOOL, fold_goal,
};
use dsh_tools::{ScopeId, ToolExecutionInput, ToolExecutionResult, ToolPipeline, ToolRegistry};
use serde_json::{Value, json};

/// Environment variable overriding the snapshot checkout location.
pub const SNAPSHOTS_ROOT_ENV: &str = "DSH_SNAPSHOTS_ROOT";

/// The wall-clock time the goal-rounds golden corpus is frozen at
/// (`2026-10-16T00:00:00Z`).
pub const GOAL_ROUNDS_TIME: i64 = 1_792_108_800_000;

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// The golden fixtures committed in this repository.
pub fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .expect("fixtures directory must exist")
}

/// Why a snapshot-corpus test skips.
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
        Some(root) if root.join("sdk").is_dir() => Ok(root),
        Some(root) => Err(Skip {
            reason: format!("{} has no sdk/ corpus", root.display()),
        }),
        None => Err(Skip {
            reason: format!(
                "no snapshot checkout: set {SNAPSHOTS_ROOT_ENV} or place a deepseek-harness \
                 checkout next to the rust-harnes workspace"
            ),
        }),
    }
}

/// Reverses the fixture-only `request/header` tools placeholder, as
/// `contracts/NORMALIZATION.md` requires: `{{tools}}` and bare tool-name
/// lists become a real `[]` so the typed gate admits the row.
fn denormalize_row(value: &mut Value) {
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

/// Parse one fixture line into a session record, restoring the golden
/// seq/time and reversing the tools placeholder.
fn parse_row(path: &Path, index: usize, line: &str) -> Option<SessionRecord> {
    let mut value: Value = serde_json::from_str(line).expect("fixture line is valid JSON");
    if value.get("type").and_then(Value::as_str) == Some("session") {
        return None;
    }
    let object = value.as_object_mut().expect("a row is an object");
    object
        .entry("seq")
        .or_insert_with(|| Value::from(index as u64));
    object.entry("time").or_insert_with(|| Value::from(0));
    denormalize_row(&mut value);
    let normalized = serde_json::to_string(&value).expect("normalized row serializes");
    Some(
        parse_session_record(&normalized)
            .unwrap_or_else(|error| panic!("{}: line {}: {error}", path.display(), index + 1)),
    )
}

/// The committed events of one session log, in order. `seq` follows the
/// golden convention (the zero-based line index of the file); rows without
/// `time` read as 0. The header row is validated and skipped.
pub fn load_events(path: &Path) -> Vec<SessionEvent> {
    let text = fs::read_to_string(path).expect("fixture file is readable");
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_row(path, index, line) {
            None => {}
            Some(SessionRecord::Event(event)) => events.push(*event),
            Some(other) => panic!(
                "{}: line {}: expected an event row, got {other:?}",
                path.display(),
                index + 1
            ),
        }
    }
    events
}

/// The first event row whose serialized type tag and raw line contain the
/// markers (e.g. `"\"type\":\"tool/call\""` and a call id).
pub fn golden_event(path: &Path, type_tag: &str, marker: &str) -> SessionEvent {
    let text = fs::read_to_string(path).expect("fixture file is readable");
    let (index, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(type_tag) && line.contains(marker))
        .unwrap_or_else(|| panic!("{}: no {type_tag} row containing {marker}", path.display()));
    match parse_row(path, index, line) {
        Some(SessionRecord::Event(event)) => *event,
        other => panic!(
            "{}: line {}: expected an event row, got {other:?}",
            path.display(),
            index + 1
        ),
    }
}

/// The `tool/result` payload of the fixture row answering `call_id`.
pub fn golden_tool_result(path: &Path, call_id: &str) -> ToolResultData {
    match golden_event(path, "\"type\":\"tool/result\"", call_id).kind {
        SessionEventKind::ToolResult(data) => data,
        other => panic!("{}: expected tool/result, got {other:?}", path.display()),
    }
}

/// The parsed model arguments of the `tool/call` fixture row `call_id`.
pub fn golden_tool_call(path: &Path, call_id: &str) -> (String, Value) {
    match golden_event(path, "\"type\":\"tool/call\"", call_id).kind {
        SessionEventKind::ToolCall(data) => {
            let arguments =
                serde_json::from_str(&data.arguments).expect("tool/call arguments are valid JSON");
            (data.name, arguments)
        }
        other => panic!("{}: expected tool/call, got {other:?}", path.display()),
    }
}

/// The durable projection of `result` equals the golden payload: the message
/// (with the writer-assigned id from the golden row), the structured error,
/// and the metadata.
pub fn assert_golden_envelope(golden: &ToolResultData, result: &ToolExecutionResult) {
    let message = result.to_result_message(
        &ToolCallId::new(golden.message.tool_call_id.as_str()),
        golden.message.id.clone(),
    );
    assert_eq!(
        serde_json::to_value(&golden.message).expect("golden message serializes"),
        serde_json::to_value(&message).expect("message serializes"),
    );
    assert_eq!(golden.error, result.error_info().cloned());
    assert_eq!(golden.meta.as_ref(), result.meta());
}

/// The concatenated text of all text blocks of a result.
pub fn text_of(result: &ToolExecutionResult) -> String {
    result
        .content()
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// In-memory session log: seeds replay fixture history; appends continue the
/// dense sequence with a zero timestamp.
pub struct MemLog {
    events: Mutex<Vec<SessionEvent>>,
}

impl MemLog {
    pub fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    /// Replace the log with already-committed events (fixture replay).
    pub fn seed(&self, events: Vec<SessionEvent>) {
        *lock(&self.events) = events;
    }

    /// Append already-committed events after the current tail.
    pub fn extend(&self, events: impl IntoIterator<Item = SessionEvent>) {
        lock(&self.events).extend(events);
    }

    /// The committed events so far.
    pub fn snapshot(&self) -> Vec<SessionEvent> {
        lock(&self.events).clone()
    }
}

impl Default for MemLog {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SessionLog for MemLog {
    async fn append(&self, kind: SessionEventKind) -> Result<SessionEvent, SessionLogError> {
        let mut events = lock(&self.events);
        let seq = events.last().map(|event| event.seq.0 + 1).unwrap_or(0);
        let event = SessionEvent {
            seq: SessionSeq(seq),
            time: TimestampMs(0),
            ignorable: None,
            surface_op: None,
            source_event_seqs: None,
            kind,
        };
        events.push(event.clone());
        Ok(event)
    }

    async fn events(&self) -> Result<Vec<SessionEvent>, SessionLogError> {
        Ok(lock(&self.events).clone())
    }
}

/// A registry with one agent scope, running calls through the pipeline.
pub struct Rig {
    pub registry: ToolRegistry,
    pub scope: ScopeId,
}

impl Rig {
    pub fn new() -> Self {
        let registry = ToolRegistry::new();
        let scope = registry.new_scope(None).expect("root scope is creatable");
        Self { registry, scope }
    }

    /// Run one call on behalf of the agent scope.
    pub async fn run(&self, call_id: &str, name: &str, arguments: Value) -> ToolExecutionResult {
        self.run_as(Some(self.scope), call_id, name, arguments)
            .await
    }

    /// Run one call without an agent scope.
    pub async fn run_agentless(
        &self,
        call_id: &str,
        name: &str,
        arguments: Value,
    ) -> ToolExecutionResult {
        self.run_as(None, call_id, name, arguments).await
    }

    async fn run_as(
        &self,
        agent: Option<ScopeId>,
        call_id: &str,
        name: &str,
        arguments: Value,
    ) -> ToolExecutionResult {
        let pipeline = ToolPipeline::new(&self.registry);
        let mut input = ToolExecutionInput::new(ToolCallId::new(call_id), name, arguments);
        input.agent = agent;
        pipeline.run(input).await
    }
}

impl Default for Rig {
    fn default() -> Self {
        Self::new()
    }
}

/// A `turn/start` kind.
pub fn turn_start(turn: i64) -> SessionEventKind {
    SessionEventKind::TurnStart(dsh_protocol::events::TurnStartData { turn })
}

/// A `user/message` kind with one text block and the given source.
pub fn user_message(id: &str, text: &str, source: MessageSource) -> SessionEventKind {
    SessionEventKind::UserMessage(UserMessage {
        role: UserRole::default(),
        id: MessageId::new(id),
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        source,
    })
}

/// A direct human `user/message` kind.
pub fn human_message(id: &str, text: &str) -> SessionEventKind {
    user_message(
        id,
        text,
        MessageSource::User {
            client_time_zone: None,
            rpc_id: None,
        },
    )
}

/// A goal-round `user/message` kind (TS `GoalMessageSource`).
pub fn goal_round_message(id: &str, goal_id: &str, revision: i64, round: i64) -> SessionEventKind {
    user_message(
        id,
        &format!("goal round {round}"),
        MessageSource::Unknown(json!({
            "kind": "goal",
            "goalId": goal_id,
            "revision": revision,
            "round": round,
        })),
    )
}

/// Index, name, and parsed arguments of the `tool/call` event `call_id`.
pub fn find_tool_call(events: &[SessionEvent], call_id: &str) -> (usize, String, Value) {
    events
        .iter()
        .enumerate()
        .find_map(|(index, event)| match &event.kind {
            SessionEventKind::ToolCall(data) if data.call_id.as_str() == call_id => Some((
                index,
                data.name.clone(),
                serde_json::from_str(&data.arguments).expect("tool/call arguments are valid JSON"),
            )),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool/call {call_id}"))
}

/// Replay the recorded goal-rounds scenario (`sdk/goal-rounds`) against the
/// real capability stack: seed the committed history, run `get_goal` and
/// `update_goal` through the pipeline at the fixed recorded time, and compare
/// every model-visible and durable output with the golden rows — the
/// `tool/result` envelopes, the committed `goal/change`, and the deferred
/// wrap-up context.
pub async fn replay_goal_rounds(path: &Path) {
    let events = load_events(path);

    // The recorded log folds to the completed goal after two admitted rounds.
    let projection = fold_goal(&events)
        .expect("the recorded goal history folds")
        .expect("the recorded run leaves a current goal");
    assert_eq!(projection.goal.id.as_str(), "{{id:1}}");
    assert_eq!(projection.goal.revision, 2);
    assert_eq!(projection.goal.phase, GoalPhase::Complete);
    assert_eq!(projection.rounds_started, 2);
    assert_eq!(projection.created_at, GOAL_ROUNDS_TIME);
    assert_eq!(projection.updated_at, GOAL_ROUNDS_TIME);

    let (get_index, get_name, get_args) = find_tool_call(&events, "commands-tool-2");
    assert_eq!(get_name, GET_GOAL_TOOL);
    let (update_index, update_name, update_args) = find_tool_call(&events, "commands-tool-3");
    assert_eq!(update_name, UPDATE_GOAL_TOOL);

    // Seed the history up to the `get_goal` call; the recorded run had the
    // continuation armed through the goal round.
    let log = Arc::new(MemLog::new());
    log.seed(events[..get_index].to_vec());
    let rig = Rig::new();
    let tools = TodoPlanGoalTools::new(
        log.clone(),
        Arc::new(|| GOAL_ROUNDS_TIME),
        None,
        ToolsConfig::default(),
    )
    .expect("the capabilities build");
    let _registrations = tools.register(&rig.registry, None).expect("tools register");
    tools.goals().set_activation(GoalActivation::Armed);

    let result = rig.run("commands-tool-2", GET_GOAL_TOOL, get_args).await;
    assert!(!result.is_error());
    assert_golden_envelope(&golden_tool_result(path, "commands-tool-2"), &result);

    // The intermediate model step committed no goal-relevant state.
    log.extend(events[get_index + 1..update_index].iter().cloned());

    let result = rig
        .run("commands-tool-3", UPDATE_GOAL_TOOL, update_args)
        .await;
    assert!(!result.is_error());
    assert_golden_envelope(&golden_tool_result(path, "commands-tool-3"), &result);
    assert_eq!(tools.goals().activation(), GoalActivation::Disarmed);

    // The committed completion is identical to the golden `goal/change` row.
    let golden_change = golden_event(
        path,
        "\"type\":\"goal/change\"",
        "\"operation\":\"complete\"",
    );
    assert_eq!(
        log.snapshot().last().expect("the completion commits").kind,
        golden_change.kind
    );

    // The deferred wrap-up context equals the golden notice (content and
    // source; the message id belongs to the writer).
    let golden_notice = golden_event(path, "\"type\":\"user/message\"", "\"tool-goal\"");
    let SessionEventKind::UserMessage(golden_message) = golden_notice.kind else {
        panic!("the golden notice is a user/message");
    };
    let contexts = result.additional_contexts();
    assert_eq!(contexts.len(), 1, "one deferred wrap-up context");
    assert_eq!(contexts[0].content, golden_message.content);
    assert_eq!(contexts[0].source, golden_message.source);
}
