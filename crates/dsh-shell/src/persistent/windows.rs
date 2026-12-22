//! Owner-scoped persistent PowerShell tool.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dsh_protocol::events::SandboxMode;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Registration, ScopeId, Tool, ToolFailure, ToolRegistry, ToolRunContext};
use serde_json::{Map, Value, json};

use super::{PersistentShell, PersistentShellConfig, PersistentShellError, clip};
use crate::shell::{ShellBinding, powershell::PersistentPwsh};
use crate::{ShellExecSpec, args_error};

type Slot = Arc<tokio::sync::Mutex<PersistentPwsh>>;

pub(super) struct Backend {
    config: PersistentShellConfig,
    slots: Mutex<HashMap<ScopeId, Slot>>,
}

impl Backend {
    pub(super) fn new(config: PersistentShellConfig) -> Self {
        Self {
            config,
            slots: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn attach(&self, scope: ScopeId) {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(scope)
            .or_default();
    }

    pub(super) async fn close(&self, scope: ScopeId) {
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&scope);
        if let Some(slot) = slot {
            slot.lock().await.close().await;
        }
    }
}

struct Pwsh {
    backend: Arc<PersistentShell>,
    scope: ScopeId,
    binding: ShellBinding,
    schema: Map<String, Value>,
}

pub(super) fn register(
    backend: Arc<PersistentShell>,
    registry: &ToolRegistry,
    scope: ScopeId,
    workspace: &Path,
    mode: SandboxMode,
) -> Result<Registration, PersistentShellError> {
    let workspace = workspace
        .canonicalize()
        .map_err(|error| PersistentShellError::Workspace {
            path: workspace.display().to_string(),
            detail: error.to_string(),
        })?;
    if !workspace.is_dir() {
        return Err(PersistentShellError::Workspace {
            path: workspace.display().to_string(),
            detail: "expected a directory".into(),
        });
    }
    let schema = json!({
        "type":"object", "additionalProperties":false, "required":["command"],
        "properties":{"command":{"type":"string","description":"The PowerShell command to run."}}
    });
    Ok(registry.register(
        Some(scope),
        Arc::new(Pwsh {
            backend,
            scope,
            binding: ShellBinding {
                cwd: workspace,
                mode,
            },
            schema: schema.as_object().cloned().unwrap_or_default(),
        }),
    )?)
}

#[async_trait]
impl Tool for Pwsh {
    fn name(&self) -> &str {
        "pwsh"
    }

    fn description(&self) -> &str {
        &self.backend.inner.config.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.schema
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        if ctx.execution().agent() != Some(self.scope) {
            return Err(ToolFailure::context_unavailable(
                "pwsh requires an owning agent session",
            ));
        }
        let command = args["command"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
            .filter(|_| args.as_object().is_some_and(|fields| fields.len() == 1))
            .ok_or_else(|| {
                args_error(vec![
                    "command must be a non-empty string without NUL".into(),
                ])
            })?;
        let slot = self
            .backend
            .inner
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.scope)
            .cloned()
            .ok_or_else(|| ToolFailure::context_unavailable("pwsh owner is closed"))?;
        let config = &self.backend.inner.config;
        let spec = ShellExecSpec {
            command: command.into(),
            requested_workdir: None,
            timeout_ms: u64::from(config.timeout_ms),
            max_output_bytes: config.max_output_chars.saturating_mul(4),
            max_spill_bytes: 0,
        };
        let mut shell = tokio::select! {
            biased;
            () = ctx.cancel_token().cancelled() => return Err(ToolFailure::aborted()),
            shell = slot.lock() => shell,
        };
        let (result, reset) = shell
            .run(&spec, &self.binding, ctx.cancel_token(), &self.binding.cwd)
            .await
            .map_err(ToolFailure::from)?;
        if result.aborted {
            return Err(ToolFailure::aborted());
        }
        let mut output = result.stdout.text;
        if !result.stderr.text.is_empty() {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&result.stderr.text);
        }
        let mut output = clip(
            &output,
            config.max_output_chars,
            result.stdout.truncated || result.stderr.truncated,
        );
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        if result.timed_out {
            output.push_str("[Command timed out]\nThe persistent pwsh shell was reset; the next pwsh call starts from the workspace with a fresh current directory and environment.");
        } else if reset {
            if let Some(code) = result.exit_code {
                output.push_str(&format!("[shell exited: code {code}]\n"));
            } else {
                output.push_str("[shell exited]\n");
            }
            output.push_str("The persistent pwsh shell was reset; the next pwsh call starts from the workspace with a fresh current directory and environment.");
        } else if let Some(code) = result.exit_code {
            output.push_str(&format!("[Command finished with exit code {code}]"));
        }
        if let Some(mode) = result.sandbox_denial {
            output.push('\n');
            output.push_str(&dsh_sandbox::sandbox_denial_marker(mode));
        }
        Ok(Value::String(output))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: value.as_str().unwrap_or_default().into(),
        }]
    }
}
