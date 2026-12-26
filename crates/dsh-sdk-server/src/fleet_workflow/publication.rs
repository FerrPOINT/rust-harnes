//! Read back the successful Forge build and its immutable image receipt.

use chrono::DateTime;
use dsh_tools::{CancelToken, ToolFailure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::forge::{AssignedForge, array, field, git_commit, symbolic_key};
use super::{CliReply, WorkflowAssignment, json_object, uuid_text};
use crate::server::fleet::digest;

// PublishedImage v1 permits an image reference of up to 1024 bytes.
const MAX_RECEIPT_BYTES: u64 = 2048;

pub(super) struct ForgeBuild {
    pub(super) commit: String,
    pub(super) pipeline_id: String,
    pub(super) operation: Value,
}

impl WorkflowAssignment {
    pub(super) async fn forge_build_operation(
        &self,
        found: &AssignedForge<'_>,
        id: &str,
        cancel: &CancelToken,
    ) -> Result<Result<ForgeBuild, CliReply>, ToolFailure> {
        let reply = self
            .forge_workspace_cli(found, "operation", &["--operation-id", id], cancel)
            .await?;
        if reply.exit_code != 0 {
            return Ok(Err(reply));
        }
        let operation: Value = json_object(&reply.output)?.into();
        let request = &operation["request"];
        let commit = field(
            &request["source_commit"],
            git_commit,
            "Forge publication has no source commit",
        )?;
        let recipe = field(
            &request["recipe"],
            symbolic_key,
            "Forge publication recipe is missing",
        )?;
        let recipes = array(
            &found.details["workspace"]["profile"]["checks"],
            "Forge returned no published workspace profile",
        )?;
        if operation["id"] != id
            || operation["workspace_id"] != found.workspace
            || operation["state"] != "succeeded"
            || request["action"] != "check"
            || !recipes.iter().any(|entry| {
                entry["key"] == recipe
                    && entry["executor"] == "forge-build"
                    && entry["kind"] == "build"
            })
        {
            return Err(ToolFailure::new(
                "Forge publication does not match a successful workspace build",
            ));
        }
        let pipeline = field(
            &operation["pipeline_id"],
            uuid_text,
            "Forge publication has no pipeline",
        )?;
        Ok(Ok(ForgeBuild {
            commit: commit.to_owned(),
            pipeline_id: pipeline.to_owned(),
            operation,
        }))
    }

    pub(super) async fn forge_build_pipeline(
        &self,
        found: &AssignedForge<'_>,
        build: &ForgeBuild,
        cancel: &CancelToken,
    ) -> Result<Result<Value, CliReply>, ToolFailure> {
        let project = field(
            &found.details["workspace"]["project_id"],
            uuid_text,
            "Forge workspace project UUID is missing",
        )?;
        let reply = self
            .forge_cli(
                &["pipeline", "show", "--id", &build.pipeline_id],
                None,
                cancel,
            )
            .await?;
        if reply.exit_code != 0 {
            return Ok(Err(reply));
        }
        let detail: Value = json_object(&reply.output)?.into();
        let pipeline = &detail["pipeline"];
        if pipeline["id"] != build.pipeline_id
            || pipeline["project_id"] != project
            || pipeline["git_ref"] != build.commit
            || pipeline["status"] != "success"
            || detail["plan"]["resolved_commit_sha"] != build.commit
        {
            return Err(ToolFailure::new(
                "Forge publication pipeline does not match the accepted project and commit",
            ));
        }
        Ok(Ok(detail))
    }

    pub(super) async fn developer_publication(
        &self,
        found: &AssignedForge<'_>,
        id: &str,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let build = match self.forge_build_operation(found, id, cancel).await? {
            Ok(build) => build,
            Err(reply) => return Ok(reply),
        };
        let card = &found.details["workspace"];
        let session = &found.details["session"];
        let invalid = || {
            ToolFailure::new(
                "Use a successful publication of the prepared commit from the current Developer session",
            )
        };
        let date = |value: &Value| {
            value
                .as_str()
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        };
        let operation_time = date(&build.operation["created_at"]).ok_or_else(invalid)?;
        let session_start = date(&session["started_at"]).ok_or_else(invalid)?;
        let actor = field(
            &session["actor_id"],
            uuid_text,
            "Forge Developer session has no actor",
        )?;
        let prepared = array(&card["sources"], "Forge workspace has no prepared source")?
            .iter()
            .find(|source| source["repository_id"] == found.repository);
        if build.operation["actor_id"] != actor
            || operation_time < session_start
            || prepared.is_none_or(|source| source["commit"] != build.commit)
        {
            return Err(invalid());
        }
        let detail = match self.forge_build_pipeline(found, &build, cancel).await? {
            Ok(detail) => detail,
            Err(reply) => return Ok(reply),
        };
        let publisher = unique(
            array(
                &detail["plan"]["plan"]["jobs"],
                "Forge plan has no publication jobs",
            )?
            .iter()
            .filter(|job| !job["image_publish"].is_null()),
            "Forge plan must contain one image publication job",
        )?;
        let job_key = field(
            &publisher["key"],
            symbolic_key,
            "Forge publication job has no key",
        )?;
        let image = &publisher["image_publish"];
        let stages = array(&detail["stages"], "Forge pipeline has no stages")?;
        let jobs = stages
            .iter()
            .filter(|stage| stage["pipeline_id"] == build.pipeline_id)
            .flat_map(|stage| {
                stage["jobs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(move |job| {
                        job["stage_id"] == stage["id"]
                            && job["name"] == job_key
                            && job["status"] == "success"
                    })
            });
        let job = unique(
            jobs,
            "Forge pipeline must contain the successful image publication job",
        )?;
        let job_id = field(&job["id"], uuid_text, "Forge publication job has no UUID")?;
        let reply = self
            .forge_cli(&["artifact", "list", "--job", job_id], None, cancel)
            .await?;
        if reply.exit_code != 0 {
            return Ok(reply);
        }
        let artifacts: Vec<Value> = serde_json::from_str(&reply.output)
            .map_err(|_| ToolFailure::new("Forge returned no publication artifact list"))?;
        let published_name = artifact_name(&image["published_artifact"])?;
        let descriptor_name = artifact_name(&image["descriptor_artifact"])?;
        if published_name == descriptor_name {
            return Err(ToolFailure::new(
                "Forge plan must distinguish the receipt and descriptor artifacts",
            ));
        }
        let for_job = artifacts.iter().filter(|artifact| {
            artifact["job_id"] == job_id && artifact.get("purged_at").is_some_and(Value::is_null)
        });
        let receipt = unique(
            for_job
                .clone()
                .filter(|artifact| artifact["name"] == published_name),
            "Forge publication receipt artifact is required",
        )?;
        let descriptor = unique(
            for_job.filter(|artifact| artifact["name"] == descriptor_name),
            "Forge build descriptor artifact is required",
        )?;
        let attempt = field(
            &receipt["attempt_id"],
            uuid_text,
            "Forge publication artifact has no job attempt",
        )?;
        if descriptor["attempt_id"] != attempt {
            return Err(ToolFailure::new(
                "Forge publication and build descriptor differ in job attempt",
            ));
        }
        let artifact_id = field(
            &receipt["id"],
            uuid_text,
            "Forge publication artifact has no UUID",
        )?;
        let receipt_hash = field(
            &receipt["sha256"],
            digest,
            "Forge publication artifact has no checksum",
        )?;
        let descriptor_hash = field(
            &descriptor["sha256"],
            digest,
            "Forge build descriptor has no checksum",
        )?;
        let size = receipt["size_bytes"]
            .as_u64()
            .filter(|size| (1..=MAX_RECEIPT_BYTES).contains(size))
            .ok_or_else(|| ToolFailure::new("Invalid size for a Forge publication artifact"))?;
        let directory = tempfile::tempdir()
            .map_err(|_| ToolFailure::new("Cannot allocate a Forge publication directory"))?;
        let path = directory.path().join("image.json");
        let output = path
            .to_str()
            .ok_or_else(|| ToolFailure::new("Forge publication location is not UTF-8"))?;
        let reply = self
            .forge_cli(
                &[
                    "artifact",
                    "download",
                    "--id",
                    artifact_id,
                    "--output",
                    output,
                ],
                None,
                cancel,
            )
            .await?;
        if reply.exit_code != 0 {
            return Ok(reply);
        }
        let mut bytes = Vec::new();
        tokio::fs::File::open(&path)
            .await
            .map_err(|_| ToolFailure::new("Cannot open the downloaded Forge publication artifact"))?
            .take(size + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| {
                ToolFailure::new("Cannot read the downloaded Forge publication artifact")
            })?;
        if bytes.len() as u64 != size || format!("{:x}", Sha256::digest(&bytes)) != receipt_hash {
            return Err(ToolFailure::new(
                "Forge publication artifact checksum differs from its receipt",
            ));
        }
        let contents: Value = serde_json::from_slice(&bytes)
            .map_err(|_| ToolFailure::new("Forge publication artifact is not JSON"))?;
        let image_ref = field(
            &contents["imageRef"],
            |reference| {
                reference
                    .split_once("@sha256:")
                    .is_some_and(|(repository, hash)| {
                        reference.len() <= 1024
                            && !repository.is_empty()
                            && !repository.contains('@')
                            && !repository
                                .chars()
                                .any(|c| c.is_whitespace() || c.is_control())
                            && image["repository"] == repository
                            && digest(hash)
                    })
            },
            "Forge publication artifact has no immutable image for the published repository",
        )?;
        if contents["schema"] != "forge/published-image/v1"
            || contents["sourceCommit"] != build.commit
            || contents["descriptorSha256"] != descriptor_hash
        {
            return Err(ToolFailure::new(
                "Forge publication artifact differs from the original build and source commit",
            ));
        }
        Ok(CliReply::json(json!({
            "operation_id":id, "pipeline_id":build.pipeline_id, "job_id":job_id, "artifact_id":artifact_id,
            "artifact_sha256":receipt_hash, "source_commit":build.commit, "image_ref":self.tools.redact(image_ref),
            "descriptor_sha256":descriptor_hash,
        })))
    }
}

fn unique<T>(mut matches: impl Iterator<Item = T>, error: &str) -> Result<T, ToolFailure> {
    let value = matches.next().ok_or_else(|| ToolFailure::new(error))?;
    if matches.next().is_some() {
        return Err(ToolFailure::new(error));
    }
    Ok(value)
}

fn artifact_name(path: &Value) -> Result<String, ToolFailure> {
    let path = field(
        path,
        |path| !path.is_empty() && !path.chars().any(char::is_control),
        "Forge plan has no publication artifact path",
    )?;
    Ok(path.replace(['/', '\\'], "__"))
}
