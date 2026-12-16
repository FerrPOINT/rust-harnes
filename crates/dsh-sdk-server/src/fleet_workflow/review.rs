//! Task-linked Forge review and testing evidence.

use std::io::SeekFrom;
use std::path::Path;

use dsh_tools::{CancelToken, ToolFailure};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::forge::array;
use super::{CliReply, WorkflowAssignment, json_object, positive_integer, uuid_text};

const ACTIONS: &[&str] = &[
    "candidate",
    "pull_requests",
    "context",
    "patch",
    "tree",
    "blob",
    "checks",
    "pipeline",
    "artifacts",
    "comment",
    "comments",
];
const PATCH_PAGE_BYTES: usize = 24 * 1024;
const MAX_SDK_INTEGER: u64 = 9_007_199_254_740_991;

pub(super) fn schema() -> Map<String, Value> {
    Map::from_iter([
        ("type".to_owned(), json!("object")),
        ("required".to_owned(), json!(["action"])),
        (
            "properties".to_owned(),
            json!({
                "action": {"type":"string","enum":ACTIONS,"description":"Tester uses candidate to read the accepted results."},
                "repository_id": {"type":"string","description":"Forge repository UUID from pull_requests."},
                "number": {"type":"integer","description":"Pull request number from pull_requests."},
                "base_sha": {"type":"string","description":"Exact base SHA from context."},
                "head_sha": {"type":"string","description":"Exact head SHA from context."},
                "commit": {"type":"string","description":"Exact commit from context for tree or blob."},
                "path": {"type":"string","description":"Exact repository path, required for blob."},
                "offset": {"type":"integer","description":"Next patch byte offset or list item offset."},
                "document": {"type":"string","description":"Forge comment JSON with original operation ID, base and head SHAs, body, severity, and anchor."},
                "operation_id": {"type":"string","description":"Original comment operation UUID for readback."},
                "pipeline_id": {"type":"string","description":"Pipeline UUID from this page of candidate checks."},
                "job_id": {"type":"string","description":"Job UUID from the candidate pipeline."}
            }),
        ),
    ])
}

pub(super) struct TestingCandidate {
    pub(super) reviewer: Value,
    pub(super) developer: Value,
}

impl WorkflowAssignment {
    pub(super) async fn reviewed_candidate(
        &self,
        reviewer_id: &Value,
        cancel: &CancelToken,
    ) -> Result<Result<TestingCandidate, CliReply>, ToolFailure> {
        let reply = self.read_result(reviewer_id, cancel).await?;
        if reply.exit_code != 0 {
            return Ok(Err(reply));
        }
        let reviewer: Value = json_object(&reply.output)?.into();
        if reviewer["output"]["role"] != "reviewer"
            || reviewer["previous_stage"] != "Review"
            || reviewer["next_stage"] != "Testing"
            || reviewer["cycle"]
                .as_u64()
                .is_none_or(|cycle| cycle > MAX_SDK_INTEGER)
        {
            return Err(ToolFailure::new(
                "Tracker returned no accepted review for this assignment",
            ));
        }
        let reply = self
            .read_result(&reviewer["previous_result_id"], cancel)
            .await?;
        if reply.exit_code != 0 {
            return Ok(Err(reply));
        }
        let developer: Value = json_object(&reply.output)?.into();
        if developer["output"]["role"] != "developer"
            || !matches!(
                developer["previous_stage"].as_str(),
                Some("Development" | "Rework")
            )
            || developer["next_stage"] != "Review"
            || developer["cycle"] != reviewer["cycle"]
            || developer["output"]["pull_requests"]
                .as_array()
                .is_none_or(Vec::is_empty)
        {
            return Err(ToolFailure::new(
                "Tracker returned no accepted Developer candidate for this review cycle",
            ));
        }
        Ok(Ok(TestingCandidate {
            reviewer,
            developer,
        }))
    }

    pub(super) async fn review_action(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let action = args["action"]
            .as_str()
            .filter(|action| ACTIONS.contains(action))
            .ok_or_else(|| ToolFailure::new("Choose a Forge review action"))?;
        let reply = self.context(cancel).await?;
        if reply.exit_code != 0 {
            return Ok(reply);
        }
        let context: Value = self.verify_context(&reply.output)?.into();
        let stage = context["stage"].as_str();
        if !matches!(stage, Some("Review" | "Testing"))
            || context["status"] != "InProgress"
            || self.scope.tracker.forge_session_id.is_some()
        {
            return Err(ToolFailure::new(
                "Forge evidence requires an active Reviewer or Tester assignment",
            ));
        }
        if action == "comment" && stage != Some("Review") {
            return Err(ToolFailure::new(
                "Only the active Reviewer can post Forge review comments",
            ));
        }
        let candidate = if stage == Some("Testing") {
            match self
                .reviewed_candidate(&context["previous_result_id"], cancel)
                .await?
            {
                Ok(candidate) => Some(candidate),
                Err(reply) => return Ok(reply),
            }
        } else {
            None
        };
        if action == "candidate" {
            let candidate = candidate.ok_or_else(|| {
                ToolFailure::new("The accepted testing candidate is available to Tester")
            })?;
            return Ok(CliReply::json(
                json!({"reviewer":candidate.reviewer,"developer":candidate.developer}),
            ));
        }
        let (source, _) = match self.active_forge_source(&context, cancel).await? {
            Ok(source) => source,
            Err(reply) => return Ok(reply),
        };
        let found = match self.read_forge_workspace(&source, cancel).await? {
            Ok(found) => found,
            Err(reply) => return Ok(reply),
        };
        let listed = self.forge_pull_requests(&found, cancel).await?;
        if listed.exit_code != 0 || action == "pull_requests" {
            return Ok(listed);
        }
        let repository = uuid_arg(
            &args["repository_id"],
            "Use the Forge repository UUID from the assigned task",
        )?;
        let number = positive_integer(&args["number"])
            .filter(|number| *number <= i32::MAX as u64)
            .ok_or_else(|| {
                ToolFailure::new("Use the pull request number from the assigned task")
            })?;
        let catalog: Value = json_object(&listed.output)?.into();
        let linked = array(
            &catalog["items"],
            "Forge returned no task-linked pull requests",
        )?
        .iter()
        .find(|item| item["repository_id"] == repository && item["number"] == number)
        .ok_or_else(|| ToolFailure::new("Pull request is outside the assigned Tracker task"))?;
        let id = uuid_arg(&linked["id"], "Forge returned no linked pull request UUID")?;
        let accepted = candidate
            .as_ref()
            .map(|candidate| {
                array(
                    &candidate.developer["output"]["pull_requests"],
                    "Tracker returned no candidate pull requests",
                )?
                .iter()
                .find(|item| item["repository_id"] == repository && item["pull_request_id"] == id)
                .ok_or_else(|| {
                    ToolFailure::new("Pull request is outside the accepted Developer result")
                })
            })
            .transpose()?;
        let offset = match args.get("offset") {
            None => 0,
            Some(offset) => offset
                .as_u64()
                .filter(|offset| *offset <= MAX_SDK_INTEGER)
                .ok_or_else(|| ToolFailure::new("Use a nonnegative offset"))?,
        };
        let number = number.to_string();
        let pull = Pull {
            assignment: self,
            repository,
            number: &number,
            cancel,
        };
        if action == "comments" {
            let offset = offset.to_string();
            let mut options = vec!["--limit", "100", "--offset", &offset];
            if let Some(operation) = args.get("operation_id") {
                options.extend([
                    "--operation-id",
                    uuid_arg(operation, "Use the original Forge comment operation UUID")?,
                ]);
            }
            return pull.cli("comments", &options, None).await;
        }
        let pinned = pull.cli("review-context", &[], None).await?;
        if pinned.exit_code != 0 {
            return Ok(pinned);
        }
        let revisions: Value = json_object(&pinned.output)?.into();
        let base = review_sha(&revisions["base_sha"])?;
        let head = review_sha(&revisions["head_sha"])?;
        if revisions["pull_request_id"] != id {
            return Err(ToolFailure::new(
                "Forge review context does not match the linked pull request",
            ));
        }
        if accepted.is_some_and(|accepted| accepted["head_sha"] != head) {
            return Err(ToolFailure::new(
                "The current Forge head differs from the accepted Developer commit",
            ));
        }
        if action == "context" {
            return Ok(pinned);
        }
        if args["base_sha"] != base || args["head_sha"] != head {
            return Err(ToolFailure::new(
                "Review revisions changed. Read the current Forge review context.",
            ));
        }
        match action {
            "patch" => pull.patch(args, base, head, offset).await,
            "checks" | "pipeline" | "artifacts" => {
                pull.check_evidence(action, args, head, offset).await
            }
            "tree" | "blob" => pull.source(action, args, &revisions, offset).await,
            "comment" => {
                let document = args["document"]
                    .as_str()
                    .ok_or_else(|| ToolFailure::new("Use the original Forge comment JSON"))?;
                let body = json_object(document)?;
                if body.get("base_sha").and_then(Value::as_str) != Some(base)
                    || body.get("head_sha").and_then(Value::as_str) != Some(head)
                    || !body
                        .get("operation_id")
                        .and_then(Value::as_str)
                        .is_some_and(uuid_text)
                {
                    return Err(ToolFailure::new(
                        "Use a comment operation UUID and both current Forge review SHAs",
                    ));
                }
                pull.cli("comment", &["--from-file", "-"], Some(document.to_owned()))
                    .await
            }
            _ => Err(ToolFailure::new("Unknown Forge review action")),
        }
    }
}

struct Pull<'a> {
    assignment: &'a WorkflowAssignment,
    repository: &'a str,
    number: &'a str,
    cancel: &'a CancelToken,
}

impl Pull<'_> {
    async fn cli(
        &self,
        action: &str,
        extra: &[&str],
        input: Option<String>,
    ) -> Result<CliReply, ToolFailure> {
        let mut options = vec![
            "pr",
            action,
            "--repository-id",
            self.repository,
            "--number",
            self.number,
        ];
        options.extend_from_slice(extra);
        self.assignment
            .forge_cli(&options, input, self.cancel)
            .await
    }

    async fn source(
        &self,
        action: &str,
        args: &Value,
        revisions: &Value,
        offset: u64,
    ) -> Result<CliReply, ToolFailure> {
        let commit = review_sha(&args["commit"])?;
        if !["base_sha", "head_sha", "merge_base"]
            .iter()
            .any(|key| revisions[*key] == commit)
        {
            return Err(ToolFailure::new(
                "Read source from an exact commit in the current Forge review context",
            ));
        }
        let path = path_arg(args, action == "blob")?;
        let repository = self
            .assignment
            .forge_cli(
                &["repository", "get", "--id", self.repository],
                None,
                self.cancel,
            )
            .await?;
        if repository.exit_code != 0 {
            return Ok(repository);
        }
        let repository: Value = json_object(&repository.output)?.into();
        let name = repository["public_name"].as_str().filter(|name| {
            name.split_once('/').is_some_and(|(namespace, repo)| {
                [namespace, repo].iter().all(|part| {
                    !part.is_empty()
                        && *part != "."
                        && *part != ".."
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
                })
            })
        });
        let name = name
            .filter(|_| repository["id"] == self.repository)
            .ok_or_else(|| ToolFailure::new("Forge returned a different reviewed repository"))?;
        let mut options = vec!["repository", action, "--repo", name, "--git-ref", commit];
        let offset = offset.to_string();
        if action == "tree" {
            options.extend(["--limit", "100", "--offset", &offset]);
        }
        options.extend(path.as_deref());
        self.assignment.forge_cli(&options, None, self.cancel).await
    }

    async fn check_evidence(
        &self,
        action: &str,
        args: &Value,
        head: &str,
        offset: u64,
    ) -> Result<CliReply, ToolFailure> {
        let offset = offset.to_string();
        let checks = self
            .cli(
                "checks",
                &["--head-sha", head, "--limit", "100", "--offset", &offset],
                None,
            )
            .await?;
        if checks.exit_code != 0 {
            return Ok(checks);
        }
        let page: Value = json_object(&checks.output)?.into();
        let items = array(&page["items"], "Forge returned no candidate check page")?;
        if page["total"]
            .as_u64()
            .is_none_or(|total| !(items.len() as u64..=MAX_SDK_INTEGER).contains(&total))
            || items.iter().any(|item| item["commit_sha"] != head)
        {
            return Err(ToolFailure::new(
                "Forge checks do not match the candidate commit",
            ));
        }
        if action == "checks" {
            return Ok(checks);
        }
        let pipeline = uuid_arg(
            &args["pipeline_id"],
            "Use a pipeline UUID from this candidate check page",
        )?;
        if !items.iter().any(|item| item["pipeline_id"] == pipeline) {
            return Err(ToolFailure::new(
                "Use a pipeline UUID from this candidate check page",
            ));
        }
        let detail = self
            .assignment
            .forge_cli(&["pipeline", "show", "--id", pipeline], None, self.cancel)
            .await?;
        if detail.exit_code != 0 {
            return Ok(detail);
        }
        let evidence: Value = json_object(&detail.output)?.into();
        if evidence["pipeline"]["id"] != pipeline || evidence["plan"]["resolved_commit_sha"] != head
        {
            return Err(ToolFailure::new(
                "Forge pipeline does not match the candidate commit",
            ));
        }
        if action == "pipeline" {
            return Ok(detail);
        }
        let job_error = "Use a job UUID from the candidate pipeline";
        let job = uuid_arg(&args["job_id"], job_error)?;
        if !array(&evidence["stages"], job_error)?.iter().any(|stage| {
            stage["pipeline_id"] == pipeline
                && stage["id"].as_str().is_some_and(uuid_text)
                && stage["jobs"].as_array().is_some_and(|jobs| {
                    jobs.iter()
                        .any(|item| item["id"] == job && item["stage_id"] == stage["id"])
                })
        }) {
            return Err(ToolFailure::new(job_error));
        }
        let artifacts = self
            .assignment
            .forge_cli(&["artifact", "list", "--job", job], None, self.cancel)
            .await?;
        if artifacts.exit_code == 0 {
            let entries: Vec<Value> = serde_json::from_str(&artifacts.output)
                .map_err(|_| ToolFailure::new("Forge returned no artifact list"))?;
            if entries.iter().any(|item| item["job_id"] != job) {
                return Err(ToolFailure::new(
                    "Forge artifacts do not belong to the candidate job",
                ));
            }
        }
        Ok(artifacts)
    }

    async fn patch(
        &self,
        args: &Value,
        base: &str,
        head: &str,
        offset: u64,
    ) -> Result<CliReply, ToolFailure> {
        let filter = path_arg(args, false)?;
        let directory = tempfile::tempdir()
            .map_err(|_| ToolFailure::new("Cannot allocate a Forge patch directory"))?;
        let path = directory.path().join("pull.patch");
        let output = path
            .to_str()
            .ok_or_else(|| ToolFailure::new("Forge patch location is not UTF-8"))?;
        let mut options = vec!["--base-sha", base, "--head-sha", head, "--output", output];
        options.extend(filter.as_deref());
        let reply = self.cli("patch", &options, None).await?;
        if reply.exit_code != 0 {
            return Ok(reply);
        }
        let receipt: Value = json_object(&reply.output)?.into();
        let (patch, total, next) = patch_page(&path, &receipt["bytes"], offset).await?;
        let mut value = json!({
            "base_sha":base,"head_sha":head,"offset":offset,"total_bytes":total,"next_offset":next,
            "patch":self.assignment.tools.redact(&patch)
        });
        if let Some(path) = args.get("path") {
            value["path"] = path.clone();
        }
        Ok(CliReply::json(value))
    }
}

async fn patch_page(
    path: &Path,
    bytes: &Value,
    offset: u64,
) -> Result<(String, u64, Option<u64>), ToolFailure> {
    let io = |_| ToolFailure::new("Forge patch could not be read");
    let mut file = tokio::fs::File::open(path).await.map_err(io)?;
    let metadata = file.metadata().await.map_err(io)?;
    let total = metadata.len();
    if !metadata.is_file() || bytes.as_u64() != Some(total) || offset > total {
        return Err(ToolFailure::new(
            "Forge patch size or offset does not match",
        ));
    }
    file.seek(SeekFrom::Start(offset)).await.map_err(io)?;
    let length = (total - offset).min((PATCH_PAGE_BYTES + 1) as u64) as usize;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes).await.map_err(io)?;
    let mut end = length.min(PATCH_PAGE_BYTES);
    while end > 0 && end < length && bytes[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    if end == 0 && length != 0 {
        return Err(ToolFailure::new("Forge patch or offset is not UTF-8"));
    }
    let text = std::str::from_utf8(&bytes[..end])
        .map_err(|_| ToolFailure::new("Forge patch or offset is not UTF-8"))?;
    let next = offset + end as u64;
    Ok((text.to_owned(), total, (next < total).then_some(next)))
}

fn path_arg(args: &Value, required: bool) -> Result<Option<String>, ToolFailure> {
    match args.get("path") {
        Some(path) => path
            .as_str()
            .filter(|path| !path.is_empty() && !path.chars().any(char::is_control))
            .map(|path| Some(format!("--path={path}")))
            .ok_or_else(|| ToolFailure::new("Use an exact repository path")),
        None if required => Err(ToolFailure::new(
            "Use an exact path for the Forge source file",
        )),
        None => Ok(None),
    }
}

fn review_sha(value: &Value) -> Result<&str, ToolFailure> {
    value
        .as_str()
        .filter(|value| {
            matches!(value.len(), 40 | 64)
                && value
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| ToolFailure::new("Use an exact commit SHA from the Forge review context"))
}

fn uuid_arg<'a>(value: &'a Value, error: &str) -> Result<&'a str, ToolFailure> {
    value
        .as_str()
        .filter(|value| uuid_text(value))
        .ok_or_else(|| ToolFailure::new(error))
}
