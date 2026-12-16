use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use dsh_protocol::events::SandboxMode;
use dsh_sandbox::diagnostics::classify_runner_failure;
use dsh_sandbox::local::LocalSandboxProvider;
use dsh_sandbox::{ConfinedSandboxMode, SandboxEnforcement, SandboxError, SandboxPolicy};
use dsh_tools::CancelToken;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::config::{Limits, Server};
use super::{LspError, lock};

const HEADER_LIMIT: usize = 8192;
const STDERR_TAIL: usize = 4096;
type Input = Arc<tokio::sync::Mutex<ChildStdin>>;

pub(super) struct Transport {
    child: Child,
    input: Input,
    responses: mpsc::Receiver<Result<Value, LspError>>,
    reader_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
    stderr: Arc<Mutex<Vec<u8>>>,
    confinement: Option<dsh_sandbox::ConfinedArgv>,
    max_message: usize,
    next_id: u64,
}

impl Transport {
    pub async fn start(
        server: &Server,
        workspace: &Path,
        mode: SandboxMode,
        sandbox: &LocalSandboxProvider,
        require_full_sandbox: bool,
        limits: &Limits,
        cancel: &CancelToken,
    ) -> Result<Self, LspError> {
        let confinement = if mode == SandboxMode::DangerFullAccess {
            None
        } else {
            let mode = ConfinedSandboxMode::ReadOnly;
            if !cfg!(target_os = "linux") {
                return Err(SandboxError::unavailable(
                    mode,
                    Some("language servers require an isolated workspace runner".into()),
                )
                .into());
            }
            Some(
                sandbox
                    .confine(
                        &server.argv,
                        &SandboxPolicy {
                            mode,
                            workspace_root: workspace.to_owned(),
                            additional_writable_roots: None,
                            session_id: None,
                        },
                        Some(cancel),
                    )
                    .await?,
            )
        };
        if require_full_sandbox
            && confinement
                .as_ref()
                .is_some_and(|run| run.enforcement != SandboxEnforcement::Full)
        {
            return Err(SandboxError::unavailable(
                ConfinedSandboxMode::ReadOnly,
                Some("SSH language servers require full sandbox enforcement".into()),
            )
            .into());
        }
        let uri = url::Url::from_file_path(workspace).map_err(|_| LspError::Workspace)?;
        let argv = confinement
            .as_ref()
            .map_or(server.argv.as_slice(), |run| run.argv.as_slice());
        let [program, args @ ..] = argv else {
            return Err(LspError::Spawn(
                "language server runner returned an empty command".into(),
            ));
        };
        let mut command = Command::new(program);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .args(args)
            .current_dir(workspace)
            .env_clear()
            .envs(std::env::vars_os().filter(|(key, _)| public_env(&key.to_string_lossy())))
            .envs(server.env.iter().filter(|(key, _)| public_env(key)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                if confinement.is_some() {
                    SandboxError::unavailable(
                        ConfinedSandboxMode::ReadOnly,
                        Some(error.to_string()),
                    )
                    .into()
                } else {
                    LspError::Spawn(error.to_string())
                }
            })?;
        let (Some(input), Some(output), Some(mut errors)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(LspError::Spawn(
                "language server did not get piped stdio".into(),
            ));
        };
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let tail = stderr.clone();
        let stderr_task = tokio::spawn(async move {
            let mut chunk = [0; 1024];
            while let Ok(count @ 1..) = errors.read(&mut chunk).await {
                let mut tail = lock(&tail);
                tail.extend_from_slice(&chunk[..count]);
                let drop = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..drop);
            }
        });
        // Drain notifications even while the owner is writing a large source document.
        // Otherwise diagnostics can fill the server's stdout and prevent it reading stdin.
        let input = Arc::new(tokio::sync::Mutex::new(input));
        let (sender, responses) = mpsc::channel(1);
        let writer = input.clone();
        let configuration = server.configuration.clone();
        let folders = json!([{"uri":uri.as_str(),"name":"workspace"}]);
        let max_message = limits.message;
        let reader_task = tokio::spawn(async move {
            if let Err(error) = pump(
                output,
                &writer,
                &sender,
                &configuration,
                &folders,
                max_message,
            )
            .await
            {
                let _ = sender.send(Err(error)).await;
            }
        });
        Ok(Self {
            child,
            input,
            responses,
            reader_task,
            stderr_task,
            stderr,
            confinement,
            max_message: limits.message,
            next_id: 0,
        })
    }

    pub async fn notify(&mut self, method: &str, params: Value) -> Result<(), LspError> {
        write_message(
            &self.input,
            &json!({"jsonrpc":"2.0","method":method,"params":params}),
            self.max_message,
        )
        .await
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, LspError> {
        self.next_id += 1;
        let id = self.next_id;
        write_message(
            &self.input,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            self.max_message,
        )
        .await?;
        let packet = match self.responses.recv().await {
            Some(Ok(packet)) => packet,
            Some(Err(LspError::Exited)) | None => return Err(self.exit_error()),
            Some(Err(error)) => return Err(error),
        };
        if packet["id"] != id {
            return Err(LspError::Protocol(
                "uncorrelated language server response".into(),
            ));
        }
        if let Some(error) = packet.get("error") {
            let message = error["message"].as_str().ok_or(LspError::Malformed)?;
            return Err(LspError::Server(message.chars().take(1024).collect()));
        }
        packet.get("result").cloned().ok_or(LspError::Malformed)
    }

    fn exit_error(&self) -> LspError {
        if let Some(run) = &self.confinement {
            let tail = lock(&self.stderr);
            if let Some(failure) = classify_runner_failure(
                None,
                &String::from_utf8_lossy(&tail),
                &run.runner_failure_rules,
            ) {
                return SandboxError::unavailable(
                    ConfinedSandboxMode::ReadOnly,
                    Some(failure.detail),
                )
                .into();
            }
        }
        LspError::Exited
    }

    pub async fn terminate(&mut self) {
        self.signal_group();
        let _ = self.child.wait().await;
    }

    pub async fn shutdown(&mut self, deadline: std::time::Duration) {
        let graceful = tokio::time::timeout(deadline, async {
            self.request("shutdown", Value::Null).await?;
            self.notify("exit", Value::Null).await?;
            self.child.wait().await?;
            Ok::<_, LspError>(())
        })
        .await;
        if !matches!(graceful, Ok(Ok(()))) {
            self.terminate().await;
        }
    }

    fn signal_group(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self
            .child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .filter(|id| *id > 1)
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.child.start_kill();
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.signal_group();
        self.reader_task.abort();
        self.stderr_task.abort();
    }
}

async fn write_message(input: &Input, value: &Value, cap: usize) -> Result<(), LspError> {
    let raw = serde_json::to_vec(value).map_err(|error| LspError::Protocol(error.to_string()))?;
    if raw.len() > cap {
        return Err(LspError::MessageTooLarge);
    }
    let header = format!("Content-Length: {}\r\n\r\n", raw.len());
    let mut input = input.lock().await;
    input.write_all(header.as_bytes()).await?;
    input.write_all(&raw).await?;
    input.flush().await?;
    Ok(())
}

async fn pump(
    output: ChildStdout,
    input: &Input,
    responses: &mpsc::Sender<Result<Value, LspError>>,
    configuration: &Value,
    folders: &Value,
    cap: usize,
) -> Result<(), LspError> {
    let mut output = BufReader::new(output);
    let configuration_size = serde_json::to_vec(configuration)
        .map_err(|error| LspError::Protocol(error.to_string()))?
        .len();
    loop {
        let packet = read_message(&mut output, cap).await?;
        if packet["jsonrpc"] != "2.0" {
            return Err(LspError::Protocol("invalid JSON-RPC version".into()));
        }
        let Some(method) = packet["method"].as_str() else {
            if responses.send(Ok(packet)).await.is_err() {
                return Ok(());
            }
            continue;
        };
        let Some(id) = packet
            .get("id")
            .filter(|id| id.is_string() || id.is_number())
        else {
            continue;
        };
        let result = match method {
            "workspace/configuration" => {
                let count = packet["params"]["items"].as_array().map_or(0, Vec::len);
                if count.saturating_mul(configuration_size.saturating_add(1)) > cap {
                    return Err(LspError::MessageTooLarge);
                }
                Some(Value::Array(vec![configuration.clone(); count]))
            }
            "workspace/workspaceFolders" => Some(folders.clone()),
            "window/workDoneProgress/create" => Some(Value::Null),
            "workspace/applyEdit" => Some(json!({
                "applied":false,"failureReason":"LSP navigation is read-only"
            })),
            _ => None,
        };
        let reply = if let Some(value) = result {
            json!({"jsonrpc":"2.0","id":id,"result":value})
        } else {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})
        };
        write_message(input, &reply, cap).await?;
    }
}

fn public_env(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    !name.starts_with("DSH_")
        && !["KEY", "PASSWORD", "SECRET", "TOKEN"]
            .iter()
            .any(|fragment| name.contains(fragment))
}

async fn read_message(reader: &mut BufReader<ChildStdout>, cap: usize) -> Result<Value, LspError> {
    let mut remaining = HEADER_LIMIT;
    let mut length = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = (&mut *reader)
            .take((remaining + 1) as u64)
            .read_until(b'\n', &mut line)
            .await?;
        if count == 0 {
            return Err(LspError::Exited);
        }
        if count > remaining {
            return Err(LspError::Protocol(
                "language server frame header is too large".into(),
            ));
        }
        remaining -= count;
        if line == b"\r\n" {
            break;
        }
        let header = std::str::from_utf8(&line)
            .ok()
            .and_then(|line| line.strip_suffix("\r\n"))
            .and_then(|line| line.split_once(':'))
            .ok_or_else(|| LspError::Protocol("invalid language server frame header".into()))?;
        if header.0.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() {
                return Err(LspError::Protocol("duplicate Content-Length header".into()));
            }
            length = Some(
                header
                    .1
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| LspError::Protocol("invalid Content-Length header".into()))?,
            );
        }
    }
    let len = length.ok_or_else(|| LspError::Protocol("missing Content-Length header".into()))?;
    if len > cap {
        return Err(LspError::MessageTooLarge);
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await.map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            LspError::Exited
        } else {
            error.into()
        }
    })?;
    serde_json::from_slice(&body).map_err(|error| LspError::Protocol(error.to_string()))
}
