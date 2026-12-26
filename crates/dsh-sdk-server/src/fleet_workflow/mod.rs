//! Configured Fleet task tools. The admission journal owns the task scope.

mod delivery;
mod forge;
mod planning;
mod process;
mod publication;
mod review;
#[cfg(all(test, unix))]
mod tests;
mod tracker;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dsh_protocol::fleet::FleetTaskScope;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{CancelToken, Tool, ToolFailure, ToolRunContext};
use hmac::{Hmac, Mac};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::Sha256;

use crate::error::SdkError;
use crate::fleet_process::verify_program;
use crate::server::fleet::WorkspaceCommand;

const MAX_BYTES: usize = 128 * 1024;
const CLI_PROTOCOL: &str = "configured-cli-v1";
const REQUIRED_KEYS: &[&str] = &[
    "FLEET_AGENT_ID",
    "FLEET_CLI_PROTOCOL",
    "PROJECT_WORKFLOW_API_TOKEN",
    "PROJECT_WORKFLOW_NAMESPACE_ID",
    "PROJECT_WORKFLOW_URL",
    "TASKTRACKER_API_URL",
    "TASKTRACKER_TOKEN",
];

pub(crate) struct WorkflowTools {
    proof: String,
    environment: BTreeMap<String, String>,
    tracker_program: PathBuf,
    workflow_program: PathBuf,
    forge_program: Option<PathBuf>,
    wiki_program: Option<PathBuf>,
    cwd: PathBuf,
}

impl WorkflowTools {
    pub(crate) fn load(
        keys: &[String],
        deployment: &str,
        revision: &str,
        token: &str,
        cwd: &Path,
    ) -> Result<Self, SdkError> {
        if !uuid_text(deployment) {
            return Err(SdkError::validation(
                "Workflow deployment requires a Fleet agent UUID",
            ));
        }
        let environment = selected_environment(keys, deployment, REQUIRED_KEYS, |key| {
            std::env::var(key).ok()
        })?;
        let tracker_program = PathBuf::from("/usr/local/bin/task-tracker");
        let workflow_program = PathBuf::from("/usr/local/bin/project-workflow");
        verify_program(&tracker_program)?;
        verify_program(&workflow_program)?;
        let forge_program = if environment.contains_key("CICD_API_TOKEN") {
            let program = PathBuf::from("/usr/local/bin/cicd-cli");
            verify_program(&program)?;
            Some(program)
        } else {
            None
        };
        let wiki_program = if environment.contains_key("WIKI_TOKEN") {
            let program = PathBuf::from("/usr/local/bin/wiki");
            verify_program(&program)?;
            Some(program)
        } else {
            None
        };
        Ok(Self {
            proof: proof(&environment, revision, token)?,
            environment,
            tracker_program,
            workflow_program,
            forge_program,
            wiki_program,
            cwd: cwd.to_owned(),
        })
    }

    pub(crate) fn proof(&self) -> &str {
        &self.proof
    }

    pub(crate) fn environment(&self) -> &BTreeMap<String, String> {
        &self.environment
    }

    pub(crate) fn bind(
        self: &Arc<Self>,
        scope: FleetTaskScope,
        forge: Option<Arc<WorkspaceCommand>>,
    ) -> WorkflowAssignment {
        WorkflowAssignment {
            tools: self.clone(),
            scope: Arc::new(scope),
            forge,
        }
    }

    fn redact(&self, text: &str) -> String {
        let mut credentials: Vec<_> = self
            .environment
            .iter()
            .filter(|(key, value)| {
                (key.ends_with("_TOKEN") || key.ends_with("_KEY")) && !value.is_empty()
            })
            .map(|(_, value)| value.as_str())
            .collect();
        credentials.sort_unstable_by_key(|key| std::cmp::Reverse(key.len()));
        credentials
            .into_iter()
            .fold(text.to_owned(), |text, credential| {
                text.replace(credential, "[credential]")
            })
    }
}

pub(crate) fn selected_environment(
    keys: &[String],
    deployment: &str,
    required: &[&str],
    get: impl Fn(&str) -> Option<String>,
) -> Result<BTreeMap<String, String>, SdkError> {
    let distinct: BTreeSet<_> = keys.iter().map(String::as_str).collect();
    if keys.len() != distinct.len()
        || !required.iter().all(|key| distinct.contains(key))
        || keys.iter().any(|key| {
            !key.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
        })
    {
        return Err(SdkError::validation(
            "Invalid Fleet Workflow environment selection",
        ));
    }
    let environment = distinct
        .into_iter()
        .map(|key| {
            get(key)
                .filter(|value| !value.trim().is_empty())
                .map(|value| (key.to_owned(), value))
                .ok_or_else(|| {
                    SdkError::validation(format!("Missing Fleet Workflow environment key: {key}"))
                })
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    if environment["FLEET_AGENT_ID"] != deployment
        || environment["FLEET_CLI_PROTOCOL"] != CLI_PROTOCOL
    {
        return Err(SdkError::validation(
            "Fleet Workflow environment belongs to a different deployment or protocol",
        ));
    }
    Ok(environment)
}

pub(crate) fn proof(
    environment: &BTreeMap<String, String>,
    revision: &str,
    token: &str,
) -> Result<String, SdkError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes())
        .map_err(|_| SdkError::validation("Invalid Fleet Workflow proof key"))?;
    mac.update(b"pdlc-dsh-workflow-env/v1\0");
    mac.update(revision.as_bytes());
    for (key, value) in environment {
        mac.update(key.as_bytes());
        mac.update(b"\0");
        mac.update(value.as_bytes());
        mac.update(b"\0");
    }
    Ok(format!("{:x}", mac.finalize().into_bytes()))
}

#[derive(Clone)]
pub(crate) struct WorkflowAssignment {
    tools: Arc<WorkflowTools>,
    scope: Arc<FleetTaskScope>,
    forge: Option<Arc<WorkspaceCommand>>,
}

impl WorkflowAssignment {
    pub(crate) fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        let mut add = |kind, schema| {
            tools.push(Arc::new(AssignmentTool {
                binding: self.clone(),
                kind,
                schema,
            }));
        };
        add(AssignmentToolKind::Tracker, tracker::schema());
        add(AssignmentToolKind::Workflow, workflow_schema());
        if self.scope.tracker.forge_session_id.is_some() {
            if self.forge.is_some() {
                add(AssignmentToolKind::ForgeWorkspace, forge::schema());
            }
        } else {
            if self.tools.wiki_program.is_some() {
                add(AssignmentToolKind::WikiProject, planning::wiki_schema());
            }
            if self.tools.forge_program.is_some() {
                add(AssignmentToolKind::ForgeSource, planning::forge_schema());
                add(AssignmentToolKind::ForgeReview, review::schema());
                if self.tools.wiki_program.is_some() {
                    add(AssignmentToolKind::ForgeDelivery, delivery::schema());
                }
            }
        }
        tools
    }

    async fn tracker(
        &self,
        args: Vec<String>,
        input: Option<String>,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        self.tools
            .execute(Service::Tracker, args, input, cancel)
            .await
    }

    async fn context(&self, cancel: &CancelToken) -> Result<CliReply, ToolFailure> {
        self.tracker(
            vec![
                "sdlc".into(),
                "context".into(),
                "--task".into(),
                self.scope.tracker.task_id.clone(),
            ],
            None,
            cancel,
        )
        .await
    }

    async fn tracker_source(&self, cancel: &CancelToken) -> Result<CliReply, ToolFailure> {
        self.tracker(
            ["sdlc", "source", "--task", &self.scope.tracker.task_id]
                .map(str::to_owned)
                .to_vec(),
            None,
            cancel,
        )
        .await
    }

    fn verify_context(&self, output: &str) -> Result<Map<String, Value>, ToolFailure> {
        let context = json_object(output)?;
        if context.get("stage").and_then(Value::as_str).is_none()
            || !context
                .get("assignment")
                .is_some_and(|assignment| self.matches_assignment(assignment, "version"))
        {
            return Err(ToolFailure::new("The current Tracker assignment changed"));
        }
        Ok(context)
    }

    fn matches_assignment(&self, value: &Value, version: &str) -> bool {
        let owner = &self.scope.tracker;
        value["assignment_id"] == owner.assignment_id
            && value["execution_id"] == owner.execution_id
            && value["agent_id"] == owner.agent_id
            && value["machine_subject"] == owner.machine_subject
            && value[version] == owner.assignment_version
    }

    fn fence(&self) -> Value {
        let owner = &self.scope.tracker;
        json!({"assignment_id":owner.assignment_id, "execution_id":owner.execution_id,
            "agent_id":owner.agent_id, "assignment_version":owner.assignment_version})
    }

    async fn workflow(&self, args: &Value, cancel: &CancelToken) -> Result<CliReply, ToolFailure> {
        let mut command = vec!["--json".to_owned()];
        let mut options = vec![format!("--task={}", self.scope.workflow)];
        let operation = args
            .get("operation_key")
            .map(|value| {
                value
                    .as_str()
                    .filter(|key| !key.trim().is_empty() && !key.contains('\0'))
                    .ok_or_else(|| ToolFailure::new("Use the original Workflow operation key"))
            })
            .transpose()?;
        let input = match (args.get("report"), operation) {
            (None, Some(key)) => {
                command.push("history".to_owned());
                options.push(format!("--operation-key={key}"));
                None
            }
            (None, None) => {
                command.push("step".to_owned());
                None
            }
            (Some(report), Some(key)) if report.is_object() => {
                let revision = positive_integer(&args["expected_version"]).ok_or_else(|| {
                    ToolFailure::new("Workflow reports require the exact phase version")
                })?;
                let context = self.context(cancel).await?;
                if context.exit_code != 0 {
                    return Ok(context);
                }
                self.verify_context(&context.output)?;
                command.push("step".to_owned());
                options.extend([
                    "--report".to_owned(),
                    "-".to_owned(),
                    format!("--operation-key={key}"),
                    format!("--expected-version={revision}"),
                ]);
                if args.get("requirements_revision").is_some()
                    || args.get("requirements_sha256").is_some()
                {
                    let revision = positive_integer(&args["requirements_revision"]);
                    let hash = args["requirements_sha256"]
                        .as_str()
                        .filter(|hash| crate::server::fleet::digest(hash));
                    let (Some(revision), Some(hash)) = (revision, hash) else {
                        return Err(ToolFailure::new(
                            "Owner confirmation requires the saved requirements revision and hash",
                        ));
                    };
                    options.extend([
                        format!("--requirements-revision={revision}"),
                        format!("--requirements-sha256={hash}"),
                    ]);
                }
                Some(report.to_string())
            }
            _ => {
                return Err(ToolFailure::new(
                    "Workflow reports require an object with its original operation key",
                ));
            }
        };
        command.extend(options);
        self.tools
            .execute(Service::Workflow, command, input, cancel)
            .await
    }
}

#[derive(Clone, Copy)]
enum Service {
    Tracker,
    Workflow,
    Forge,
    Wiki,
}

#[derive(Serialize)]
struct CliReply {
    exit_code: i32,
    output: String,
}

impl CliReply {
    fn json(value: Value) -> Self {
        Self {
            exit_code: 0,
            output: value.to_string(),
        }
    }
}

struct AssignmentTool {
    binding: WorkflowAssignment,
    kind: AssignmentToolKind,
    schema: Map<String, Value>,
}

#[derive(Clone, Copy)]
enum AssignmentToolKind {
    Tracker,
    Workflow,
    ForgeWorkspace,
    ForgeReview,
    ForgeDelivery,
    ForgeSource,
    WikiProject,
}

#[async_trait]
impl Tool for AssignmentTool {
    fn name(&self) -> &str {
        match self.kind {
            AssignmentToolKind::Tracker => "task_tracker",
            AssignmentToolKind::Workflow => "project_workflow",
            AssignmentToolKind::ForgeWorkspace => "forge_workspace",
            AssignmentToolKind::ForgeReview => "forge_review",
            AssignmentToolKind::ForgeDelivery => "forge_delivery",
            AssignmentToolKind::ForgeSource => "forge_source",
            AssignmentToolKind::WikiProject => "wiki_project",
        }
    }

    fn description(&self) -> &str {
        match self.kind {
            AssignmentToolKind::Tracker => {
                "Read or update the Tracker task assigned to this run. Tracker checks assignment and owner permissions."
            }
            AssignmentToolKind::Workflow => {
                "Read the assigned Workflow phase, submit a phase report, or read the original receipt by operation key."
            }
            AssignmentToolKind::ForgeWorkspace => {
                "Use the assigned Forge workspace, candidate branch, and published verification recipes for the active Developer assignment."
            }
            AssignmentToolKind::ForgeReview => {
                "Read task-linked source and CI evidence for Reviewer or Tester. Only Reviewer can publish Forge review comments."
            }
            AssignmentToolKind::ForgeDelivery => {
                "Read the accepted candidate, Wiki plan and Forge receipts. Submit or reconcile the published recipe for the active DevOps assignment."
            }
            AssignmentToolKind::ForgeSource => {
                "Read the repository and base branch bound to the current Analysis or Architecture assignment. Read context before requesting tree or blob by its exact commit."
            }
            AssignmentToolKind::WikiProject => {
                "List Wiki spaces linked to the active Analysis or Architecture project, or search a linked space for published project material."
            }
        }
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.schema
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let cancel = CancelToken::new();
        let timeout = if matches!(self.kind, AssignmentToolKind::Tracker) {
            30
        } else {
            120
        };
        let operation = async {
            match self.kind {
                AssignmentToolKind::Tracker => self.binding.tracker_action(args, &cancel).await,
                AssignmentToolKind::Workflow => self.binding.workflow(args, &cancel).await,
                AssignmentToolKind::ForgeWorkspace => {
                    self.binding.forge_action(args, &cancel).await
                }
                AssignmentToolKind::ForgeReview => self.binding.review_action(args, &cancel).await,
                AssignmentToolKind::ForgeDelivery => {
                    self.binding.delivery_action(args, &cancel).await
                }
                AssignmentToolKind::ForgeSource => self.binding.forge_source(args, &cancel).await,
                AssignmentToolKind::WikiProject => self.binding.wiki_project(args, &cancel).await,
            }
        };
        tokio::pin!(operation);
        let stop = tokio::select! {
            biased;
            () = ctx.cancel_token().cancelled() => "Workflow tool was cancelled",
            () = tokio::time::sleep(Duration::from_secs(timeout)) => "Workflow tool timed out",
            result = &mut operation => return result.map(|reply| json!(reply)),
        };
        cancel.cancel();
        let _ = operation.await;
        Err(ToolFailure::new(stop))
    }

    fn render(&self, _: &Value, value: &Value) -> Vec<ContentBlock> {
        let output = value["output"].as_str().unwrap_or_default();
        let exit = value["exit_code"].as_i64().unwrap_or(1);
        let text = if exit == 0 {
            output.to_owned()
        } else {
            format!("Exit code {exit}\n{output}")
        };
        vec![ContentBlock::Text { text }]
    }
}

fn positive_integer(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .filter(|value| (1..=9_007_199_254_740_991).contains(value))
}

fn json_object(value: &str) -> Result<Map<String, Value>, ToolFailure> {
    if value.len() > MAX_BYTES {
        return Err(ToolFailure::new("Workflow document is too large"));
    }
    serde_json::from_str(value).map_err(|_| ToolFailure::new("Expected a JSON document"))
}

fn uuid_text(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

fn workflow_schema() -> Map<String, Value> {
    Map::from_iter([
        ("type".to_owned(), json!("object")),
        (
            "properties".to_owned(),
            json!({
                "report":{"type":"object", "description":"Phase report with source, result, and unresolved fields."},
                "expected_version":{"type":"integer", "description":"Exact current phase version required with a report."},
                "operation_key":{"type":"string", "description":"Original report key. Use alone to read the original receipt."},
                "requirements_revision":{"type":"integer"}, "requirements_sha256":{"type":"string"}
            }),
        ),
    ])
}
