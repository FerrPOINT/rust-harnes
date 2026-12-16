use super::*;

const REGISTRY: &str = "8f593379-401c-4a2d-b289-ba0e9228dc26";
const OTHER_PROJECT: &str = "91db07d0-b72b-43f9-a125-8e7700df212c";

impl Fixture {
    fn with_planning(mut self) -> Self {
        let wiki = self.root.path().join("wiki");
        fs::write(
            &wiki,
            r#"#!/bin/sh
set -eu
test "$WIKI_TOKEN" = fixture-wiki-token
test -z "${CICD_API_TOKEN:-}${TASKTRACKER_TOKEN:-}${DEEPSEEK_API_KEY:-}"
printf '%s\n' "$*" >> wiki-planning-calls
test "$1:$2" = "--output:json"
shift 2
case "$1:$2" in
    space:list) cat wiki-spaces.json ;;
    space:project-contexts) cat "wiki-space-$3-$7.json" ;;
    search:query) printf '{"results":[{"title":"Project guide"}]}' ;;
    *) exit 5 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&wiki, fs::Permissions::from_mode(0o700)).unwrap();
        let tools = Arc::get_mut(&mut self.assignment.tools).unwrap();
        tools.wiki_program = Some(wiki);
        tools
            .environment
            .insert("WIKI_TOKEN".into(), "fixture-wiki-token".into());
        let context: Value = serde_json::from_str(&self.read("context.json")).unwrap();
        let mut source = context["source_binding"].clone();
        source["root_task_id"] = json!(TASK);
        source["base_ref"] = json!("refs/heads/main");
        source["namespace"] =
            json!({"namespace_id":TRACKER_NAMESPACE,"registry_instance_id":REGISTRY});
        self.write(
            "delivery-source.json",
            &json!({"state":"bound","binding":source}),
        );
        self.write(
            "forge-repository.json",
            &json!({
                "id":REPO,"public_name":"local/source","namespace":source["namespace"]
            }),
        );
        self.write("forge-commits.json", &json!({"items":[{"sha":HEAD}]}));
        self.write(
            "wiki-spaces.json",
            &json!({"spaces":[
                {"key":"engineering","name":"Engineering"},{"key":"archive","name":"Archive"},
                {"key":"external","name":"External"}
            ]}),
        );
        let project = &self.assignment.scope.tracker.project_id;
        let active = json!({"lifecycle":{"project":{"project_id":project},"archived":false}});
        let archived = json!({"lifecycle":{"project":{"project_id":project},"archived":true}});
        let foreign =
            json!({"lifecycle":{"project":{"project_id":OTHER_PROJECT},"archived":false}});
        self.write(
            "wiki-space-engineering-0.json",
            &json!({"projects":[foreign],"has_more":true}),
        );
        self.write(
            "wiki-space-engineering-50.json",
            &json!({"projects":[active],"has_more":false}),
        );
        self.write(
            "wiki-space-archive-0.json",
            &json!({"projects":[archived],"has_more":false}),
        );
        self.write(
            "wiki-space-external-0.json",
            &json!({"projects":[foreign],"has_more":false}),
        );
        self
    }

    async fn planning(&self, wiki: bool, args: Value) -> Result<Value, String> {
        let cancel = CancelToken::new();
        let reply = if wiki {
            self.assignment.wiki_project(&args, &cancel).await
        } else {
            self.assignment.forge_source(&args, &cancel).await
        }
        .map_err(|error| error.message)?;
        assert_eq!(reply.exit_code, 0, "{}", reply.output);
        Ok(serde_json::from_str(&reply.output).unwrap())
    }
}

#[tokio::test]
async fn planning_forge_reads_only_the_bound_namespace_and_current_base_revision() {
    let fixture = Fixture::new().with_review("Analysis").with_planning();
    assert!(
        fixture
            .assignment
            .tools()
            .iter()
            .any(|tool| tool.name() == "forge_source")
    );
    let context = fixture
        .planning(false, json!({"action":"context"}))
        .await
        .unwrap();
    assert_eq!(
        context,
        json!({"repository_id":REPO,"repository":"local/source","ref":"refs/heads/main","commit":HEAD})
    );
    assert_eq!(
        fixture
            .planning(
                false,
                json!({"action":"tree","commit":HEAD,"path":"src","offset":20})
            )
            .await
            .unwrap()["found"],
        true
    );
    assert!(
        fixture
            .planning(
                false,
                json!({"action":"blob","commit":HEAD,"path":"src/../file"})
            )
            .await
            .unwrap_err()
            .contains("Invalid repository path")
    );
    assert!(
        fixture
            .planning(false, json!({"action":"tree","commit":HEAD,"offset":-1}))
            .await
            .unwrap_err()
            .contains("offset")
    );
    fixture.write("forge-commits.json", &json!({"items":[{"sha":MOVED}]}));
    assert!(
        fixture
            .planning(
                false,
                json!({"action":"blob","commit":HEAD,"path":"src/file.rs"})
            )
            .await
            .unwrap_err()
            .contains("base branch changed")
    );
    fixture.write("forge-repository.json", &json!({
        "id":REPO,"public_name":"local/source","namespace":{"namespace_id":TRACKER_NAMESPACE,"registry_instance_id":OTHER_PROJECT}
    }));
    assert!(
        fixture
            .planning(false, json!({"action":"context"}))
            .await
            .unwrap_err()
            .contains("Tracker source binding")
    );
    let calls = fixture.read("forge-calls");
    assert!(calls.lines().any(|line| line == format!(
        "--output json repository tree --repo local/source --git-ref {HEAD} --path src --limit 20 --offset 20"
    )));
    assert!(!calls.contains("repository blob"));
}

#[tokio::test]
async fn planning_wiki_pages_project_links_and_searches_only_a_current_linked_space() {
    let fixture = Fixture::new().with_review("Architecture").with_planning();
    assert!(
        fixture
            .assignment
            .tools()
            .iter()
            .any(|tool| tool.name() == "wiki_project")
    );
    let list = fixture.planning(true, json!({})).await.unwrap();
    assert_eq!(
        list["spaces"],
        json!([{"key":"engineering","name":"Engineering"}])
    );
    let result = fixture
        .planning(
            true,
            json!({"space":"engineering","query":"--deployment guide","offset":20}),
        )
        .await
        .unwrap();
    assert_eq!(result["results"][0]["title"], "Project guide");
    for space in ["archive", "external"] {
        assert!(
            fixture
                .planning(true, json!({"space":space,"query":"guide"}))
                .await
                .unwrap_err()
                .contains("linked Wiki space")
        );
    }
    let calls = fixture.read("wiki-planning-calls");
    assert!(calls.contains("project-contexts engineering --limit 50 --offset 50"));
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.contains("search query"))
            .collect::<Vec<_>>(),
        [
            "--output json search query --space engineering --limit 20 --offset 20 -- --deployment guide"
        ]
    );
}

#[tokio::test]
async fn planning_tools_recheck_assignment_and_stage_before_any_product_read() {
    let fixture = Fixture::new().with_review("Review").with_planning();
    assert!(
        fixture
            .planning(false, json!({"action":"context"}))
            .await
            .unwrap_err()
            .contains("Analysis or Architecture")
    );
    let mut context: Value = serde_json::from_str(&fixture.read("context.json")).unwrap();
    context["stage"] = json!("Architecture");
    context["assignment"]["version"] = json!(8);
    fixture.write("context.json", &context);
    assert!(
        fixture
            .planning(true, json!({}))
            .await
            .unwrap_err()
            .contains("assignment changed")
    );
    assert!(!fixture.root.path().join("wiki-planning-calls").exists());
    assert!(!fixture.root.path().join("forge-calls").exists());
}
