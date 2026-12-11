//! The goal capability: the event-sourced domain lifecycle, the strict
//! replay fold, and the open-turn authority of the model-facing tools.

mod common;

use std::sync::{Arc, Mutex};

use common::{
    MemLog, Rig, fixtures_root, goal_round_message, human_message, load_events, lock, text_of,
    turn_start, user_message,
};
use dsh_protocol::events::{GoalBlockedReason, GoalPhase, GoalRef, SessionEventKind};
use dsh_protocol::message::MessageSource;
use dsh_todo_plan_goal::{
    CREATE_GOAL_TOOL, Clock, CreateGoalRequest, EditGoalRequest, GET_GOAL_TOOL, GoalActivation,
    GoalService, GoalServiceConfig, GoalTools, GoalToolsConfig, SessionLog, UPDATE_GOAL_TOOL,
    fold_goal,
};
use serde_json::json;

fn service(log: &Arc<MemLog>, time: i64) -> Arc<GoalService> {
    Arc::new(
        GoalService::new(
            log.clone(),
            Arc::new(move || time),
            GoalServiceConfig::default(),
        )
        .expect("the default configuration is valid"),
    )
}

fn goal_ref(view: &dsh_todo_plan_goal::GoalView) -> GoalRef {
    GoalRef {
        id: view.goal.id.clone(),
        revision: view.goal.revision,
    }
}

/// The full mutation ladder commits one golden-shaped `goal/change` each and
/// folds back to the returned view.
#[tokio::test]
async fn goal_service_lifecycle() {
    let log = Arc::new(MemLog::new());
    let service = service(&log, 1000);

    let created = service
        .create(CreateGoalRequest {
            objective: "  Ship the port.  ".to_string(),
            max_goal_rounds: None,
        })
        .await
        .expect("create commits");
    assert_eq!(created.goal.revision, 1);
    assert_eq!(created.goal.phase, GoalPhase::Active);
    assert_eq!(created.goal.objective, "Ship the port.");
    assert_eq!(created.goal.max_goal_rounds, 256);
    assert_eq!(created.rounds_started, 0);
    assert_eq!((created.created_at, created.updated_at), (1000, 1000));
    assert_eq!(created.activation, GoalActivation::Armed);

    let edited = service
        .edit(
            &goal_ref(&created),
            EditGoalRequest {
                objective: None,
                max_goal_rounds: Some(10),
            },
        )
        .await
        .expect("edit commits");
    assert_eq!(edited.goal.revision, 2);
    assert_eq!(edited.goal.objective, "Ship the port.");
    assert_eq!(edited.goal.max_goal_rounds, 10);
    assert_eq!(edited.activation, GoalActivation::Armed);

    let paused = service
        .pause(&goal_ref(&edited))
        .await
        .expect("pause commits");
    assert_eq!(paused.goal.phase, GoalPhase::Paused);
    assert_eq!(paused.activation, GoalActivation::Disarmed);

    let resumed = service
        .resume(&goal_ref(&paused))
        .await
        .expect("resume commits");
    assert_eq!(resumed.goal.phase, GoalPhase::Active);
    assert_eq!(resumed.activation, GoalActivation::Armed);

    let completed = service
        .complete(&goal_ref(&resumed))
        .await
        .expect("complete commits");
    assert_eq!(completed.goal.phase, GoalPhase::Complete);
    assert_eq!(completed.activation, GoalActivation::Disarmed);

    // Every committed step folds back to the same projection.
    let events = service.log().events().await.expect("the log reads back");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, SessionEventKind::GoalChange(_)))
            .count(),
        5,
        "five mutations commit five goal/change events"
    );
    let projection = fold_goal(&events)
        .expect("the committed log folds")
        .expect("a current goal");
    assert_eq!(projection.goal, completed.goal);
}

/// Only a complete goal may be replaced by a new create.
#[tokio::test]
async fn create_replaces_only_a_complete_goal() {
    let log = Arc::new(MemLog::new());
    let service = service(&log, 1000);
    let created = service
        .create(CreateGoalRequest {
            objective: "first".to_string(),
            max_goal_rounds: None,
        })
        .await
        .unwrap();

    let error = service
        .create(CreateGoalRequest {
            objective: "second".to_string(),
            max_goal_rounds: None,
        })
        .await
        .expect_err("an active goal blocks create");
    assert_eq!(error.code(), "GOAL_ALREADY_EXISTS");
    assert_eq!(
        error.to_string(),
        format!(
            "goal \"{}\" already exists with phase \"active\"",
            created.goal.id.as_str()
        )
    );

    service.complete(&goal_ref(&created)).await.unwrap();
    let replaced = service
        .create(CreateGoalRequest {
            objective: "second".to_string(),
            max_goal_rounds: None,
        })
        .await
        .expect("a complete goal may be replaced");
    assert_eq!(replaced.goal.revision, 1);
    assert_ne!(replaced.goal.id, created.goal.id);
}

/// A compare-and-set ref naming another revision is rejected.
#[tokio::test]
async fn mutations_reject_a_stale_ref() {
    let log = Arc::new(MemLog::new());
    let service = service(&log, 1000);
    let created = service
        .create(CreateGoalRequest {
            objective: "goal".to_string(),
            max_goal_rounds: None,
        })
        .await
        .unwrap();
    let stale = GoalRef {
        id: created.goal.id.clone(),
        revision: 99,
    };
    let error = service.pause(&stale).await.expect_err("a stale ref fails");
    assert_eq!(error.code(), "GOAL_STALE_REVISION");
    assert_eq!(
        error.to_string(),
        format!(
            "stale goal ref \"{}\" revision 99; current is \"{}\" revision 1",
            created.goal.id.as_str(),
            created.goal.id.as_str()
        )
    );
    let missing = service
        .pause(&GoalRef {
            id: dsh_protocol::ids::GoalId::new("goal-absent"),
            revision: 1,
        })
        .await
        .expect_err("an unknown ref fails");
    assert_eq!(missing.code(), "GOAL_STALE_REVISION");
    let gone = GoalService::new(
        Arc::new(MemLog::new()),
        Arc::new(|| 1000),
        GoalServiceConfig::default(),
    )
    .unwrap()
    .pause(&GoalRef {
        id: dsh_protocol::ids::GoalId::new("goal-absent"),
        revision: 1,
    })
    .await
    .expect_err("without a goal every mutation fails");
    assert_eq!(gone.code(), "GOAL_NOT_FOUND");
}

/// Domain value validation at the service boundary.
#[tokio::test]
async fn goal_values_are_validated() {
    let log = Arc::new(MemLog::new());
    let service = service(&log, 1000);

    let error = service
        .create(CreateGoalRequest {
            objective: "   ".to_string(),
            max_goal_rounds: None,
        })
        .await
        .expect_err("a blank objective fails");
    assert_eq!(error.code(), "GOAL_INVALID_OBJECTIVE");

    let error = service
        .create(CreateGoalRequest {
            objective: "goal".to_string(),
            max_goal_rounds: Some(0),
        })
        .await
        .expect_err("a zero cap fails");
    assert_eq!(error.code(), "GOAL_INVALID_MAX_ROUNDS");

    let error = GoalService::new(
        Arc::new(MemLog::new()),
        Arc::new(|| 1000),
        GoalServiceConfig {
            default_max_goal_rounds: 0,
        },
    )
    .map(|_| ())
    .expect_err("an invalid deployment default fails at construction");
    assert_eq!(error.code(), "GOAL_INVALID_MAX_ROUNDS");

    let error = GoalTools::new(
        service.clone(),
        GoalToolsConfig {
            blocked_after_consecutive_rounds: 0,
        },
    )
    .map(|_| ())
    .expect_err("an invalid blocked threshold fails at construction");
    assert_eq!(error.code(), "GOAL_INVALID_CONFIG");

    let created = service
        .create(CreateGoalRequest {
            objective: "goal".to_string(),
            max_goal_rounds: None,
        })
        .await
        .unwrap();
    let error = service
        .edit(&goal_ref(&created), EditGoalRequest::default())
        .await
        .expect_err("an empty edit fails");
    assert_eq!(error.code(), "GOAL_INVALID_EDIT");

    let error = service
        .block(
            &goal_ref(&created),
            GoalBlockedReason {
                code: "NotKebab".to_string(),
                message: "waiting".to_string(),
            },
        )
        .await
        .expect_err("a non-kebab code fails");
    assert_eq!(error.code(), "GOAL_INVALID_BLOCK_REASON");

    let blocked = service
        .block(
            &goal_ref(&created),
            GoalBlockedReason {
                code: "model-reported".to_string(),
                message: "  waiting on the user  ".to_string(),
            },
        )
        .await
        .expect("a valid reason commits");
    assert_eq!(blocked.goal.phase, GoalPhase::Blocked);
    assert_eq!(
        blocked
            .goal
            .blocked_reason
            .as_ref()
            .map(|r| r.message.as_str()),
        Some("waiting on the user")
    );
    assert_eq!(blocked.activation, GoalActivation::Disarmed);

    let error = service
        .block(
            &goal_ref(&blocked),
            GoalBlockedReason {
                code: "model-reported".to_string(),
                message: "again".to_string(),
            },
        )
        .await
        .expect_err("block admits only the active phase");
    assert_eq!(error.code(), "GOAL_INVALID_TRANSITION");
    assert_eq!(
        error.to_string(),
        format!(
            "cannot block goal \"{}\" from phase \"blocked\"; expected active",
            blocked.goal.id.as_str()
        )
    );
}

/// `clear` retains a durable tombstone; a later create starts fresh.
#[tokio::test]
async fn clear_keeps_a_tombstone() {
    let log = Arc::new(MemLog::new());
    let service = service(&log, 1000);
    let created = service
        .create(CreateGoalRequest {
            objective: "goal".to_string(),
            max_goal_rounds: None,
        })
        .await
        .unwrap();
    let tombstone = service
        .clear(&goal_ref(&created))
        .await
        .expect("clear commits");
    assert_eq!(tombstone.id, created.goal.id);
    assert_eq!(tombstone.revision, 2);
    assert!(service.get().await.expect("get reads").is_none());
    assert_eq!(service.activation(), GoalActivation::Disarmed);

    let recreated = service
        .create(CreateGoalRequest {
            objective: "next".to_string(),
            max_goal_rounds: None,
        })
        .await
        .expect("a cleared goal may be replaced");
    assert_eq!(recreated.goal.revision, 1);
}

/// A backward-moving wall clock never rewrites history.
#[tokio::test]
async fn mutation_time_clamps_backward_clock_movement() {
    let log = Arc::new(MemLog::new());
    let time = Arc::new(Mutex::new(1000_i64));
    let clock: Clock = {
        let time = time.clone();
        Arc::new(move || *lock(&time))
    };
    let service =
        Arc::new(GoalService::new(log.clone(), clock, GoalServiceConfig::default()).unwrap());
    let created = service
        .create(CreateGoalRequest {
            objective: "goal".to_string(),
            max_goal_rounds: None,
        })
        .await
        .unwrap();
    *lock(&time) = 500;
    let edited = service
        .edit(
            &goal_ref(&created),
            EditGoalRequest {
                objective: Some("goal v2".to_string()),
                max_goal_rounds: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(edited.created_at, 1000);
    assert_eq!(edited.updated_at, 1000, "updatedAt never moves backward");
    *lock(&time) = 2000;
    let paused = service.pause(&goal_ref(&edited)).await.unwrap();
    assert_eq!(paused.updated_at, 2000);
}

/// Resume requires remaining round budget and refuses to rearm an armed goal.
#[tokio::test]
async fn resume_checks_activation_and_round_budget() {
    let log = Arc::new(MemLog::new());
    let service = service(&log, 1000);
    let created = service
        .create(CreateGoalRequest {
            objective: "goal".to_string(),
            max_goal_rounds: Some(1),
        })
        .await
        .unwrap();

    let error = service
        .resume(&goal_ref(&created))
        .await
        .expect_err("an armed active goal refuses resume");
    assert_eq!(error.code(), "GOAL_INVALID_TRANSITION");
    assert_eq!(
        error.to_string(),
        format!(
            "goal \"{}\" is already active and armed",
            created.goal.id.as_str()
        )
    );

    service.disarm();
    log.append(goal_round_message("r1", created.goal.id.as_str(), 1, 1))
        .await
        .unwrap();
    let error = service
        .resume(&goal_ref(&created))
        .await
        .expect_err("an exhausted budget refuses resume");
    assert_eq!(error.code(), "GOAL_INVALID_TRANSITION");
    assert_eq!(
        error.to_string(),
        format!(
            "goal \"{}\" exhausted 1 goal rounds; increase maxGoalRounds before resuming",
            created.goal.id.as_str()
        )
    );
}

/// The recorded `sdk/goal-rounds` log folds strictly to the completed goal.
#[test]
fn fold_replays_the_golden_goal_rounds_log() {
    let events = load_events(&fixtures_root().join("sdk/goal-rounds/session.v4.jsonl"));
    let projection = fold_goal(&events)
        .expect("the recorded goal history folds")
        .expect("a current goal");
    assert_eq!(projection.goal.id.as_str(), "{{id:1}}");
    assert_eq!(projection.goal.revision, 2);
    assert_eq!(projection.goal.phase, GoalPhase::Complete);
    assert_eq!(projection.rounds_started, 2);
}

/// A goal-round message that is not the next admitted round of the active
/// goal corrupts the replay (TS `GOAL_STATE_CORRUPT`).
#[tokio::test]
async fn fold_rejects_an_unadmitted_goal_round() {
    let log = Arc::new(MemLog::new());
    let service = service(&log, 1000);
    let created = service
        .create(CreateGoalRequest {
            objective: "goal".to_string(),
            max_goal_rounds: None,
        })
        .await
        .unwrap();
    log.append(goal_round_message("r5", created.goal.id.as_str(), 1, 5))
        .await
        .unwrap();
    let error = service.get().await.expect_err("the replay refuses the gap");
    assert_eq!(error.code(), "GOAL_STATE_CORRUPT");
    assert!(
        error
            .to_string()
            .contains("is not the next admitted round of the active goal"),
        "{error}"
    );
}

/// A rig with the three goal tools registered over one in-memory log.
struct GoalRig {
    rig: Rig,
    log: Arc<MemLog>,
    service: Arc<GoalService>,
    _registrations: Vec<dsh_tools::Registration>,
}

fn goal_rig(config: GoalToolsConfig) -> GoalRig {
    let log = Arc::new(MemLog::new());
    let rig = Rig::new();
    let service = service(&log, 1000);
    let tools =
        GoalTools::new(service.clone(), config).expect("the default configuration is valid");
    let registrations = tools
        .register(&rig.registry, None)
        .expect("goal tools register");
    GoalRig {
        rig,
        log,
        service,
        _registrations: registrations,
    }
}

impl GoalRig {
    /// Open a turn with one direct human message.
    async fn open_human_turn(&self) {
        self.log.append(turn_start(1)).await.unwrap();
        self.log.append(human_message("m1", "do it")).await.unwrap();
    }

    async fn create(&self, objective: &str) -> dsh_todo_plan_goal::GoalView {
        self.service
            .create(CreateGoalRequest {
                objective: objective.to_string(),
                max_goal_rounds: None,
            })
            .await
            .expect("create commits")
    }
}

/// The goal tools need an agent scope and an open model turn.
#[tokio::test]
async fn goal_tools_require_an_agent_and_an_open_turn() {
    let rigged = goal_rig(GoalToolsConfig::default());

    let result = rigged
        .rig
        .run_agentless("c1", GET_GOAL_TOOL, json!({}))
        .await;
    assert!(result.is_error());
    assert_eq!(
        result
            .error_info()
            .map(|info| (info.name.as_str(), info.code.as_str())),
        Some(("HarnessError", "GOAL_TOOL_AGENT_REQUIRED"))
    );

    let result = rigged.rig.run("c2", GET_GOAL_TOOL, json!({})).await;
    assert!(result.is_error());
    assert_eq!(
        result
            .error_info()
            .map(|info| (info.name.as_str(), info.code.as_str())),
        Some(("HarnessError", "GOAL_TOOL_DRIVER_REQUIRED"))
    );
}

/// `get_goal` with no goal reads `{"goal":null}`; after a create it reads the
/// armed goal back.
#[tokio::test]
async fn get_goal_reads_the_current_goal() {
    let rigged = goal_rig(GoalToolsConfig::default());
    rigged.open_human_turn().await;

    let result = rigged.rig.run("c1", GET_GOAL_TOOL, json!({})).await;
    assert!(!result.is_error());
    assert_eq!(text_of(&result), "{\"goal\":null}");

    let created = rigged.create("Ship the port.").await;
    let result = rigged.rig.run("c2", GET_GOAL_TOOL, json!({})).await;
    assert!(!result.is_error());
    assert_eq!(
        text_of(&result),
        format!(
            "{{\"goal\":{{\"id\":\"{}\",\"revision\":1,\"objective\":\"Ship the port.\",\"phase\":\"active\",\"roundsStarted\":0,\"maxGoalRounds\":256}},\"activation\":\"armed\"}}",
            created.goal.id.as_str()
        )
    );
}

/// `create_goal` is reserved for direct human turns.
#[tokio::test]
async fn create_goal_requires_a_direct_human_turn() {
    let rigged = goal_rig(GoalToolsConfig::default());
    rigged.open_human_turn().await;

    let result = rigged
        .rig
        .run(
            "c1",
            CREATE_GOAL_TOOL,
            json!({"objective": "Verify the port over two rounds."}),
        )
        .await;
    assert!(!result.is_error());
    let value = result.value().expect("a success carries its value");
    assert_eq!(value["goal"]["phase"], json!("active"));
    assert_eq!(value["goal"]["revision"], json!(1));
    assert_eq!(value["activation"], json!("armed"));

    // A turn driven by a goal round carries no human authority.
    let created = rigged.service.get().await.unwrap().expect("a current goal");
    rigged.log.append(turn_start(2)).await.unwrap();
    rigged
        .log
        .append(goal_round_message("g1", created.goal.id.as_str(), 1, 1))
        .await
        .unwrap();
    let result = rigged
        .rig
        .run("c2", CREATE_GOAL_TOOL, json!({"objective": "another"}))
        .await;
    assert!(result.is_error());
    assert_eq!(
        result.error_info().map(|info| info.code.as_str()),
        Some("GOAL_TOOL_AUTHORITY_REQUIRED")
    );
    assert_eq!(
        text_of(&result),
        "Error: this goal operation requires a direct human turn on a top-level agent"
    );
}

/// `update_goal edit` rewrites the objective under human authority and bumps
/// the revision.
#[tokio::test]
async fn update_goal_edit_replaces_fields() {
    let rigged = goal_rig(GoalToolsConfig::default());
    rigged.open_human_turn().await;
    let created = rigged.create("goal v1").await;

    let result = rigged
        .rig
        .run(
            "c1",
            UPDATE_GOAL_TOOL,
            json!({
                "goal_id": created.goal.id.as_str(),
                "revision": 1,
                "action": "edit",
                "objective": "goal v2",
                "max_goal_rounds": 12,
            }),
        )
        .await;
    assert!(!result.is_error());
    let value = result.value().expect("a success carries its value");
    assert_eq!(value["goal"]["objective"], json!("goal v2"));
    assert_eq!(value["goal"]["revision"], json!(2));
    assert_eq!(value["goal"]["maxGoalRounds"], json!(12));
    // Activation is an observation of the armed service, not replay state.
    assert_eq!(value["activation"], json!("armed"));
}

/// `complete` and `blocked` need a human turn or the current goal round.
#[tokio::test]
async fn completion_requires_human_or_matching_goal_round() {
    let rigged = goal_rig(GoalToolsConfig::default());
    let created = rigged.create("goal").await;
    // An open turn with a non-human, non-goal message carries no authority.
    rigged.log.append(turn_start(1)).await.unwrap();
    rigged
        .log
        .append(user_message(
            "ctx",
            "context",
            MessageSource::Unknown(json!({"kind": "runtime-context"})),
        ))
        .await
        .unwrap();

    let result = rigged
        .rig
        .run(
            "c1",
            UPDATE_GOAL_TOOL,
            json!({
                "goal_id": created.goal.id.as_str(),
                "revision": 1,
                "action": "complete",
            }),
        )
        .await;
    assert!(result.is_error());
    assert_eq!(
        result.error_info().map(|info| info.code.as_str()),
        Some("GOAL_TOOL_AUTHORITY_REQUIRED")
    );
    assert_eq!(
        text_of(&result),
        "Error: complete and blocked require a direct human turn or the current goal round"
    );
}

/// `blocked` requires its reason and, inside a goal round, the configured
/// consecutive-round threshold; met, it commits and defers the wrap-up.
#[tokio::test]
async fn blocked_policy_and_wrapup() {
    let rigged = goal_rig(GoalToolsConfig::default());
    rigged.open_human_turn().await;
    let created = rigged.create("goal").await;

    // Human authority, but the reason is missing.
    let result = rigged
        .rig
        .run(
            "c1",
            UPDATE_GOAL_TOOL,
            json!({
                "goal_id": created.goal.id.as_str(),
                "revision": 1,
                "action": "blocked",
            }),
        )
        .await;
    assert!(result.is_error());
    assert_eq!(
        result.error_info().map(|info| info.code.as_str()),
        Some("GOAL_TOOL_INVALID_UPDATE")
    );
    assert_eq!(
        text_of(&result),
        "Error: blocked_reason is required with action blocked"
    );

    // A goal round below the threshold may not self-report blocked.
    rigged.log.append(turn_start(2)).await.unwrap();
    rigged
        .log
        .append(goal_round_message("g1", created.goal.id.as_str(), 1, 1))
        .await
        .unwrap();
    let result = rigged
        .rig
        .run(
            "c2",
            UPDATE_GOAL_TOOL,
            json!({
                "goal_id": created.goal.id.as_str(),
                "revision": 1,
                "action": "blocked",
                "blocked_reason": "waiting on the user",
            }),
        )
        .await;
    assert!(result.is_error());
    assert_eq!(
        result.error_info().map(|info| info.code.as_str()),
        Some("GOAL_TOOL_BLOCK_THRESHOLD")
    );
    assert_eq!(
        text_of(&result),
        "Error: blocked requires at least 3 consecutive goal rounds; current round is 1"
    );

    // With the threshold met the block commits and defers the wrap-up
    // context (TS renderWrapupContext).
    let strict = goal_rig(GoalToolsConfig {
        blocked_after_consecutive_rounds: 1,
    });
    let created = strict.create("Ship the port.").await;
    strict.log.append(turn_start(1)).await.unwrap();
    strict
        .log
        .append(goal_round_message("g1", created.goal.id.as_str(), 1, 1))
        .await
        .unwrap();
    let result = strict
        .rig
        .run(
            "c3",
            UPDATE_GOAL_TOOL,
            json!({
                "goal_id": created.goal.id.as_str(),
                "revision": 1,
                "action": "blocked",
                "blocked_reason": "waiting on the user",
            }),
        )
        .await;
    assert!(!result.is_error());
    let value = result.value().expect("a success carries its value");
    assert_eq!(value["goal"]["phase"], json!("blocked"));
    assert_eq!(
        value["goal"]["blockedReason"]["code"],
        json!("model-reported")
    );
    assert_eq!(value["activation"], json!("disarmed"));
    let contexts = result.additional_contexts();
    assert_eq!(contexts.len(), 1, "one deferred wrap-up context");
    let dsh_protocol::message::ContentBlock::Text { text } = &contexts[0].content[0] else {
        panic!("the wrap-up is a text block");
    };
    assert!(text.starts_with(
        "<goal_blocked>\nObjective: \"Ship the port.\"\nBlocked: \"waiting on the user\"\n"
    ));
    assert!(text.ends_with("</goal_blocked>"));
    assert_eq!(
        contexts[0].source,
        MessageSource::Unknown(json!({
            "kind": "tool-goal",
            "form": "notice",
            "summary": "blocked: Ship the port.",
        }))
    );
}

/// The model cannot resume a paused goal; the user must.
#[tokio::test]
async fn resume_of_a_paused_goal_is_user_only() {
    let rigged = goal_rig(GoalToolsConfig::default());
    rigged.open_human_turn().await;
    let created = rigged.create("goal").await;

    let result = rigged
        .rig
        .run(
            "c1",
            UPDATE_GOAL_TOOL,
            json!({
                "goal_id": created.goal.id.as_str(),
                "revision": 1,
                "action": "pause",
            }),
        )
        .await;
    assert!(!result.is_error());
    assert_eq!(
        result.value().expect("a success carries its value")["goal"]["phase"],
        json!("paused")
    );

    let result = rigged
        .rig
        .run(
            "c2",
            UPDATE_GOAL_TOOL,
            json!({
                "goal_id": created.goal.id.as_str(),
                "revision": 2,
                "action": "resume",
            }),
        )
        .await;
    assert!(result.is_error());
    assert_eq!(
        result.error_info().map(|info| info.code.as_str()),
        Some("GOAL_TOOL_RESUME_PAUSED")
    );
    assert_eq!(
        text_of(&result),
        "Error: the model cannot resume a paused goal; the user must resume it"
    );
}

/// Malformed refs and unknown actions fail with their TS identities.
#[tokio::test]
async fn update_goal_validates_ref_and_action() {
    let rigged = goal_rig(GoalToolsConfig::default());
    rigged.open_human_turn().await;
    rigged.create("goal").await;

    let result = rigged
        .rig
        .run(
            "c1",
            UPDATE_GOAL_TOOL,
            json!({"goal_id": "", "revision": 1, "action": "complete"}),
        )
        .await;
    assert!(result.is_error());
    assert_eq!(
        result.error_info().map(|info| info.code.as_str()),
        Some("GOAL_TOOL_INVALID_UPDATE")
    );
    assert_eq!(
        text_of(&result),
        "Error: goal_id must be non-empty and revision must be a positive safe integer"
    );

    let result = rigged
        .rig
        .run(
            "c2",
            UPDATE_GOAL_TOOL,
            json!({"goal_id": "goal-x", "revision": 1, "action": "rewind"}),
        )
        .await;
    assert!(result.is_error());
    assert_eq!(
        result.error_info().map(|info| info.code.as_str()),
        Some("INVALID_ARGS")
    );

    let result = rigged
        .rig
        .run("c3", UPDATE_GOAL_TOOL, json!({"goal_id": "goal-x"}))
        .await;
    assert!(result.is_error());
    assert_eq!(
        text_of(&result),
        "Error: invalid arguments: missing required property \"revision\""
    );
}

/// The entry point registers all five tools in the documented order.
#[tokio::test]
async fn entry_point_registers_the_five_tools() {
    use dsh_todo_plan_goal::{
        EXIT_PLAN_MODE_TOOL, TODO_WRITE_TOOL, TodoPlanGoalTools, ToolsConfig,
    };
    let log = Arc::new(MemLog::new());
    let rig = Rig::new();
    let tools = TodoPlanGoalTools::new(log, Arc::new(|| 1000), None, ToolsConfig::default())
        .expect("the capabilities build");
    let _registrations = tools.register(&rig.registry, None).expect("tools register");
    let registered = rig.registry.get_all(None).expect("the global layer reads");
    let names: Vec<&str> = registered.iter().map(|tool| tool.name()).collect();
    assert_eq!(
        names,
        [
            TODO_WRITE_TOOL,
            EXIT_PLAN_MODE_TOOL,
            GET_GOAL_TOOL,
            CREATE_GOAL_TOOL,
            UPDATE_GOAL_TOOL,
        ]
    );
}
