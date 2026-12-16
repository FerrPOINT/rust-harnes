use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dsh_protocol::events::{SandboxMode, ToolError};
use dsh_protocol::message::ContentBlock;
use dsh_protocol::ssh::{MAX_TERMINAL_INPUT, TerminalOpen, TerminalSendFrame};
use dsh_protocol::terminal::{SendResult, Status, WaitReason};
use dsh_remote::ssh::{HelperConnection, SshError};
#[cfg(target_os = "linux")]
use dsh_remote::terminal::{OpenTerminal, TerminalOptions, TerminalService};
use dsh_remote::terminal::{TerminalError, TerminalFrame};
use dsh_sandbox::SandboxError;
use dsh_tools::{
    CancelToken, Registration, ScopeId, Tool, ToolFailure, ToolRegistry, ToolRunContext,
};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::args_error;
use crate::shell::quote_for_bash;

use super::{PersistentBash, PersistentBashConfig, PersistentBashError};

const RESET: &str = "The persistent bash shell was reset; the next bash call starts from the workspace with a fresh current directory and environment.";
const LOST_PREFIX: &str = "<response clipped><NOTE>The beginning of this command output was dropped by the terminal scrollback limit. The following text is the earliest retained output.</NOTE>\n";
const CLIPPED: &str = "<response clipped><NOTE>To save on context only part of this file has been shown to you. You should retry this tool after you have searched inside the file with `grep -n` in order to find the line numbers of what you are looking for.</NOTE>";

struct ActiveTerminal {
    id: String,
    workspace: PathBuf,
}

type Slot = Arc<tokio::sync::Mutex<Option<ActiveTerminal>>>;

enum TerminalBackend {
    #[cfg(target_os = "linux")]
    Local(Box<TerminalService>),
    Ssh(Arc<HelperConnection>),
}

pub(super) struct Backend {
    config: PersistentBashConfig,
    terminal: TerminalBackend,
    slots: Mutex<HashMap<ScopeId, Slot>>,
}

impl Backend {
    #[cfg(target_os = "linux")]
    pub fn local(config: PersistentBashConfig) -> Result<Self, PersistentBashError> {
        Ok(Self {
            config,
            terminal: TerminalBackend::Local(Box::new(TerminalService::new(
                TerminalOptions::default(),
            )?)),
            slots: Mutex::new(HashMap::new()),
        })
    }

    pub fn ssh(config: PersistentBashConfig, connection: Arc<HelperConnection>) -> Self {
        Self {
            config,
            terminal: TerminalBackend::Ssh(connection),
            slots: Mutex::new(HashMap::new()),
        }
    }

    pub fn attach(&self, scope: ScopeId) {
        #[cfg(target_os = "linux")]
        if let TerminalBackend::Local(terminal) = &self.terminal {
            terminal.attach(scope);
        }
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(scope)
            .or_default();
    }

    pub async fn close(&self, scope: ScopeId) -> Result<(), PersistentBashError> {
        #[cfg(target_os = "linux")]
        if let TerminalBackend::Local(terminal) = &self.terminal {
            terminal.dispose(scope).await?;
        }
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&scope);
        if matches!(self.terminal, TerminalBackend::Ssh(_))
            && let Some(slot) = slot
        {
            let mut active = slot.lock().await;
            self.reset(scope, &mut active).await?;
        }
        Ok(())
    }

    async fn reset(
        &self,
        scope: ScopeId,
        active: &mut Option<ActiveTerminal>,
    ) -> Result<(), PersistentBashError> {
        if let Some(session) = active.as_ref() {
            match &self.terminal {
                #[cfg(target_os = "linux")]
                TerminalBackend::Local(terminal) => terminal.close(scope, &session.id).await?,
                TerminalBackend::Ssh(connection) => {
                    let _ = scope;
                    connection.close_terminal(&session.id).await?;
                }
            }
            *active = None;
        }
        Ok(())
    }

    async fn check_mode(
        &self,
        scope: ScopeId,
        mode: SandboxMode,
    ) -> Result<(), PersistentBashError> {
        match &self.terminal {
            #[cfg(target_os = "linux")]
            TerminalBackend::Local(terminal) => terminal.check_mode(scope, mode).await?,
            TerminalBackend::Ssh(connection) => {
                let _ = scope;
                if connection.terminal_mode() != Some(mode) {
                    return Err(TerminalError::Invalid(
                        "Bash requires the recorded SSH sandbox mode",
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    async fn open(
        &self,
        scope: ScopeId,
        workspace: &Path,
        mode: SandboxMode,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<ActiveTerminal, PersistentBashError> {
        let session = match &self.terminal {
            #[cfg(target_os = "linux")]
            TerminalBackend::Local(terminal) => {
                terminal
                    .open_at(
                        scope,
                        OpenTerminal {
                            backend: &self.config.backend_type,
                            name: None,
                            workspace,
                            cwd: None,
                            mode,
                        },
                        deadline,
                        cancel,
                    )
                    .await?
            }
            TerminalBackend::Ssh(connection) => {
                let _ = (scope, mode);
                if cancel.is_cancelled() {
                    return Err(TerminalError::Cancelled.into());
                }
                if deadline <= Instant::now() {
                    return Err(TerminalError::Timeout.into());
                }
                // Wait for the ID even if the caller cancels during spawn so the
                // owner can close the PTY before settling the invocation.
                connection
                    .open_terminal(TerminalOpen {
                        cwd: workspace
                            .to_str()
                            .ok_or(TerminalError::Invalid("SSH workspace must be UTF-8"))?
                            .into(),
                        name: None,
                    })
                    .await?
            }
        };
        Ok(ActiveTerminal {
            id: session.session.session_id,
            workspace: workspace.to_owned(),
        })
    }

    async fn send_frame(
        &self,
        scope: ScopeId,
        id: &str,
        frame: TerminalFrame<'_>,
        cancel: &CancelToken,
    ) -> Result<SendResult, PersistentBashError> {
        match &self.terminal {
            #[cfg(target_os = "linux")]
            TerminalBackend::Local(terminal) => {
                Ok(terminal.send_frame(scope, id, frame, cancel).await?)
            }
            TerminalBackend::Ssh(connection) => {
                let _ = scope;
                let remaining = frame
                    .deadline
                    .checked_duration_since(Instant::now())
                    .ok_or(TerminalError::Timeout)?;
                let timeout_ms = remaining.as_millis().max(1) as u32;
                let request = TerminalSendFrame {
                    id: id.into(),
                    text: frame.text.into(),
                    start_line: frame.start_line.into(),
                    status_prefix: frame.status_prefix.into(),
                    timeout_ms,
                };
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(TerminalError::Cancelled.into()),
                    result = connection.send_terminal_frame(request) => Ok(result?),
                }
            }
        }
    }
}

struct Bash {
    backend: Arc<PersistentBash>,
    scope: ScopeId,
    workspace: PathBuf,
    mode: SandboxMode,
    schema: Map<String, Value>,
}

pub(super) fn register(
    backend: Arc<PersistentBash>,
    registry: &ToolRegistry,
    scope: ScopeId,
    workspace: &Path,
    mode: SandboxMode,
) -> Result<Registration, PersistentBashError> {
    let schema = json!({
        "type":"object","additionalProperties":false,"required":["command"],
        "properties":{"command":{"type":"string","description":"The bash command to run. Relative path is preferred in the command."}},
    });
    Ok(registry.register(
        Some(scope),
        Arc::new(Bash {
            backend,
            scope,
            workspace: workspace.to_owned(),
            mode,
            schema: schema.as_object().cloned().unwrap_or_default(),
        }),
    )?)
}

#[async_trait]
impl Tool for Bash {
    fn name(&self) -> &str {
        "bash"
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
                "bash requires an owning agent session",
            ));
        }
        let command = args["command"]
            .as_str()
            .filter(|command| !command.trim().is_empty() && !command.contains('\0'))
            .ok_or_else(|| {
                args_error(vec![
                    "command must be a non-empty string without NUL".into(),
                ])
            })?;
        if args.as_object().is_none_or(|fields| fields.len() != 1) {
            return Err(args_error(vec![
                "persistent bash accepts only command".into(),
            ]));
        }
        let output = self
            .command(command, ctx.cancel_token())
            .await
            .map_err(failure)?;
        Ok(Value::String(output))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: value.as_str().unwrap_or_default().into(),
        }]
    }
}

impl Bash {
    async fn command(
        &self,
        command: &str,
        cancel: &CancelToken,
    ) -> Result<String, PersistentBashError> {
        let backend = &self.backend.inner;
        let frame = Frame::new(command);
        if matches!(backend.terminal, TerminalBackend::Ssh(_))
            && frame.line.len() > MAX_TERMINAL_INPUT
        {
            return Err(
                TerminalError::Invalid("command exceeds the SSH terminal input limit").into(),
            );
        }
        let slot = backend
            .slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&self.scope)
            .cloned()
            .ok_or(TerminalError::OwnerClosed)?;
        let deadline = Instant::now() + Duration::from_millis(u64::from(backend.config.timeout_ms));
        let mut active = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TerminalError::Cancelled.into()),
            result = tokio::time::timeout_at(deadline, slot.lock()) => result.map_err(|_| TerminalError::Timeout)?,
        };
        backend.check_mode(self.scope, self.mode).await?;
        if matches!(backend.terminal, TerminalBackend::Ssh(_))
            && active
                .as_ref()
                .is_some_and(|session| session.workspace != self.workspace)
        {
            backend.reset(self.scope, &mut active).await?;
        }
        if active.is_none() {
            *active = Some(
                backend
                    .open(self.scope, &self.workspace, self.mode, deadline, cancel)
                    .await?,
            );
            let setup = Frame::new("stty -echo && set +H");
            let id = &active.as_ref().ok_or(TerminalError::Exited)?.id;
            let result = backend
                .send_frame(self.scope, id, setup.request(deadline), cancel)
                .await;
            match result {
                Ok(result)
                    if setup.output(&result).exit_code == Some(0)
                        && result.session_status == Status::Running => {}
                other => {
                    backend.reset(self.scope, &mut active).await?;
                    return Err(other.err().unwrap_or_else(|| {
                        TerminalError::Start(
                            "persistent bash shell did not accept initialization".into(),
                        )
                        .into()
                    }));
                }
            }
        }

        let id = &active.as_ref().ok_or(TerminalError::Exited)?.id;
        let result = backend
            .send_frame(self.scope, id, frame.request(deadline), cancel)
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                backend.reset(self.scope, &mut active).await?;
                return Err(error);
            }
        };
        let max_chars = backend.config.max_output_chars;
        let capture = frame.output(&result);
        if result.wait_reason == WaitReason::Timeout {
            backend.reset(self.scope, &mut active).await?;
            let seconds = (u64::from(backend.config.timeout_ms) + 500) / 1000;
            let partial = clip(capture.text, max_chars, capture.incomplete);
            return Ok(format!(
                "Your command timed out after {seconds} seconds. Below is partial output:\n{}\n{RESET}",
                with_line(partial, "[Command timed out]")
            ));
        }
        let mut output = clip(capture.text, max_chars, capture.incomplete);
        if let Some(code) = capture.exit_code {
            return Ok(with_line(
                output,
                &format!("[Command finished with exit code {code}]"),
            ));
        }
        if let Status::Exited { exit_code, signal } = &result.session_status {
            backend.reset(self.scope, &mut active).await?;
            let marker = if let Some(signal) = signal {
                format!("[shell killed by signal: {signal}]")
            } else if let Some(code) = exit_code {
                format!("[shell exited: code {code}]")
            } else {
                "[shell exited]".into()
            };
            output = with_line(with_line(output, &marker), RESET);
        } else if result.wait_reason == WaitReason::StdinRead {
            backend.reset(self.scope, &mut active).await?;
            output = with_line(
                with_line(output, "[Command stopped while waiting for terminal input]"),
                RESET,
            );
        }
        Ok(output)
    }
}

struct Frame {
    start: String,
    end: String,
    line: String,
}

struct Capture<'a> {
    text: &'a str,
    incomplete: bool,
    exit_code: Option<i32>,
}

impl Frame {
    fn new(command: &str) -> Self {
        let id = uuid::Uuid::new_v4().simple();
        let start = format!("__DSH_PERSISTENT_BASH_START_{id}__");
        let end = format!("\n__DSH_PERSISTENT_BASH_END_{id}:");
        let line = format!(
            "printf '%s\\n' {}; eval -- {}; __dsh_status=$?; printf '%s%s\\n' {} \"$__dsh_status\"",
            quote_for_bash(&start),
            quote_for_bash(command),
            quote_for_bash(&end)
        );
        Self { start, end, line }
    }

    fn request(&self, deadline: Instant) -> TerminalFrame<'_> {
        TerminalFrame {
            text: &self.line,
            start_line: &self.start,
            status_prefix: &self.end,
            deadline,
        }
    }

    fn output<'a>(&self, result: &'a SendResult) -> Capture<'a> {
        let viewport = &result.viewport;
        let (body, exit_code) = match viewport.rsplit_once(&self.end) {
            Some((body, tail)) => (
                body,
                tail.split_once('\n')
                    .and_then(|(code, _)| code.parse().ok()),
            ),
            None => (viewport.as_str(), None),
        };
        let (body, incomplete) = match body.rsplit_once(&self.start) {
            Some((_, body)) => (body.strip_prefix('\n').unwrap_or(body), false),
            None => (body, result.truncated),
        };
        Capture {
            text: body.trim_end_matches('\n'),
            incomplete,
            exit_code,
        }
    }
}

fn clip(text: &str, cap: usize, incomplete: bool) -> String {
    let mut remaining = cap;
    let clipped =
        text.char_indices()
            .find_map(|(offset, ch)| match remaining.checked_sub(ch.len_utf16()) {
                Some(next) => {
                    remaining = next;
                    None
                }
                None => Some(offset),
            });
    let prefix = if incomplete && !text.is_empty() {
        LOST_PREFIX
    } else {
        ""
    };
    let suffix = if clipped.is_some() || incomplete {
        CLIPPED
    } else {
        ""
    };
    format!("{prefix}{}{suffix}", &text[..clipped.unwrap_or(text.len())])
}

fn with_line(mut text: String, line: &str) -> String {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
    text
}

fn failure(error: PersistentBashError) -> ToolFailure {
    match error {
        PersistentBashError::Terminal(
            TerminalError::Cancelled | TerminalError::Sandbox(SandboxError::Aborted),
        ) => ToolFailure::aborted(),
        PersistentBashError::Terminal(TerminalError::Sandbox(error)) => error.into(),
        PersistentBashError::Terminal(other) => ToolFailure::with_info(
            other.to_string(),
            ToolError {
                name: "TerminalError".into(),
                code: other.code().into(),
                reason: None,
            },
        ),
        PersistentBashError::Ssh(SshError::Remote(remote))
            if remote.code.as_deref() == Some("ABORTED") =>
        {
            ToolFailure::aborted()
        }
        PersistentBashError::Ssh(SshError::Remote(remote)) => ToolFailure::with_info(
            remote.message,
            ToolError {
                name: remote.name,
                code: remote.code.unwrap_or_else(|| "SSH_TERMINAL".into()),
                reason: None,
            },
        ),
        PersistentBashError::Ssh(error) => ToolFailure::with_info(
            error.to_string(),
            ToolError {
                name: "SshError".into(),
                code: "SSH_TERMINAL_TRANSPORT".into(),
                reason: None,
            },
        ),
        PersistentBashError::Registry(error) => ToolFailure::new(error.to_string()),
    }
}
