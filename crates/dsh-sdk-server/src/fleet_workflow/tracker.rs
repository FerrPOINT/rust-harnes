//! Task actions with the assignment bound to the Fleet admission.

use std::path::Path;

use dsh_tools::{CancelToken, ToolFailure};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::{
    CLI_PROTOCOL, CliReply, MAX_BYTES, WorkflowAssignment, json_object, positive_integer, uuid_text,
};

const READS: &[(&str, &[&str])] = &[
    ("context", &["context"]),
    ("input", &["input"]),
    ("questions", &["questions"]),
    ("requirements", &["requirements"]),
    ("discussion", &["discussion", "read"]),
    ("lifecycle", &["lifecycle"]),
];
const WRITES: &[(&str, &[&str])] = &[
    ("start", &["stage", "start"]),
    ("publish_question", &["question", "publish"]),
    ("publish_requirements", &["revision", "publish"]),
    ("comment", &["discussion", "publish"]),
    ("complete", &["pm", "completion", "submit"]),
    ("propose_result", &["result", "propose"]),
];

pub(super) fn schema() -> Map<String, Value> {
    let actions: Vec<_> = READS
        .iter()
        .chain(WRITES)
        .map(|(name, _)| *name)
        .chain([
            "confirmation",
            "read_completion",
            "completion_operation",
            "upload_artifact",
            "previous_result",
            "read_artifact",
            "read_decomposition",
            "save_decomposition",
            "decomposition_operation",
            "decomposition_revision",
        ])
        .collect();
    Map::from_iter([
        ("type".to_owned(), json!("object")),
        ("required".to_owned(), json!(["action"])),
        (
            "properties".to_owned(),
            json!({
                "action":{"type":"string","enum":actions},
                "document":{"type":"string","description":"JSON request body. For start use only the stable idempotency_key. The tool binds the assignment fence."},
                "revision":{"type":"integer","description":"Exact requirements or decomposition revision."},
                "operation_key":{"type":"string","description":"Original key for completion_operation or decomposition_operation."},
                "artifact_reference":{"type":"string","description":"Exact Tracker attachment reference from the accepted result or upload receipt."},
                "artifact_sha256":{"type":"string","description":"SHA-256 from the same Tracker attachment receipt."},
                "file_name":{"type":"string","description":"Plain file name for upload_artifact."},
                "content":{"type":"string","description":"Complete artifact text. Use the saved artifact receipt in the technical result."}
            }),
        ),
    ])
}

impl WorkflowAssignment {
    pub(super) async fn tracker_action(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let action = args["action"]
            .as_str()
            .ok_or_else(|| ToolFailure::new("Choose a Tracker action"))?;
        let task = &self.scope.tracker.task_id;
        let task_args = |prefix: &[&str]| {
            let mut list = argv(prefix);
            list.extend(["--task".to_owned(), task.clone()]);
            list
        };
        let operation = || {
            args["operation_key"]
                .as_str()
                .filter(|key| !key.trim().is_empty() && !key.contains('\0'))
                .ok_or_else(|| ToolFailure::new("Use the original Tracker operation key"))
        };
        let revision = || {
            positive_integer(&args["revision"])
                .ok_or_else(|| ToolFailure::new("Use the exact positive Tracker revision"))
        };
        let mut command = match action {
            "upload_artifact" => return self.upload_artifact(args, cancel).await,
            "previous_result" => return self.previous_result(cancel).await,
            "read_artifact" => return self.read_artifact(args, cancel).await,
            "save_decomposition" => return self.save_decomposition(args, cancel).await,
            "read_completion" => return self.read_completion(None, cancel).await,
            "completion_operation" => {
                return self.read_completion(Some(operation()?), cancel).await;
            }
            "read_decomposition" => task_args(&["decomposition", "read"]),
            "decomposition_operation" => {
                let mut command = task_args(&["decomposition", "operation"]);
                command.push(format!("--key={}", operation()?));
                command
            }
            "decomposition_revision" => task_args(&["decomposition", "revision"]),
            "confirmation" => task_args(&["sdlc", "confirmation", "read"]),
            _ => {
                if let Some((_, route)) = READS.iter().find(|(name, _)| *name == action) {
                    let mut command = vec!["sdlc".to_owned()];
                    command.extend(task_args(route));
                    return self.tracker(command, None, cancel).await;
                }
                if let Some((_, route)) = WRITES.iter().find(|(name, _)| *name == action) {
                    return self.write_tracker(action, route, args, cancel).await;
                }
                return Err(ToolFailure::new("Unknown Tracker action"));
            }
        };
        if matches!(action, "confirmation" | "decomposition_revision") {
            command.extend(["--revision".to_owned(), revision()?.to_string()]);
        }
        self.tracker(command, None, cancel).await
    }

    async fn write_tracker(
        &self,
        action: &str,
        route: &[&str],
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let mut body = document(args)?;
        let mut current_fence = self.fence();
        if matches!(action, "start" | "propose_result") {
            let context = self.context(cancel).await?;
            if context.exit_code != 0 {
                return Ok(context);
            }
            let context = self.verify_context(&context.output)?;
            if context.get("stage").is_some_and(|stage| stage == "Draft") {
                if action == "propose_result" {
                    return Err(ToolFailure::new("A PM run must use complete"));
                }
                current_fence["kind"] = json!("pm");
            } else {
                let lifecycle = self
                    .tracker(
                        argv(&["sdlc", "lifecycle", "--task", &self.scope.tracker.task_id]),
                        None,
                        cancel,
                    )
                    .await?;
                if lifecycle.exit_code != 0 {
                    return Ok(lifecycle);
                }
                current_fence = self.delivery_fence(&lifecycle.output, action == "start")?;
            }
        }
        body.insert("fence".to_owned(), current_fence);
        if action == "complete" {
            body.insert("interaction_protocol".to_owned(), json!(CLI_PROTOCOL));
        }
        let mut command = vec!["sdlc".to_owned()];
        command.extend(argv(route));
        command.extend(argv(&[
            "--task",
            &self.scope.tracker.task_id,
            "--from-file",
            "-",
        ]));
        self.tracker(command, Some(Value::Object(body).to_string()), cancel)
            .await
    }

    fn delivery_fence(&self, lifecycle: &str, start: bool) -> Result<Value, ToolFailure> {
        let owner = &self.scope.tracker;
        let lifecycle: Value = json_object(lifecycle)?.into();
        let receipt = &lifecycle["receipt"];
        let assignment = &receipt["assignment"];
        let lease = &receipt["lease"];
        let lease_id = assignment["lease_id"]
            .as_str()
            .filter(|id| !id.is_empty() && lease["lease_id"] == *id);
        let lease_version = positive_integer(&lease["version"]);
        let (Some(lease_id), Some(lease_version)) = (lease_id, lease_version) else {
            return Err(ToolFailure::new(
                "The current Tracker delivery lease changed",
            ));
        };
        if !self.matches_assignment(assignment, "fencing_token")
            || assignment["task_id"] != owner.task_id
            || receipt["binding"]["machine_subject"] != owner.machine_subject
        {
            return Err(ToolFailure::new(
                "The current Tracker delivery assignment or binding changed",
            ));
        }
        let mut fence = json!({"assignment_id":owner.assignment_id, "execution_id":owner.execution_id,
            "fencing_token":owner.assignment_version, "lease_id":lease_id, "expected_lease_version":lease_version});
        if start {
            fence["kind"] = json!("delivery");
        }
        Ok(fence)
    }

    async fn previous_result(&self, cancel: &CancelToken) -> Result<CliReply, ToolFailure> {
        let current = self.context(cancel).await?;
        if current.exit_code != 0 {
            return Ok(current);
        }
        let context = self.verify_context(&current.output)?;
        self.read_result(&context["previous_result_id"], cancel)
            .await
    }

    pub(super) async fn read_result(
        &self,
        result: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let result = result.as_str().filter(|id| uuid_text(id)).ok_or_else(|| {
            ToolFailure::new("No accepted predecessor result for this assignment")
        })?;
        let task = &self.scope.tracker.task_id;
        let reply = self
            .tracker(
                argv(&["sdlc", "result", "read", "--task", task, "--result", result]),
                None,
                cancel,
            )
            .await?;
        if reply.exit_code == 0 {
            let saved = json_object(&reply.output)?;
            if saved.get("task_id").and_then(Value::as_str) != Some(task)
                || saved.get("result_id").and_then(Value::as_str) != Some(result)
            {
                return Err(ToolFailure::new(
                    "Tracker predecessor receipt does not match the assigned task",
                ));
            }
        }
        Ok(reply)
    }

    async fn read_completion(
        &self,
        operation: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let owner = &self.scope.tracker;
        let mut args = argv(&[
            "sdlc",
            "pm",
            "completion",
            if operation.is_some() {
                "operation"
            } else {
                "read"
            },
            "--task",
            &owner.task_id,
        ]);
        if let Some(key) = operation {
            args.push(format!("--key={key}"));
        }
        let reply = self.tracker(args, None, cancel).await?;
        if reply.exit_code != 0 {
            return Ok(reply);
        }
        let response: Value = json_object(&reply.output)?.into();
        let field = if operation.is_some() {
            "result"
        } else {
            "current"
        };
        if operation.is_none() && response.get(field).is_some_and(Value::is_null) {
            return Ok(reply);
        }
        let receipt = &response[field];
        let fence = &receipt["fence"];
        if receipt["interaction_protocol"] != CLI_PROTOCOL
            || receipt["task_id"] != owner.task_id
            || receipt["root_task_id"] != owner.task_id
            || receipt["project_id"] != owner.project_id
            || receipt["tracker_instance_id"] != owner.tracker_instance_id
            || fence["agent_id"] != owner.agent_id
            || fence["execution_id"] != owner.execution_id
            || fence["assignment_id"] != owner.assignment_id
            || fence["assignment_version"] != owner.assignment_version
            || operation.is_some_and(|key| {
                response["idempotency_key"] != key || receipt["idempotency_key"] != key
            })
        {
            return Err(ToolFailure::new(
                "Tracker PM completion does not match the assigned execution",
            ));
        }
        Ok(reply)
    }

    async fn save_decomposition(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let mut body = document(args)?;
        let current = self.context(cancel).await?;
        if current.exit_code != 0 {
            return Ok(current);
        }
        if self
            .verify_context(&current.output)?
            .get("stage")
            .and_then(Value::as_str)
            != Some("Architecture")
        {
            return Err(ToolFailure::new(
                "Saving decomposition requires the current Architecture assignment",
            ));
        }
        body.insert("fence".to_owned(), self.fence());
        self.tracker(
            argv(&[
                "decomposition",
                "save",
                "--task",
                &self.scope.tracker.task_id,
                "--from-file",
                "-",
            ]),
            Some(Value::Object(body).to_string()),
            cancel,
        )
        .await
    }

    async fn upload_artifact(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let file_name = args["file_name"]
            .as_str()
            .filter(|name| {
                !name.is_empty()
                    && name.len() <= 255
                    && *name == name.trim()
                    && !name.starts_with('.')
                    && !name.ends_with('.')
                    && !name.chars().all(|ch| ch == '_')
                    && !name
                        .chars()
                        .any(|ch| matches!(ch, '/' | '\\') || ch.is_control())
                    && matches!(
                        Path::new(name).components().next(),
                        Some(std::path::Component::Normal(_))
                    )
            })
            .ok_or_else(|| {
                ToolFailure::new(
                    "Use a plain artifact file name without a path, control characters, or padding",
                )
            })?;
        let content = args["content"]
            .as_str()
            .filter(|value| !value.trim().is_empty() && value.len() <= MAX_BYTES)
            .ok_or_else(|| {
                ToolFailure::new("Tracker artifact content must be nonempty and fit within 128 KiB")
            })?;
        let current = self.context(cancel).await?;
        if current.exit_code != 0 {
            return Ok(current);
        }
        if self
            .verify_context(&current.output)?
            .get("stage")
            .and_then(Value::as_str)
            == Some("Draft")
        {
            return Err(ToolFailure::new(
                "Tracker delivery artifacts require a technical assignment",
            ));
        }
        let directory = tempfile::tempdir()
            .map_err(|_| ToolFailure::new("Could not stage a Tracker artifact"))?;
        let file = directory.path().join(file_name);
        tokio::fs::write(&file, content)
            .await
            .map_err(|_| ToolFailure::new("Could not stage a Tracker artifact"))?;
        let owner = &self.scope.tracker;
        let reply = self
            .tracker(
                argv(&[
                    "attachment",
                    "upload",
                    "--issue",
                    &owner.task_id,
                    "--file",
                    path_argument(&file)?,
                ]),
                None,
                cancel,
            )
            .await?;
        if reply.exit_code == 0 {
            let saved: Value = json_object(&reply.output)?.into();
            let artifact = &saved["artifact"];
            let id = saved["id"].as_str().filter(|value| uuid_text(value));
            if saved["issue_id"] != owner.task_id
                || saved["file_name"] != file_name
                || saved["size_bytes"] != content.len()
                || artifact["binding"]["assignment_id"] != owner.assignment_id
                || artifact["binding"]["execution_id"] != owner.execution_id
                || id.is_none_or(|id| {
                    artifact["receipt"]["reference"] != format!("tracker-attachment:{id}")
                })
                || artifact["receipt"]["sha256"] != content_hash(content.as_bytes())
            {
                return Err(ToolFailure::new(
                    "Tracker artifact receipt does not match the assigned task and uploaded bytes",
                ));
            }
        }
        Ok(reply)
    }

    async fn read_artifact(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let id = args["artifact_reference"]
            .as_str()
            .and_then(|value| value.strip_prefix("tracker-attachment:"))
            .filter(|value| uuid_text(value));
        let hash = args["artifact_sha256"]
            .as_str()
            .filter(|value| crate::server::fleet::digest(value));
        let (Some(id), Some(hash)) = (id, hash) else {
            return Err(ToolFailure::new(
                "Use the exact Tracker attachment reference and SHA-256",
            ));
        };
        let current = self.context(cancel).await?;
        if current.exit_code != 0 {
            return Ok(current);
        }
        self.verify_context(&current.output)?;
        let task = &self.scope.tracker.task_id;
        let mut offset = 0;
        loop {
            let listed = self
                .tracker(
                    argv(&[
                        "attachment",
                        "list",
                        "--issue",
                        task,
                        "--limit",
                        "50",
                        "--offset",
                        &offset.to_string(),
                    ]),
                    None,
                    cancel,
                )
                .await?;
            if listed.exit_code != 0 {
                return Ok(listed);
            }
            let response: Value = json_object(&listed.output)?.into();
            let (Some(entries), Some(total)) = (
                response["attachments"].as_array(),
                response["total"].as_u64(),
            ) else {
                return Err(ToolFailure::new("Tracker attachment listing is invalid"));
            };
            if let Some(file) = entries.iter().find(|entry| entry["id"] == id) {
                let receipt = &file["artifact"]["receipt"];
                if file["issue_id"] != *task
                    || receipt["reference"] != args["artifact_reference"]
                    || receipt["sha256"] != hash
                {
                    return Err(ToolFailure::new(
                        "Tracker attachment receipt does not match the assigned task and requested artifact",
                    ));
                }
                return self.download_artifact(id, hash, file, cancel).await;
            }
            offset += entries.len() as u64;
            if entries.is_empty() || offset >= total {
                break;
            }
        }
        Err(ToolFailure::new(
            "Tracker attachment is unavailable in this assignment",
        ))
    }

    async fn download_artifact(
        &self,
        id: &str,
        hash: &str,
        file: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let size = positive_integer(&file["size_bytes"]).filter(|size| *size <= MAX_BYTES as u64);
        let Some(size) = size.filter(|_| {
            file["content_type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("text/") || kind == "application/json")
        }) else {
            return Err(ToolFailure::new(
                "Read a UTF-8 Tracker attachment of up to 128 KiB",
            ));
        };
        let directory = tempfile::tempdir()
            .map_err(|_| ToolFailure::new("Could not stage a Tracker attachment"))?;
        let target = directory.path().join("attachment");
        let reply = self
            .tracker(
                argv(&[
                    "attachment",
                    "download",
                    id,
                    "--out",
                    path_argument(&target)?,
                ]),
                None,
                cancel,
            )
            .await?;
        if reply.exit_code != 0 {
            return Ok(reply);
        }
        let file = tokio::fs::File::open(target)
            .await
            .map_err(|_| ToolFailure::new("Tracker attachment was not written"))?;
        let mut bytes = Vec::new();
        file.take(size + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| ToolFailure::new("Could not read the Tracker attachment"))?;
        if bytes.len() as u64 != size || content_hash(&bytes) != hash {
            return Err(ToolFailure::new(
                "Tracker attachment differs from its receipt",
            ));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| ToolFailure::new("Tracker attachment is not UTF-8"))?;
        Ok(CliReply {
            exit_code: 0,
            output: self.tools.redact(&text),
        })
    }
}

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|value| (*value).to_owned()).collect()
}

fn document(args: &Value) -> Result<Map<String, Value>, ToolFailure> {
    json_object(
        args["document"]
            .as_str()
            .ok_or_else(|| ToolFailure::new("An exact Tracker write document is required"))?,
    )
}

fn content_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn path_argument(path: &Path) -> Result<&str, ToolFailure> {
    path.to_str()
        .ok_or_else(|| ToolFailure::new("Tracker staging path is not UTF-8"))
}
