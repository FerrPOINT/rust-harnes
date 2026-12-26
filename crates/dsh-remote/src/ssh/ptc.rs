//! Node PTC workers run through a workspace helper's leased process and control stream.
//! The caller supplies the approved bindings for every evaluation.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use dsh_protocol::ptc::{
    JsonWire, JsonWireError, NODE_PROTOCOL_VERSION, Namespace, NodeFrame, Program, ProgramError,
    ProgramErrorKind, ProgramFormat, ProgramResult, RpcError,
};
use dsh_protocol::ssh::{
    PROCESS_CHUNK_BYTES, ProcessInput, ProcessRequest, ProcessStream, ProcessWriteStream,
};
use dsh_tools::CancelToken;
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::{HelperConnection, SshError, absolute};

const DIAGNOSTIC_BYTES: usize = 16 * 1024;

/// Trusted deployment paths in the remote filesystem.
#[derive(Clone, Copy)]
pub struct NodeLaunch<'a> {
    pub executable: &'a str,
    pub bootstrap: &'a str,
}

/// One evaluation and its caller-selected resource limits.
pub struct NodeEvaluation<'a> {
    pub code: &'a str,
    pub cwd: &'a str,
    pub format: ProgramFormat,
    pub namespaces: &'a [Namespace],
    pub timeout_ms: u64,
    pub message_bytes: usize,
    pub output_bytes: usize,
    pub call_budget: usize,
}

/// One admitted invocation of a declared host binding.
#[derive(Debug)]
pub struct BindingCall {
    pub namespace: String,
    pub name: String,
    pub arguments: Value,
    pub cancel: CancelToken,
}

/// A rejection is visible to the program. A host failure ends the evaluation.
#[derive(Debug, thiserror::Error)]
pub enum BindingError {
    #[error("{0}")]
    Rejected(String),
    #[error("{0}")]
    Host(String),
}

#[derive(Debug)]
pub struct NodeOutcome {
    pub logs: Vec<String>,
    pub completion: Result<Option<Value>, ProgramError>,
}

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error("invalid SSH PTC worker configuration")]
    Config,
    #[error("SSH PTC worker transport: {0}")]
    Ssh(#[from] SshError),
    #[error("SSH PTC control channel JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Value(#[from] JsonWireError),
    #[error("unexpected SSH PTC control message: {0}")]
    Protocol(&'static str),
    #[error("SSH PTC worker wire revision {0} is not supported")]
    Version(u64),
    #[error("SSH PTC evaluation was cancelled")]
    Cancelled,
    #[error("SSH PTC evaluation exceeded its deadline")]
    Timeout,
    #[error("SSH PTC evaluation exceeded its output budget")]
    OutputLimit,
    #[error("SSH PTC evaluation exceeded its host call budget")]
    CallLimit,
    #[error("SSH PTC worker RPC failed: {0}")]
    Worker(String),
    #[error("PTC TypeScript could not be prepared: {0}")]
    Compile(String),
    #[error("PTC host failed to settle the binding: {0}")]
    Host(String),
    #[error("could not confirm SSH PTC worker cleanup: {source}")]
    Cleanup {
        #[source]
        source: SshError,
        evaluation: Option<Box<NodeError>>,
    },
}

/// A scope-owned Node runtime, with optional reuse of one verified worker.
///
/// A failed cleanup leaves the worker in the slot for an explicit retry.
/// The runtime never admits another program to that worker.
pub struct NodeRuntime {
    retained: bool,
    worker: Option<Control>,
    closing: bool,
}

impl NodeRuntime {
    pub fn new(retained: bool) -> Self {
        Self {
            retained,
            worker: None,
            closing: false,
        }
    }

    /// The helper applies its policy to both the type erasure and evaluation.
    /// A cancelled binding is signalled and awaited before returning.
    pub async fn evaluate<F, Fut>(
        &mut self,
        helper: Arc<HelperConnection>,
        launch: NodeLaunch<'_>,
        evaluation: NodeEvaluation<'_>,
        cancel: &CancelToken,
        mut invoke: F,
    ) -> Result<NodeOutcome, NodeError>
    where
        F: FnMut(BindingCall) -> Fut,
        Fut: Future<Output = Result<Value, BindingError>>,
    {
        if !absolute(launch.executable)
            || !absolute(launch.bootstrap)
            || !absolute(evaluation.cwd)
            || !(1..=i32::MAX as u64).contains(&evaluation.timeout_ms)
            || evaluation.output_bytes < 4
            || evaluation.message_bytes < evaluation.output_bytes
            || self.retained && evaluation.format == ProgramFormat::FunctionBody
        {
            return Err(NodeError::Config);
        }
        let activity = Activity {
            cancel,
            deadline: Instant::now() + Duration::from_millis(evaluation.timeout_ms),
        };
        if self.closing {
            self.close().await?;
        }
        let result = self
            .run(helper, launch, evaluation, &activity, &mut invoke)
            .await;
        let discard = !self.retained
            || match &result {
                Err(NodeError::Compile(_)) => false,
                Err(_) => true,
                Ok(outcome) => outcome
                    .completion
                    .as_ref()
                    .is_err_and(|error| error.kind == ProgramErrorKind::OutputLimit),
            };
        if discard && let Err(source) = self.stop_worker().await {
            return Err(NodeError::Cleanup {
                source,
                evaluation: result.err().map(Box::new),
            });
        }
        result
    }

    /// Stop the worker and confirm cleanup before releasing its helper.
    pub async fn close(&mut self) -> Result<(), NodeError> {
        self.stop_worker()
            .await
            .map_err(|source| NodeError::Cleanup {
                source,
                evaluation: None,
            })
    }

    async fn stop_worker(&mut self) -> Result<(), SshError> {
        if let Some(worker) = &mut self.worker {
            self.closing = true;
            worker.process.stop().await?;
            self.worker = None;
        }
        self.closing = false;
        Ok(())
    }

    async fn run<F, Fut>(
        &mut self,
        helper: Arc<HelperConnection>,
        launch: NodeLaunch<'_>,
        evaluation: NodeEvaluation<'_>,
        activity: &Activity<'_>,
        invoke: &mut F,
    ) -> Result<NodeOutcome, NodeError>
    where
        F: FnMut(BindingCall) -> Fut,
        Fut: Future<Output = Result<Value, BindingError>>,
    {
        if let Some(worker) = &self.worker
            && (!Arc::ptr_eq(&worker.process.ssh, &helper)
                || worker.format != evaluation.format
                || worker.limit != evaluation.message_bytes)
        {
            return Err(NodeError::Config);
        }
        // A retained process can change its own cwd. Resolve the admitted
        // directory again for every evaluation and reset the worker to it.
        let cwd = if self.retained {
            activity
                .wait(helper.resolve_directory(evaluation.cwd, None))
                .await??
                .target_key
        } else {
            ".".into()
        };
        let code = erase_types(helper.clone(), launch, &evaluation, activity).await?;
        if self.worker.is_none() {
            let request = ProcessRequest {
                argv: vec![
                    launch.executable.into(),
                    "--experimental-vm-modules".into(),
                    launch.bootstrap.into(),
                    evaluation.message_bytes.to_string(),
                ],
                cwd: evaluation.cwd.into(),
                stdin: ProcessInput::Null,
                stdout_max_bytes: DIAGNOSTIC_BYTES,
                stderr_max_bytes: DIAGNOSTIC_BYTES,
                stdout_stream: false,
                stderr_stream: false,
                control_stream: true,
                timeout_ms: if self.retained {
                    None
                } else {
                    Some(activity.remaining_ms()?)
                },
            };
            let process = Process::reserve(helper, request).await?;
            self.worker = Some(Control {
                process,
                format: evaluation.format,
                limit: evaluation.message_bytes,
                read_offset: 0,
                write_offset: 0,
                input: Vec::new(),
            });
            let worker = self
                .worker
                .as_mut()
                .ok_or(NodeError::Protocol("missing reserved worker"))?;
            activity
                .wait(worker.process.ssh.start_process(worker.process.id))
                .await??;
            worker.ready(activity).await?;
        }
        let worker = self
            .worker
            .as_mut()
            .ok_or(NodeError::Protocol("missing worker"))?;
        let program = Program {
            code: &code,
            program_format: evaluation.format,
            retains_state: self.retained,
            namespaces: evaluation.namespaces,
            max_output_bytes: evaluation.output_bytes,
        };
        worker
            .evaluate(program, cwd, evaluation.call_budget, activity, invoke)
            .await
    }
}

struct Activity<'a> {
    cancel: &'a CancelToken,
    deadline: Instant,
}

impl Activity<'_> {
    async fn stopped(&self) -> NodeError {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => NodeError::Cancelled,
            () = tokio::time::sleep_until(self.deadline) => NodeError::Timeout,
        }
    }

    async fn wait<T>(&self, future: impl Future<Output = T>) -> Result<T, NodeError> {
        tokio::select! {
            biased;
            error = self.stopped() => Err(error),
            result = future => Ok(result),
        }
    }

    fn remaining_ms(&self) -> Result<u64, NodeError> {
        if self.cancel.is_cancelled() {
            return Err(NodeError::Cancelled);
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(NodeError::Timeout);
        }
        Ok((remaining.as_millis() as u64).max(1))
    }

    async fn binding<T>(
        &self,
        future: impl Future<Output = T>,
        token: CancelToken,
    ) -> Result<T, NodeError> {
        tokio::pin!(future);
        tokio::select! {
            biased;
            error = self.stopped() => {
                token.cancel();
                future.await;
                Err(error)
            }
            result = &mut future => Ok(result),
        }
    }
}

// Fixed deployment code. The program reaches Node's parser as stdin data.
// Function-body mode follows DSH's wrapper so that await and return parse.
const ERASE_TYPES: &str = r#"
import { readFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
const program = readFileSync(0, 'utf8');
if (process.argv[1] === 'body') {
    const prefix = 'async function __dsh_program__() {\n';
    const suffix = '\n}';
    const code = stripTypeScriptTypes(prefix + program + suffix);
    process.stdout.write(code.slice(prefix.length, code.length - suffix.length));
} else {
    process.stdout.write(stripTypeScriptTypes(program));
}
"#;

async fn erase_types(
    ssh: Arc<HelperConnection>,
    launch: NodeLaunch<'_>,
    evaluation: &NodeEvaluation<'_>,
    activity: &Activity<'_>,
) -> Result<String, NodeError> {
    if evaluation.code.len() >= evaluation.message_bytes {
        return Err(NodeError::Protocol(
            "program exceeds its control byte limit",
        ));
    }
    let request = ProcessRequest {
        argv: vec![
            launch.executable.into(),
            "--disable-warning=ExperimentalWarning".into(),
            "--input-type=module".into(),
            "--eval".into(),
            ERASE_TYPES.into(),
            if evaluation.format == ProgramFormat::FunctionBody {
                "body"
            } else {
                "script"
            }
            .into(),
        ],
        cwd: evaluation.cwd.into(),
        stdin: ProcessInput::Stream,
        stdout_max_bytes: 1,
        stderr_max_bytes: DIAGNOSTIC_BYTES,
        stdout_stream: true,
        stderr_stream: false,
        control_stream: false,
        timeout_ms: Some(activity.remaining_ms()?),
    };
    let mut process = Process::reserve(ssh, request).await?;
    let result = activity
        .wait(async {
            process.ssh.start_process(process.id).await?;
            let mut offset = 0;
            for chunk in evaluation.code.as_bytes().chunks(PROCESS_CHUNK_BYTES) {
                offset = process
                    .ssh
                    .write_process_input(
                        process.id,
                        ProcessWriteStream::Stdin,
                        offset,
                        chunk,
                        false,
                    )
                    .await?;
            }
            process
                .ssh
                .write_process_input(process.id, ProcessWriteStream::Stdin, offset, &[], true)
                .await?;
            let mut output = Vec::new();
            let mut offset = 0;
            loop {
                let chunk = process
                    .ssh
                    .read_process_output(process.id, ProcessStream::Stdout, offset)
                    .await?;
                if chunk.eof {
                    break;
                }
                offset = chunk.next_offset;
                if offset >= evaluation.message_bytes as u64 {
                    return Err(NodeError::Protocol(
                        "compiled program exceeds its control byte limit",
                    ));
                }
                output.extend(chunk.data);
            }
            let result = process.ssh.process_result(process.id).await?;
            if result.timed_out {
                return Err(NodeError::Timeout);
            }
            if result.exit_code != Some(0) {
                let stderr = STANDARD
                    .decode(result.stderr.tail)
                    .map_err(|_| NodeError::Protocol("invalid compiler diagnostic"))?;
                return Err(NodeError::Compile(
                    String::from_utf8_lossy(&stderr).trim().to_owned(),
                ));
            }
            String::from_utf8(output)
                .map_err(|_| NodeError::Protocol("compiler output must be UTF-8"))
        })
        .await;
    process.settle(result.and_then(|outcome| outcome)).await
}

struct Process {
    ssh: Arc<HelperConnection>,
    id: Uuid,
    terminated: bool,
}

impl Process {
    async fn reserve(
        ssh: Arc<HelperConnection>,
        request: ProcessRequest,
    ) -> Result<Self, SshError> {
        let id = ssh.prepare_process(request).await?;
        Ok(Self {
            ssh,
            id,
            terminated: false,
        })
    }

    async fn stop(&mut self) -> Result<(), SshError> {
        if !self.terminated {
            self.ssh.terminate_process(self.id).await?;
            self.terminated = true;
        }
        Ok(())
    }

    async fn settle<T>(&mut self, result: Result<T, NodeError>) -> Result<T, NodeError> {
        match self.stop().await {
            Ok(()) => result,
            Err(source) => Err(NodeError::Cleanup {
                source,
                evaluation: result.err().map(Box::new),
            }),
        }
    }
}

struct Control {
    process: Process,
    format: ProgramFormat,
    limit: usize,
    read_offset: u64,
    write_offset: u64,
    input: Vec<u8>,
}

impl Control {
    async fn read(&mut self) -> Result<NodeFrame, NodeError> {
        let mut scanned = 0;
        loop {
            if let Some(newline) = self.input[scanned..].iter().position(|byte| *byte == b'\n') {
                let end = scanned + newline;
                if end > self.limit || self.input.first() != Some(&b'{') {
                    return Err(NodeError::Protocol("invalid control line"));
                }
                let message = serde_json::from_slice(&self.input[..end])?;
                self.input.drain(..=end);
                return Ok(message);
            }
            scanned = self.input.len();
            if scanned > self.limit {
                return Err(NodeError::Protocol("control line exceeds its byte limit"));
            }
            let chunk = self
                .process
                .ssh
                .read_process_output(self.process.id, ProcessStream::Control, self.read_offset)
                .await?;
            if chunk.eof {
                return Err(NodeError::Protocol(
                    "worker closed control before completion",
                ));
            }
            self.read_offset = chunk.next_offset;
            self.input.extend(chunk.data);
        }
    }

    async fn write(&mut self, message: NodeFrame) -> Result<(), NodeError> {
        let mut line = serde_json::to_vec(&message)?;
        if line.len() >= self.limit {
            return Err(NodeError::Protocol("control line exceeds its byte limit"));
        }
        line.push(b'\n');
        for chunk in line.chunks(PROCESS_CHUNK_BYTES) {
            self.write_offset = self
                .process
                .ssh
                .write_process_input(
                    self.process.id,
                    ProcessWriteStream::Control,
                    self.write_offset,
                    chunk,
                    false,
                )
                .await?;
        }
        Ok(())
    }

    async fn ready(&mut self, activity: &Activity<'_>) -> Result<(), NodeError> {
        let NodeFrame::Request {
            method,
            args,
            id: None,
        } = activity.wait(self.read()).await??
        else {
            return Err(NodeError::Protocol("expected the worker ready event"));
        };
        let version = match args.as_slice() {
            [version] if method == "ready" => version.as_u64(),
            _ => None,
        }
        .ok_or(NodeError::Protocol("expected the worker wire revision"))?;
        if version != u64::from(NODE_PROTOCOL_VERSION) {
            return Err(NodeError::Version(version));
        }
        Ok(())
    }

    async fn evaluate<F, Fut>(
        &mut self,
        program: Program<'_>,
        cwd: String,
        call_budget: usize,
        activity: &Activity<'_>,
        invoke: &mut F,
    ) -> Result<NodeOutcome, NodeError>
    where
        F: FnMut(BindingCall) -> Fut,
        Fut: Future<Output = Result<Value, BindingError>>,
    {
        let run_id = Uuid::new_v4().to_string();
        activity
            .wait(self.write(NodeFrame::Request {
                method: "run".into(),
                args: vec![json!(cwd), serde_json::to_value(&program)?],
                id: Some(run_id.clone()),
            }))
            .await??;

        let mut logs = Vec::new();
        let mut remaining = program.max_output_bytes - 2;
        let mut calls = HashSet::new();
        loop {
            match activity.wait(self.read()).await?? {
                NodeFrame::Request {
                    method,
                    args,
                    id: None,
                } if method == "log" => {
                    let args: [Value; 1] = args
                        .try_into()
                        .map_err(|_| NodeError::Protocol("invalid log event"))?;
                    let [Value::String(text)] = args else {
                        return Err(NodeError::Protocol("invalid log event"));
                    };
                    let bytes = serde_json::to_vec(&text)?.len() + usize::from(!logs.is_empty());
                    remaining = remaining.checked_sub(bytes).ok_or(NodeError::OutputLimit)?;
                    logs.push(text);
                }
                NodeFrame::Request {
                    method,
                    args,
                    id: None,
                } if method == "outputLimit" && args.is_empty() => {
                    return Err(NodeError::OutputLimit);
                }
                NodeFrame::Request {
                    method,
                    args,
                    id: Some(id),
                } if method == "invoke" => {
                    if id.is_empty() || calls.contains(&id) {
                        return Err(NodeError::Protocol(
                            "invalid or duplicate host call identity",
                        ));
                    }
                    if calls.len() == call_budget {
                        return Err(NodeError::CallLimit);
                    }
                    calls.insert(id.clone());
                    let call = binding(args, program.namespaces)?;
                    let token = call.cancel.clone();
                    let (result, error) = match activity.binding(invoke(call), token).await? {
                        Ok(value) => (
                            Some(serde_json::to_value(JsonWire::from_value(&value)?)?),
                            None,
                        ),
                        Err(BindingError::Rejected(message)) => (None, Some(RpcError { message })),
                        Err(BindingError::Host(message)) => return Err(NodeError::Host(message)),
                    };
                    activity
                        .wait(self.write(NodeFrame::Response { id, result, error }))
                        .await??;
                }
                NodeFrame::Response {
                    id,
                    result: Some(result),
                    error: None,
                } if id == run_id => {
                    let output: ProgramResult = serde_json::from_value(result)?;
                    let completion = match (output.value, output.error) {
                        (None, None) => Ok(None),
                        (Some(value), None) => {
                            let value = value.into_value()?;
                            if serde_json::to_vec(&value)?.len() > remaining {
                                return Err(NodeError::OutputLimit);
                            }
                            Ok(Some(value))
                        }
                        (None, Some(error)) => {
                            if error.kind != ProgramErrorKind::OutputLimit
                                && serde_json::to_vec(&error.message)?.len() > remaining
                            {
                                return Err(NodeError::OutputLimit);
                            }
                            Err(error)
                        }
                        (Some(_), Some(_)) => {
                            return Err(NodeError::Protocol("ambiguous program completion"));
                        }
                    };
                    return Ok(NodeOutcome { logs, completion });
                }
                NodeFrame::Response {
                    id,
                    result: None,
                    error: Some(error),
                } if id == run_id => {
                    return Err(NodeError::Worker(error.message));
                }
                _ => {
                    return Err(NodeError::Protocol(
                        "operation is not admitted for this evaluation",
                    ));
                }
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.terminated
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let ssh = Arc::clone(&self.ssh);
            let id = self.id;
            runtime.spawn(async move {
                let _ = ssh.terminate_process(id).await;
            });
        }
    }
}

fn binding(args: Vec<Value>, namespaces: &[Namespace]) -> Result<BindingCall, NodeError> {
    let args: [Value; 3] = args
        .try_into()
        .map_err(|_| NodeError::Protocol("invalid host call"))?;
    let [Value::String(namespace), Value::String(name), arguments] = args else {
        return Err(NodeError::Protocol("invalid host call"));
    };
    if !namespaces
        .iter()
        .any(|entry| entry.global == namespace && entry.names.contains(&name))
    {
        return Err(NodeError::Protocol("worker invoked an undeclared binding"));
    }
    Ok(BindingCall {
        namespace,
        name,
        arguments: serde_json::from_value::<JsonWire>(arguments)?.into_value()?,
        cancel: CancelToken::new(),
    })
}
