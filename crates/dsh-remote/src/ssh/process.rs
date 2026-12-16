use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use dsh_protocol::events::SandboxMode;
use dsh_protocol::ssh::{
    Failure, MAX_PROCESS_IO, MAX_PROCESSES, ProcessChunk, ProcessId, ProcessOutput, ProcessRead,
    ProcessRequest, ProcessResult, ProcessStarted, ProcessWrite, ProcessWritten,
};
use dsh_sandbox::diagnostics::classify_runner_failure;
use dsh_sandbox::local::LocalSandboxProvider;
use dsh_sandbox::policy::{ConfinedSandboxMode, SandboxEnforcement, SandboxPolicy};
use rustix::process::{self, Pid, PidfdFlags};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, Interest};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::linux_process::{signal_name, stop_session_members};

use super::{ControlSlot, helper::refusal};

mod streams;

use streams::{InputPipe, Pipes, PreparedInput, STREAM_BUDGET, Streams, write_input};

const CLEANUP_LIMIT: Duration = Duration::from_secs(2);
const PROCESS_BUDGET: usize = 64 * 1024 * 1024;
const DIAGNOSTIC_BYTES: usize = 32 * 1024;

type Completion = Arc<Result<ProcessResult, Failure>>;

pub(super) struct Processes {
    mode: SandboxMode,
    root: PathBuf,
    sandbox: LocalSandboxProvider,
    control_slot: Arc<ControlSlot>,
    table: Mutex<Table>,
}

#[derive(Default)]
struct Table {
    entries: VecDeque<(Uuid, Entry)>,
    closing: bool,
}

struct Entry {
    bytes: usize,
    state: State,
}

enum State {
    Prepared(Box<Prepared>),
    Started(Running),
}

struct Prepared {
    request: ProcessRequest,
    cwd: File,
    physical: PathBuf,
    streams: Arc<Streams>,
    pipes: Pipes,
}

#[derive(Clone)]
struct Running {
    stop: CancellationToken,
    streams: Arc<Streams>,
    result: watch::Receiver<Option<Completion>>,
}

impl Running {
    async fn result(mut self) -> Result<Completion, Failure> {
        let value = self.result.wait_for(Option::is_some).await.map_err(|_| {
            refusal(
                "SSH_PROCESS_CLEANUP",
                "process supervisor ended without a result",
            )
        })?;
        Ok(value.as_ref().expect("waited for result").clone())
    }

    async fn stop(self) -> Result<(), Failure> {
        self.stop.cancel();
        if let Err(failure) = self.result().await?.as_ref()
            && failure.code.as_deref() == Some("SSH_PROCESS_CLEANUP")
        {
            return Err(failure.clone());
        }
        Ok(())
    }
}

impl Processes {
    pub(super) fn new(
        mode: SandboxMode,
        root: PathBuf,
        control_slot: ControlSlot,
    ) -> Result<Self, Failure> {
        let sandbox = LocalSandboxProvider::new(Default::default())
            .map_err(|error| refusal("SANDBOX_UNAVAILABLE", &error.to_string()))?;
        Ok(Self {
            mode,
            root,
            sandbox,
            control_slot: Arc::new(control_slot),
            table: Mutex::new(Table::default()),
        })
    }

    pub(super) fn prepare(
        &self,
        mut request: ProcessRequest,
        cwd: File,
        physical: PathBuf,
    ) -> Result<ProcessId, Failure> {
        let argv_bytes = request.argv.iter().try_fold(0usize, |size, arg| {
            (!arg.contains('\0'))
                .then_some(size + arg.len() + 1)
                .filter(|size| *size <= MAX_PROCESS_IO)
        });
        if request.argv.first().is_none_or(String::is_empty)
            || argv_bytes.is_none()
            || !(1..=MAX_PROCESS_IO).contains(&request.stdout_max_bytes)
            || !(1..=MAX_PROCESS_IO).contains(&request.stderr_max_bytes)
            || request
                .timeout_ms
                .is_some_and(|ms| !(1..=i32::MAX as u64).contains(&ms))
        {
            return Err(invalid());
        }
        let stdin = PreparedInput::decode(std::mem::take(&mut request.stdin), MAX_PROCESS_IO)?;
        let bytes = argv_bytes.expect("validated argv")
            + stdin.budget()
            + STREAM_BUDGET
                * (usize::from(request.stdout_stream)
                    + usize::from(request.stderr_stream)
                    + 2 * usize::from(request.control_stream))
            + 3 * (request.stdout_max_bytes + request.stderr_max_bytes)
            + DIAGNOSTIC_BYTES;
        let mut table = self.table.lock().expect("process table");
        if table.closing {
            return Err(refusal("SSH_PROCESS_CLOSED", "process session is closing"));
        }
        while table.entries.len() >= MAX_PROCESSES
            || table
                .entries
                .iter()
                .map(|(_, entry)| entry.bytes)
                .sum::<usize>()
                + bytes
                > PROCESS_BUDGET
        {
            let oldest = table.entries.iter().position(|(_, entry)| {
                matches!(&entry.state, State::Started(running)
                    if (running.stop.is_cancelled() || running.streams.settled())
                        && running.result.borrow().as_ref().is_some_and(|result| !cleanup_failed(result)))
            }).ok_or_else(|| refusal("SSH_PROCESS_BUSY", "process capacity reached"))?;
            table.entries.remove(oldest);
        }
        let (streams, pipes) = Streams::open(
            stdin,
            request.stdout_stream,
            request.stderr_stream,
            request.control_stream,
        );
        let id = Uuid::new_v4();
        table.entries.push_back((
            id,
            Entry {
                bytes,
                state: State::Prepared(Box::new(Prepared {
                    request,
                    cwd,
                    physical,
                    streams: Arc::new(streams),
                    pipes,
                })),
            },
        ));
        Ok(ProcessId { id })
    }

    pub(super) async fn start(self: &Arc<Self>, id: Uuid) -> Result<ProcessStarted, Failure> {
        let (accept, accepted) = oneshot::channel();
        let (completion, result) = watch::channel(None);
        let stop = CancellationToken::new();
        {
            let mut table = self.table.lock().expect("process table");
            if table.closing {
                return Err(refusal("SSH_PROCESS_CLOSED", "process session is closing"));
            }
            let entry = table
                .entries
                .iter_mut()
                .find(|(key, _)| *key == id)
                .map(|(_, entry)| entry)
                .ok_or_else(unknown)?;
            let State::Prepared(reserved) = &entry.state else {
                return Err(refusal(
                    "SSH_PROCESS_ALREADY_STARTED",
                    "process ID has already been used",
                ));
            };
            let streams = Arc::clone(&reserved.streams);
            let State::Prepared(prepared) = std::mem::replace(
                &mut entry.state,
                State::Started(Running {
                    stop: stop.clone(),
                    streams,
                    result,
                }),
            ) else {
                unreachable!("started entries were excluded")
            };
            let processes = Arc::clone(self);
            tokio::spawn(async move {
                let mut accept = Some(accept);
                let result = processes.run(*prepared, &stop, &mut accept).await;
                if let Some(accept) = accept {
                    stop.cancel();
                    let failure = result.as_ref().expect_err("no child was accepted").clone();
                    let _ = accept.send(Err(failure));
                }
                completion.send_replace(Some(Arc::new(result)));
            });
        }
        accepted.await.map_err(|_| {
            refusal(
                "SSH_PROCESS_CLEANUP",
                "process supervisor ended before start",
            )
        })?
    }

    pub(super) async fn result(&self, id: Uuid) -> Result<Completion, Failure> {
        self.running(id)?.result().await
    }

    pub(super) async fn read_output(&self, request: ProcessRead) -> Result<ProcessChunk, Failure> {
        self.running(request.id)?.streams.read(request).await
    }

    pub(super) async fn write_input(
        &self,
        request: ProcessWrite,
    ) -> Result<ProcessWritten, Failure> {
        self.running(request.id)?.streams.write(request).await
    }

    fn running(&self, id: Uuid) -> Result<Running, Failure> {
        let table = self.table.lock().expect("process table");
        match table
            .entries
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, entry)| &entry.state)
        {
            Some(State::Started(running)) => Ok(running.clone()),
            Some(State::Prepared(_)) => Err(refusal(
                "SSH_PROCESS_NOT_STARTED",
                "process is only prepared",
            )),
            None => Err(unknown()),
        }
    }

    pub(super) async fn terminate(&self, id: Uuid) -> Result<(), Failure> {
        let running = {
            let mut table = self.table.lock().expect("process table");
            let index = table
                .entries
                .iter()
                .position(|(key, _)| *key == id)
                .ok_or_else(unknown)?;
            match &table.entries[index].1.state {
                State::Started(running) => running.clone(),
                State::Prepared(_) => {
                    table.entries.remove(index);
                    return Ok(());
                }
            }
        };
        running.stop().await
    }

    pub(super) async fn shutdown(&self) -> Result<(), Failure> {
        let running = {
            let mut table = self.table.lock().expect("process table");
            table.closing = true;
            table
                .entries
                .drain(..)
                .filter_map(|(_, entry)| match entry.state {
                    State::Started(running) => {
                        running.stop.cancel();
                        Some(running)
                    }
                    State::Prepared(_) => None,
                })
                .collect::<Vec<_>>()
        };
        let mut outcome = Ok(());
        for process in running {
            if let Err(error) = process.stop().await {
                outcome = Err(error);
            }
        }
        outcome
    }

    async fn run(
        &self,
        prepared: Prepared,
        stop: &CancellationToken,
        accept: &mut Option<oneshot::Sender<Result<ProcessStarted, Failure>>>,
    ) -> Result<ProcessResult, Failure> {
        let Prepared {
            request,
            cwd,
            physical,
            pipes:
                Pipes {
                    stdin,
                    stdout: stdout_queue,
                    stderr: stderr_queue,
                    control,
                },
            ..
        } = prepared;
        let confined_mode = match self.mode {
            SandboxMode::ReadOnly => Some(ConfinedSandboxMode::ReadOnly),
            SandboxMode::WorkspaceWrite => Some(ConfinedSandboxMode::WorkspaceWrite),
            SandboxMode::DangerFullAccess => None,
        };
        let (argv, failure_rules) = if let Some(mode) = confined_mode {
            // The Linux sandbox backend may set cwd to the workspace root.
            // Fixed shell code sets the verified nested cwd inside confinement.
            let argv = [
                "/bin/sh".into(),
                "-c".into(),
                "cd -P -- \"$1\" && shift && exec \"$@\"".into(),
                "dsh-ssh".into(),
                physical.to_str().ok_or_else(invalid)?.to_owned(),
            ]
            .into_iter()
            .chain(request.argv)
            .collect::<Vec<_>>();
            let policy = SandboxPolicy {
                mode,
                workspace_root: self.root.clone(),
                additional_writable_roots: None,
                session_id: None,
            };
            let wrapped = tokio::select! {
                biased;
                _ = stop.cancelled() => return Err(cancelled()),
                result = self.sandbox.confine(&argv, &policy, None) =>
                    result.map_err(|error| refusal(error.code(), &error.to_string()))?,
            };
            if wrapped.enforcement != SandboxEnforcement::Full {
                return Err(refusal(
                    "SANDBOX_UNAVAILABLE",
                    "remote sandbox cannot fully enforce the selected mode",
                ));
            }
            (wrapped.argv, wrapped.runner_failure_rules)
        } else {
            (request.argv, Vec::new())
        };

        // Refuse to start if the kernel cannot provide stable process identities.
        let parent = process::getpid();
        process::pidfd_open(parent, PidfdFlags::empty())
            .map_err(|e| failure("SSH_PROCESS_START", e))?;
        let (control_io, child_control) = if let Some(pipes) = control {
            let (local, peer) = StdUnixStream::pair().map_err(control_setup)?;
            local.set_nonblocking(true).map_err(control_setup)?;
            let local = UnixStream::from_std(local).map_err(control_setup)?;
            (Some((local, pipes)), Some(peer))
        } else {
            (None, None)
        };
        let control_slot = Arc::clone(&self.control_slot);
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(if matches!(stdin, InputPipe::Null) {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env_clear()
            .envs(std::env::vars_os().filter(|(key, _)| {
                let key = key.to_string_lossy();
                matches!(key.as_ref(), "HOME" | "USER" | "LOGNAME" | "LANG")
                    || key.starts_with("LC_")
            }))
            .env("PATH", "/usr/bin:/bin");
        if child_control.is_some() {
            command.env("DSH_SUBPROCESS_CONTROL", "pipe");
        }
        // SAFETY: The child only performs direct async-signal-safe syscalls
        // before exec. The working directory capability is retained here.
        unsafe {
            command.pre_exec(move || {
                process::setsid()?;
                process::set_parent_process_death_signal(Some(process::Signal::KILL))?;
                if process::getppid() != Some(parent) {
                    return Err(rustix::io::Errno::SRCH.into());
                }
                process::fchdir(cwd.as_fd())?;
                if let Some(peer) = &child_control {
                    control_slot.install_in_child(peer)?;
                }
                Ok(())
            });
        };
        if stop.is_cancelled() {
            return Err(cancelled());
        }
        let mut child = command.spawn().map_err(|e| {
            failure(
                if confined_mode.is_some() {
                    "SANDBOX_UNAVAILABLE"
                } else {
                    "SSH_PROCESS_START"
                },
                e,
            )
        })?;
        // Release the parent's copy of the peer captured by pre_exec.
        drop(command);
        let raw_pid = child.id().expect("new child has an id");
        let leader = Pid::from_raw(raw_pid.try_into().expect("Linux PID is a signed integer"))
            .expect("child PID is positive");
        let descriptor = process::pidfd_open(leader, PidfdFlags::empty())
            .map_err(io::Error::from)
            // SAFETY: AsyncFd owns the pidfd and never swaps its descriptor.
            .and_then(|fd| {
                unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
                    .map_err(io::Error::from)
            });
        let descriptor = match descriptor {
            Ok(descriptor) => descriptor,
            Err(error) => {
                let killed = child.start_kill();
                let cleaned = cleanup(leader).await;
                let reaped = tokio::time::timeout(CLEANUP_LIMIT, child.wait()).await;
                killed.map_err(|error| failure("SSH_PROCESS_CLEANUP", error))?;
                cleaned?;
                reaped
                    .map_err(|error| failure("SSH_PROCESS_CLEANUP", error))?
                    .map_err(|error| failure("SSH_PROCESS_CLEANUP", error))?;
                return Err(failure("SSH_PROCESS_START", error));
            }
        };
        let _ = accept
            .take()
            .expect("start acknowledged once")
            .send(Ok(ProcessStarted { pid: raw_pid }));

        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let input_stop = CancellationToken::new();
        let output_stop = CancellationToken::new();
        let mut pipes = tokio::task::JoinSet::new();
        let stdout_stop = output_stop.clone();
        pipes.spawn(async move {
            collect(
                stdout,
                request.stdout_max_bytes,
                false,
                stdout_queue,
                stdout_stop,
            )
            .await
            .map(Pipe::Stdout)
        });
        let stderr_stop = output_stop.clone();
        let diagnostics = !failure_rules.is_empty();
        pipes.spawn(async move {
            collect(
                stderr,
                request.stderr_max_bytes,
                diagnostics,
                stderr_queue,
                stderr_stop,
            )
            .await
            .map(Pipe::Stderr)
        });
        if let Some(writer) = child.stdin.take() {
            let input_stop = input_stop.clone();
            pipes.spawn(async move {
                write_input(writer, stdin, input_stop)
                    .await
                    .map(|()| Pipe::Auxiliary)
            });
        }
        if let Some((socket, control)) = control_io {
            let (reader, writer) = socket.into_split();
            let input_stop = input_stop.clone();
            let output_stop = output_stop.clone();
            pipes.spawn(async move {
                write_input(writer, control.input, input_stop)
                    .await
                    .map(|()| Pipe::Auxiliary)
            });
            pipes.spawn(async move {
                forward_control(reader, control.output, output_stop)
                    .await
                    .map(|()| Pipe::Auxiliary)
            });
        }
        let deadline = async {
            match request.timeout_ms {
                Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let (timed_out, observed) = tokio::select! {
            result = descriptor.readable() => (false, result.map(drop)),
            _ = stop.cancelled() => {
                output_stop.cancel();
                (false, kill(&descriptor))
            },
            _ = deadline => {
                output_stop.cancel();
                (true, kill(&descriptor))
            },
        };
        input_stop.cancel();
        let exited = tokio::time::timeout(CLEANUP_LIMIT, async {
            descriptor.readable().await.map(drop)
        })
        .await;
        let cleaned = cleanup(leader).await;
        let reaped = tokio::time::timeout(CLEANUP_LIMIT, child.wait()).await;
        observed.map_err(|error| failure("SSH_PROCESS_CLEANUP", error))?;
        exited
            .map_err(|error| failure("SSH_PROCESS_CLEANUP", error))?
            .map_err(|error| failure("SSH_PROCESS_CLEANUP", error))?;
        cleaned?;
        let status = reaped
            .map_err(|error| failure("SSH_PROCESS_CLEANUP", error))?
            .map_err(|error| failure("SSH_PROCESS_CLEANUP", error))?;
        let drain = async {
            let (mut stdout, mut stderr) = (None, None);
            while let Some(pipe) = pipes.join_next().await {
                match pipe
                    .map_err(|error| failure("SSH_PROCESS_IO", error))?
                    .map_err(|error| failure("SSH_PROCESS_IO", error))?
                {
                    Pipe::Stdout(output) => stdout = Some(output),
                    Pipe::Stderr(output) => stderr = Some(output),
                    Pipe::Auxiliary => {}
                }
            }
            Ok::<_, Failure>((
                stdout.expect("stdout collected"),
                stderr.expect("stderr collected"),
            ))
        };
        tokio::pin!(drain);
        let (stdout, stderr) = match tokio::time::timeout(CLEANUP_LIMIT, &mut drain).await {
            Ok(output) => output?,
            Err(_) => {
                // A stopped process releases its owner even if the client stopped
                // reading. Keep collecting the final tails from the closed pipes.
                output_stop.cancel();
                tokio::time::timeout(CLEANUP_LIMIT, drain)
                    .await
                    .map_err(|error| failure("SSH_PROCESS_CLEANUP", error))??
            }
        };
        if let Some(runner) = classify_runner_failure(
            status.code(),
            &String::from_utf8_lossy(&stderr.prefix),
            &failure_rules,
        ) {
            return Err(refusal("SANDBOX_UNAVAILABLE", &runner.detail));
        }
        Ok(ProcessResult {
            exit_code: status.code(),
            signal: status.signal().map(signal_name),
            timed_out,
            stdout: stdout.output,
            stderr: stderr.output,
        })
    }
}

fn cleanup_failed(result: &Completion) -> bool {
    matches!(result.as_ref(), Err(error) if error.code.as_deref() == Some("SSH_PROCESS_CLEANUP"))
}

fn failure(code: &str, error: impl std::fmt::Display) -> Failure {
    refusal(code, &error.to_string())
}

fn control_setup(error: io::Error) -> Failure {
    failure("SSH_PROCESS_CONTROL_SETUP", error)
}

fn invalid() -> Failure {
    refusal(
        "SSH_PROCESS_INVALID",
        "invalid argv, stdin, working directory, output budget or execution timeout",
    )
}

fn unknown() -> Failure {
    refusal(
        "SSH_PROCESS_UNKNOWN",
        "process ID is unknown or its result was evicted",
    )
}

fn cancelled() -> Failure {
    refusal("SSH_PROCESS_CANCELLED", "process cancelled before launch")
}

fn kill(descriptor: &AsyncFd<rustix::fd::OwnedFd>) -> io::Result<()> {
    match process::pidfd_send_signal(descriptor.get_ref(), process::Signal::KILL) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn cleanup(leader: Pid) -> Result<(), Failure> {
    tokio::time::timeout(CLEANUP_LIMIT, async {
        while stop_session_members(leader)? {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<(), io::Error>(())
    })
    .await
    .map_err(|error| failure("SSH_PROCESS_CLEANUP", error))?
    .map_err(|error| failure("SSH_PROCESS_CLEANUP", error))
}

enum Pipe {
    Stdout(Collected),
    Stderr(Collected),
    Auxiliary,
}

struct Collected {
    output: ProcessOutput,
    prefix: Vec<u8>,
}

async fn collect(
    mut pipe: impl AsyncRead + Unpin,
    limit: usize,
    diagnostic: bool,
    mut forward: Option<mpsc::Sender<Vec<u8>>>,
    stop: CancellationToken,
) -> io::Result<Collected> {
    let mut buffer = [0; 8192];
    let mut tail = VecDeque::new();
    let mut prefix = Vec::new();
    let mut total_bytes = 0u64;
    loop {
        let read = pipe.read(&mut buffer).await?;
        let chunk = &buffer[..read];
        if let Some(sender) = &forward
            && !forward_chunk(sender, chunk, &stop).await
        {
            forward = None;
        }
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(read as u64);
        if diagnostic && prefix.len() < DIAGNOSTIC_BYTES {
            let length = read.min(DIAGNOSTIC_BYTES - prefix.len());
            prefix.extend_from_slice(&chunk[..length]);
        }
        if read >= limit {
            tail.clear();
            tail.extend(&chunk[read - limit..]);
        } else {
            let excess = (tail.len() + read).saturating_sub(limit);
            tail.drain(..excess);
            tail.extend(chunk);
        }
    }
    Ok(Collected {
        output: ProcessOutput {
            tail: STANDARD.encode(tail.make_contiguous()),
            total_bytes,
        },
        prefix,
    })
}

async fn forward_control(
    mut socket: impl AsyncRead + Unpin,
    sender: mpsc::Sender<Vec<u8>>,
    stop: CancellationToken,
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let read = tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(()),
            result = socket.read(&mut buffer) => match result {
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return Ok(()),
                result => result?,
            }
        };
        if !forward_chunk(&sender, &buffer[..read], &stop).await || read == 0 {
            return Ok(());
        }
    }
}

async fn forward_chunk(
    sender: &mpsc::Sender<Vec<u8>>,
    data: &[u8],
    stop: &CancellationToken,
) -> bool {
    tokio::select! {
        biased;
        _ = stop.cancelled() => false,
        result = sender.send(data.to_vec()) => result.is_ok(),
    }
}
