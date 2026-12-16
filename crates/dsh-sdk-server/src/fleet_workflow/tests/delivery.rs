use super::*;

const TEST_RESULT: &str = "29099014-701c-420b-9c63-374212340fc6";
const PUBLICATION: &str = "91db07d0-b72b-43f9-a125-8e7700df212c";
const DEPLOY_OP: &str = "3d730656-7096-441c-8204-e8742589ec03";
const FORGE_PROJECT: &str = "63d478ad-dc16-4f69-a7a8-8083f23111cf";
const ACTOR: &str = "27687304-e32b-4918-b795-d6643dfac03b";

impl Fixture {
    fn with_delivery(mut self) -> Self {
        let wiki = self.root.path().join("wiki");
        fs::write(
            &wiki,
            r#"#!/bin/sh
set -eu
test "$WIKI_TOKEN" = fixture-wiki-token
test -z "${CICD_API_TOKEN:-}${TASKTRACKER_TOKEN:-}${DEEPSEEK_API_KEY:-}"
printf '%s\n' "$*" >> wiki-calls
test "$1:$2:$3:$5:$7:$8" = '--output:json:--delivery-task:--delivery-namespace:doc:get'
cat wiki-plan.json
"#,
        )
        .unwrap();
        fs::set_permissions(&wiki, fs::Permissions::from_mode(0o700)).unwrap();
        let tools = Arc::get_mut(&mut self.assignment.tools).unwrap();
        tools.wiki_program = Some(wiki);
        tools
            .environment
            .insert("WIKI_TOKEN".into(), "fixture-wiki-token".into());
        let owner = &self.assignment.scope.tracker;
        let context: Value = serde_json::from_str(&self.read("context.json")).unwrap();
        let assignment = &context["assignment"];
        let mut source = context["source_binding"].clone();
        source["root_task_id"] = json!(TASK);
        source["source_hash"] = json!("c".repeat(64));
        source["namespace"]["namespace_id"] = json!(TRACKER_NAMESPACE);
        self.write("context.json", &json!({
            "stage":"Deployment","status":"InProgress","previous_result_id":TEST_RESULT,"assignment":assignment
        }));
        self.write("delivery-source.json", &json!({"state":"bound","binding":source,"current":{"receipt":{
            "assignment":{"assignment_id":owner.assignment_id,"execution_id":owner.execution_id,
                "agent_id":AGENT,"machine_subject":owner.machine_subject,"fencing_token":owner.assignment_version},
            "task":{"task_id":TASK,"stage":"Deployment","status":"InProgress","cycle":2,"previous_result_id":TEST_RESULT}
        }}}));
        self.write(&format!("{TEST_RESULT}.json"), &json!({
            "task_id":TASK,"result_id":TEST_RESULT,"previous_result_id":REVIEW_RESULT,
            "previous_stage":"Testing","next_stage":"Deployment","cycle":2,"output":{"role":"tester","verdict":"passed"}
        }));
        let mut review: Value =
            serde_json::from_str(&self.read(&format!("{REVIEW_RESULT}.json"))).unwrap();
        review["output"]["verdict"] = json!("approved");
        self.write(&format!("{REVIEW_RESULT}.json"), &review);
        let mut developer: Value =
            serde_json::from_str(&self.read(&format!("{DEV_RESULT}.json"))).unwrap();
        developer["output"]["pull_requests"][0]["publication_operation_id"] = json!(PUBLICATION);
        self.write(&format!("{DEV_RESULT}.json"), &developer);
        self.write("forge-workspace.json", &json!({
            "workspace":{"id":WORKSPACE,"repository_id":REPO,"project_id":FORGE_PROJECT,
                "tracker_project_id":owner.project_id,"tracker_instance_id":TRACKER_NAMESPACE,"version":11,
                "profile":{"checks":[{"key":"build","executor":"forge-build","kind":"build"},
                    {"key":"stage","executor":"forge-delivery","kind":"deployment"}]}},
            "session":{"workspace_id":WORKSPACE,"task_id":TASK,"owner_subject":owner.machine_subject,"actor_id":ACTOR,
                "started_at":"2026-12-15T12:30:00+03:00","ended_at":null,
                "machine_assignment":{"assignment_id":owner.assignment_id,"execution_id":owner.execution_id,
                    "agent_id":AGENT,"machine_subject":owner.machine_subject,"version":owner.assignment_version,
                    "task_id":TASK,"stage":"Deployment","source":source}}
        }));
        self.write("forge-pulls.json", &json!({
            "items":[{"repository_id":REPO,"number":3,"id":PULL,"status":"merged","merge_commit_sha":MOVED,"target_branch":"main"}]
        }));
        self.write(
            "forge-merge-comparison.json",
            &json!({
                "head":MOVED,"merge_base":HEAD,"total":0,"patch_truncated":false,"patch":""
            }),
        );
        self.write(&format!("operation-{PUBLICATION}.json"), &json!({
            "id":PUBLICATION,"workspace_id":WORKSPACE,"pipeline_id":PIPELINE,"state":"succeeded",
            "request":{"action":"check","source_commit":HEAD,"recipe":"build"}
        }));
        self.write("forge-pipeline.json", &json!({
            "pipeline":{"id":PIPELINE,"project_id":FORGE_PROJECT,"status":"success","git_ref":HEAD},
            "plan":{"resolved_commit_sha":HEAD}
        }));
        self.write(
            "wiki-plan.json",
            &json!({"body_markdown":"# Disposable delivery plan"}),
        );
        self.delivery_operation("2026-12-15T09:30:15Z", "failed");
        self
    }

    fn delivery_operation(&self, created_at: &str, state: &str) {
        self.write(&format!("operation-{DEPLOY_OP}.json"), &json!({
            "id":DEPLOY_OP,"workspace_id":WORKSPACE,"actor_id":ACTOR,"state":state,"created_at":created_at,
            "request":{"action":"check","source_commit":HEAD,"source_pipeline_id":PIPELINE,"recipe":"stage"}
        }));
    }

    async fn delivery(&self, action: &str) -> Result<Value, String> {
        let args = json!({"action":action,"operation_id":DEPLOY_OP,"expected_version":11,"recipe":"stage"});
        let reply = self
            .assignment
            .delivery_action(&args, &CancelToken::new())
            .await
            .map_err(|error| error.message)?;
        assert_eq!(reply.exit_code, 0, "{}", reply.output);
        Ok(serde_json::from_str(&reply.output).unwrap())
    }
}

#[tokio::test]
async fn deploy_uses_the_accepted_publication_and_the_scoped_wiki_plan() {
    let fixture = Fixture::new().with_review("Deployment").with_delivery();
    assert!(
        fixture
            .assignment
            .tools()
            .iter()
            .any(|tool| tool.name() == "forge_delivery")
    );
    let candidate = fixture.delivery("candidate").await.unwrap();
    assert_eq!(candidate["tester"]["result_id"], TEST_RESULT);
    assert_eq!(
        fixture.delivery("publication").await.unwrap()["pipelineId"],
        PIPELINE
    );
    assert_eq!(
        fixture.delivery("plan").await.unwrap()["body_markdown"],
        "# Disposable delivery plan"
    );
    let deploy = fixture.delivery("deploy").await.unwrap();
    assert_eq!(deploy["queued"], true);
    assert_eq!(
        fixture.read("delivery-check").trim(),
        format!(
            "dev-workspace check --workspace {WORKSPACE} --operation-id {DEPLOY_OP} --expected-version 11 --recipe stage --commit {HEAD} --source-pipeline {PIPELINE}"
        )
    );
    let project = fixture.assignment.scope.tracker.project_id.replace('-', "");
    assert!(fixture.read("wiki-calls").lines().all(|line| line == format!(
        "--output json --delivery-task {TASK} --delivery-namespace {TRACKER_NAMESPACE} doc get devops-delivery-{project}"
    )));
}

#[tokio::test]
async fn deploy_refuses_moved_publication_stale_session_and_missing_plan_before_writing() {
    let fixture = Fixture::new().with_review("Deployment").with_delivery();
    fixture.write(
        "forge-review.json",
        &json!({"pull_request_id":PULL,"head_sha":MOVED}),
    );
    assert!(
        fixture
            .delivery("deploy")
            .await
            .unwrap_err()
            .contains("accepted Developer commit")
    );
    fixture.write(
        "forge-review.json",
        &json!({"pull_request_id":PULL,"head_sha":HEAD}),
    );
    let mut workspace: Value = serde_json::from_str(&fixture.read("forge-workspace.json")).unwrap();
    workspace["session"]["machine_assignment"]["version"] = json!(8);
    fixture.write("forge-workspace.json", &workspace);
    assert!(
        fixture
            .delivery("deploy")
            .await
            .unwrap_err()
            .contains("current DevOps assignment")
    );
    workspace["session"]["machine_assignment"]["version"] = json!(7);
    fixture.write("forge-workspace.json", &workspace);
    fixture.write("wiki-plan.json", &json!({"body_markdown":" "}));
    assert!(
        fixture
            .delivery("deploy")
            .await
            .unwrap_err()
            .contains("published Wiki delivery plan")
    );
    assert!(!fixture.root.path().join("delivery-check").exists());
}

#[tokio::test]
async fn reconcile_reuses_the_original_operation_and_refuses_a_receipt_before_the_session() {
    let fixture = Fixture::new().with_review("Deployment").with_delivery();
    fixture.delivery_operation("2026-12-15T12:29:59+03:00", "failed");
    assert!(
        fixture
            .delivery("reconcile")
            .await
            .unwrap_err()
            .contains("accepted deployment")
    );
    fixture.delivery_operation("2026-12-15T09:30:15Z", "failed");
    assert_eq!(
        fixture.delivery("reconcile").await.unwrap()["reconciled"],
        true
    );
    fixture.delivery_operation("2026-12-15T09:30:15Z", "succeeded");
    assert_eq!(
        fixture.delivery("reconcile").await.unwrap()["state"],
        "succeeded"
    );
    assert_eq!(
        fixture.read("delivery-reconcile").trim(),
        format!("dev-workspace reconcile --workspace {WORKSPACE} --operation-id {DEPLOY_OP}")
    );
    assert!(!fixture.root.path().join("delivery-check").exists());
}

#[tokio::test]
async fn merge_recovers_the_receipt_after_a_lost_reply_and_does_not_repeat_the_write() {
    let fixture = Fixture::new().with_review("Deployment").with_delivery();
    let merged: Value = serde_json::from_str(&fixture.read("forge-pulls.json")).unwrap();
    fixture.write("forge-merged-pulls.json", &merged);
    fixture.write("forge-pulls.json", &json!({
        "items":[{"repository_id":REPO,"number":3,"id":PULL,"status":"open","target_branch":"main"}]
    }));
    assert!(
        fixture
            .delivery("publication")
            .await
            .unwrap_err()
            .contains("cannot be confirmed")
    );
    fixture.write("wiki-plan.json", &json!({"body_markdown":""}));
    assert!(
        fixture
            .delivery("merge")
            .await
            .unwrap_err()
            .contains("published Wiki delivery plan")
    );
    fixture.write(
        "wiki-plan.json",
        &json!({"body_markdown":"# Disposable delivery plan"}),
    );
    let mut developer: Value =
        serde_json::from_str(&fixture.read(&format!("{DEV_RESULT}.json"))).unwrap();
    let accepted = developer["output"]["pull_requests"].clone();
    developer["output"]["pull_requests"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "repository_id":REPO,"pull_request_id":TEST_RESULT,"head_sha":HEAD
        }));
    fixture.write(&format!("{DEV_RESULT}.json"), &developer);
    assert!(
        fixture
            .delivery("merge")
            .await
            .unwrap_err()
            .contains("cannot be confirmed")
    );
    assert!(!fixture.root.path().join("forge-merges").exists());
    developer["output"]["pull_requests"] = accepted;
    fixture.write(&format!("{DEV_RESULT}.json"), &developer);

    let publication = fixture.delivery("merge").await.unwrap();
    let merge = &publication["merges"][0];
    assert_eq!(merge["head_sha"], HEAD);
    assert_eq!(merge["merge_commit_sha"], MOVED);
    assert_eq!(merge["target_branch"], "main");
    assert_eq!(fixture.delivery("merge").await.unwrap(), publication);
    assert_eq!(fixture.read("forge-merges").lines().count(), 1);
}

#[tokio::test]
async fn deploy_rejects_merge_content_or_ancestry_that_differs_from_the_tested_head() {
    let fixture = Fixture::new().with_review("Deployment").with_delivery();
    let comparison: Value =
        serde_json::from_str(&fixture.read("forge-merge-comparison.json")).unwrap();
    for (field, invalid) in [
        ("merge_base", json!(MOVED)),
        ("patch", json!("extra")),
        ("patch_truncated", json!(true)),
    ] {
        let mut wrong = comparison.clone();
        wrong[field] = invalid;
        fixture.write("forge-merge-comparison.json", &wrong);
        assert!(
            fixture
                .delivery("deploy")
                .await
                .unwrap_err()
                .contains("merge content differs")
        );
    }
    assert!(!fixture.root.path().join("delivery-check").exists());
}
