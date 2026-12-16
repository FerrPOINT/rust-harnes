//! Deployment actions scoped to the accepted Tester result and Forge publication.

use chrono::DateTime;
use dsh_tools::{CancelToken, ToolFailure};
use serde_json::{Map, Value, json};

use super::forge::{AssignedForge, array, field, git_commit, qualified_repository, symbolic_key};
use super::review::TestingCandidate;
use super::{CliReply, WorkflowAssignment, json_object, positive_integer, uuid_text};

const ACTIONS: &[&str] = &[
    "candidate",
    "plan",
    "workspace",
    "publication",
    "merge",
    "environments",
    "deploy",
    "operation",
    "reconcile",
];

pub(super) fn schema() -> Map<String, Value> {
    Map::from_iter([
        ("type".to_owned(), json!("object")),
        ("required".to_owned(), json!(["action"])),
        (
            "properties".to_owned(),
            json!({
                "action": {"type":"string","enum":ACTIONS},
                "operation_id": {"type":"string","description":"Original Forge operation UUID for deploy, operation, or reconcile."},
                "expected_version": {"type":"integer","description":"Expected version from workspace."},
                "recipe": {"type":"string","description":"Published Forge delivery recipe from the workspace profile and Wiki plan."}
            }),
        ),
    ])
}

impl WorkflowAssignment {
    pub(super) async fn delivery_action(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let action = field(
            &args["action"],
            |action| ACTIONS.contains(&action),
            "Choose a Forge delivery action",
        )?;
        let current = self.context(cancel).await?;
        if current.exit_code != 0 {
            return Ok(current);
        }
        let context: Value = self.verify_context(&current.output)?.into();
        if context["stage"] != "Deployment"
            || context["status"] != "InProgress"
            || self.scope.tracker.forge_session_id.is_some()
        {
            return Err(ToolFailure::new(
                "Forge delivery requires the current DevOps assignment",
            ));
        }
        let tested = self
            .read_result(&context["previous_result_id"], cancel)
            .await?;
        if tested.exit_code != 0 {
            return Ok(tested);
        }
        let tester: Value = json_object(&tested.output)?.into();
        if tester["output"]["role"] != "tester"
            || tester["previous_stage"] != "Testing"
            || tester["next_stage"] != "Deployment"
        {
            return Err(ToolFailure::new(
                "Tracker returned no accepted Tester result for this DevOps assignment",
            ));
        }
        let candidate = match self
            .reviewed_candidate(&tester["previous_result_id"], cancel)
            .await?
        {
            Ok(candidate) => candidate,
            Err(reply) => return Ok(reply),
        };
        if candidate.reviewer["cycle"] != tester["cycle"] {
            return Err(ToolFailure::new(
                "Accepted Tester and Reviewer results differ in cycle",
            ));
        }
        let (source, registered) = match self.active_forge_source(&context, cancel).await? {
            Ok(source) => source,
            Err(reply) => return Ok(reply),
        };
        if source["root_task_id"] != self.scope.tracker.task_id
            || registered["cycle"] != tester["cycle"]
            || registered["previous_result_id"] != tester["result_id"]
        {
            return Err(ToolFailure::new(
                "Tracker source differs from the active DevOps assignment",
            ));
        }
        if action == "candidate" {
            return Ok(CliReply::json(
                json!({"tester":tester,"reviewer":candidate.reviewer,"developer":candidate.developer}),
            ));
        }
        if action == "plan" {
            return self.delivery_plan(&source, cancel).await;
        }
        let found = match self.read_forge_workspace(&source, cancel).await? {
            Ok(found) => found,
            Err(reply) => return Ok(reply),
        };
        let card = &found.details["workspace"];
        match action {
            "workspace" => return Ok(found.response),
            "environments" => {
                let project = field(
                    &card["project_id"],
                    uuid_text,
                    "Forge workspace project UUID is missing",
                )?;
                return self
                    .forge_cli(&["environment", "list", "--project", project], None, cancel)
                    .await;
            }
            "operation" => {
                let id = field(
                    &args["operation_id"],
                    uuid_text,
                    "Use the original Forge operation UUID",
                )?;
                return self
                    .forge_workspace_cli(&found, "operation", &["--operation-id", id], cancel)
                    .await;
            }
            _ => {}
        }
        let publication = match self
            .source_publication(&found, &tester, &candidate, cancel)
            .await?
        {
            Ok(publication) => publication,
            Err(reply) => return Ok(reply),
        };
        if action != "publication"
            && !self.current_forge_session(&found, &source, &context["stage"])
        {
            return Err(ToolFailure::new(
                "Forge delivery session does not match the current DevOps assignment",
            ));
        }
        if action == "merge" {
            let plan = self.require_delivery_plan(&source, cancel).await?;
            if plan.exit_code != 0 {
                return Ok(plan);
            }
        }
        let merges = match self
            .confirmed_merges(&found, &candidate, action == "merge", cancel)
            .await?
        {
            Ok(merges) => merges,
            Err(reply) => return Ok(reply),
        };
        if matches!(action, "publication" | "merge") {
            return Ok(CliReply::json(json!({
                "commit":publication.commit,"pipelineId":publication.pipeline_id,
                "operation":publication.operation,"pipeline":publication.pipeline,"merges":merges
            })));
        }
        let id = field(
            &args["operation_id"],
            uuid_text,
            "Use the original Forge operation UUID",
        )?;
        let recipes = array(
            &card["profile"]["checks"],
            "Forge returned no published delivery profile",
        )?;
        if action == "reconcile" {
            let readback = self
                .forge_workspace_cli(&found, "operation", &["--operation-id", id], cancel)
                .await?;
            if readback.exit_code != 0 {
                return Ok(readback);
            }
            let operation: Value = json_object(&readback.output)?.into();
            if !publication.matches_operation(&operation, id, &found, recipes) {
                return Err(ToolFailure::new(
                    "Forge operation does not match the accepted deployment",
                ));
            }
            if operation["state"] == "succeeded" {
                return Ok(readback);
            }
            return self
                .forge_workspace_cli(&found, "reconcile", &["--operation-id", id], cancel)
                .await;
        }
        let recipe = field(
            &args["recipe"],
            symbolic_key,
            "Use the published Forge delivery recipe",
        )?;
        if !delivery_recipe(recipes, &args["recipe"]) {
            return Err(ToolFailure::new(
                "Recipe is outside the published Forge delivery profile",
            ));
        }
        let version = positive_integer(&args["expected_version"])
            .ok_or_else(|| ToolFailure::new("Use the expected Forge workspace version"))?
            .to_string();
        let plan = self.require_delivery_plan(&source, cancel).await?;
        if plan.exit_code != 0 {
            return Ok(plan);
        }
        self.forge_workspace_cli(
            &found,
            "check",
            &[
                "--operation-id",
                id,
                "--expected-version",
                &version,
                "--recipe",
                recipe,
                "--commit",
                &publication.commit,
                "--source-pipeline",
                &publication.pipeline_id,
            ],
            cancel,
        )
        .await
    }

    async fn require_delivery_plan(
        &self,
        source: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let plan = self.delivery_plan(source, cancel).await?;
        if plan.exit_code == 0
            && json_object(&plan.output)?
                .get("body_markdown")
                .and_then(Value::as_str)
                .is_none_or(|body| body.trim().is_empty())
        {
            return Err(ToolFailure::new(
                "The published Wiki delivery plan is missing",
            ));
        }
        Ok(plan)
    }

    async fn delivery_plan(
        &self,
        source: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let namespace = field(
            &source["namespace"]["namespace_id"],
            uuid_text,
            "Wiki delivery namespace is missing",
        )?;
        let owner = &self.scope.tracker;
        let slug = format!("devops-delivery-{}", owner.project_id.replace('-', ""));
        let args = [
            "--delivery-task",
            &owner.task_id,
            "--delivery-namespace",
            namespace,
            "doc",
            "get",
            &slug,
        ];
        self.wiki_cli(&args, cancel).await
    }

    async fn source_publication(
        &self,
        found: &AssignedForge<'_>,
        tester: &Value,
        candidate: &TestingCandidate,
        cancel: &CancelToken,
    ) -> Result<Result<Publication, CliReply>, ToolFailure> {
        if candidate.reviewer["output"]["verdict"] != "approved"
            || tester["output"]["verdict"] != "passed"
        {
            return Err(ToolFailure::new(
                "Deployment requires approved Reviewer and passing Tester results",
            ));
        }
        let pulls = array(
            &candidate.developer["output"]["pull_requests"],
            "Tracker returned no candidate pull requests",
        )?;
        let mut published = pulls.iter().filter(|pull| {
            pull["repository_id"] == found.repository
                && pull["publication_operation_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
        });
        let publication = published
            .next()
            .filter(|_| published.next().is_none())
            .ok_or_else(|| {
                ToolFailure::new("No unique accepted publication for the assigned Forge workspace")
            })?;
        let commit = field(
            &publication["head_sha"],
            git_commit,
            "Accepted Developer commit is missing",
        )?;
        let id = field(
            &publication["publication_operation_id"],
            uuid_text,
            "Developer publication operation UUID is missing",
        )?;
        let build = match self.forge_build_operation(found, id, cancel).await? {
            Ok(build) => build,
            Err(reply) => return Ok(Err(reply)),
        };
        if build.commit != commit {
            return Err(ToolFailure::new(
                "Forge publication does not match the accepted Developer commit",
            ));
        }
        let detail = match self.forge_build_pipeline(found, &build, cancel).await? {
            Ok(detail) => detail,
            Err(reply) => return Ok(Err(reply)),
        };
        Ok(Ok(Publication {
            commit: build.commit,
            pipeline_id: build.pipeline_id,
            operation: build.operation,
            pipeline: detail,
        }))
    }

    async fn confirmed_merges(
        &self,
        found: &AssignedForge<'_>,
        candidate: &TestingCandidate,
        merge: bool,
        cancel: &CancelToken,
    ) -> Result<Result<Vec<Value>, CliReply>, ToolFailure> {
        let pulls = array(
            &candidate.developer["output"]["pull_requests"],
            "Tracker returned no candidate pull requests",
        )?;
        let listed = self.forge_pull_requests(found, cancel).await?;
        if listed.exit_code != 0 {
            return Ok(Err(listed));
        }
        let catalog: Value = json_object(&listed.output)?.into();
        let mut checked = Vec::with_capacity(pulls.len());
        for pull in pulls {
            let repository = field(
                &pull["repository_id"],
                uuid_text,
                "Accepted PR repository UUID is missing",
            )?;
            let id = field(
                &pull["pull_request_id"],
                uuid_text,
                "Accepted PR UUID is missing",
            )?;
            let head = field(
                &pull["head_sha"],
                git_commit,
                "Accepted Developer commit is missing",
            )?;
            let current = linked_pull(&catalog, repository, id)?
                .filter(|item| item["status"] == "merged" || (merge && item["status"] == "open"))
                .ok_or_else(|| {
                    ToolFailure::new(
                        "An accepted Developer pull request cannot be confirmed for delivery",
                    )
                })?;
            let number = positive_integer(&current["number"])
                .filter(|number| *number <= i32::MAX as u64)
                .ok_or_else(|| {
                    ToolFailure::new("Forge returned no accepted pull request number")
                })?;
            let reviewed = self
                .forge_cli(
                    &[
                        "pr",
                        "review-context",
                        "--repository-id",
                        repository,
                        "--number",
                        &number.to_string(),
                    ],
                    None,
                    cancel,
                )
                .await?;
            if reviewed.exit_code != 0 {
                return Ok(Err(reviewed));
            }
            let observed: Value = json_object(&reviewed.output)?.into();
            if observed["pull_request_id"] != id || observed["head_sha"] != head {
                return Err(ToolFailure::new(
                    "Forge pull request differs from the accepted Developer commit",
                ));
            }
            let fetched = self
                .forge_cli(&["repository", "get", "--id", repository], None, cancel)
                .await?;
            if fetched.exit_code != 0 {
                return Ok(Err(fetched));
            }
            let metadata: Value = json_object(&fetched.output)?.into();
            if metadata["id"] != repository {
                return Err(ToolFailure::new(
                    "Forge repository differs from the accepted Developer result",
                ));
            }
            let name = field(
                &metadata["public_name"],
                qualified_repository,
                "Forge returned no qualified repository name",
            )?;
            checked.push((
                current.clone(),
                repository,
                id,
                head,
                number,
                name.to_owned(),
            ));
        }

        let mut merges = Vec::with_capacity(checked.len());
        for (mut item, repository, id, head, number, name) in checked {
            if item["status"] == "open" {
                // Forge checks the accepted head and current DevOps assignment before mutating.
                let requested = self
                    .forge_cli(
                        &[
                            "pr",
                            "merge",
                            "--repo",
                            &name,
                            "--number",
                            &number.to_string(),
                        ],
                        None,
                        cancel,
                    )
                    .await;
                let observed = self.forge_pull_requests(found, cancel).await?;
                if observed.exit_code != 0 {
                    return Ok(Err(observed));
                }
                let catalog: Value = json_object(&observed.output)?.into();
                if let Some(merged) = linked_pull(&catalog, repository, id)?
                    .filter(|entry| entry["status"] == "merged" && entry["number"] == number)
                {
                    item = merged.clone();
                } else {
                    let requested = requested?;
                    if requested.exit_code != 0 {
                        return Ok(Err(requested));
                    }
                    return Err(ToolFailure::new(
                        "Forge did not confirm the accepted pull request merge",
                    ));
                }
            }
            let merge_commit = field(
                &item["merge_commit_sha"],
                git_commit,
                "Forge did not return the merge commit",
            )?;
            let compared = self
                .forge_cli(
                    &[
                        "repository",
                        "compare",
                        "--repo",
                        &name,
                        "--from",
                        head,
                        "--to",
                        merge_commit,
                    ],
                    None,
                    cancel,
                )
                .await?;
            if compared.exit_code != 0 {
                return Ok(Err(compared));
            }
            let comparison: Value = json_object(&compared.output)?.into();
            if comparison["head"] != merge_commit
                || comparison["merge_base"] != head
                || comparison["total"].as_u64() != Some(0)
                || comparison["patch_truncated"] != false
                || comparison["patch"] != ""
            {
                return Err(ToolFailure::new(
                    "Forge merge content differs from the accepted Developer commit",
                ));
            }
            merges.push(json!({
                "repository_id":repository,"pull_request_id":id,"number":number,"target_branch":item["target_branch"],
                "head_sha":head,"merge_commit_sha":merge_commit,"comparison":comparison
            }));
        }
        Ok(Ok(merges))
    }
}

fn linked_pull<'a>(
    catalog: &'a Value,
    repository: &str,
    id: &str,
) -> Result<Option<&'a Value>, ToolFailure> {
    let linked = array(
        &catalog["items"],
        "Forge returned no task-linked pull requests",
    )?;
    let mut matching = linked
        .iter()
        .filter(|item| item["repository_id"] == repository && item["id"] == id);
    let pull = matching.next();
    if matching.next().is_some() {
        return Err(ToolFailure::new(
            "Forge returned duplicate task-linked pull requests",
        ));
    }
    Ok(pull)
}

struct Publication {
    commit: String,
    pipeline_id: String,
    operation: Value,
    pipeline: Value,
}

impl Publication {
    fn matches_operation(
        &self,
        operation: &Value,
        id: &str,
        found: &AssignedForge<'_>,
        recipes: &[Value],
    ) -> bool {
        let session = &found.details["session"];
        let request = &operation["request"];
        let parse = |value: &Value| {
            value
                .as_str()
                .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
        };
        let current_session = parse(&operation["created_at"])
            .zip(parse(&session["started_at"]))
            .is_some_and(|(created, started)| created >= started);
        operation["id"] == id
            && operation["workspace_id"] == found.workspace
            && session["actor_id"].as_str().is_some_and(uuid_text)
            && operation["actor_id"] == session["actor_id"]
            && current_session
            && request["action"] == "check"
            && request["source_commit"] == self.commit
            && request["source_pipeline_id"] == self.pipeline_id
            && delivery_recipe(recipes, &request["recipe"])
    }
}

fn delivery_recipe(recipes: &[Value], key: &Value) -> bool {
    key.as_str().is_some_and(symbolic_key)
        && recipes
            .iter()
            .any(|recipe| recipe["key"] == *key && recipe["executor"] == "forge-delivery")
}
