use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::os::fd::AsFd;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use dsh_protocol::ssh::{
    Empty, FileToolCall, Frame, Hello, HelloRequest, MAX_FRAME_BYTES, MAX_LEASE_MS, MAX_PENDING,
    MIN_LEASE_MS, PROCESS_CHUNK_BYTES, ProcessChunk, ProcessId, ProcessRead, ProcessRequest,
    ProcessResult, ProcessStarted, ProcessStream, ProcessWrite, ProcessWriteStream, ProcessWritten,
    ReadImageRequest, ReadImageResult, ReadTextRequest, Request, ResolveRequest, SkillGet,
    SkillList, Target, TerminalId, TerminalOpen, TerminalRead, TerminalResize, TerminalSend,
    TerminalSendFrame, TerminalSignal, ToolResult, VERSION,
};
use dsh_protocol::terminal::{Page, SendResult, SignalResult, Snapshot, SpawnResult};
use dsh_protocol::{
    events::SandboxMode,
    llm::ToolSchema,
    lsp::LspConfig,
    message::{ImageAttachmentRef, ImageMediaType},
};
use dsh_skill::{SkillCatalogSnapshot, SkillDefinition};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{SshError, absolute, frame, is_digest};

/// A deployment-owned connection. Host aliases and the pinned helper remain
/// outside the model-facing tool arguments.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SshConfig {
    pub host: String,
    /// Optional deployment-owned OpenSSH config. Otherwise OpenSSH uses its
    /// configured user and system files.
    pub open_ssh_config: Option<PathBuf>,
    pub helper: String,
    pub helper_hash: String,
    pub workspace: String,
    pub process_mode: Option<SandboxMode>,
    #[serde(default = "default_timeout")]
    pub request_timeout_ms: u64,
    #[serde(default = "default_lease")]
    pub lease_ms: u64,
    #[serde(default = "default_frame_limit")]
    pub max_frame_bytes: usize,
    #[serde(default = "default_pending")]
    pub max_pending: usize,
}

fn default_timeout() -> u64 {
    30_000
}
fn default_lease() -> u64 {
    30_000
}
fn default_frame_limit() -> usize {
    MAX_FRAME_BYTES
}
fn default_pending() -> usize {
    MAX_PENDING
}

impl SshConfig {
    pub fn validate(&self) -> Result<(), SshError> {
        let mut alias = self.host.bytes();
        if !alias
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
            || !alias.all(|byte| byte.is_ascii_alphanumeric() || b"_.@-".contains(&byte))
        {
            return Err(SshError::Config("expected an OpenSSH host alias"));
        }
        if self
            .open_ssh_config
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err(SshError::Config("OpenSSH config path must be absolute"));
        }
        if !absolute(&self.helper) || !absolute(&self.workspace) || !is_digest(&self.helper_hash) {
            return Err(SshError::Config(
                "expected absolute remote paths and a lowercase SHA-256 pin",
            ));
        }
        if !(1..=i32::MAX as u64).contains(&self.request_timeout_ms)
            || !(MIN_LEASE_MS..=MAX_LEASE_MS).contains(&self.lease_ms)
            || !(1..=MAX_PENDING).contains(&self.max_pending)
            || !(1..=MAX_FRAME_BYTES).contains(&self.max_frame_bytes)
        {
            return Err(SshError::Config(
                "timeout, lease, or protocol capacity is out of range",
            ));
        }
        Ok(())
    }
}

/// A binary slice of one process output stream.
#[derive(Debug, PartialEq, Eq)]
pub struct ReadProcessChunk {
    pub data: Vec<u8>,
    pub next_offset: u64,
    pub eof: bool,
}

/// The native workspace helper on a dedicated local pipe or authenticated SSH
/// transport. The connection never replays possibly executed operations.
pub struct HelperConnection {
    peer: Peer,
    hello: Hello,
    frame_bytes: usize,
    _socket_dir: Option<tempfile::TempDir>,
}

impl HelperConnection {
    /// Start OpenSSH and verify the helper and workspace before exposing them.
    pub async fn connect(config: &SshConfig) -> Result<Self, SshError> {
        config.validate()?;
        let socket_dir = tempfile::Builder::new()
            .prefix("dsh-ssh-")
            .tempdir_in("/tmp")?;
        let mut command = Command::new("ssh");
        if let Some(path) = &config.open_ssh_config {
            command.arg("-F").arg(path);
        }
        let remote = format!("exec '{}'", config.helper.replace('\'', "'\\''"));
        let child = command
            .args(["-T", "-M", "-S"])
            .arg(socket_dir.path().join("control"))
            .args([
                "-o",
                "ControlPersist=no",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "CheckHostIP=no",
                "-o",
                "VerifyHostKeyDNS=no",
                "-o",
                "UpdateHostKeys=no",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "PermitLocalCommand=no",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "--",
            ])
            .arg(&config.host)
            .arg(remote)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(SshError::Spawn)?;
        Self::open(
            child,
            Limits {
                frame_bytes: config.max_frame_bytes,
                pending: config.max_pending,
                lease: Duration::from_millis(config.lease_ms),
                timeout: Duration::from_millis(config.request_timeout_ms),
                exit_grace: None,
            },
            &config.workspace,
            config.process_mode,
            Some((&config.helper_hash, socket_dir)),
        )
        .await
    }

    /// Launch this executable as a dedicated helper. The directory capability
    /// is inherited as cwd, so the child does not reopen a workspace path.
    #[cfg(target_os = "linux")]
    pub async fn connect_local(
        directory: File,
        workspace: &str,
        process_mode: SandboxMode,
    ) -> Result<Self, SshError> {
        if !absolute(workspace) {
            return Err(SshError::Config("expected an absolute local workspace"));
        }
        let mut command = Command::new("/proc/self/exe");
        command
            .arg(super::helper::LOCAL_HELPER_ARG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| {
                let name = name.to_string_lossy();
                matches!(name.as_ref(), "HOME" | "USER" | "LOGNAME" | "LANG" | "PATH")
                    || name.starts_with("LC_")
            }))
            .kill_on_drop(true);
        // SAFETY: the child performs one async-signal-safe syscall before exec.
        unsafe {
            command.pre_exec(move || {
                rustix::process::fchdir(directory.as_fd()).map_err(std::io::Error::from)
            });
        }
        let child = command.spawn().map_err(SshError::Spawn)?;
        Self::open(
            child,
            Limits {
                frame_bytes: default_frame_limit(),
                pending: default_pending(),
                lease: Duration::from_millis(default_lease()),
                timeout: Duration::from_millis(default_timeout()),
                exit_grace: Some(Duration::from_secs(10)),
            },
            workspace,
            Some(process_mode),
            None,
        )
        .await
    }

    async fn open(
        child: Child,
        limits: Limits,
        workspace: &str,
        process_mode: Option<SandboxMode>,
        remote: Option<(&str, tempfile::TempDir)>,
    ) -> Result<Self, SshError> {
        let lease_ms = limits.lease.as_millis() as u64;
        let frame_bytes = limits.frame_bytes;
        let peer = Peer::start(child, limits)?;
        let handshake = peer
            .call::<Hello>(Request::Hello(HelloRequest {
                protocol: VERSION,
                workspace: workspace.to_owned(),
                lease_ms,
                process_mode,
            }))
            .await
            .and_then(|hello| {
                if hello.protocol != VERSION
                    || !absolute(&hello.workspace)
                    || hello.process_mode != process_mode
                    || remote.is_none() && hello.workspace != workspace
                {
                    return Err(SshError::Protocol);
                }
                if remote.as_ref().is_some_and(|(hash, _)| hello.hash != *hash) {
                    return Err(SshError::Digest);
                }
                Ok(hello)
            });
        match handshake {
            Ok(hello) => Ok(Self {
                peer,
                hello,
                frame_bytes,
                _socket_dir: remote.map(|(_, socket)| socket),
            }),
            Err(error) => {
                peer.stop().await;
                Err(error)
            }
        }
    }

    /// The physical working directory was resolved by the remote helper.
    pub fn workspace(&self) -> &str {
        &self.hello.workspace
    }

    /// Process policy granted by the verified Linux helper.
    pub fn terminal_mode(&self) -> Option<SandboxMode> {
        match self.hello.platform {
            dsh_protocol::ssh::Platform::Linux => self.hello.process_mode,
            dsh_protocol::ssh::Platform::Darwin => None,
        }
    }

    /// Resolve a checked path in the remote filesystem.
    pub async fn resolve(&self, path: &str, cwd: Option<&str>) -> Result<Target, SshError> {
        let target: Target = self
            .peer
            .call(Request::Resolve(ResolveRequest {
                path: path.into(),
                cwd: cwd.map(str::to_owned),
            }))
            .await?;
        if !absolute(&target.target_key) {
            self.peer.shutdown.cancel();
            return Err(SshError::Protocol);
        }
        Ok(target)
    }

    pub async fn resolve_directory(
        &self,
        path: &str,
        cwd: Option<&str>,
    ) -> Result<Target, SshError> {
        let target: Target = self
            .peer
            .call(Request::ResolveDirectory(ResolveRequest {
                path: path.into(),
                cwd: cwd.map(str::to_owned),
            }))
            .await?;
        if !absolute(&target.target_key) {
            self.peer.shutdown.cancel();
            return Err(SshError::Protocol);
        }
        Ok(target)
    }

    pub async fn list_skills(&self, cwd: String) -> Result<SkillCatalogSnapshot, SshError> {
        self.peer.call(Request::ListSkills(SkillList { cwd })).await
    }

    pub async fn get_skill(
        &self,
        cwd: String,
        name: String,
    ) -> Result<Option<SkillDefinition>, SshError> {
        self.peer
            .call(Request::GetSkill(SkillGet { cwd, name }))
            .await
    }

    pub async fn configure_lsp(&self, config: LspConfig) -> Result<ToolSchema, SshError> {
        self.peer.call(Request::ConfigureLsp(config)).await
    }

    pub async fn invoke_lsp(
        &self,
        request: dsh_protocol::ssh::LspCall,
    ) -> Result<ToolResult, SshError> {
        self.peer
            .call_inner(Request::InvokeLsp(request), None)
            .await
    }

    pub async fn file_tools(&self) -> Result<Vec<ToolSchema>, SshError> {
        self.peer.call(Request::FileTools(Empty {})).await
    }

    pub async fn invoke_file_tool(&self, request: FileToolCall) -> Result<ToolResult, SshError> {
        self.peer.call(Request::InvokeFileTool(request)).await
    }

    /// Read bounded UTF-8 text through the helper's workspace capability.
    pub async fn read_text(&self, target: Target) -> Result<String, SshError> {
        self.peer
            .call(Request::ReadText(ReadTextRequest { target }))
            .await
    }

    /// Fetch one normalized image within the connection's JSON frame limit.
    pub async fn read_image(
        &self,
        path: &str,
        cwd: &str,
        declared: Option<ImageMediaType>,
    ) -> Result<(String, ImageAttachmentRef, Vec<u8>), SshError> {
        let reply: ReadImageResult = self
            .peer
            .call(Request::ReadImage(ReadImageRequest {
                path: path.into(),
                cwd: cwd.into(),
                declared,
                max_frame_bytes: self.frame_bytes,
            }))
            .await?;
        let path = Path::new(&reply.path);
        if !absolute(&reply.path)
            || !path.starts_with(self.workspace())
            || path.components().any(|part| part == Component::ParentDir)
        {
            self.peer.shutdown.cancel();
            return Err(SshError::Protocol);
        }
        let bytes = STANDARD.decode(reply.data).map_err(|_| {
            self.peer.shutdown.cancel();
            SshError::Protocol
        })?;
        Ok((reply.path, reply.reference, bytes))
    }

    /// Reserve a single-use process ID without launching the command.
    pub async fn prepare_process(&self, request: ProcessRequest) -> Result<Uuid, SshError> {
        let reply: ProcessId = self.peer.call(Request::PrepareProcess(request)).await?;
        Ok(reply.id)
    }

    /// Launch the reserved command once within this connection.
    pub async fn start_process(&self, id: Uuid) -> Result<ProcessStarted, SshError> {
        self.peer
            .call(Request::StartProcess(ProcessId { id }))
            .await
    }

    /// Queue the next input chunk at the acknowledged offset. EOF closes the
    /// selected write direction after all earlier bytes have been written.
    pub async fn write_process_input(
        &self,
        id: Uuid,
        stream: ProcessWriteStream,
        offset: u64,
        data: &[u8],
        eof: bool,
    ) -> Result<u64, SshError> {
        let next_offset = offset
            .checked_add(data.len() as u64)
            .filter(|_| data.len() <= PROCESS_CHUNK_BYTES && (!data.is_empty() || eof))
            .ok_or(SshError::Config("invalid process input chunk or offset"))?;
        let response: ProcessWritten = self
            .peer
            .call_inner(
                Request::WriteProcessInput(ProcessWrite {
                    id,
                    stream,
                    offset,
                    data: STANDARD.encode(data),
                    eof,
                }),
                None,
            )
            .await?;
        if response.next_offset != next_offset {
            self.peer.shutdown.cancel();
            return Err(SshError::Protocol);
        }
        Ok(response.next_offset)
    }

    /// Read the next chunk or repeat the current offset to recover the same
    /// response. Supply the returned offset to advance this output stream.
    pub async fn read_process_output(
        &self,
        id: Uuid,
        stream: ProcessStream,
        offset: u64,
    ) -> Result<ReadProcessChunk, SshError> {
        let chunk: ProcessChunk = self
            .peer
            .call_inner(
                Request::ReadProcessOutput(ProcessRead { id, stream, offset }),
                None,
            )
            .await?;
        let data = STANDARD.decode(&chunk.data).ok().filter(|data| {
            data.len() <= PROCESS_CHUNK_BYTES
                && chunk.eof == data.is_empty()
                && offset.checked_add(data.len() as u64) == Some(chunk.next_offset)
        });
        let Some(data) = data else {
            self.peer.shutdown.cancel();
            return Err(SshError::Protocol);
        };
        Ok(ReadProcessChunk {
            data,
            next_offset: chunk.next_offset,
            eof: chunk.eof,
        })
    }

    /// Observe completion while the authenticated connection and process lease remain live.
    pub async fn process_result(&self, id: Uuid) -> Result<ProcessResult, SshError> {
        self.peer
            .call_inner(Request::ProcessDone(ProcessId { id }), None)
            .await
    }

    /// Cancel a reservation or wait for the owned process session to stop.
    pub async fn terminate_process(&self, id: Uuid) -> Result<(), SshError> {
        self.peer
            .call(Request::TerminateProcess(ProcessId { id }))
            .await
    }

    /// Open a leased persistent Bash PTY in the verified workspace.
    pub async fn open_terminal(&self, request: TerminalOpen) -> Result<SpawnResult, SshError> {
        self.peer.call(Request::OpenTerminal(request)).await
    }

    pub async fn send_terminal(&self, request: TerminalSend) -> Result<SendResult, SshError> {
        self.peer
            .call_inner(Request::SendTerminal(request), None)
            .await
    }

    /// A completed frame has a status marker and a fresh shell prompt.
    pub async fn send_terminal_frame(
        &self,
        request: TerminalSendFrame,
    ) -> Result<SendResult, SshError> {
        self.peer
            .call_inner(Request::SendTerminalFrame(request), None)
            .await
    }

    pub async fn read_terminal(&self, request: TerminalRead) -> Result<Page, SshError> {
        self.peer.call(Request::ReadTerminal(request)).await
    }

    pub async fn resize_terminal(&self, request: TerminalResize) -> Result<(), SshError> {
        self.peer.call(Request::ResizeTerminal(request)).await
    }

    pub async fn signal_terminal(&self, request: TerminalSignal) -> Result<SignalResult, SshError> {
        self.peer.call(Request::SignalTerminal(request)).await
    }

    pub async fn list_terminals(&self) -> Result<Vec<Snapshot>, SshError> {
        self.peer.call(Request::ListTerminals(Empty {})).await
    }

    pub async fn close_terminal(&self, id: &str) -> Result<(), SshError> {
        self.peer
            .call(Request::CloseTerminal(TerminalId { id: id.into() }))
            .await
    }

    /// Confirm remote cleanup when the transport permits it, and always wait
    /// for the locally owned OpenSSH child to stop.
    pub async fn close(&self) -> Result<(), SshError> {
        let result = self.peer.call(Request::Close(Empty {})).await;
        self.peer.stop().await;
        result
    }
}

type Reply = oneshot::Sender<Result<Value, SshError>>;

enum CommandMessage {
    Call {
        id: Uuid,
        request: Request,
        reply: Reply,
    },
    Cancel(Uuid),
}

struct CancelCall<'a> {
    commands: &'a mpsc::Sender<CommandMessage>,
    id: Option<Uuid>,
}

impl Drop for CancelCall<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let _ = self.commands.try_send(CommandMessage::Cancel(id));
        }
    }
}

struct Peer {
    commands: mpsc::Sender<CommandMessage>,
    shutdown: CancellationToken,
    worker: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    timeout: Duration,
}

impl Peer {
    fn start(mut child: Child, limits: Limits) -> Result<Self, SshError> {
        let input = child.stdout.take().ok_or(SshError::Protocol)?;
        let output = child.stdin.take().ok_or(SshError::Protocol)?;
        let (commands, receive_commands) = mpsc::channel(limits.pending + 2);
        let shutdown = CancellationToken::new();
        let timeout = limits.timeout;
        let worker = tokio::spawn(run_peer(
            child,
            input,
            output,
            receive_commands,
            shutdown.clone(),
            limits,
        ));
        Ok(Self {
            commands,
            shutdown,
            worker: tokio::sync::Mutex::new(Some(worker)),
            timeout,
        })
    }

    async fn call<T: DeserializeOwned>(&self, request: Request) -> Result<T, SshError> {
        self.call_inner(request, Some(self.timeout)).await
    }

    async fn call_inner<T: DeserializeOwned>(
        &self,
        request: Request,
        timeout: Option<Duration>,
    ) -> Result<T, SshError> {
        if self.shutdown.is_cancelled() {
            return Err(SshError::Disconnected);
        }
        let (reply, result) = oneshot::channel();
        let id = Uuid::new_v4();
        self.commands
            .try_send(CommandMessage::Call { id, request, reply })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => SshError::Busy,
                mpsc::error::TrySendError::Closed(_) => SshError::Disconnected,
            })?;
        let mut cancel = CancelCall {
            commands: &self.commands,
            id: Some(id),
        };
        let reply = if let Some(duration) = timeout {
            match tokio::time::timeout(duration, result).await {
                Ok(reply) => reply,
                Err(_) => {
                    self.shutdown.cancel();
                    return Err(SshError::Deadline);
                }
            }
        } else {
            result.await
        };
        cancel.id = None;
        let value = reply.map_err(|_| SshError::Disconnected)??;
        match serde_json::from_value(value) {
            Ok(result) => Ok(result),
            Err(error) => {
                self.shutdown.cancel();
                Err(error.into())
            }
        }
    }

    async fn stop(&self) {
        self.shutdown.cancel();
        if let Some(worker) = self.worker.lock().await.take() {
            let _ = worker.await;
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

struct Limits {
    frame_bytes: usize,
    pending: usize,
    lease: Duration,
    timeout: Duration,
    exit_grace: Option<Duration>,
}

async fn run_peer(
    mut child: Child,
    mut input: ChildStdout,
    mut output: ChildStdin,
    mut commands: mpsc::Receiver<CommandMessage>,
    shutdown: CancellationToken,
    limits: Limits,
) {
    let (incoming, mut frames) = mpsc::channel(2);
    let read = tokio::spawn(async move {
        while let Ok(Some(message)) = frame::receive(&mut input, limits.frame_bytes).await {
            if incoming.send(message).await.is_err() {
                break;
            }
        }
    });
    let (outgoing, mut writes) = mpsc::channel(limits.pending + 2);
    let write = tokio::spawn(async move {
        while let Some(message) = writes.recv().await {
            frame::send(&mut output, &message, limits.frame_bytes).await?;
        }
        Ok::<(), SshError>(())
    });
    exchange(&mut commands, &mut frames, &outgoing, &shutdown, &limits).await;
    shutdown.cancel();
    read.abort();
    write.abort();
    let _ = read.await;
    let _ = write.await;
    // A local helper receives EOF after its input pipe closes. Let it settle
    // owned process sessions before resorting to killing the helper itself.
    if let Some(grace) = limits.exit_grace
        && matches!(tokio::time::timeout(grace, child.wait()).await, Ok(Ok(_)))
    {
        return;
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

async fn exchange(
    commands: &mut mpsc::Receiver<CommandMessage>,
    frames: &mut mpsc::Receiver<Frame>,
    outgoing: &mpsc::Sender<Frame>,
    shutdown: &CancellationToken,
    limits: &Limits,
) {
    let mut pending = HashMap::<Uuid, Reply>::new();
    let mut hello = None;
    let mut ready = false;
    let mut heartbeat = None;
    let mut tick = tokio::time::interval(limits.lease / 3);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tick.tick(), if ready => {
                if heartbeat.is_some() { break; }
                let id = Uuid::new_v4();
                heartbeat = Some(id);
                if outgoing.try_send(Frame::Request { id, request: Request::Heartbeat(Empty {}) }).is_err() {
                    break;
                }
            }
            next = commands.recv() => match next {
                Some(CommandMessage::Call { id, request, reply }) => {
                    let capacity = limits.pending + match request {
                        Request::Hello(_) | Request::TerminateProcess(_)
                        | Request::SignalTerminal(_) | Request::CloseTerminal(_) => 1,
                        Request::Close(_) => 2,
                        _ => 0,
                    };
                    if pending.len() >= capacity {
                        let _ = reply.send(Err(SshError::Busy));
                        continue;
                    }
                    if reply.is_closed() { continue; }
                    if matches!(request, Request::Hello(_)) { hello = Some(id); }
                    if outgoing.try_send(Frame::Request { id, request }).is_err() {
                        let _ = reply.send(Err(SshError::Disconnected));
                        break;
                    }
                    pending.insert(id, reply);
                }
                Some(CommandMessage::Cancel(id)) => {
                    if pending.remove(&id).is_some() && outgoing.try_send(Frame::Cancel { id }).is_err() {
                        break;
                    }
                }
                None => break,
            },
            next = frames.recv() => {
                let (id, result) = match next {
                    Some(Frame::Result { id, value }) => (id, Ok(value)),
                    Some(Frame::Error { id, error }) => (id, Err(SshError::Remote(error))),
                    _ => break,
                };
                if heartbeat == Some(id) {
                    if !matches!(result, Ok(Value::Null)) { break; }
                    heartbeat = None;
                    continue;
                }
                if hello == Some(id) && result.is_ok() {
                    ready = true;
                    tick.reset();
                }
                if let Some(reply) = pending.remove(&id) { let _ = reply.send(result); }
            }
        }
    }
    for reply in pending.into_values() {
        let _ = reply.send(Err(SshError::Disconnected));
    }
}
