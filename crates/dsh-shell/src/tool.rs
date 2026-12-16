//! Model-facing Bash and PowerShell tools.
//!
//! Port of `@deepseek-ai/dsh-tool-bash` (`packages/shell/tool-bash`): the
//! parameter schema, the argument value constraints (`validateCommandArgs`,
//! `rejectUnadvertisedArgs`), the canonical foreground value
//! (`canonicalBashResult`), and the `render`/`presentationMeta` projections.
//! Foreground execution uses the persistent shell. Detached work is owned by
//! the caller's job registry and uses the same process runner and approvals.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::events::SandboxMode;
use dsh_protocol::message::ContentBlock;
use dsh_sandbox::{
    ESCALATION_TARGETS, EscalationApproval, EscalationRequest, approve_escalation,
    sandbox_permissions_description, validate_escalation_args, wider_modes,
};
use dsh_tools::{
    PostReplacement, PostToolAccept, PostToolDecision, Tool, ToolFailure, ToolRunContext,
};
use serde_json::{Map, Value, json};

use crate::error::{ShellError, args_error};
use crate::jobs::{Jobs, RunMode};
use crate::render::{CollectedOutput, render_result};
use crate::request::{ShellExecRequest, ShellExecSpec};
use crate::retention;
use crate::shell::{ShellBinding, ShellExecutor, ShellRunResult};
use crate::{ShellApprover, ShellContext, spill};

pub(crate) const NAME: &str = if cfg!(windows) { "pwsh" } else { "bash" };

const BACKGROUND_UNAVAILABLE: &str = "background jobs unavailable without a live owning agent";

/// The native shell tool.
pub struct ShellTool {
    ctx: Arc<ShellContext>,
    cwd: PathBuf,
    mode: SandboxMode,
    approver: Option<Arc<ShellApprover>>,
    jobs: Option<Arc<Jobs>>,
    parameters: Map<String, Value>,
    description: String,
}

/// Parsed tool arguments; execute validates the value constraints the
/// schema cannot express (the TS `BashToolArgs`).
struct ShellArgs {
    command: String,
    timeout_ms: Option<u64>,
    workdir: Option<String>,
    escalation: Option<(String, String)>,
    background: bool,
}

fn shell_description() -> String {
    if cfg!(windows) {
        return "Execute a PowerShell command and return its stdout/stderr. Commands run in a fresh \
                PowerShell process. Use workdir to select the working directory. Use native \
                Windows paths and $env:NAME for environment variables. Long output is truncated \
                to its tail with the full-output path when available. Provide description before \
                command. Before any delete or move, verify the resolved absolute target path. \
                Do not assign to PowerShell automatic variables such as $HOME."
            .to_string();
    }
    "Execute a bash command and return its stdout/stderr. \
     Commands run in one persistent shell per agent: the current directory and exported variables \
     persist across calls; pass `workdir` to run a command from another directory. \
     Long output is truncated to its tail; the full output is saved to a file whose path is \
     reported when available. \
     Provide `description` before `command` in the arguments. \
     Before any delete or move, verify that the resolved absolute target path is the intended \
     one; never run it against a computed path you have not checked. \
     An unset variable expands to an empty string, so guard variables in such paths with \
     `${VAR:?}`."
        .to_string()
}

/// The model-facing Bash schema for the capabilities of the current agent.
fn shell_parameters(allow_escalation: bool, background: bool) -> Map<String, Value> {
    let mut properties = Map::new();
    let mut property = |name: &str, kind: &str, description: &str| {
        properties.insert(
            name.to_string(),
            json!({"type": kind, "description": description}),
        );
    };
    property(
        "description",
        "string",
        "Clear, concise description of what this command does in active voice, \
         5-10 words (shown in the UI). Examples: \"ls\" → \"List files in current directory\"; \
         \"git status\" → \"Show working tree status\"; \"npm install\" → \"Install package dependencies\".",
    );
    property(
        "command",
        "string",
        if cfg!(windows) {
            "The PowerShell command to execute."
        } else {
            "The bash command to execute."
        },
    );
    property(
        "timeoutMs",
        "number",
        if background {
            "Time to wait in milliseconds. The executor applies its configured default and cap. \
             A command that is still running after this time continues as a background job."
        } else {
            "Timeout in milliseconds. The executor applies its configured default and cap, \
             and kills the command on expiry."
        },
    );
    property(
        "workdir",
        "string",
        if cfg!(windows) {
            "Working directory for this command. Defaults to the session's current directory; a \
             relative path resolves against it."
        } else {
            "Working directory for this command. Defaults to the shell's current directory \
             (the session workspace at the first call); a relative path resolves against the \
             session workspace."
        },
    );
    if background {
        property(
            "run_in_background",
            "boolean",
            "Run in the background and return a job id immediately (collect with job_output, stop with job_kill). No timeout applies.",
        );
    }
    if allow_escalation {
        properties.insert(
            "sandbox_permissions".to_string(),
            json!({
                "type": "string",
                "enum": ESCALATION_TARGETS,
                "description": sandbox_permissions_description("command")
            }),
        );
        properties.insert(
            "justification".to_string(),
            json!({
                "type": "string",
                "description": "Explain why this exact command needs wider access."
            }),
        );
    }
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("properties".to_string(), Value::Object(properties));
    schema.insert("required".to_string(), json!(["description", "command"]));
    schema
}

impl ShellTool {
    pub(crate) fn new(
        ctx: &Arc<ShellContext>,
        cwd: &Path,
        mode: SandboxMode,
        approver: Option<Arc<ShellApprover>>,
        jobs: Option<Arc<Jobs>>,
    ) -> Self {
        let approver = approver.filter(|_| !wider_modes(mode).is_empty());
        Self {
            ctx: ctx.clone(),
            cwd: cwd.to_path_buf(),
            mode,
            parameters: shell_parameters(approver.is_some(), jobs.is_some()),
            approver,
            jobs,
            description: shell_description(),
        }
    }

    async fn approve(
        &self,
        target: String,
        justification: String,
        binding: &mut ShellBinding,
        spec: &mut ShellExecSpec,
        ctx: &ToolRunContext<'_>,
        background: bool,
    ) -> Result<bool, ToolFailure> {
        let directory = spec.requested_workdir.as_ref().unwrap_or(&binding.cwd);
        let wider = wider_modes(binding.mode)
            .iter()
            .any(|mode| mode.as_str() == target);
        let audit_dir = if wider {
            Some(physical_directory(directory)?)
        } else {
            None
        };
        let mode = approve_escalation(
            &EscalationRequest {
                requested_mode: target,
                justification: format!(
                    "{justification}\nCommand {}\nWorking directory {}\n{}",
                    json!(spec.command),
                    json!(audit_dir.as_ref().unwrap_or(directory)),
                    if background {
                        "Background execution with no command timeout".to_owned()
                    } else if self.jobs.is_some() {
                        format!(
                            "Wait {} ms before continuing the same command in the background if it is still running",
                            spec.timeout_ms
                        )
                    } else {
                        format!("Timeout {} ms", spec.timeout_ms)
                    },
                ),
                effective_mode: binding.mode,
                subject: "command".to_string(),
                environment: None,
            },
            &EscalationApproval {
                approver: self.approver.as_deref(),
                agent: Some(ctx.execution()),
                call_id: ctx.execution().call_id(),
                tool_name: NAME,
                cancel: Some(ctx.cancel_token()),
            },
        )
        .await?;
        if let Some(audit_dir) = audit_dir {
            if physical_directory(directory)? != audit_dir
                || physical_directory(&self.cwd)? != binding.cwd
            {
                return Err(ShellError::Root {
                    path: directory.display().to_string(),
                    detail: "the working directory changed during approval".to_string(),
                }
                .into());
            }
            if spec.requested_workdir.is_some() {
                spec.requested_workdir = Some(audit_dir);
            }
            binding.mode = mode;
            return Ok(true);
        }
        Ok(false)
    }
}

fn physical_directory(path: &Path) -> Result<PathBuf, ShellError> {
    let physical = path.canonicalize().map_err(|error| ShellError::Root {
        path: path.display().to_string(),
        detail: error.to_string(),
    })?;
    if !physical.is_dir() {
        return Err(ShellError::Root {
            path: path.display().to_string(),
            detail: "expected a directory".to_string(),
        });
    }
    Ok(physical)
}

/// Check the value constraints of the arguments (the TS
/// `validateCommandArgs` + `rejectUnadvertisedArgs` of the composition
/// without a sandboxing executor).
fn validate_shell_args(
    args: &Value,
    mode: SandboxMode,
    allow_escalation: bool,
) -> Result<ShellArgs, ToolFailure> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if command.trim().is_empty() {
        return Err(args_error(vec![
            "invalid command: expected a non-empty string".to_string(),
        ]));
    }
    if command.contains('\0') {
        return Err(args_error(vec![
            "invalid command: NUL is not valid shell input".to_owned(),
        ]));
    }
    let description = args
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if description.trim().is_empty() {
        return Err(args_error(vec![
            "invalid description: expected a non-empty string".to_string(),
        ]));
    }
    let timeout_ms = match args.get("timeoutMs") {
        None => None,
        Some(value) => match value.as_f64() {
            Some(number) if number.is_finite() && number > 0.0 =>
            {
                #[allow(clippy::cast_possible_truncation)]
                #[allow(clippy::cast_sign_loss)]
                Some(number as u64)
            }
            _ => {
                return Err(args_error(vec![format!(
                    "invalid timeoutMs: expected a positive number, got {}",
                    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
                )]));
            }
        },
    };
    let escalation_field = |name| match args.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| args_error(vec![format!("invalid {name}: expected a string")])),
    };
    let sandbox_permissions = escalation_field("sandbox_permissions")?;
    let justification = escalation_field("justification")?
        .filter(|text| sandbox_permissions.is_some() || !text.trim().is_empty());
    let escalation = if allow_escalation {
        if sandbox_permissions != Some(mode.as_str()) {
            validate_escalation_args(sandbox_permissions, justification)?;
        }
        sandbox_permissions
            .zip(justification)
            .map(|(target, text)| (target.to_string(), text.to_string()))
    } else {
        if sandbox_permissions.is_some() || justification.is_some() {
            return Err(args_error(vec![
                "sandbox_permissions and justification are not available in this composition \
                 (no sandboxing executor to escalate)"
                    .to_string(),
            ]));
        }
        None
    };
    let background = args
        .get("run_in_background")
        .map_or(Some(false), Value::as_bool)
        .ok_or_else(|| {
            args_error(vec![
                "invalid run_in_background: expected a boolean".to_owned(),
            ])
        })?;
    let workdir = args
        .get("workdir")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    Ok(ShellArgs {
        command: command.to_string(),
        timeout_ms,
        workdir,
        escalation,
        background,
    })
}

/// The canonical foreground value (the TS `canonicalBashResult`).
fn canonical_bash_result(result: &ShellRunResult) -> Value {
    let output = |stream: &CollectedOutput| {
        let mut value = json!({
            "text": stream.text,
            "truncated": stream.truncated,
        });
        if let Some(spill_path) = &stream.spill_path {
            value["spillPath"] = json!(spill_path);
        }
        value
    };
    let mut value = json!({
        "kind": "foreground",
        "cwd": result.cwd,
        "exitCode": result.exit_code,
        "signal": result.signal,
        "timedOut": result.timed_out,
        "aborted": result.aborted,
        "timeoutMs": result.timeout_ms,
        "stdout": output(&result.stdout),
        "stderr": output(&result.stderr),
    });
    if let Some(mode) = result.sandbox_denial {
        value["sandbox"] = json!({"mode": mode, "denied": true});
    }
    value
}

/// Rebuild the run result from a canonical value (`render` is total:
/// missing fields degrade to the empty-success shape).
fn result_from_value(value: &Value) -> ShellRunResult {
    let stream = |key: &str| {
        let stream = value.get(key);
        CollectedOutput {
            text: stream
                .and_then(|stream| stream.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            truncated: stream
                .and_then(|stream| stream.get("truncated"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            spill_path: stream
                .and_then(|stream| stream.get("spillPath"))
                .and_then(Value::as_str)
                .map(ToString::to_string),
        }
    };
    ShellRunResult {
        sandbox_denial: value
            .get("sandbox")
            .and_then(|sandbox| serde_json::from_value(sandbox.get("mode")?.clone()).ok()),
        cwd: value
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        exit_code: value
            .get("exitCode")
            .and_then(Value::as_i64)
            .map(|code| i32::try_from(code).unwrap_or(i32::MAX)),
        signal: value
            .get("signal")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        timed_out: value
            .get("timedOut")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        aborted: value
            .get("aborted")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        timeout_ms: value
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        stdout: stream("stdout"),
        stderr: stream("stderr"),
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let input = validate_shell_args(args, self.mode, self.approver.is_some())?;
        if input.background && self.jobs.is_none() {
            return Err(ToolFailure::context_unavailable(BACKGROUND_UNAVAILABLE));
        }
        let cwd = physical_directory(&self.cwd)?;
        if !cwd.starts_with(&self.ctx.root) {
            return Err(ShellError::Root {
                path: self.cwd.display().to_string(),
                detail: "expected a directory inside the session workspace".to_string(),
            }
            .into());
        }
        let mut spec = self.ctx.resolve(
            &cwd,
            ShellExecRequest {
                command: input.command,
                workdir: input.workdir,
                timeout_ms: input.timeout_ms,
            },
        )?;
        let mut binding = ShellBinding {
            cwd,
            mode: self.mode,
        };
        let cancel = ctx.cancel_token();
        let spill_dir = self.ctx.spill_dir();
        let widened = if let Some((target, justification)) = input.escalation {
            self.approve(
                target,
                justification,
                &mut binding,
                &mut spec,
                ctx,
                input.background,
            )
            .await?
        } else {
            false
        };
        if let Some(jobs) = &self.jobs {
            let mode = if input.background {
                RunMode::Background
            } else {
                RunMode::Foreground {
                    reuse_shell: !widened && !cfg!(windows),
                }
            };
            return jobs.run(self.ctx.clone(), spec, binding, mode, ctx).await;
        }
        if widened || cfg!(windows) {
            let mut once = ShellExecutor::default();
            let result = once
                .run(&spec, &binding, &self.ctx.runner, cancel, &spill_dir, None)
                .await;
            once.kill().await;
            return finished_result(result?);
        }
        let shell = self.ctx.shells.get(ctx.execution().agent());
        let mut shell = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolFailure::aborted()),
            lock = shell.lock() => lock,
        };
        let result = shell
            .run(&spec, &binding, &self.ctx.runner, cancel, &spill_dir, None)
            .await?;
        finished_result(result)
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let text = match value["kind"].as_str() {
            Some("background") => format!(
                "started background job {}",
                value["jobId"].as_str().unwrap_or_default()
            ),
            Some("promoted") => {
                let output = value["output"].as_str().unwrap_or_default();
                let mut text = output.to_owned();
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                let id = value["jobId"].as_str().unwrap_or_default();
                let timeout_ms = value["timeoutMs"].as_u64().unwrap_or_default();
                text.push_str(&format!(
                    "[still running after {timeout_ms}ms; moved to background job {id}]"
                ));
                text
            }
            _ => render_result(&result_from_value(value), self.approver.is_some()),
        };
        vec![ContentBlock::Text { text }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        Some(json!({
            "cwd": value.get("cwd").and_then(Value::as_str).unwrap_or_default(),
        }))
    }
}

pub(crate) fn finished_result(result: ShellRunResult) -> Result<Value, ToolFailure> {
    if result.aborted {
        return Err(ToolFailure::aborted());
    }
    Ok(canonical_bash_result(&result))
}

/// The `tools/post-execute` retention hook of the bash tool (the text arm of
/// the TS spill-policy): an accepted result over `max_inline_tokens` is
/// persisted to the spill store and replaced by its priced head/tail preview
/// with the locator notice. Under-budget results, failures, non-text
/// content, and save errors pass through unchanged.
pub(crate) fn shell_retention_hook(ctx: Arc<ShellContext>) -> dsh_tools::PostExecuteHook {
    let hook: dsh_tools::PostExecuteHook = Arc::new(move |exec, result, next| {
        let ctx = ctx.clone();
        crate::boxed(async move {
            let decision = next.run(exec, result).await;
            let PostToolDecision::Accept(accept) = &decision else {
                return decision;
            };
            // A value replacement recomputes content downstream; retention
            // applies to rendered content only (the TS `hasOwn('value')` skip).
            if matches!(accept.replacement, Some(PostReplacement::Value(_))) {
                return decision;
            }
            if exec.name() != NAME || result.is_error() {
                return decision;
            }
            let Some(max_tokens) = ctx.config.max_inline_tokens else {
                return decision;
            };
            let content: Vec<ContentBlock> = match &accept.replacement {
                Some(PostReplacement::Content(content)) => content.clone(),
                _ => result.content().to_vec(),
            };
            let [ContentBlock::Text { text }] = content.as_slice() else {
                return decision;
            };
            let spill_dir = ctx.spill_dir();
            let Some(retained) = retention::retain_result(text, max_tokens, |complete| {
                spill::save_text(
                    &spill_dir,
                    if cfg!(windows) {
                        "pwsh.txt"
                    } else {
                        "bash.txt"
                    },
                    complete,
                )
            }) else {
                return decision;
            };
            PostToolDecision::Accept(PostToolAccept {
                replacement: Some(PostReplacement::Content(vec![ContentBlock::Text {
                    text: retained,
                }])),
                additional_contexts: accept.additional_contexts.clone(),
            })
        })
    });
    hook
}
