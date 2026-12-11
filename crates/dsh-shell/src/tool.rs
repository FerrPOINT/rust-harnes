//! The model-facing `bash` tool.
//!
//! Port of `@deepseek-ai/dsh-tool-bash` (`packages/shell/tool-bash`): the
//! parameter schema, the argument value constraints (`validateCommandArgs`,
//! `rejectUnadvertisedArgs`), the canonical foreground value
//! (`canonicalBashResult`), and the `render`/`presentationMeta` projections.
//! Execution runs in the per-agent persistent shell; sandbox escalation and
//! background jobs are not advertised by this composition (see the crate
//! README).

use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{
    PostReplacement, PostToolAccept, PostToolDecision, Tool, ToolFailure, ToolRunContext,
};
use serde_json::{Map, Value, json};

use crate::error::args_error;
use crate::render::{CollectedOutput, render_result};
use crate::request::ShellExecRequest;
use crate::retention;
use crate::shell::ShellRunResult;
use crate::{ShellContext, spill};

const NAME: &str = "bash";

/// The failure of a background call in a composition without a job registry
/// (the TS `BACKGROUND_UNAVAILABLE`).
const BACKGROUND_UNAVAILABLE: &str =
    "background jobs unavailable: load @deepseek-ai/dsh-jobs and @deepseek-ai/dsh-tool-jobs";

/// The `bash` tool.
pub struct BashTool {
    ctx: Arc<ShellContext>,
    parameters: Map<String, Value>,
    description: String,
}

/// Parsed tool arguments; execute validates the value constraints the
/// schema cannot express (the TS `BashToolArgs`).
struct BashArgs {
    command: String,
    timeout_ms: Option<u64>,
    workdir: Option<String>,
}

fn bash_description() -> String {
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

/// The model-facing parameter schema: `description`, `command`, `timeoutMs`,
/// `workdir` (the TS composition without a sandboxing executor and without
/// an advertised `run_in_background`).
fn bash_parameters() -> Map<String, Value> {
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
    property("command", "string", "The bash command to execute.");
    property(
        "timeoutMs",
        "number",
        "Timeout in milliseconds. The executor applies its configured default and cap, \
         and kills the command on expiry.",
    );
    property(
        "workdir",
        "string",
        "Working directory for this command. Defaults to the shell's current directory \
         (the session workspace at the first call); a relative path resolves against the \
         session workspace.",
    );
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("properties".to_string(), Value::Object(properties));
    schema.insert("required".to_string(), json!(["description", "command"]));
    schema
}

impl BashTool {
    pub(crate) fn new(ctx: &Arc<ShellContext>) -> Self {
        Self {
            ctx: ctx.clone(),
            parameters: bash_parameters(),
            description: bash_description(),
        }
    }
}

/// Check the value constraints of the arguments (the TS
/// `validateCommandArgs` + `rejectUnadvertisedArgs` of the composition
/// without a sandboxing executor).
fn validate_bash_args(args: &Value) -> Result<BashArgs, ToolFailure> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if command.trim().is_empty() {
        return Err(args_error(vec![
            "invalid command: expected a non-empty string".to_string(),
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
    // This composition advertises neither a sandboxing executor nor
    // background jobs: the escalation fields are rejected unless vacuous
    // (a whitespace-only `justification` rides through, as in the TS check),
    // and `run_in_background` names the unported jobs registry.
    let sandbox_permissions = args.get("sandbox_permissions").and_then(Value::as_str);
    let justification = args.get("justification").and_then(Value::as_str);
    if sandbox_permissions.is_some() || justification.is_some_and(|text| !text.trim().is_empty()) {
        return Err(args_error(vec![
            "sandbox_permissions and justification are not available in this composition \
             (no sandboxing executor to escalate)"
                .to_string(),
        ]));
    }
    if args.get("run_in_background").and_then(Value::as_bool) == Some(true) {
        return Err(ToolFailure::context_unavailable(BACKGROUND_UNAVAILABLE));
    }
    let workdir = args
        .get("workdir")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    Ok(BashArgs {
        command: command.to_string(),
        timeout_ms,
        workdir,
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
    json!({
        "kind": "foreground",
        "cwd": result.cwd,
        "exitCode": result.exit_code,
        "signal": result.signal,
        "timedOut": result.timed_out,
        "aborted": result.aborted,
        "timeoutMs": result.timeout_ms,
        "stdout": output(&result.stdout),
        "stderr": output(&result.stderr),
    })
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
impl Tool for BashTool {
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
        let input = validate_bash_args(args)?;
        let spec = self.ctx.resolve(ShellExecRequest {
            command: input.command,
            workdir: input.workdir,
            timeout_ms: input.timeout_ms,
        })?;
        let shell = self.ctx.shells.get(ctx.execution().agent(), &self.ctx.root);
        let mut shell = shell.lock().await;
        let spill_dir = self.ctx.spill_dir();
        let result = shell.run(&spec, ctx.cancel_token(), &spill_dir).await?;
        // The caller's own cancellation is not a command failure (the TS
        // `if (result.aborted) throw toolAborted()`).
        if result.aborted {
            return Err(ToolFailure::aborted());
        }
        Ok(canonical_bash_result(&result))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: render_result(&result_from_value(value)),
        }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        Some(json!({
            "cwd": value.get("cwd").and_then(Value::as_str).unwrap_or_default(),
        }))
    }
}

/// The `tools/post-execute` retention hook of the bash tool (the text arm of
/// the TS spill-policy): an accepted result over `max_inline_tokens` is
/// persisted to the spill store and replaced by its priced head/tail preview
/// with the locator notice. Under-budget results, failures, non-text
/// content, and save errors pass through unchanged.
pub(crate) fn bash_retention_hook(ctx: Arc<ShellContext>) -> dsh_tools::PostExecuteHook {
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
                spill::save_text(&spill_dir, "bash.txt", complete)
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
