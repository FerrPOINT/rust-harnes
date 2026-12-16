//! Execute the installed product CLIs with separate service identities.

use std::time::Duration;

use dsh_tools::{CancelToken, ToolFailure};
use tokio::process::Command;

use super::{CliReply, MAX_BYTES, Service, WorkflowAssignment, WorkflowTools};
use crate::fleet_process::capture;

impl WorkflowAssignment {
    pub(super) async fn wiki_cli(
        &self,
        args: &[&str],
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let argv = ["--output", "json"]
            .into_iter()
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect();
        self.tools.execute(Service::Wiki, argv, None, cancel).await
    }
}

impl WorkflowTools {
    pub(super) async fn execute(
        &self,
        service: Service,
        args: Vec<String>,
        input: Option<String>,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let (program, prefix, timeout) = match service {
            Service::Tracker => (self.tracker_program.as_path(), "TASKTRACKER_", 30),
            Service::Workflow => (self.workflow_program.as_path(), "PROJECT_WORKFLOW_", 120),
            Service::Forge => (
                self.forge_program.as_deref().ok_or_else(|| {
                    ToolFailure::new("This Fleet profile has no Forge CLI identity")
                })?,
                "CICD_",
                120,
            ),
            Service::Wiki => (
                self.wiki_program.as_deref().ok_or_else(|| {
                    ToolFailure::new("This Fleet profile has no Wiki CLI identity")
                })?,
                "WIKI_",
                120,
            ),
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&self.cwd)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .envs(self.environment.iter().filter(|(key, _)| {
                key.starts_with(prefix) || key.as_str() == "PDLC_CLI_TRUSTED_HTTP_ORIGINS"
            }));
        if matches!(service, Service::Workflow) {
            command.env("PROJECT_WORKFLOW_MODE", "platform");
        }
        self.run(
            command,
            input,
            timeout,
            matches!(service, Service::Workflow),
            cancel,
        )
        .await
    }

    pub(super) async fn run(
        &self,
        command: Command,
        input: Option<String>,
        timeout: u64,
        stdout_on_error: bool,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        if cancel.is_cancelled() {
            return Err(ToolFailure::new("Workflow CLI was cancelled"));
        }
        if input.as_ref().is_some_and(|input| input.len() > MAX_BYTES) {
            return Err(ToolFailure::new("Workflow document is too large"));
        }
        let result = capture(
            command,
            input,
            Duration::from_secs(timeout),
            MAX_BYTES,
            cancel.cancelled(),
        )
        .await
        .map_err(|error| ToolFailure::new(error.to_string()))?;
        let stdout = String::from_utf8_lossy(&result.stdout);
        let stderr = String::from_utf8_lossy(&result.stderr);
        let (primary, secondary) = if result.status.success() || stdout_on_error {
            (stdout.trim(), stderr.trim())
        } else {
            (stderr.trim(), stdout.trim())
        };
        let output = [primary, secondary]
            .into_iter()
            .find(|text| !text.is_empty())
            .unwrap_or("The command returned no output");
        Ok(CliReply {
            exit_code: result.status.code().unwrap_or(1),
            output: self.redact(output),
        })
    }
}
