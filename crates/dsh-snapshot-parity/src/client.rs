//! A stdio JSON-RPC client driving the real `dsh-sdk-server` binary, the
//! same surface the TS snapshot harness exercises (`tests/gate/sdk_gate.py`
//! does the same in Python).

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::error::ParityError;

/// Upper bound for one request or process wait; a replay run answers in
/// milliseconds, the bound only catches a hung server.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

fn lock<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, ParityError>>>>>;

/// A running `dsh-sdk-server` child process with its line transport.
pub struct StdioServer {
    child: Child,
    stdin: tokio::sync::Mutex<ChildStdin>,
    pending: Pending,
    notifications: Arc<Mutex<Vec<Value>>>,
    next_id: AtomicU64,
    read_task: JoinHandle<()>,
    stderr_task: JoinHandle<String>,
}

impl StdioServer {
    /// Spawn the server with the fixture's session store, file policy and replay script.
    pub async fn spawn(
        binary: &Path,
        sessions_dir: &Path,
        sandbox_mode: &str,
        replay_script: &Path,
    ) -> Result<Self, ParityError> {
        let mut command = tokio::process::Command::new(binary);
        command
            .arg("--sessions")
            .arg(sessions_dir)
            .args(["--permission-mode", sandbox_mode])
            .arg("--replay")
            .arg(replay_script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| ParityError::Wire(format!("spawn {}: {error}", binary.display())))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ParityError::Wire("server stdin is not piped".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ParityError::Wire("server stdout is not piped".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ParityError::Wire("server stderr is not piped".to_string()))?;
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let notifications: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let read_task = tokio::spawn({
            let pending = Arc::clone(&pending);
            let notifications = Arc::clone(&notifications);
            let mut lines = BufReader::new(stdout).lines();
            async move {
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => {
                            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            let id = frame.get("id").and_then(Value::as_u64);
                            let is_response =
                                frame.get("result").is_some() || frame.get("error").is_some();
                            match (id, is_response) {
                                (Some(id), true) => {
                                    let sender = lock(&pending).remove(&id);
                                    if let Some(sender) = sender {
                                        let outcome = if let Some(error) = frame.get("error") {
                                            Err(ParityError::Rpc {
                                                code: error
                                                    .get("code")
                                                    .and_then(Value::as_i64)
                                                    .unwrap_or(-32603),
                                                message: error
                                                    .get("message")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or_default()
                                                    .to_string(),
                                            })
                                        } else {
                                            Ok(frame.get("result").cloned().unwrap_or(Value::Null))
                                        };
                                        let _ = sender.send(outcome);
                                    }
                                }
                                _ => lock(&notifications).push(frame),
                            }
                        }
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                // EOF: fail every pending request so callers do not hang.
                for (_, sender) in lock(&pending).drain() {
                    let _ = sender.send(Err(ParityError::Wire(
                        "server stdout closed with requests in flight".to_string(),
                    )));
                }
            }
        });
        let stderr_task = tokio::spawn(async move {
            let mut collected = String::new();
            let mut reader = BufReader::new(stderr);
            let _ = tokio::io::AsyncReadExt::read_to_string(&mut reader, &mut collected).await;
            collected
        });
        Ok(Self {
            child,
            stdin: tokio::sync::Mutex::new(stdin),
            pending,
            notifications,
            next_id: AtomicU64::new(1),
            read_task,
            stderr_task,
        })
    }

    /// One request: the result value or the wire/RPC error.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, ParityError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        lock(&self.pending).insert(id, sender);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&frame)
            .map_err(|error| ParityError::Wire(format!("request frame: {error}")))?;
        line.push('\n');
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            let mut stdin = self.stdin.lock().await;
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        })
        .await
        .map_err(|_| ParityError::Wire(format!("{method}: write timed out")))?
        .map_err(|error| ParityError::Wire(format!("{method}: write failed: {error}")))?;
        match tokio::time::timeout(REQUEST_TIMEOUT, receiver).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => Err(ParityError::Wire(format!(
                "{method}: response channel dropped"
            ))),
            Err(_) => Err(ParityError::Wire(format!("{method}: timed out"))),
        }
    }

    /// The notifications received so far, in arrival order.
    pub fn notifications(&self) -> Vec<Value> {
        lock(&self.notifications).clone()
    }

    /// Wait until the collected notifications satisfy `predicate`.
    pub async fn wait_for_notifications(
        &self,
        what: &str,
        predicate: impl Fn(&[Value]) -> bool,
    ) -> Result<(), ParityError> {
        let deadline = std::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            if predicate(&self.notifications()) {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(ParityError::Wire(format!("timed out waiting for {what}")));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Send `shutdown`, wait for the exit status, and join the transport.
    pub async fn shutdown(mut self) -> Result<String, ParityError> {
        let outcome = self.request("shutdown", json!({})).await;
        let status = match tokio::time::timeout(REQUEST_TIMEOUT, self.child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                return Err(ParityError::Wire(format!("wait failed: {error}")));
            }
            Err(_) => {
                let _ = self.child.kill().await;
                return Err(ParityError::Wire(
                    "server did not exit after shutdown".to_string(),
                ));
            }
        };
        let _ = self.read_task.await;
        let stderr = self.stderr_task.await.unwrap_or_default();
        outcome?;
        if !status.success() {
            return Err(ParityError::Wire(format!(
                "server exited with {status}; stderr: {stderr}"
            )));
        }
        Ok(stderr)
    }
}
