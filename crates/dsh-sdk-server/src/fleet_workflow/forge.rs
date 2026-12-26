//! Developer operations for the Forge session admitted with this Fleet run.

use std::path::Path;

use dsh_tools::{CancelToken, ToolFailure};
use serde_json::{Map, Value, json};
use tokio::process::Command;
use url::Url;

use super::{CliReply, Service, WorkflowAssignment, json_object, positive_integer, uuid_text};
use crate::server::fleet::{WorkspaceCommand, digest};

const ROOT: &str = "/workspace";
const OPERATOR: &str = "/opt/pdlc-workspace/bin/pdlc-dev-workspace-operator";
const ACTIONS: &[&str] = &[
    "workspace",
    "profiles",
    "remote_head",
    "push",
    "prepare",
    "check",
    "operation",
    "publication",
    "pull_requests",
    "create_pr",
];

pub(super) fn schema() -> Map<String, Value> {
    Map::from_iter([
        ("type".to_owned(), json!("object")),
        ("required".to_owned(), json!(["action"])),
        (
            "properties".to_owned(),
            json!({
                "action":{"type":"string","enum":ACTIONS},
                "operation_id":{"type":"string","description":"Original Forge operation UUID for prepare, check, operation, or publication."},
                "expected_version":{"type":"integer","description":"Expected workspace version for prepare or check."},
                "commit":{"type":"string","description":"Full candidate SHA for push, prepare, or check."},
                "recipe":{"type":"string","description":"Published Forge recipe for check."},
                "title":{"type":"string","description":"Pull request title for create_pr."},
                "description":{"type":"string","description":"Pull request description for create_pr."}
            }),
        ),
    ])
}

struct BoundWorkspace<'a> {
    assignment: &'a WorkflowAssignment,
    policy: &'a WorkspaceCommand,
    workspace: String,
    repository: String,
    tracker_namespace: String,
    candidate: String,
    base: String,
    card: Value,
}

pub(super) struct AssignedForge<'a> {
    pub(super) workspace: &'a str,
    pub(super) repository: &'a str,
    tracker_namespace: String,
    pub(super) response: CliReply,
    pub(super) details: Value,
}

impl WorkflowAssignment {
    pub(super) async fn active_forge_source(
        &self,
        context: &Value,
        cancel: &CancelToken,
    ) -> Result<Result<(Value, Value), CliReply>, ToolFailure> {
        let reply = self.tracker_source(cancel).await?;
        if reply.exit_code != 0 {
            return Ok(Err(reply));
        }
        let envelope: Value = json_object(&reply.output)?.into();
        let source = &envelope["binding"];
        let receipt = &envelope["current"]["receipt"];
        let task = &receipt["task"];
        let owner = &self.scope.tracker;
        if envelope["state"] != "bound"
            || source["task_id"] != owner.task_id
            || source["project_id"] != owner.project_id
            || source["tracker_instance_id"] != owner.tracker_instance_id
            || !self.matches_assignment(&receipt["assignment"], "fencing_token")
            || task["task_id"] != owner.task_id
            || task["stage"] != context["stage"]
            || task["status"] != "InProgress"
            || task["previous_result_id"] != context["previous_result_id"]
        {
            return Err(ToolFailure::new(
                "Tracker source differs from the active Forge assignment",
            ));
        }
        Ok(Ok((source.clone(), task.clone())))
    }

    pub(super) async fn forge_action(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let action = field(
            &args["action"],
            |value| ACTIONS.contains(&value),
            "Choose a Forge workspace action",
        )?;
        let policy = self
            .forge
            .as_deref()
            .ok_or_else(|| ToolFailure::new("No configured Forge workspace policy"))?;
        let owner = &self.scope.tracker;
        let session_id = owner
            .forge_session_id
            .as_deref()
            .ok_or_else(|| ToolFailure::new("No Forge session for the Developer assignment"))?;
        let reply = self.context(cancel).await?;
        if reply.exit_code != 0 {
            return Ok(reply);
        }
        let context: Value = self.verify_context(&reply.output)?.into();
        let stage = &context["stage"];
        if context["status"] != "InProgress"
            || !matches!(stage.as_str(), Some("Development" | "Rework"))
        {
            return Err(ToolFailure::new(
                "Forge commands require an active Developer assignment",
            ));
        }
        let source = &context["source_binding"];
        let candidate = format!("refs/heads/sdlc/{}", owner.task_id);
        if source["root_task_id"] != context["root_task_id"] || source["candidate_ref"] != candidate
        {
            return Err(ToolFailure::new(
                "Tracker source binding does not match the Developer assignment",
            ));
        }
        let base = field(
            &source["base_ref"],
            valid_branch,
            "Tracker returned no Forge base branch",
        )?;
        let found = match self.read_forge_workspace(source, cancel).await? {
            Ok(found) => found,
            Err(reply) => return Ok(reply),
        };
        let workspace = found.workspace;
        let session = &found.details["session"];
        if session["id"] != session_id || !self.current_forge_session(&found, source, stage) {
            return Err(ToolFailure::new(
                "Forge workspace or session does not match the Developer assignment",
            ));
        }
        let bound = BoundWorkspace {
            assignment: self,
            policy,
            workspace: workspace.to_owned(),
            repository: found.repository.to_owned(),
            tracker_namespace: found.tracker_namespace.clone(),
            candidate,
            base: base.to_owned(),
            card: found.details["workspace"].clone(),
        };
        match action {
            "workspace" => Ok(found.response),
            "operation" | "publication" => {
                let id = field(
                    &args["operation_id"],
                    uuid_text,
                    "Use the original Forge operation UUID",
                )?;
                if action == "publication" {
                    return self.developer_publication(&found, id, cancel).await;
                }
                self.forge_workspace_cli(&found, "operation", &["--operation-id", id], cancel)
                    .await
            }
            "pull_requests" => self.forge_pull_requests(&found, cancel).await,
            "create_pr" => bound.create_pr(args, cancel).await,
            "prepare" | "check" => bound.operation(action, args, cancel).await,
            "profiles" | "remote_head" | "push" => {
                bound.candidate_action(action, args, cancel).await
            }
            _ => Err(ToolFailure::new("Unknown Forge workspace action")),
        }
    }

    pub(super) async fn read_forge_workspace<'a>(
        &self,
        source: &'a Value,
        cancel: &CancelToken,
    ) -> Result<Result<AssignedForge<'a>, CliReply>, ToolFailure> {
        let owner = &self.scope.tracker;
        if source["task_id"] != owner.task_id
            || source["project_id"] != owner.project_id
            || source["tracker_instance_id"] != owner.tracker_instance_id
        {
            return Err(ToolFailure::new(
                "Tracker source binding does not match the current assignment",
            ));
        }
        let workspace = field(
            &source["development_workspace_id"],
            uuid_text,
            "Tracker returned no assigned Forge workspace",
        )?;
        let repository = field(
            &source["repository_id"],
            uuid_text,
            "Tracker returned no assigned Forge repository",
        )?;
        let response = self
            .forge_cli(
                &["dev-workspace", "show", "--workspace", workspace],
                None,
                cancel,
            )
            .await?;
        if response.exit_code != 0 {
            return Ok(Err(response));
        }
        let details: Value = json_object(&response.output)?.into();
        let card = &details["workspace"];
        if card["id"] != workspace
            || card["repository_id"] != repository
            || card["tracker_project_id"] != owner.project_id
        {
            return Err(ToolFailure::new(
                "Forge workspace differs from the accepted Tracker source",
            ));
        }
        let tracker_namespace = field(
            &card["tracker_instance_id"],
            uuid_text,
            "Forge returned no Tracker namespace instance",
        )?
        .to_owned();
        Ok(Ok(AssignedForge {
            workspace,
            repository,
            tracker_namespace,
            response,
            details,
        }))
    }

    pub(super) async fn forge_pull_requests(
        &self,
        found: &AssignedForge<'_>,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        self.forge_cli(
            &[
                "pr",
                "for-task",
                "--tracker-instance-id",
                &found.tracker_namespace,
                "--task-id",
                &self.scope.tracker.task_id,
            ],
            None,
            cancel,
        )
        .await
    }

    pub(super) fn current_forge_session(
        &self,
        found: &AssignedForge<'_>,
        source: &Value,
        stage: &Value,
    ) -> bool {
        let owner = &self.scope.tracker;
        let session = &found.details["session"];
        let assignment = &session["machine_assignment"];
        let saved = &assignment["source"];
        session["workspace_id"] == found.workspace
            && session["task_id"] == owner.task_id
            && session["owner_subject"] == owner.machine_subject
            && session.get("ended_at").is_some_and(Value::is_null)
            && self.matches_assignment(assignment, "version")
            && assignment["task_id"] == owner.task_id
            && assignment["stage"] == *stage
            && source["source_hash"].as_str().is_some_and(digest)
            && [
                "source_hash",
                "tracker_instance_id",
                "project_id",
                "task_id",
                "repository_id",
                "development_workspace_id",
            ]
            .iter()
            .all(|key| saved[*key] == source[*key])
    }

    pub(super) async fn forge_workspace_cli(
        &self,
        found: &AssignedForge<'_>,
        action: &str,
        extra: &[&str],
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let mut options = vec!["dev-workspace", action, "--workspace", found.workspace];
        options.extend_from_slice(extra);
        self.forge_cli(&options, None, cancel).await
    }

    pub(super) async fn forge_cli(
        &self,
        args: &[&str],
        input: Option<String>,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let argv = ["--output", "json"]
            .into_iter()
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect();
        self.tools
            .execute(Service::Forge, argv, input, cancel)
            .await
    }
}

impl BoundWorkspace<'_> {
    async fn create_pr(&self, args: &Value, cancel: &CancelToken) -> Result<CliReply, ToolFailure> {
        let repository = self
            .assignment
            .forge_cli(
                &["repository", "get", "--id", &self.repository],
                None,
                cancel,
            )
            .await?;
        if repository.exit_code != 0 {
            return Ok(repository);
        }
        let metadata: Value = json_object(&repository.output)?.into();
        if metadata["id"] != self.repository {
            return Err(ToolFailure::new("Forge returned a different repository"));
        }
        let name = field(
            &metadata["public_name"],
            qualified_repository,
            "Forge returned no qualified repository name",
        )?;
        let title = field(
            &args["title"],
            |title| {
                !title.trim().is_empty()
                    && title.chars().count() <= 250
                    && !title.chars().any(char::is_control)
            },
            "Use a nonempty pull request title",
        )?;
        let source = format!("--source-branch={}", &self.candidate["refs/heads/".len()..]);
        let target = format!("--target-branch={}", &self.base["refs/heads/".len()..]);
        self.assignment
            .forge_cli(
                &[
                    "pr",
                    "create",
                    "--repo",
                    name,
                    "--tracker-instance-id",
                    &self.tracker_namespace,
                    "--task-id",
                    &self.assignment.scope.tracker.task_id,
                    "--title",
                    title,
                    &source,
                    &target,
                    "--from-file",
                    "-",
                ],
                Some(args["description"].as_str().unwrap_or_default().to_owned()),
                cancel,
            )
            .await
    }

    async fn operation(
        &self,
        action: &str,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let id = field(
            &args["operation_id"],
            uuid_text,
            "Supply the original Forge operation UUID",
        )?;
        let version = positive_integer(&args["expected_version"])
            .ok_or_else(|| ToolFailure::new("Supply the expected Forge workspace version"))?
            .to_string();
        let commit = field(
            &args["commit"],
            git_commit,
            "Use the exact published candidate commit",
        )?;
        let base = [
            "dev-workspace",
            action,
            "--workspace",
            &self.workspace,
            "--operation-id",
            id,
            "--expected-version",
            &version,
        ];
        if action == "check" {
            let recipe = field(
                &args["recipe"],
                symbolic_key,
                "Use a published Forge recipe name",
            )?;
            let argv: Vec<_> = base
                .into_iter()
                .chain(["--recipe", recipe, "--commit", commit])
                .collect();
            return self.assignment.forge_cli(&argv, None, cancel).await;
        }
        self.policy
            .verify_policy()
            .await
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        let sources = array(
            &self.card["sources"],
            "Forge returned no prepared source list",
        )?;
        if !sources
            .iter()
            .any(|source| source["repository_id"] == self.repository)
        {
            return Err(ToolFailure::new(
                "Forge workspace has no prepared candidate repository",
            ));
        }
        let mut command = self.git_configured("/usr/local/bin/cicd-cli");
        command.args(["--output", "json"]).args(base).args([
            "--root",
            ROOT,
            "--source-helper",
            OPERATOR,
        ]);
        for source in sources {
            let key = field(
                &source["key"],
                symbolic_key,
                "Forge returned an invalid source key",
            )?;
            let sha = if source["repository_id"] == self.repository {
                commit
            } else {
                field(&source["commit"], git_commit, "Forge source SHA missing")?
            };
            command.args(["--source", &format!("{key}={sha}")]);
        }
        self.assignment
            .tools
            .run(command, None, 120, false, cancel)
            .await
    }

    async fn candidate_action(
        &self,
        action: &str,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let project = field(
            &self.card["project_id"],
            uuid_text,
            "Forge returned no workspace project",
        )?;
        let profiles = self
            .assignment
            .forge_cli(
                &["dev-workspace", "profiles", "--project", project],
                None,
                cancel,
            )
            .await?;
        if profiles.exit_code != 0 {
            return Ok(profiles);
        }
        let records: Value = json_object(&profiles.output)?.into();
        let profile = array(&records["items"], "Forge returned no workspace profiles")?
            .iter()
            .find(|item| {
                item["id"] == self.card["catalog_target_id"]
                    && item["profile_hash"] == self.card["profile_hash"]
                    && item["repository_id"] == self.repository
            })
            .ok_or_else(|| ToolFailure::new("Forge published workspace profile changed"))?;
        if action == "profiles" {
            return Ok(CliReply {
                exit_code: 0,
                output: profile.to_string(),
            });
        }
        let source = array(
            &profile["repositories"],
            "Forge returned no candidate repository list",
        )?
        .iter()
        .find(|item| item["repository_id"] == self.repository)
        .ok_or_else(|| ToolFailure::new("Forge profile has no candidate repository"))?;
        let origin = self
            .assignment
            .tools
            .environment
            .get("CICD_GIT_ORIGIN")
            .map(String::as_str)
            .unwrap_or_default();
        let remote = candidate_remote(source["clone_url"].as_str().unwrap_or_default(), origin)?;
        let candidate = if action == "push" {
            let commit = field(
                &args["commit"],
                git_commit,
                "Push the exact local candidate commit",
            )?;
            let relative = field(
                &source["checkout_path"],
                checkout_path,
                "Forge returned an invalid checkout path",
            )?;
            let objects = Path::new(ROOT).join(relative).join(".git/objects");
            let canonical = tokio::fs::canonicalize(&objects)
                .await
                .map_err(|_| ToolFailure::new("Forge checkout object directory is unavailable"))?;
            if canonical != objects || !canonical.is_dir() {
                return Err(ToolFailure::new(
                    "Forge checkout object directory has changed",
                ));
            }
            Some((commit, objects))
        } else {
            None
        };
        self.policy
            .verify_policy()
            .await
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        // The checkout is model-writable. Only its object directory is used;
        // the credential is isolated from its Git configuration and hooks.
        let directory = tempfile::tempdir()
            .map_err(|_| ToolFailure::new("Could not isolate Forge Git credentials"))?;
        let git_dir = directory
            .path()
            .to_str()
            .ok_or_else(|| ToolFailure::new("Isolated Git directory is not UTF-8"))?;
        let mut init = git_command();
        init.args(["init", "--bare", "--template=", git_dir]);
        let initialized = self
            .assignment
            .tools
            .run(init, None, 120, false, cancel)
            .await?;
        if initialized.exit_code != 0 {
            return Ok(initialized);
        }
        let mut command = self.git_configured("/usr/bin/git");
        command
            .arg(format!("--git-dir={git_dir}"))
            .arg("-c")
            .arg(format!("credential.username=workspace-{}", self.workspace));
        if let Some((commit, objects)) = candidate {
            command
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects)
                .args([
                    "push",
                    remote.as_str(),
                    &format!("{commit}:{}", self.candidate),
                ]);
        } else {
            command.args(["ls-remote", "--refs", remote.as_str(), &self.candidate]);
        }
        self.assignment
            .tools
            .run(command, None, 120, false, cancel)
            .await
    }

    fn git_configured(&self, program: &str) -> Command {
        let mut command = git_command_for(program);
        command.envs(self.policy.git_environment()).envs(
            self.assignment.tools.environment.iter().filter(|(key, _)| {
                key.starts_with("CICD_") || key.as_str() == "PDLC_CLI_TRUSTED_HTTP_ORIGINS"
            }),
        );
        command
    }
}

fn git_command() -> Command {
    git_command_for("/usr/bin/git")
}

fn git_command_for(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(ROOT)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null");
    command
}

pub(super) fn field<'a>(
    input: &'a Value,
    accept: impl FnOnce(&str) -> bool,
    message: &str,
) -> Result<&'a str, ToolFailure> {
    input
        .as_str()
        .filter(|value| accept(value))
        .ok_or_else(|| ToolFailure::new(message))
}

pub(super) fn array<'a>(input: &'a Value, message: &str) -> Result<&'a [Value], ToolFailure> {
    input
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| ToolFailure::new(message))
}

pub(super) fn git_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

pub(super) fn symbolic_key(value: &str) -> bool {
    value.len() <= 128 && component(value)
}

pub(super) fn qualified_repository(value: &str) -> bool {
    value
        .split_once('/')
        .is_some_and(|(namespace, repository)| component(namespace) && component(repository))
}

fn checkout_path(value: &str) -> bool {
    value.split('/').all(component)
}

fn valid_branch(value: &str) -> bool {
    value
        .strip_prefix("refs/heads/")
        .is_some_and(|branch| !branch.is_empty() && !branch.chars().any(char::is_control))
}

fn candidate_remote(value: &str, origin: &str) -> Result<Url, ToolFailure> {
    let invalid =
        || ToolFailure::new("Forge candidate remote differs from the configured Git origin");
    let remote = Url::parse(value).map_err(|_| invalid())?;
    let origin = Url::parse(origin).map_err(|_| invalid())?;
    let valid_path = remote
        .path()
        .strip_prefix("/git/")
        .and_then(|path| path.strip_suffix(".git"))
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(namespace, repo)| component(namespace) && component(repo));
    if !matches!(remote.scheme(), "http" | "https")
        || remote.origin() != origin.origin()
        || origin.path() != "/"
        || !origin.username().is_empty()
        || origin.password().is_some()
        || origin.query().is_some()
        || origin.fragment().is_some()
        || !remote.username().is_empty()
        || remote.password().is_some()
        || remote.query().is_some()
        || remote.fragment().is_some()
        || !valid_path
    {
        return Err(invalid());
    }
    Ok(remote)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_and_checkout_are_bound_to_registered_forge_paths() {
        let origin = "https://forge.example.test/";
        let remote = "https://forge.example.test/git/pdlc/rust-harnes.git";
        assert_eq!(candidate_remote(remote, origin).unwrap().as_str(), remote);
        for invalid in [
            "https://another.example.test/git/pdlc/rust-harnes.git",
            "https://user@forge.example.test/git/pdlc/rust-harnes.git",
            "https://forge.example.test/api/pdlc/rust-harnes.git",
            "https://forge.example.test/git/pdlc/rust-harnes.git?argument=1",
            "https://forge.example.test/git/pdlc/repo%2Fchild.git",
        ] {
            assert!(candidate_remote(invalid, origin).is_err(), "{invalid}");
        }
        assert!(checkout_path("source/rust-harnes"));
        assert!(!checkout_path("source/../chosen"));
        assert!(!checkout_path("/source/chosen"));
    }
}
