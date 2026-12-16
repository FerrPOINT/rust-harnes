//! Execute the exact research policy published by Fleet for the admitted run.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::process::Command;

use super::{SdkError, digest};
use crate::fleet_process::{capture, read_policy, verify_program};
use crate::fleet_workflow::{proof, selected_environment};

const ROOT: &str = "/workspace";
const POLICY: &str = "/etc/dsh/research-command.py";
const SKILL: &str = "/pdlc-kit/skills/project-workflow/SKILL.md";
const PYTHON: &str = "/usr/bin/python3";
const NAME: &str = "fleet_research";
const MAX_BYTES: usize = 128 * 1024;
const REQUIRED_KEYS: &[&str] = &[
    "FLEET_AGENT_ID",
    "FLEET_CLI_PROTOCOL",
    "PROJECT_WORKFLOW_NAMESPACE_ID",
    "PROJECT_WORKFLOW_URL",
    "PROJECT_WORKFLOW_API_TOKEN",
    "CICD_API_URL",
    "CICD_API_TOKEN",
    "PDLC_FLEET_CONTROL_URL",
    "PDLC_FLEET_CONTROL_TOKEN",
];
const TRUSTED_ORIGINS: &str = "PDLC_CLI_TRUSTED_HTTP_ORIGINS";

pub(super) struct ResearchPolicy {
    sha256: String,
    proof: String,
    program: String,
    schema: ResearchSchema,
    environment: BTreeMap<String, String>,
    credentials: Vec<String>,
}

#[derive(Deserialize)]
struct ResearchSchema {
    name: String,
    description: String,
    parameters: Map<String, Value>,
}

impl ResearchPolicy {
    pub(super) async fn load(
        sha256: String,
        keys: &[String],
        deployment: &str,
        revision: &str,
        token: &str,
        cwd: &Path,
    ) -> Result<Self, SdkError> {
        if cwd != Path::new(ROOT)
            || !digest(&sha256)
            || !uuid(deployment)
            || keys
                .iter()
                .any(|key| key != TRUSTED_ORIGINS && !REQUIRED_KEYS.contains(&key.as_str()))
        {
            return Err(SdkError::validation("Invalid Fleet research configuration"));
        }
        let environment = selected_environment(keys, deployment, REQUIRED_KEYS, |key| {
            std::env::var(key).ok()
        })?;
        let proof = proof(&environment, revision, token)?;
        let program = read_policy(Path::new(POLICY), &sha256).await?;
        for path in [
            PYTHON,
            "/usr/local/bin/project-workflow",
            "/usr/local/bin/cicd-cli",
            "/usr/local/bin/fleet-control",
        ] {
            verify_program(Path::new(path))?;
        }
        if !Path::new(SKILL).is_file() {
            return Err(SdkError::validation(
                "Fleet research Workflow skill is unavailable",
            ));
        }
        let result = capture(
            command(&program, &["--schema"]),
            None,
            Duration::from_secs(8),
            MAX_BYTES,
            std::future::pending(),
        )
        .await
        .map_err(|_| SdkError::validation("Fleet research tool schema is unavailable"))?;
        let invalid = || SdkError::validation("Invalid Fleet research tool schema");
        if !result.status.success() {
            return Err(invalid());
        }
        let schema: ResearchSchema =
            serde_json::from_slice(&result.stdout).map_err(|_| invalid())?;
        if schema.name != NAME
            || schema.description.trim().is_empty()
            || schema.parameters.get("type").and_then(Value::as_str) != Some("object")
            || schema
                .parameters
                .get("additionalProperties")
                .and_then(Value::as_bool)
                != Some(false)
        {
            return Err(invalid());
        }
        let mut credentials: Vec<_> = environment
            .iter()
            .filter(|(key, _)| key.ends_with("_TOKEN"))
            .map(|(_, secret)| secret.clone())
            .collect();
        credentials.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
        Ok(Self {
            sha256,
            proof,
            program,
            schema,
            environment,
            credentials,
        })
    }

    pub(super) fn sha256(&self) -> &str {
        &self.sha256
    }

    pub(super) fn proof(&self) -> &str {
        &self.proof
    }

    pub(super) fn bind(self: &Arc<Self>, run: &str) -> Arc<dyn Tool> {
        Arc::new(ResearchTool {
            policy: self.clone(),
            run: run.to_owned(),
        })
    }
}

struct ResearchTool {
    policy: Arc<ResearchPolicy>,
    run: String,
}

#[async_trait]
impl Tool for ResearchTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        &self.policy.schema.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.policy.schema.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let args = scoped_arguments(args, &self.run)?;
        if ctx.cancel_token().is_cancelled() {
            return Err(ToolFailure::new("Fleet research tool was cancelled"));
        }
        let mut command = command(&self.policy.program, &["--run", &self.run]);
        command.envs(&self.policy.environment);
        let result = capture(
            command,
            Some(args),
            Duration::from_secs(120),
            MAX_BYTES,
            ctx.cancel_token().cancelled(),
        )
        .await
        .map_err(|failure| ToolFailure::new(failure.to_string()))?;
        if !result.status.success() {
            return Err(ToolFailure::new("Fleet research command is unavailable"));
        }
        let output = std::str::from_utf8(&result.stdout)
            .map_err(|_| ToolFailure::new("Fleet research command returned invalid UTF-8"))?;
        let visible = self
            .policy
            .credentials
            .iter()
            .fold(output.trim().to_owned(), |body, secret| {
                body.replace(secret, "[credential]")
            });
        Ok(Value::String(visible))
    }

    fn render(&self, _: &Value, result: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: result.as_str().unwrap_or_default().to_owned(),
        }]
    }
}

fn scoped_arguments(args: &Value, run: &str) -> Result<String, ToolFailure> {
    let args = args
        .as_object()
        .ok_or_else(|| ToolFailure::new("Invalid Fleet research tool arguments"))?;
    let in_scope = if args.get("operation").and_then(Value::as_str) == Some("instructions") {
        args.len() == 1
    } else {
        args.get("run_id").and_then(Value::as_str) == Some(run)
    };
    if !in_scope {
        return Err(ToolFailure::new(
            "Research request is outside the retained run",
        ));
    }
    let args = serde_json::to_string(args)
        .map_err(|_| ToolFailure::new("Invalid Fleet research tool arguments"))?;
    if args.len() > MAX_BYTES {
        return Err(ToolFailure::new("Fleet research document is too large"));
    }
    Ok(args)
}

fn command(program: &str, args: &[&str]) -> Command {
    let mut command = Command::new(PYTHON);
    command
        .args(["-I", "-B", "-c", program])
        .args(args)
        .current_dir(ROOT)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8");
    command
}

pub(super) fn background_run<'a>(
    session: &'a str,
    deployment: &str,
) -> Result<Option<&'a str>, SdkError> {
    let Some(scope) = session.strip_prefix("fleet-background:") else {
        return Ok(None);
    };
    match scope.split_once(':') {
        Some((run, agent)) if uuid(run) && uuid(agent) && agent == deployment => Ok(Some(run)),
        _ => Err(SdkError::validation("Invalid Fleet research session")),
    }
}

fn uuid(text: &str) -> bool {
    uuid::Uuid::parse_str(text).is_ok_and(|id| !id.is_nil() && id.to_string() == text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const AGENT: &str = "8ce88a09-7515-41fa-9c73-c80976e8843d";
    const RUN: &str = "f17590ac-304f-43ee-b4e2-87595f4c421e";

    #[test]
    fn background_identity_rejects_foreign_agents_and_malformed_sessions() {
        assert_eq!(
            background_run(&format!("fleet-background:{RUN}:{AGENT}"), AGENT).unwrap(),
            Some(RUN)
        );
        assert_eq!(background_run("ordinary-chat", AGENT).unwrap(), None);
        assert!(background_run(&format!("fleet-background:{RUN}:{RUN}"), AGENT).is_err());
        assert!(background_run(&format!("fleet-background:{RUN}:{AGENT}:extra"), AGENT).is_err());
    }

    #[test]
    fn policy_requests_are_bound_to_admission_and_bounded() {
        assert!(scoped_arguments(&json!({"operation":"instructions"}), RUN).is_ok());
        assert!(scoped_arguments(&json!({"operation":"instructions","run_id":RUN}), RUN).is_err());
        assert!(scoped_arguments(&json!({"operation":"architecture","run_id":RUN}), RUN).is_ok());
        assert!(
            scoped_arguments(&json!({"operation":"architecture","run_id":AGENT}), RUN).is_err()
        );
        assert!(
            scoped_arguments(
                &json!({"operation":"workflow_step","run_id":RUN,"report":"x".repeat(MAX_BYTES)}),
                RUN
            )
            .is_err()
        );
    }
}
