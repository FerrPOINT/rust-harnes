use super::*;
use crate::server::fleet::WorkspaceCommand;

const SESSION: &str = "2038935d-388e-4bb5-b97d-2172ba90cba3";
const ACTOR: &str = "27687304-e32b-4918-b795-d6643dfac03b";
const PUBLICATION: &str = "91db07d0-b72b-43f9-a125-8e7700df212c";
const FORGE_PROJECT: &str = "63d478ad-dc16-4f69-a7a8-8083f23111cf";
const ATTEMPT: &str = "f8cd9e41-4269-40d1-87e0-7ee936bfa4f6";
const DESCRIPTOR: &str = "a7ddd74d-fe8e-4dde-9d95-a46a7e89ad29";
const IMAGE: &str = "registry.example.test/team/project";

impl Fixture {
    fn with_publication(mut self) -> Self {
        Arc::get_mut(&mut self.assignment.scope)
            .unwrap()
            .tracker
            .forge_session_id = Some(SESSION.to_owned());
        self.assignment.forge = Some(Arc::new(WorkspaceCommand::for_read_only_tests()));
        let owner = &self.assignment.scope.tracker;
        let mut context: Value = serde_json::from_str(&self.read("context.json")).unwrap();
        let source = &mut context["source_binding"];
        source["root_task_id"] = json!(TASK);
        source["base_ref"] = json!("refs/heads/main");
        source["candidate_ref"] = json!(format!("refs/heads/sdlc/{TASK}"));
        source["source_hash"] = json!("c".repeat(64));
        let workspace = json!({
            "workspace":{"id":WORKSPACE,"repository_id":REPO,"project_id":FORGE_PROJECT,
                "tracker_project_id":owner.project_id,"tracker_instance_id":TRACKER_NAMESPACE,
                "sources":[{"repository_id":REPO,"commit":HEAD}],
                "profile":{"checks":[{"key":"build","executor":"forge-build","kind":"build"}]}},
            "session":{"id":SESSION,"workspace_id":WORKSPACE,"task_id":TASK,
                "owner_subject":owner.machine_subject,"actor_id":ACTOR,"ended_at":null,
                "started_at":"2026-12-15T12:30:00+03:00",
                "machine_assignment":{"assignment_id":owner.assignment_id,"execution_id":owner.execution_id,
                    "agent_id":AGENT,"machine_subject":owner.machine_subject,"version":owner.assignment_version,
                    "task_id":TASK,"stage":"Development","source":source}}
        });
        context["root_task_id"] = json!(TASK);
        self.write("context.json", &context);
        self.write("forge-workspace.json", &workspace);
        self.write(&format!("operation-{PUBLICATION}.json"), &json!({
            "id":PUBLICATION,"workspace_id":WORKSPACE,"pipeline_id":PIPELINE,"state":"succeeded",
            "actor_id":ACTOR,"created_at":"2026-12-15T09:30:01Z",
            "request":{"action":"check","source_commit":HEAD,"recipe":"build"}
        }));
        self.write("forge-pipeline.json", &json!({
            "pipeline":{"id":PIPELINE,"status":"success","project_id":FORGE_PROJECT,"git_ref":HEAD},
            "plan":{"resolved_commit_sha":HEAD,"plan":{"jobs":[{"key":"regular"},
                {"key":"publish","image_publish":{"repository":IMAGE,"descriptor_artifact":"out/build.json","published_artifact":"out/image.json"}}]}},
            "stages":[{"id":STAGE,"pipeline_id":PIPELINE,"jobs":[
                {"id":JOB,"stage_id":STAGE,"name":"publish","status":"success"}]}]
        }));
        let image = format!("{IMAGE}@sha256:{}", "a".repeat(64));
        let descriptor_hash = "b".repeat(64);
        let artifact = json!({
            "schema":"forge/published-image/v1","sourceCommit":HEAD,
            "imageRef":image,"descriptorSha256":descriptor_hash
        });
        let file = format!("forge-artifact-{ARTIFACT}.json");
        self.write(&file, &artifact);
        let contents = self.read(&file);
        self.write(
            "forge-artifacts.json",
            &json!([
                {"id":DESCRIPTOR,"name":"out__build.json","job_id":JOB,"attempt_id":ATTEMPT,
                    "sha256":descriptor_hash,"purged_at":null},
                {"id":ARTIFACT,"name":"out__image.json","job_id":JOB,"attempt_id":ATTEMPT,
                    "sha256":format!("{:x}",sha2::Sha256::digest(contents.as_bytes())),
                    "size_bytes":contents.len(),"purged_at":null}
            ]),
        );
        self
    }

    async fn publication(&self) -> Result<Value, String> {
        let args = json!({"action":"publication","operation_id":PUBLICATION});
        let result = self
            .assignment
            .forge_action(&args, &CancelToken::new())
            .await
            .map_err(|error| error.message)?;
        assert_eq!(result.exit_code, 0, "{}", result.output);
        Ok(serde_json::from_str(&result.output).unwrap())
    }
}

#[tokio::test]
async fn developer_reads_the_verified_publication_for_its_current_build() {
    let fixture = Fixture::new().with_review("Development").with_publication();
    assert!(
        fixture
            .assignment
            .tools()
            .iter()
            .any(|tool| tool.name() == "forge_workspace")
    );
    let receipt = fixture.publication().await.unwrap();
    assert_eq!(
        receipt,
        json!({
            "operation_id":PUBLICATION,"pipeline_id":PIPELINE,"job_id":JOB,"artifact_id":ARTIFACT,
            "artifact_sha256":format!("{:x}",sha2::Sha256::digest(fixture.read(&format!("forge-artifact-{ARTIFACT}.json")).as_bytes())),
            "source_commit":HEAD,"image_ref":format!("{IMAGE}@sha256:{}","a".repeat(64)),
            "descriptor_sha256":"b".repeat(64)
        })
    );
    assert!(
        fixture
            .read("forge-calls")
            .contains(&format!("artifact download --id {ARTIFACT} --output "))
    );
    assert!(!fixture.read("forge-calls").contains("dev-workspace check"));
}

#[tokio::test]
async fn developer_publication_rejects_stale_operations_and_untrusted_artifacts() {
    let fixture = Fixture::new().with_review("Development").with_publication();
    let file = format!("operation-{PUBLICATION}.json");
    let operation: Value = serde_json::from_str(&fixture.read(&file)).unwrap();
    let mut stale = operation.clone();
    stale["created_at"] = json!("2026-12-15T09:29:59Z");
    fixture.write(&file, &stale);
    assert!(
        fixture
            .publication()
            .await
            .unwrap_err()
            .contains("current Developer session")
    );
    assert!(!fixture.read("forge-calls").contains("pipeline show"));
    fixture.write(&file, &operation);

    let artifacts: Value = serde_json::from_str(&fixture.read("forge-artifacts.json")).unwrap();
    let mut wrong_attempt = artifacts.clone();
    wrong_attempt[1]["attempt_id"] = json!(PIPELINE);
    fixture.write("forge-artifacts.json", &wrong_attempt);
    assert!(
        fixture
            .publication()
            .await
            .unwrap_err()
            .contains("job attempt")
    );
    assert!(!fixture.read("forge-calls").contains("artifact download"));
    fixture.write("forge-artifacts.json", &artifacts);

    let path = format!("forge-artifact-{ARTIFACT}.json");
    fs::write(
        fixture.root.path().join(&path),
        fixture
            .read(&path)
            .replace(IMAGE, "registry.example.test/team/changed"),
    )
    .unwrap();
    assert!(
        fixture
            .publication()
            .await
            .unwrap_err()
            .contains("checksum")
    );
}
