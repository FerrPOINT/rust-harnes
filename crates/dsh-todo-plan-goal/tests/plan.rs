//! The plan capability: the `plan/mode` fold over `/plan` command envelopes
//! and the `exit_plan_mode` golden replays of `fixtures/sdk/plan-review`.

mod common;

use std::sync::Arc;

use async_trait::async_trait;
use common::{
    MemLog, Rig, assert_golden_envelope, fixtures_root, golden_event, golden_tool_call,
    golden_tool_result, load_events, text_of,
};
use dsh_protocol::events::{CommandDoneKind, CommandRunData, CommandSource, SessionEventKind};
use dsh_protocol::ids::CommandId;
use dsh_todo_plan_goal::{
    EXIT_PLAN_MODE_TOOL, ExitPlanModeTool, PlanReview, PlanReviewer, SessionLog, plan_fold,
    plan_view,
};
use serde_json::{Map, json};

const FIXTURE: &str = "sdk/plan-review/session.v4.jsonl";

/// A reviewer returning a scripted decision.
struct FixedReviewer(PlanReview);

#[async_trait]
impl PlanReviewer for FixedReviewer {
    async fn review(&self, _plan: &str) -> PlanReview {
        self.0.clone()
    }
}

/// The recorded `command/run "plan"` … `plan/mode {active: true}` …
/// `command/done success` envelope, ready to seed a log.
fn plan_mode_on_events() -> Vec<dsh_protocol::events::SessionEvent> {
    let events = load_events(&fixtures_root().join(FIXTURE));
    let start = events
        .iter()
        .position(|event| matches!(&event.kind, SessionEventKind::CommandRun(data) if data.name == "plan"))
        .expect("the fixture runs /plan");
    let end = events
        .iter()
        .position(|event| matches!(&event.kind, SessionEventKind::CommandDone(data) if data.kind == CommandDoneKind::Success))
        .expect("the fixture settles /plan");
    events[start..=end].to_vec()
}

async fn seed_plan_mode(log: &MemLog) {
    for event in plan_mode_on_events() {
        log.append(event.kind)
            .await
            .expect("the in-memory log appends");
    }
}

/// The recorded `/plan` envelope activates plan mode; the paired
/// `command/done` settles the selection without leaving it pending.
#[tokio::test]
async fn plan_fold_tracks_the_recorded_command_envelope() {
    let events = plan_mode_on_events();
    let run = events
        .iter()
        .position(|event| matches!(&event.kind, SessionEventKind::CommandRun(_)))
        .expect("a command/run");

    // While the command runs, its selection is outstanding.
    let state = plan_fold(&events[..=run]);
    let running = state.running.clone().expect("the command is running");
    assert!(running.wanted);
    assert!(!state.active);
    assert!(plan_view(&state).pending);

    // The committed mode settles; the success pairs with the run.
    let state = plan_fold(&events);
    assert!(state.active);
    assert!(state.entered);
    assert_eq!(state.wanted, None);
    assert_eq!(state.running, None);
    let view = plan_view(&state);
    assert!(view.active);
    assert!(!view.pending);
}

/// A `/plan` invocation without args changes nothing; an errored command
/// leaves no selection behind.
#[tokio::test]
async fn plan_fold_ignores_argless_and_failed_commands() {
    let source = CommandSource {
        kind: "user".to_string(),
        extra: Map::new(),
    };
    let run = |id: &str, args: Option<&str>| {
        SessionEventKind::CommandRun(CommandRunData {
            command_id: CommandId::new(id),
            name: "plan".to_string(),
            args: args.map(str::to_string),
            source: source.clone(),
        })
    };
    let done = |id: &str, kind: CommandDoneKind| {
        SessionEventKind::CommandDone(dsh_protocol::events::CommandDoneData {
            command_id: CommandId::new(id),
            kind,
            text: None,
            source_event_seq: None,
        })
    };

    let log = MemLog::new();
    log.append(run("c1", None)).await.unwrap();
    let state = plan_fold(&log.events().await.unwrap());
    assert_eq!(state, Default::default());

    log.append(run("c2", Some(" on"))).await.unwrap();
    log.append(done("c2", CommandDoneKind::Error))
        .await
        .unwrap();
    let state = plan_fold(&log.events().await.unwrap());
    assert_eq!(state.running, None);
    assert_eq!(state.wanted, None);

    // `/plan off` targets the inactive mode: pending only while active.
    log.append(run("c3", Some(" off"))).await.unwrap();
    let state = plan_fold(&log.events().await.unwrap());
    assert!(!plan_view(&state).pending);
}

/// `exit_plan_mode` outside plan mode fails `PLAN_NOT_ACTIVE`, as the TS
/// tool does against the committed state.
#[tokio::test]
async fn exit_plan_mode_requires_plan_mode() {
    let log = Arc::new(MemLog::new());
    let rig = Rig::new();
    let _tool = ExitPlanModeTool::new(log, Some(Arc::new(FixedReviewer(PlanReview::Approved))))
        .register(&rig.registry, None)
        .expect("exit_plan_mode registers");
    let result = rig
        .run(
            "call_1",
            EXIT_PLAN_MODE_TOOL,
            json!({"plan": "# Plan\n\n- Step."}),
        )
        .await;
    assert!(result.is_error());
    let info = result.error_info().expect("a failure carries its identity");
    assert_eq!(info.name, "PlanModeError");
    assert_eq!(info.code, "PLAN_NOT_ACTIVE");
    assert_eq!(
        text_of(&result),
        "Error: exit_plan_mode is only available in plan mode"
    );
}

/// The plan must be a non-empty markdown document starting with a heading.
#[tokio::test]
async fn exit_plan_mode_requires_a_heading() {
    let log = Arc::new(MemLog::new());
    seed_plan_mode(&log).await;
    let rig = Rig::new();
    let _tool = ExitPlanModeTool::new(log, Some(Arc::new(FixedReviewer(PlanReview::Approved))))
        .register(&rig.registry, None)
        .expect("exit_plan_mode registers");
    for plan in ["no heading", "#", "#   "] {
        let result = rig
            .run("call_h", EXIT_PLAN_MODE_TOOL, json!({ "plan": plan }))
            .await;
        assert!(result.is_error(), "{plan:?} must fail");
        let info = result.error_info().expect("a failure carries its identity");
        assert_eq!(info.code, "INVALID_ARGS");
        assert_eq!(
            text_of(&result),
            "Error: invalid arguments: exit_plan_mode requires a non-empty markdown plan \
             starting with a # heading"
        );
    }
}

/// Without a review channel the call fails as an unavailable context.
#[tokio::test]
async fn exit_plan_mode_without_a_reviewer_is_unavailable() {
    let log = Arc::new(MemLog::new());
    seed_plan_mode(&log).await;
    let rig = Rig::new();
    let _tool = ExitPlanModeTool::new(log, None)
        .register(&rig.registry, None)
        .expect("exit_plan_mode registers");
    let result = rig
        .run(
            "call_r",
            EXIT_PLAN_MODE_TOOL,
            json!({"plan": "# Plan\n\n- Step."}),
        )
        .await;
    assert!(result.is_error());
    let info = result.error_info().expect("a failure carries its identity");
    assert_eq!(info.code, "TOOL_CONTEXT_UNAVAILABLE");
}

/// Keep-planning replays the golden `PLAN_REVISION_REQUESTED` envelope.
#[tokio::test]
async fn exit_plan_mode_revision_requested_matches_the_golden_envelope() {
    let path = fixtures_root().join(FIXTURE);
    let (_, arguments) = golden_tool_call(&path, "commands-tool-1");
    let log = Arc::new(MemLog::new());
    seed_plan_mode(&log).await;
    let rig = Rig::new();
    let reviewer = FixedReviewer(PlanReview::KeepPlanning {
        feedback: "Add rollback.".to_string(),
    });
    let _tool = ExitPlanModeTool::new(log.clone(), Some(Arc::new(reviewer)))
        .register(&rig.registry, None)
        .expect("exit_plan_mode registers");

    let result = rig
        .run("commands-tool-1", EXIT_PLAN_MODE_TOOL, arguments)
        .await;

    assert!(result.is_error());
    assert_eq!(
        text_of(&result),
        "Error: The user chose to keep planning; their feedback: Add rollback."
    );
    assert_golden_envelope(&golden_tool_result(&path, "commands-tool-1"), &result);
    // Plan mode stays active; nothing is committed.
    assert!(plan_fold(&log.events().await.unwrap()).active);
    assert!(!result.concludes_turn());
}

/// Approval replays the golden envelope and commits `plan/mode` off.
#[tokio::test]
async fn exit_plan_mode_approved_matches_the_golden_envelope() {
    let path = fixtures_root().join(FIXTURE);
    let (_, arguments) = golden_tool_call(&path, "commands-tool-2");
    let log = Arc::new(MemLog::new());
    seed_plan_mode(&log).await;
    let rig = Rig::new();
    let _tool = ExitPlanModeTool::new(
        log.clone(),
        Some(Arc::new(FixedReviewer(PlanReview::Approved))),
    )
    .register(&rig.registry, None)
    .expect("exit_plan_mode registers");

    let result = rig
        .run("commands-tool-2", EXIT_PLAN_MODE_TOOL, arguments)
        .await;

    assert!(!result.is_error());
    assert_eq!(
        text_of(&result),
        "Plan approved — plan mode exited; carry out the plan starting with your next step."
    );
    assert_golden_envelope(&golden_tool_result(&path, "commands-tool-2"), &result);
    // The committed `plan/mode` equals the golden row.
    let golden = golden_event(&path, "\"type\":\"plan/mode\"", "\"active\":false");
    let events = log.snapshot();
    assert_eq!(events.last().expect("the exit commits").kind, golden.kind);
    assert!(!plan_fold(&events).active);
}

/// A dismissed review ends the turn with the golden text and commits nothing.
#[tokio::test]
async fn exit_plan_mode_dismissed_matches_the_golden_envelope() {
    let path = fixtures_root().join(FIXTURE);
    let (_, arguments) = golden_tool_call(&path, "commands-tool-4");
    let log = Arc::new(MemLog::new());
    seed_plan_mode(&log).await;
    let committed = log.snapshot().len();
    let rig = Rig::new();
    let _tool = ExitPlanModeTool::new(
        log.clone(),
        Some(Arc::new(FixedReviewer(PlanReview::Dismissed))),
    )
    .register(&rig.registry, None)
    .expect("exit_plan_mode registers");

    let result = rig
        .run("commands-tool-4", EXIT_PLAN_MODE_TOOL, arguments)
        .await;

    assert!(!result.is_error());
    assert_eq!(
        text_of(&result),
        "The user dismissed the plan review to reply in their own words; plan mode remains active."
    );
    assert_golden_envelope(&golden_tool_result(&path, "commands-tool-4"), &result);
    assert!(result.concludes_turn());
    assert_eq!(
        log.snapshot().len(),
        committed,
        "a dismissal commits nothing"
    );
}

/// A non-agent caller cannot leave plan mode.
#[tokio::test]
async fn exit_plan_mode_requires_an_agent_scope() {
    let log = Arc::new(MemLog::new());
    seed_plan_mode(&log).await;
    let rig = Rig::new();
    let _tool = ExitPlanModeTool::new(log, Some(Arc::new(FixedReviewer(PlanReview::Approved))))
        .register(&rig.registry, None)
        .expect("exit_plan_mode registers");
    let result = rig
        .run_agentless(
            "call_root",
            EXIT_PLAN_MODE_TOOL,
            json!({"plan": "# Plan\n\n- Step."}),
        )
        .await;
    assert!(result.is_error());
    let info = result.error_info().expect("a failure carries its identity");
    assert_eq!(info.code, "TOOL_CONTEXT_UNAVAILABLE");
}
