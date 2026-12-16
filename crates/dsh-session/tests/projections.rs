//! The three fold projections against golden fixtures (pinned Python-port
//! reference values) plus synthetic behavioral slices the fixtures do not
//! cover (all 66 v4 fixtures end with an empty inbox, so claim settlement is
//! exercised synthetically).

mod common;

use common::{collect_files, fixtures_root};
use dsh_protocol::events::SessionEvent;
use dsh_protocol::session::SessionRecord;
use dsh_session::projection::{
    InboxProjection, InboxState, Projection, ProjectionError, SessionStatsProjection,
    SessionStatsState, TurnOutlineProjection, TurnOutlineState,
};
use serde_json::{Value, json};

/// Build one typed event envelope from raw parts.
fn event(seq: u64, time: i64, kind: &str, data: Value) -> SessionEvent {
    let value = json!({"seq": seq, "time": time, "type": kind, "data": data});
    serde_json::from_value(value)
        .unwrap_or_else(|error| panic!("{kind} event must deserialize: {error}"))
}

/// One user message as its JSON shape (the inbox payload's element type).
fn msg(id: &str) -> Value {
    json!({
        "role": "user",
        "id": id,
        "content": [{"type": "text", "text": format!("text of {id}")}],
        "source": {"kind": "user"},
    })
}

/// A next-turn inbox splice event.
fn splice(
    seq: u64,
    start: i64,
    inserted: Vec<Value>,
    removed_count: Option<i64>,
    outcome: Option<&str>,
) -> SessionEvent {
    let mut data = json!({"target": "next-turn", "start": start, "inserted": inserted});
    if let Some(removed) = removed_count {
        data["removedCount"] = json!(removed);
    }
    if let Some(outcome) = outcome {
        data["outcome"] = json!(outcome);
    }
    event(seq, 0, "agent/inbox/spliced", data)
}

/// The typed events of one loaded fixture (plugin records are not events and
/// never enter the projections).
fn fixture_events(path: &std::path::Path) -> Vec<SessionEvent> {
    let stored = common::load_fixture(path);
    stored
        .records
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Event(event) => Some((**event).clone()),
            SessionRecord::Extension(_) | SessionRecord::Header(_) => None,
        })
        .collect()
}

fn fold_stats(events: &[SessionEvent]) -> SessionStatsState {
    let mut state = SessionStatsProjection::init();
    for event in events {
        state = SessionStatsProjection::apply(state, event).expect("stats fold");
    }
    state
}

fn fold_outline(events: &[SessionEvent]) -> TurnOutlineState {
    let mut state = TurnOutlineProjection::init();
    for event in events {
        state = TurnOutlineProjection::apply(state, event).expect("outline fold");
    }
    state
}

fn fold_inbox(events: &[SessionEvent]) -> Result<InboxState, ProjectionError> {
    let mut state = InboxProjection::init();
    for event in events {
        state = InboxProjection::apply(state, event)?;
    }
    Ok(state)
}

// ---------------------------------------------------------------------------
// Pinned folds over golden fixtures (Python-port reference values).
// ---------------------------------------------------------------------------

#[test]
fn stats_fold_of_tool_call_turn_fixture() {
    let events = fixture_events(&fixtures_root().join("session/tool-call-turn/session.v4.jsonl"));
    let stats = fold_stats(&events);
    assert_eq!(stats.turns, 1);
    assert_eq!(stats.steps, 2);
    // Golden times normalize to 0, so model wall time is 0; the real stream
    // time0 values land in the first-token window instead.
    assert_eq!(stats.llm_ms, 0);
    assert_eq!(stats.tool_ms, 0);
    assert_eq!(stats.ttft_ms, 3_582_855_801_984);
    assert_eq!(stats.ttft_steps, 2);
    assert_eq!(stats.decode_ms, 0);
    assert_eq!(stats.decode_tokens, 117);
    assert_eq!(stats.last_turn, Some(1));
    assert!(stats.open_step.is_none());
    assert!(stats.pending_calls.is_empty());
}

#[test]
fn stats_fold_of_sdk_text_turn_fixture() {
    let events = fixture_events(&fixtures_root().join("sdk/text-turn/session.v4.jsonl"));
    let stats = fold_stats(&events);
    assert_eq!(stats.turns, 1);
    assert_eq!(stats.steps, 1);
    assert_eq!(stats.llm_ms, 0);
    assert_eq!(stats.tool_ms, 0);
    assert_eq!(stats.ttft_ms, 1_793_796_131_874);
    assert_eq!(stats.ttft_steps, 1);
    assert_eq!(stats.decode_ms, 0);
    assert_eq!(stats.decode_tokens, 24);
}

#[test]
fn outline_fold_of_sdk_text_turn_fixture() {
    let events = fixture_events(&fixtures_root().join("sdk/text-turn/session.v4.jsonl"));
    let outline = fold_outline(&events);
    assert_eq!(outline.turns.len(), 1);
    let entry = &outline.turns[0];
    assert_eq!(entry.turn, 1);
    assert_eq!(entry.seq.0, 4);
    assert_eq!(entry.prompt, "Reply with exactly: SDK snapshot OK");
    assert_eq!(entry.response, "SDK snapshot OK");
    assert!(outline.draft.is_empty());
}

#[test]
fn outline_fold_of_tool_call_turn_fixture() {
    let events = fixture_events(&fixtures_root().join("session/tool-call-turn/session.v4.jsonl"));
    let outline = fold_outline(&events);
    assert_eq!(outline.turns.len(), 1);
    let entry = &outline.turns[0];
    assert_eq!(entry.turn, 1);
    assert_eq!(entry.seq.0, 4);
    assert_eq!(
        entry.prompt,
        "Use the bash tool to run exactly: echo SNAPSHOT_O\u{2026}"
    );
    assert_eq!(entry.response, "DONE");
}

// ---------------------------------------------------------------------------
// Synthetic stats slices: wall-time windows the golden corpus never exercises
// (every golden row time normalizes to 0).
// ---------------------------------------------------------------------------

#[test]
fn stats_model_first_token_and_decode_windows() {
    let events = vec![
        event(0, 100, "step/start", json!({"turn": 1, "step": 1})),
        event(
            1,
            600,
            "assistant/message",
            json!({
                "turn": 1,
                "step": 1,
                "message": {
                    "role": "assistant",
                    "id": "a1",
                    "content": [{"type": "text", "text": "hi"}],
                    "source": {"kind": "model", "provider": "test", "model": "test"},
                },
                "stream": [{"type": "chunk", "time": 250, "chunk": {"type": "text-delta", "index": 0, "text": "hi"}}],
                "usage": {"inputTokens": 1, "outputTokens": 10},
            }),
        ),
        event(2, 700, "step/end", json!({"turn": 1, "step": 1})),
    ];
    let stats = fold_stats(&events);
    assert_eq!(stats.turns, 1);
    assert_eq!(stats.steps, 1);
    assert_eq!(stats.llm_ms, 500, "step/start → assembled message");
    assert_eq!(stats.ttft_ms, 150, "step/start → first token delta");
    assert_eq!(stats.ttft_steps, 1);
    assert_eq!(stats.decode_ms, 350, "first token → assembled message");
    assert_eq!(stats.decode_tokens, 10);
}

#[test]
fn stats_tool_pair_wall_time() {
    let events = vec![
        event(
            0,
            1_000,
            "tool/call",
            json!({"turn": 1, "step": 1, "callId": "c1", "name": "bash", "arguments": "{}"}),
        ),
        event(
            1,
            1_600,
            "tool/result",
            json!({
                "turn": 1,
                "step": 1,
                "message": {
                    "role": "tool",
                    "id": "t1",
                    "content": [{"type": "text", "text": "ok"}],
                    "source": {"kind": "tool", "callId": "c1"},
                    "toolCallId": "c1",
                },
            }),
        ),
    ];
    let stats = fold_stats(&events);
    assert_eq!(stats.tool_ms, 600, "tool/call → tool/result by callId");
    assert!(stats.pending_calls.is_empty());
}

// ---------------------------------------------------------------------------
// Inbox behavior (all 66 v4 fixtures end empty, so the settlement paths are
// synthetic; the corpus is still folded as a smoke test below).
// ---------------------------------------------------------------------------

#[test]
fn inbox_insert_then_remove_without_outcome_claims_pending() {
    let events = vec![
        splice(0, 0, vec![msg("m1"), msg("m2")], None, None),
        splice(1, 0, Vec::new(), Some(1), None),
    ];
    let state = fold_inbox(&events).expect("inbox fold");
    assert_eq!(state.queues.next_turn.len(), 1);
    assert_eq!(state.queues.next_turn[0].id.as_str(), "m2");
    assert_eq!(state.claim.pending.len(), 1);
    assert_eq!(state.claim.pending[0].id.as_str(), "m1");
    assert!(state.claim.interrupted.is_empty());
}

#[test]
fn inbox_step_start_settles_pending_claim() {
    let events = vec![
        splice(0, 0, vec![msg("m1")], None, None),
        splice(1, 0, Vec::new(), Some(1), None),
        event(2, 0, "step/start", json!({"turn": 1, "step": 1})),
    ];
    let state = fold_inbox(&events).expect("inbox fold");
    assert!(state.claim.pending.is_empty());
}

#[test]
fn inbox_interrupted_turn_moves_pending_to_interrupted() {
    let events = vec![
        splice(0, 0, vec![msg("m1")], None, None),
        splice(1, 0, Vec::new(), Some(1), None),
        event(
            2,
            0,
            "turn/end",
            json!({"turn": 1, "reason": {"kind": "interrupted"}}),
        ),
    ];
    let state = fold_inbox(&events).expect("inbox fold");
    assert!(state.claim.pending.is_empty());
    assert_eq!(state.claim.interrupted.len(), 1);
    assert_eq!(state.claim.interrupted[0].id.as_str(), "m1");
}

#[test]
fn inbox_canceled_splice_discards_removed_from_claims() {
    let events = vec![
        splice(0, 0, vec![msg("m1")], None, None),
        // A removal without an outcome records the claim.
        splice(1, 0, Vec::new(), Some(1), None),
        // The interrupted turn moves the pending claim to interrupted.
        event(
            2,
            0,
            "turn/end",
            json!({"turn": 1, "reason": {"kind": "interrupted"}}),
        ),
        // The message is queued again, then removed by a canceled splice:
        // discarded members are dropped from both claim lists.
        splice(3, 0, vec![msg("m1")], None, None),
        splice(4, 0, Vec::new(), Some(1), Some("canceled")),
    ];
    let state = fold_inbox(&events).expect("inbox fold");
    assert!(state.queues.next_turn.is_empty());
    assert!(state.claim.pending.is_empty());
    assert!(state.claim.interrupted.is_empty());
}

#[test]
fn inbox_inherited_end_seed_clears_claim() {
    let events = vec![
        splice(0, 0, vec![msg("m1")], None, None),
        splice(1, 0, Vec::new(), Some(1), None),
        event(2, 0, "session/end-seed", json!({"inherited": true})),
    ];
    let state = fold_inbox(&events).expect("inbox fold");
    // The inherited queue survives; the claim does not.
    assert!(state.claim.pending.is_empty());
    assert!(state.claim.interrupted.is_empty());
}

#[test]
fn inbox_invalid_splice_refuses_with_seq() {
    let events = vec![
        splice(0, 0, vec![msg("m1")], None, None),
        splice(1, 5, vec![msg("m2")], None, None),
    ];
    let error = fold_inbox(&events).expect_err("an out-of-range splice must refuse");
    assert!(
        error
            .to_string()
            .contains("invalid persisted inbox splice at session seq 1"),
        "unexpected refusal: {error}"
    );
}

#[test]
fn inbox_duplicate_message_identity_refuses() {
    let events = vec![
        splice(0, 0, vec![msg("m1")], None, None),
        splice(1, 1, vec![msg("m1")], None, None),
    ];
    let error = fold_inbox(&events).expect_err("a duplicate id must refuse");
    assert!(
        error.to_string().contains("is already pending"),
        "unexpected refusal: {error}"
    );
}

/// Every v4 fixture folds into an empty inbox without a refusal (the corpus's
/// observed terminal state).
#[test]
fn inbox_smoke_fold_of_every_v4_fixture() {
    let mut v4 = Vec::new();
    let mut legacy = Vec::new();
    collect_files(&fixtures_root(), &mut v4, &mut legacy);
    v4.sort();
    assert_eq!(v4.len(), 66);
    for file in &v4 {
        let events = fixture_events(file);
        let state = fold_inbox(&events)
            .unwrap_or_else(|error| panic!("{}: inbox fold refused: {error}", file.display()));
        assert!(
            state.queues.next_turn.is_empty()
                && state.queues.next_step.is_empty()
                && state.claim.pending.is_empty()
                && state.claim.interrupted.is_empty(),
            "{}: fixture must end with an empty inbox",
            file.display()
        );
    }
    println!("inbox smoke: {} fixtures fold to an empty inbox", v4.len());
}
