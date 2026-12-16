use std::fs;
use std::os::unix::fs::PermissionsExt;

use dsh_protocol::fleet::FleetTrackerTask;
use sha2::Digest;

use super::*;

mod delivery;
mod planning;
mod publication;

const AGENT: &str = "8ce88a09-7515-41fa-9c73-c80976e8843d";
const TASK: &str = "f17590ac-304f-43ee-b4e2-87595f4c421e";
const ARTIFACT: &str = "4768c8a9-505a-4a75-85b3-b111c558cd1b";
const TEST_TRACKER_TOKEN: &str = "test-tracker-credential-e963";
const TEST_WORKFLOW_TOKEN: &str = "test-workflow-credential-b375";

fn scope() -> FleetTaskScope {
    FleetTaskScope {
        workflow: "stage-workflow".to_owned(),
        tracker: FleetTrackerTask {
            task_id: TASK.to_owned(),
            project_id: "8d85c91e-9810-405d-a0cd-2f4d0c2698a7".to_owned(),
            tracker_instance_id: "tracker-fixture".to_owned(),
            agent_id: AGENT.to_owned(),
            assignment_id: "9dbd1d1b-78b0-4b13-854b-bf3925f85a85".to_owned(),
            execution_id: "7550f8e9-d736-4c33-8388-e783b0f2c56f".to_owned(),
            machine_subject: "fa123024-5117-4374-9748-90d60fd85e9d".to_owned(),
            assignment_version: 7,
            forge_session_id: None,
        },
    }
}

struct Fixture {
    root: tempfile::TempDir,
    assignment: WorkflowAssignment,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        let tracker_program = cwd.join("task-tracker");
        let workflow_program = cwd.join("project-workflow");
        let tracker = r#"#!/bin/sh
set -eu
test "$TASKTRACKER_TOKEN" = test-tracker-credential-e963
test -z "${PROJECT_WORKFLOW_API_TOKEN:-}${DEEPSEEK_API_KEY:-}"
printf '%s\n' "$*" >> tracker-calls
case "$1:$2:$3" in
  sdlc:context:--task) cat context.json ;;
  sdlc:source:--task) cat delivery-source.json ;;
  sdlc:result:read) cat "$7.json" ;;
  sdlc:lifecycle:--task) cat lifecycle.json ;;
  sdlc:stage:start|sdlc:result:propose) cat > tracker-write.json; printf '{"outcome":"saved"}' ;;
  attachment:upload:--issue) cat "$6" > uploaded.txt; cat upload.json ;;
  attachment:list:--issue) cat attachments.json ;;
  attachment:download:*) cat source.txt > "$5" ;;
  *) exit 5 ;;
esac
"#;
        let workflow = r#"#!/bin/sh
set -eu
test "$PROJECT_WORKFLOW_API_TOKEN" = test-workflow-credential-b375
test "$PROJECT_WORKFLOW_MODE" = platform
test -z "${TASKTRACKER_TOKEN:-}${DEEPSEEK_API_KEY:-}"
printf '%s\n' "$*" >> workflow-calls
if test "$2" = step && test "${4:-}" = --report; then cat > workflow-report.json; fi
printf '{"value":"%s"}' "$PROJECT_WORKFLOW_API_TOKEN"
"#;
        for (path, body) in [(&tracker_program, tracker), (&workflow_program, workflow)] {
            fs::write(path, body).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let tools = Arc::new(WorkflowTools {
            proof: "test-proof".to_owned(),
            environment: [
                ("TASKTRACKER_TOKEN".into(), TEST_TRACKER_TOKEN.into()),
                (
                    "PROJECT_WORKFLOW_API_TOKEN".into(),
                    TEST_WORKFLOW_TOKEN.into(),
                ),
            ]
            .into(),
            tracker_program,
            workflow_program,
            forge_program: None,
            wiki_program: None,
            cwd: cwd.to_owned(),
        });
        let fixture = Self {
            root,
            assignment: tools.bind(scope(), None),
        };
        fixture.context(7);
        fixture
    }

    fn write(&self, file: &str, value: &Value) {
        fs::write(self.root.path().join(file), value.to_string()).unwrap();
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.root.path().join(file)).unwrap()
    }

    fn context(&self, version: u64) {
        let owner = &self.assignment.scope.tracker;
        self.write("context.json", &json!({"stage":"Development", "status":"InProgress",
            "assignment":{"assignment_id":owner.assignment_id, "execution_id":owner.execution_id,
            "agent_id":AGENT, "machine_subject":owner.machine_subject, "version":version}
        }));
    }

    fn lifecycle(&self, lease_id: &str, expected_lease_id: &str) {
        let owner = &self.assignment.scope.tracker;
        self.write("lifecycle.json", &json!({"receipt":{
            "assignment":{"assignment_id":owner.assignment_id, "execution_id":owner.execution_id,
                "agent_id":AGENT, "task_id":TASK, "machine_subject":owner.machine_subject,
                "fencing_token":owner.assignment_version, "lease_id":expected_lease_id},
            "binding":{"machine_subject":owner.machine_subject},
            "lease":{"version":4, "lease_id":lease_id}
        }}));
    }
}

const REPO: &str = "1571cd80-9ba7-4ab4-8628-755f8a06a462";
const WORKSPACE: &str = "365196a2-675e-42d2-bf4b-ee5f6150f6c3";
const TRACKER_NAMESPACE: &str = "6a3bccf7-9e32-4e16-9f7d-59ad74d92ee1";
const PULL: &str = "c50fe6a3-2845-45d4-9a9d-b04999434b33";
const REVIEW_RESULT: &str = "baa7541d-39ff-4668-9816-4f20cd1a8312";
const DEV_RESULT: &str = "0e8be2c8-fb2c-4c36-ab1d-c7fc57ec77c4";
const PIPELINE: &str = "dff08863-2788-478a-ad85-bfd4cafe8ed5";
const STAGE: &str = "b62f7180-1e9e-4a43-92e1-2294503bc566";
const JOB: &str = "fdf5dbba-d8fb-4bdb-b46d-56ba0e55da39";
const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MOVED: &str = "cccccccccccccccccccccccccccccccccccccccc";

impl Fixture {
    fn with_review(mut self, stage: &str) -> Self {
        let forge = self.root.path().join("cicd-cli");
        fs::write(
            &forge,
            r#"#!/bin/sh
set -eu
test "$CICD_API_TOKEN" = fixture-forge-token
test -z "${TASKTRACKER_TOKEN:-}${PROJECT_WORKFLOW_API_TOKEN:-}${DEEPSEEK_API_KEY:-}"
printf '%s\n' "$*" >> forge-calls
test "$1:$2" = "--output:json"
shift 2
case "$1:$2" in
  dev-workspace:show) cat forge-workspace.json ;;
  dev-workspace:operation) cat "operation-$6.json" ;;
  dev-workspace:check) printf '%s\n' "$*" >> delivery-check; printf '{"queued":true}' ;;
  dev-workspace:reconcile) printf '%s\n' "$*" >> delivery-reconcile; printf '{"reconciled":true}' ;;
  environment:list) printf '[{"name":"fixture"}]' ;;
  pr:for-task) cat forge-pulls.json ;;
  pr:review-context) cat forge-review.json ;;
  pr:merge)
    test "$*" = "pr merge --repo local/source --number 3"
    printf '%s\n' "$*" >> forge-merges
    cp forge-merged-pulls.json forge-pulls.json
    printf '%s\n' 'connection closed after merge' >&2
    exit 7
    ;;
  pr:comment) cat > forge-comment.json; printf '{"saved":true}' ;;
  pr:comments) printf '{"comments":[]}' ;;
  pr:checks) cat forge-checks.json ;;
  pipeline:show) cat forge-pipeline.json ;;
  artifact:list) cat forge-artifacts.json ;;
  artifact:download)
    test "$3:$5" = "--id:--output"
    cp "forge-artifact-$4.json" "$6"
    printf '{"downloaded":true}'
    ;;
  repository:get) cat forge-repository.json ;;
  repository:commits) cat forge-commits.json ;;
  repository:compare) cat forge-merge-comparison.json ;;
  repository:tree|repository:blob) printf '{"found":true}' ;;
  pr:patch)
    while test "$1" != --output; do shift; done
    cp source.patch "$2"
    cat patch-receipt.json ;;
  *) exit 5 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&forge, fs::Permissions::from_mode(0o700)).unwrap();
        let tools = Arc::get_mut(&mut self.assignment.tools).unwrap();
        tools.forge_program = Some(forge);
        tools
            .environment
            .insert("CICD_API_TOKEN".into(), "fixture-forge-token".into());
        let owner = &self.assignment.scope.tracker;
        let source = json!({"task_id":TASK,"project_id":owner.project_id,
            "tracker_instance_id":owner.tracker_instance_id,"development_workspace_id":WORKSPACE,"repository_id":REPO});
        self.write("context.json", &json!({
            "stage":stage,"status":"InProgress","previous_result_id":REVIEW_RESULT,
            "assignment":{"assignment_id":owner.assignment_id,"execution_id":owner.execution_id,
                "agent_id":AGENT,"machine_subject":owner.machine_subject,"version":owner.assignment_version},
            "source_binding":source
        }));
        self.write("delivery-source.json", &json!({"state":"bound","binding":source,"current":{"receipt":{
            "assignment":{"assignment_id":owner.assignment_id,"execution_id":owner.execution_id,
                "agent_id":AGENT,"machine_subject":owner.machine_subject,"fencing_token":owner.assignment_version},
            "task":{"task_id":TASK,"stage":stage,"status":"InProgress","previous_result_id":REVIEW_RESULT}
        }}}));
        self.write("forge-workspace.json", &json!({
            "workspace":{"id":WORKSPACE,"repository_id":REPO,"tracker_project_id":owner.project_id,"tracker_instance_id":TRACKER_NAMESPACE}
        }));
        self.write(
            "forge-pulls.json",
            &json!({"items":[{"repository_id":REPO,"number":3,"id":PULL}]}),
        );
        self.write(
            "forge-review.json",
            &json!({"pull_request_id":PULL,"base_sha":BASE,"head_sha":HEAD,"merge_base":BASE}),
        );
        self.write(&format!("{REVIEW_RESULT}.json"), &json!({
            "task_id":TASK,"result_id":REVIEW_RESULT,"previous_result_id":DEV_RESULT,"previous_stage":"Review",
            "next_stage":"Testing","cycle":2,"output":{"role":"reviewer"}
        }));
        self.write(&format!("{DEV_RESULT}.json"), &json!({
            "task_id":TASK,"result_id":DEV_RESULT,"previous_stage":"Rework","next_stage":"Review","cycle":2,
            "output":{"role":"developer","pull_requests":[{"repository_id":REPO,"pull_request_id":PULL,"head_sha":HEAD}]}
        }));
        self.write(
            "forge-checks.json",
            &json!({"items":[{"commit_sha":HEAD,"pipeline_id":PIPELINE}],"total":1}),
        );
        self.write(
            "forge-pipeline.json",
            &json!({
                "pipeline":{"id":PIPELINE},"plan":{"resolved_commit_sha":HEAD},
                "stages":[{"id":STAGE,"pipeline_id":PIPELINE,"jobs":[{"id":JOB,"stage_id":STAGE}]}]
            }),
        );
        self.write("forge-artifacts.json", &json!([{"job_id":JOB}]));
        self.write(
            "forge-repository.json",
            &json!({"id":REPO,"public_name":"local/source"}),
        );
        self
    }

    async fn review(&self, action: &str, options: Value) -> Result<Value, String> {
        let mut args = json!({"action":action,"repository_id":REPO,"number":3,"base_sha":BASE,"head_sha":HEAD});
        args.as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let result = self
            .assignment
            .review_action(&args, &CancelToken::new())
            .await
            .map_err(|error| error.message)?;
        assert_eq!(result.exit_code, 0, "{}", result.output);
        Ok(serde_json::from_str(&result.output).unwrap())
    }
}

#[tokio::test]
async fn reviewer_pins_comments_and_source_to_the_assigned_pull_request() {
    let fixture = Fixture::new().with_review("Review");
    let names = fixture
        .assignment
        .tools()
        .into_iter()
        .map(|tool| tool.name().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "task_tracker",
            "project_workflow",
            "forge_source",
            "forge_review"
        ]
    );
    assert_eq!(
        fixture.review("context", json!({})).await.unwrap()["head_sha"],
        HEAD
    );
    assert!(
        fixture
            .review("context", json!({"number":4}))
            .await
            .unwrap_err()
            .contains("outside")
    );
    assert!(
        fixture
            .review("blob", json!({"commit":MOVED,"path":"src/lib.rs"}))
            .await
            .unwrap_err()
            .contains("exact commit")
    );
    assert_eq!(
        fixture
            .review("blob", json!({"commit":HEAD,"path":"src/lib.rs"}))
            .await
            .unwrap()["found"],
        true
    );
    let document =
        json!({"operation_id":PULL,"base_sha":BASE,"head_sha":HEAD,"body":"Review feedback"})
            .to_string();
    assert!(
        fixture
            .review("comment", json!({"head_sha":MOVED,"document":document}))
            .await
            .unwrap_err()
            .contains("revisions changed")
    );
    assert!(!fixture.root.path().join("forge-comment.json").exists());
    assert_eq!(
        fixture
            .review("comment", json!({"document":document}))
            .await
            .unwrap()["saved"],
        true
    );
    assert_eq!(fixture.read("forge-comment.json"), document);
}

#[tokio::test]
async fn tester_checks_the_accepted_chain_and_candidate_job_before_reading_artifacts() {
    let fixture = Fixture::new().with_review("Testing");
    let candidate = fixture.review("candidate", json!({})).await.unwrap();
    assert_eq!(candidate["reviewer"]["result_id"], REVIEW_RESULT);
    assert_eq!(candidate["developer"]["result_id"], DEV_RESULT);
    assert!(
        fixture
            .review("comment", json!({}))
            .await
            .unwrap_err()
            .contains("Only the active Reviewer")
    );
    assert_eq!(
        fixture
            .review("artifacts", json!({"pipeline_id":PIPELINE,"job_id":JOB}))
            .await
            .unwrap(),
        json!([{"job_id":JOB}])
    );
    assert!(
        fixture
            .review(
                "artifacts",
                json!({"pipeline_id":PIPELINE,"job_id":ARTIFACT})
            )
            .await
            .unwrap_err()
            .contains("job UUID")
    );
    fixture.write(
        "forge-review.json",
        &json!({"pull_request_id":PULL,"base_sha":BASE,"head_sha":MOVED}),
    );
    assert!(
        fixture
            .review("context", json!({}))
            .await
            .unwrap_err()
            .contains("accepted Developer commit")
    );
    assert_eq!(
        fixture
            .read("forge-calls")
            .lines()
            .filter(|line| line.contains("artifact list"))
            .count(),
        1
    );
}

#[tokio::test]
async fn review_checks_keep_the_page_and_reject_misbound_evidence() {
    let fixture = Fixture::new().with_review("Review");
    let page = json!({"items":[{"commit_sha":HEAD,"pipeline_id":PIPELINE}],"total":22});
    fixture.write("forge-checks.json", &page);
    assert_eq!(
        fixture
            .review("checks", json!({"offset":21}))
            .await
            .unwrap(),
        page
    );
    assert!(
        fixture
            .read("forge-calls")
            .contains("--limit 100 --offset 21")
    );
    for rejected in [
        json!([{"commit_sha":HEAD,"pipeline_id":PIPELINE}]),
        json!({"items":[{"commit_sha":HEAD,"pipeline_id":PIPELINE}],"total":0}),
        json!({"items":[{"commit_sha":MOVED,"pipeline_id":PIPELINE}],"total":1}),
    ] {
        fixture.write("forge-checks.json", &rejected);
        assert!(fixture.review("checks", json!({})).await.is_err());
    }

    fixture.write("forge-checks.json", &page);
    let before = fixture.read("forge-calls");
    let mut source: Value = serde_json::from_str(&fixture.read("delivery-source.json")).unwrap();
    source["current"]["receipt"]["assignment"]["fencing_token"] = json!(8);
    fixture.write("delivery-source.json", &source);
    assert!(
        fixture
            .review("checks", json!({}))
            .await
            .unwrap_err()
            .contains("active Forge assignment")
    );
    assert_eq!(fixture.read("forge-calls"), before);
}

#[tokio::test]
async fn forge_patch_pages_preserve_utf8_and_reject_wrong_receipt_sizes() {
    let fixture = Fixture::new().with_review("Review");
    let prefix = "x".repeat(24 * 1024 - 1);
    let patch = format!("{prefix}Я\nsecond page");
    fs::write(fixture.root.path().join("source.patch"), &patch).unwrap();
    fixture.write("patch-receipt.json", &json!({"bytes":patch.len()}));
    let first = fixture.review("patch", json!({})).await.unwrap();
    assert_eq!(first["patch"], prefix);
    assert_eq!(first["next_offset"], prefix.len());
    let second = fixture
        .review("patch", json!({"offset":first["next_offset"]}))
        .await
        .unwrap();
    assert_eq!(second["patch"], "Я\nsecond page");
    assert!(second["next_offset"].is_null());
    assert!(
        fixture
            .review("patch", json!({"offset":prefix.len()+1}))
            .await
            .unwrap_err()
            .contains("UTF-8")
    );
    fixture.write("patch-receipt.json", &json!({"bytes":patch.len()-1}));
    assert!(
        fixture
            .review("patch", json!({}))
            .await
            .unwrap_err()
            .contains("size")
    );
}

#[test]
fn workflow_proof_matches_the_fleet_consumer_and_rejects_a_foreign_generation() {
    let values = BTreeMap::from([
        ("FLEET_AGENT_ID".into(), AGENT.into()),
        (
            "PROJECT_WORKFLOW_API_TOKEN".into(),
            "sdlc_pat_synthetic_market_a".into(),
        ),
        ("PROJECT_WORKFLOW_NAMESPACE_ID".into(), "101".into()),
    ]);
    let token = format!("fcd_{AGENT}.{}", "1".repeat(64));
    let revision = "a".repeat(64);
    let signed = proof(&values, &revision, &token).unwrap();
    assert_eq!(
        signed,
        "38ccb13f20d143d5097e0f2c658f4320b90392a137ed90e3bcd398152cca140c"
    );
    assert_ne!(signed, proof(&values, &"b".repeat(64), &token).unwrap());

    let keys: Vec<String> = REQUIRED_KEYS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let value = |key: &str| {
        Some(
            match key {
                "FLEET_AGENT_ID" => AGENT,
                "FLEET_CLI_PROTOCOL" => CLI_PROTOCOL,
                _ => "fixture",
            }
            .to_owned(),
        )
    };
    assert!(selected_environment(&keys, AGENT, REQUIRED_KEYS, value).is_ok());
    assert!(selected_environment(&keys, TASK, REQUIRED_KEYS, value).is_err());
    assert!(selected_environment(&keys[..6], AGENT, REQUIRED_KEYS, value).is_err());
}

#[test]
fn a_scoped_run_cannot_encode_a_null_forge_assignment() {
    let owner = scope().tracker;
    let mut value = serde_json::to_value(&owner).unwrap();
    assert_eq!(
        serde_json::from_value::<FleetTrackerTask>(value.clone()).unwrap(),
        owner
    );
    value["forge_session_id"] = Value::Null;
    assert!(serde_json::from_value::<FleetTrackerTask>(value).is_err());
}

#[tokio::test]
async fn tracker_start_uses_the_current_delivery_lease_and_refuses_a_replaced_lease() {
    let fixture = Fixture::new();
    fixture.lifecycle("lease-original", "lease-original");
    let cancel = CancelToken::new();
    let start = json!({"action":"start", "document":r#"{"idempotency_key":"test-start","fence":{"assignment_id":"spoofed"}}"#});
    let reply = fixture
        .assignment
        .tracker_action(&start, &cancel)
        .await
        .unwrap();
    assert_eq!(reply.exit_code, 0);
    let written: Value = serde_json::from_str(&fixture.read("tracker-write.json")).unwrap();
    let owner = &fixture.assignment.scope.tracker;
    assert_eq!(
        written,
        json!({"idempotency_key":"test-start", "fence":{
            "kind":"delivery", "assignment_id":owner.assignment_id, "execution_id":owner.execution_id,
            "fencing_token":7, "lease_id":"lease-original", "expected_lease_version":4
        }})
    );
    assert!(
        fixture
            .read("tracker-calls")
            .contains(&format!("sdlc stage start --task {TASK} --from-file -"))
    );

    fixture.lifecycle("lease-replaced", "lease-original");
    let Err(error) = fixture.assignment.tracker_action(&start, &cancel).await else {
        panic!("a stale lease must fail")
    };
    assert!(error.message.contains("lease changed"));
    assert_eq!(
        fixture
            .read("tracker-calls")
            .matches("sdlc stage start")
            .count(),
        1
    );
}

#[tokio::test]
async fn workflow_reports_use_the_bound_task_and_reject_a_stale_assignment_before_writing() {
    let fixture = Fixture::new();
    let cancel = CancelToken::new();
    let args =
        json!({"report":{"result":"done"}, "operation_key":"report-1", "expected_version":11});
    let reply = fixture.assignment.workflow(&args, &cancel).await.unwrap();
    assert_eq!(reply.exit_code, 0);
    assert_eq!(reply.output, r#"{"value":"[credential]"}"#);
    assert_eq!(fixture.read("workflow-report.json"), r#"{"result":"done"}"#);
    assert_eq!(
        fixture.read("workflow-calls"),
        "--json step --task=stage-workflow --report - --operation-key=report-1 --expected-version=11\n"
    );
    fixture.context(8);
    let Err(error) = fixture.assignment.workflow(&args, &cancel).await else {
        panic!("stale assignment must fail")
    };
    assert!(error.message.contains("assignment changed"));
    assert_eq!(fixture.read("workflow-calls").lines().count(), 1);
    let receipt = fixture
        .assignment
        .workflow(&json!({"operation_key":"report-1"}), &cancel)
        .await
        .unwrap();
    assert_eq!(receipt.exit_code, 0);
    assert!(
        fixture
            .read("workflow-calls")
            .ends_with("--json history --task=stage-workflow --operation-key=report-1\n")
    );
}

#[tokio::test]
async fn tracker_artifacts_require_a_matching_receipt_and_verified_bytes() {
    let fixture = Fixture::new();
    let owner = &fixture.assignment.scope.tracker;
    let content = "Fixture artifact contents";
    let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
    let reference = format!("tracker-attachment:{ARTIFACT}");
    let artifact = json!({"id":ARTIFACT, "issue_id":TASK, "file_name":"analysis.md",
        "size_bytes":content.len(), "content_type":"text/plain", "artifact":{
            "binding":{"assignment_id":owner.assignment_id,"execution_id":owner.execution_id},
            "receipt":{"reference":reference,"sha256":hash}
        }
    });
    fixture.write("upload.json", &artifact);
    fixture.write(
        "attachments.json",
        &json!({"attachments":[artifact],"total":1}),
    );
    fs::write(fixture.root.path().join("source.txt"), content).unwrap();

    let cancel = CancelToken::new();
    let upload = json!({"action":"upload_artifact", "file_name":"analysis.md", "content":content});
    assert_eq!(
        fixture
            .assignment
            .tracker_action(&upload, &cancel)
            .await
            .unwrap()
            .exit_code,
        0
    );
    assert_eq!(fixture.read("uploaded.txt"), content);
    let read =
        json!({"action":"read_artifact", "artifact_sha256":hash, "artifact_reference":reference});
    assert_eq!(
        fixture
            .assignment
            .tracker_action(&read, &cancel)
            .await
            .unwrap()
            .output,
        content
    );
    fs::write(
        fixture.root.path().join("source.txt"),
        "Changed artifact contents",
    )
    .unwrap();
    let Err(error) = fixture.assignment.tracker_action(&read, &cancel).await else {
        panic!("tampered bytes must fail")
    };
    assert!(error.message.contains("differs from its receipt"));
}
