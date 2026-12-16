//! The persistent bash shell process: one long-lived `bash` per calling
//! agent, driven through a completion-marker protocol over pipes.
//!
//! Port of the execution mechanics of
//! `packages/shell/tool-bash-persistent/src/index.ts` (persistent state,
//! marker protocol, per-command serialization, shell reset on timeout)
//! without its PTY backend: this port pipes stdin/stdout/stderr instead of a
//! terminal. Both streams carry a completion frame with the exit status and
//! resulting `$PWD`. The per-stream bounded tails and spill files port
//! `packages/subprocess/subprocess-local/src/output.ts`.
//!
//! Simplifications against the TS stack (see the crate README): no PTY
//! scrollback, no `stdin_read` partial-return path (a command reading stdin
//! gets `/dev/null`), no SIGTERM→SIGKILL grace during cancellation, and no
//! signal classification of the command (the marker reports its exit
//! status).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use dsh_protocol::events::SandboxMode;
#[cfg(not(windows))]
use dsh_sandbox::diagnostics::{classify_runner_failure, matches_signature};
use dsh_sandbox::local::LocalSandboxProvider;
#[cfg(not(windows))]
use dsh_sandbox::{ConfinedArgv, ConfinedSandboxMode, SandboxError, SandboxPolicy};
use dsh_tools::{CancelToken, ScopeId};
#[cfg(not(windows))]
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
#[cfg(not(windows))]
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};

use crate::error::ShellError;
use crate::render::CollectedOutput;
use crate::request::ShellExecSpec;
use crate::spill;

#[cfg(windows)]
pub(crate) mod powershell;

/// Model-friendly environment overrides: disable colors, pagers, and
/// interactive terminal features that would garble tool output (the TS
/// `ENV_OVERRIDES` of `bash-local`).
#[cfg(not(windows))]
const ENV_OVERRIDES: &[(&str, &str)] = &[
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
];

/// Keep the operator's ordinary command environment while isolating the
/// harness's credentials and identity. Bash startup controls belong to the
/// launcher so ambient settings cannot run code before the command protocol.
fn inherit_environment(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_uppercase();
    !name.starts_with("DSH_")
        && !name.starts_with("BASH_FUNC_")
        && !matches!(
            name.as_str(),
            "BASH_ENV" | "ENV" | "SHELLOPTS" | "BASHOPTS" | "CDPATH" | "GLOBIGNORE"
        )
        && !["KEY", "PASSWORD", "SECRET", "TOKEN"]
            .iter()
            .any(|part| name.contains(part))
}

/// Read chunk size of the marker scan loop.
const READ_CHUNK: usize = 8192;
#[cfg(not(windows))]
const MAX_COMPLETION_BYTES: usize = 8192;

pub(crate) type OutputObserver = Arc<dyn Fn(&[u8]) + Send + Sync>;

pub(crate) struct LiveCapture<'a> {
    pub streams: [OutputObserver; 2],
    pub started_in: &'a OnceLock<String>,
    #[cfg(not(windows))]
    pub isolated: bool,
}

/// The outcome of one command (the foreground arm of the TS
/// `ShellRunResult` plus the working directory it ran in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRunResult {
    /// Runner-confirmed file denial, when observed on a failed command.
    pub sandbox_denial: Option<SandboxMode>,
    /// The shell's current directory after the command (reported by the
    /// completion marker, so `cd` persistence is reflected exactly).
    pub cwd: String,
    /// Exit code; `None` when the run was cut short before completion.
    pub exit_code: Option<i32>,
    /// Terminating signal name; always `None` in this port (see module
    /// docs).
    pub signal: Option<String>,
    /// True when the timeout was the first cause to cut the command short.
    pub timed_out: bool,
    /// True when the caller's cancellation cut the command short. Mutually
    /// exclusive with `timed_out` (the TS first-cause classification).
    pub aborted: bool,
    /// The effective timeout applied to this run (after defaulting/capping).
    pub timeout_ms: u64,
    /// Collected stdout.
    pub stdout: CollectedOutput,
    /// Collected stderr.
    pub stderr: CollectedOutput,
}

/// Per-agent shell processes. Shells spawn lazily and serialize their
/// commands through one lock per agent (the TS `serialized` queue).
pub(crate) struct ShellRegistry {
    shells: Mutex<HashMap<Option<ScopeId>, Arc<tokio::sync::Mutex<ShellExecutor>>>>,
}

impl ShellRegistry {
    pub fn new() -> Self {
        Self {
            shells: Mutex::new(HashMap::new()),
        }
    }

    /// The persistent shell of one agent scope, created on first use.
    pub fn get(&self, agent: Option<ScopeId>) -> Arc<tokio::sync::Mutex<ShellExecutor>> {
        let mut shells = self
            .shells
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        shells.entry(agent).or_default().clone()
    }

    /// A promoted command keeps its process. The next call gets a fresh shell.
    pub fn detach(&self, agent: Option<ScopeId>, shell: &Arc<tokio::sync::Mutex<ShellExecutor>>) {
        let mut shells = self
            .shells
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if shells
            .get(&agent)
            .is_some_and(|entry| Arc::ptr_eq(entry, shell))
        {
            shells.remove(&agent);
        }
    }

    pub async fn close(&self, scope: ScopeId) {
        let shell = self
            .shells
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&Some(scope));
        if let Some(shell) = shell {
            shell.lock().await.kill().await;
        }
    }
}

/// The committed working directory and mode that own a shell process.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ShellBinding {
    pub cwd: PathBuf,
    pub mode: SandboxMode,
}

#[derive(Default)]
pub(crate) struct ShellExecutor {
    #[cfg(not(windows))]
    process: Option<ShellProcess>,
}

#[cfg(not(windows))]
struct ShellProcess {
    binding: ShellBinding,
    cwd: String,
    confinement: Option<(ConfinedSandboxMode, ConfinedArgv)>,
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: ChildStderr,
}

#[cfg(not(windows))]
impl ShellProcess {
    async fn spawn(
        binding: &ShellBinding,
        runner: &LocalSandboxProvider,
        cancel: &CancelToken,
    ) -> Result<Self, ShellError> {
        let argv = ["bash", "--noprofile", "--norc"].map(str::to_owned);
        let mode = match binding.mode {
            SandboxMode::DangerFullAccess => None,
            SandboxMode::ReadOnly => Some(ConfinedSandboxMode::ReadOnly),
            SandboxMode::WorkspaceWrite => Some(ConfinedSandboxMode::WorkspaceWrite),
        };
        let confinement = if let Some(mode) = mode {
            if !cfg!(target_os = "linux") {
                return Err(SandboxError::unavailable(
                    mode,
                    Some("the shell requires a workspace-isolating process runner".to_string()),
                )
                .into());
            }
            let sandbox = runner
                .confine(
                    &argv,
                    &SandboxPolicy {
                        mode,
                        workspace_root: binding.cwd.clone(),
                        additional_writable_roots: None,
                        session_id: None,
                    },
                    Some(cancel),
                )
                .await?;
            Some((mode, sandbox))
        } else {
            None
        };
        if cancel.is_cancelled() {
            return Err(SandboxError::Aborted.into());
        }
        let argv = confinement
            .as_ref()
            .map_or(argv.as_slice(), |(_, sandbox)| &sandbox.argv);
        let [program, args @ ..] = argv else {
            return Err(ShellError::SpawnFailed {
                detail: "the process runner returned no program".to_string(),
            });
        };
        let mut command = tokio::process::Command::new(program);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .args(args)
            .current_dir(&binding.cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| inherit_environment(name)))
            .envs(ENV_OVERRIDES.iter().copied())
            .spawn()
            .map_err(|error| {
                if let Some((mode, _)) = &confinement {
                    SandboxError::unavailable(*mode, Some(error.to_string())).into()
                } else if error.kind() == std::io::ErrorKind::NotFound {
                    ShellError::SpawnNotFound {
                        detail: error.to_string(),
                    }
                } else {
                    ShellError::SpawnFailed {
                        detail: error.to_string(),
                    }
                }
            })?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(ShellError::SpawnFailed {
                detail: "piped stdio was not created".to_string(),
            });
        };
        Ok(Self {
            binding: binding.clone(),
            cwd: binding.cwd.display().to_string(),
            confinement,
            child,
            stdin,
            stdout,
            stderr,
        })
    }

    async fn exchange(
        &mut self,
        line: &str,
        marker: &str,
        stdout: &mut FramedOutput,
        stderr: &mut FramedOutput,
    ) -> Result<(i32, String), ShellError> {
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(pipe_error)?;
        self.stdin.flush().await.map_err(pipe_error)?;
        let (out, err) = tokio::join!(
            stdout.read(&mut self.stdout, marker),
            stderr.read(&mut self.stderr, marker)
        );
        let stdout_completion = match (out, err) {
            (Ok(out), Ok(err)) if out == err => out,
            (Ok(_), Ok(_)) => {
                return Err(ShellError::Desync {
                    detail: "the output streams reported different command completions".to_string(),
                });
            }
            (Err(ShellError::ShellDied), Err(ShellError::ShellDied)) => {
                if let Some((mode, sandbox)) = &self.confinement {
                    let exit = self.child.wait().await.map_err(pipe_error)?;
                    if let Some(failure) = classify_runner_failure(
                        exit.code(),
                        &stderr.diagnostic(),
                        &sandbox.runner_failure_rules,
                    ) {
                        return Err(SandboxError::unavailable(*mode, Some(failure.detail)).into());
                    }
                }
                return Err(ShellError::ShellDied);
            }
            (Err(error), _) | (_, Err(error)) => return Err(error),
        };
        Ok(stdout_completion)
    }

    fn terminate(&mut self) {
        #[cfg(unix)]
        {
            use rustix::process::{Pid, Signal, kill_process_group};

            // process_group(0) made this exact child its group's leader.
            // A reaped child has no id, and group 1 is never a target.
            let group = self
                .child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .filter(|id| *id > 1)
                .and_then(Pid::from_raw);
            if let Some(group) = group
                && let Err(error) = kill_process_group(group, Signal::KILL)
                && error != rustix::io::Errno::SRCH
            {
                tracing::warn!(%error, "could not terminate the shell process group");
            }
        }
        let _ = self.child.start_kill();
    }
}

#[cfg(not(windows))]
impl Drop for ShellProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(windows)]
impl ShellExecutor {
    pub(crate) async fn kill(&mut self) {}

    pub(crate) async fn run(
        &mut self,
        spec: &ShellExecSpec,
        binding: &ShellBinding,
        _runner: &LocalSandboxProvider,
        cancel: &CancelToken,
        spill_dir: &Path,
        live_output: Option<LiveCapture<'_>>,
    ) -> Result<ShellRunResult, ShellError> {
        powershell::run(spec, binding, cancel, spill_dir, live_output).await
    }
}

#[cfg(not(windows))]
impl ShellExecutor {
    pub(crate) async fn kill(&mut self) {
        if let Some(mut process) = self.process.take() {
            process.terminate();
            let _ = process.child.wait().await;
        }
    }

    pub(crate) async fn run(
        &mut self,
        spec: &ShellExecSpec,
        binding: &ShellBinding,
        runner: &LocalSandboxProvider,
        cancel: &CancelToken,
        spill_dir: &Path,
        live_output: Option<LiveCapture<'_>>,
    ) -> Result<ShellRunResult, ShellError> {
        if self
            .process
            .as_ref()
            .is_some_and(|process| process.binding != *binding)
        {
            self.kill().await;
        }
        if self.process.is_none() {
            self.process = Some(ShellProcess::spawn(binding, runner, cancel).await?);
        }
        let process = self.process.as_mut().ok_or(ShellError::ShellDied)?;
        let marker = format!("__DSH_SHELL_END_{}", uuid::Uuid::new_v4().simple());
        let managed = live_output.is_some();
        let isolated = live_output.as_ref().is_some_and(|capture| capture.isolated);
        let line = command_line(spec, &marker, isolated);
        let frame_marker = format!("\u{1e}{marker}");
        let mut stdout = FramedOutput::new(spec, spill_dir, "bash-stdout.txt");
        let mut stderr = FramedOutput::new(spec, spill_dir, "bash-stderr.txt");
        if let Some(LiveCapture {
            streams: [out, err],
            started_in,
            ..
        }) = live_output
        {
            stdout.capture.observer = Some(out);
            stderr.capture.observer = Some(err);
            let cwd = spec.requested_workdir.as_ref().map_or_else(
                || process.cwd.clone(),
                |directory| directory.display().to_string(),
            );
            let _ = started_in.set(cwd);
        }

        let completion = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            result = async {
                let exchange = process.exchange(&line, &frame_marker, &mut stdout, &mut stderr);
                if managed {
                    Ok(exchange.await)
                } else {
                    tokio::time::timeout(std::time::Duration::from_millis(spec.timeout_ms), exchange).await
                }
            } => Some(result),
        };
        let (cwd, exit_code, timed_out, aborted, sandbox_denial) = match completion {
            Some(Ok(Ok((code, cwd)))) => {
                process.cwd.clone_from(&cwd);
                let denied = process.confinement.as_ref().and_then(|(mode, sandbox)| {
                    if code != 0
                        && matches_signature(
                            Some(code),
                            &stderr.diagnostic(),
                            &sandbox.denial_signatures,
                        )
                    {
                        Some((*mode).into())
                    } else {
                        None
                    }
                });
                (cwd, Some(code), false, false, denied)
            }
            Some(Ok(Err(error))) => {
                self.kill().await;
                return Err(error);
            }
            interrupted => {
                self.kill().await;
                (
                    binding.cwd.display().to_string(),
                    None,
                    interrupted.is_some(),
                    interrupted.is_none(),
                    None,
                )
            }
        };
        Ok(ShellRunResult {
            sandbox_denial,
            cwd,
            exit_code,
            signal: None,
            timed_out,
            aborted,
            timeout_ms: spec.timeout_ms,
            stdout: stdout.finish(),
            stderr: stderr.finish(),
        })
    }
}

/// The command runs with stdin detached. Both output pipes receive a
/// completion record with the status and directory after the command.
#[cfg(not(windows))]
fn command_line(spec: &ShellExecSpec, end_marker: &str, detached: bool) -> String {
    let mut line = String::from("{ ");
    if let Some(workdir) = &spec.requested_workdir {
        line.push_str("cd -- ");
        line.push_str(&quote_for_bash(&workdir.display().to_string()));
        line.push_str(" && ");
    }
    line.push_str(if detached { "(eval -- " } else { "eval -- " });
    line.push_str(&quote_for_bash(&spec.command));
    if detached {
        line.push(')');
    }
    line.push_str("; } < /dev/null; __dsh_shell_status=$?; ");
    let args = format!(
        "builtin printf '\\036%s:%s:%s\\0' {} \"$__dsh_shell_status\" \"$PWD\"",
        quote_for_bash(end_marker)
    );
    line.push_str(&args);
    line.push_str(" >&2; ");
    line.push_str(&args);
    line.push('\n');
    line
}

fn pipe_error(error: std::io::Error) -> ShellError {
    ShellError::Io {
        detail: error.to_string(),
    }
}

#[cfg(not(windows))]
struct FramedOutput {
    pending: Vec<u8>,
    capture: StreamCapture,
}

#[cfg(not(windows))]
impl FramedOutput {
    fn new(spec: &ShellExecSpec, spill_dir: &Path, name: &'static str) -> Self {
        Self {
            pending: Vec::new(),
            capture: StreamCapture::new(
                spec.max_output_bytes,
                spec.max_spill_bytes,
                spill_dir.to_path_buf(),
                name,
            ),
        }
    }

    async fn read(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        marker: &str,
    ) -> Result<(i32, String), ShellError> {
        let mut chunk = [0_u8; READ_CHUNK];
        loop {
            let count = reader.read(&mut chunk).await.map_err(pipe_error)?;
            if count == 0 {
                return Err(ShellError::ShellDied);
            }
            self.pending.extend_from_slice(&chunk[..count]);
            if let Some(completion) = scan_frame(&mut self.pending, marker, &mut self.capture)? {
                self.pending.clear();
                return Ok(completion);
            }
        }
    }

    fn diagnostic(&self) -> String {
        let mut bytes = self.capture.tail.clone();
        bytes.extend_from_slice(&self.pending);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn finish(mut self) -> CollectedOutput {
        self.capture.feed(&self.pending);
        self.capture.finish()
    }
}

/// ANSI-C `$'...'` quoting (the TS `quoteForBash`).
#[cfg(not(windows))]
pub(crate) fn quote_for_bash(value: &str) -> String {
    let mut quoted = String::from("$'");
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '\'' => quoted.push_str("\\'"),
            '\r' => quoted.push_str("\\r"),
            '\n' => quoted.push_str("\\n"),
            other if other.is_ascii_control() => {
                quoted.push_str(&format!("\\x{:02x}", u32::from(other)));
            }
            other => quoted.push(other),
        }
    }
    quoted.push('\'');
    quoted
}

/// Drain the pending buffer into the capture. A NUL-terminated frame ends
/// the command with its exit status and `$PWD`.
///
/// The marker is a substring, not a line anchor (the TS `lastIndexOf`
/// semantics): a command whose output does not end with a newline gets the
/// marker appended to its last line, and the bytes before the marker are
/// the command's output.
#[cfg(not(windows))]
fn scan_frame(
    pending: &mut Vec<u8>,
    end_marker: &str,
    capture: &mut StreamCapture,
) -> Result<Option<(i32, String)>, ShellError> {
    if let Some(marker_at) = find_subsequence(pending, end_marker.as_bytes()) {
        if marker_at > 0 {
            let head: Vec<u8> = pending.drain(..marker_at).collect();
            capture.feed(&head);
        }
        let Some(end) = pending.iter().position(|byte| *byte == 0) else {
            if pending.len() > MAX_COMPLETION_BYTES {
                return Err(ShellError::Desync {
                    detail: "completion frame exceeds the maximum length".to_string(),
                });
            }
            return Ok(None);
        };
        let line: Vec<u8> = pending.drain(..=end).collect();
        let text = String::from_utf8_lossy(&line[..end]);
        let rest = text
            .strip_prefix(end_marker)
            .and_then(|rest| rest.strip_prefix(':'))
            .ok_or_else(|| ShellError::Desync {
                detail: format!("unexpected marker line: {text:?}"),
            })?;
        let mut parts = rest.splitn(2, ':');
        let status = parts.next().unwrap_or_default();
        let cwd = parts.next().unwrap_or_default();
        let exit_code = status.parse::<i32>().map_err(|_| ShellError::Desync {
            detail: format!("unexpected marker line: {text:?}"),
        })?;
        if cwd.is_empty() {
            return Err(ShellError::Desync {
                detail: format!("marker line without a working directory: {text:?}"),
            });
        }
        return Ok(Some((exit_code, cwd.to_string())));
    }
    // Hold only a possible partial marker so live readers can see short output.
    let marker = end_marker.as_bytes();
    let max_overlap = pending.len().min(marker.len().saturating_sub(1));
    let keep = (1..=max_overlap)
        .rev()
        .find(|&len| pending.ends_with(&marker[..len]))
        .unwrap_or_default();
    if pending.len() > keep {
        let flush = pending.len() - keep;
        let bytes: Vec<u8> = pending.drain(..flush).collect();
        capture.feed(&bytes);
    }
    Ok(None)
}

/// Find the first occurrence of `needle` in `haystack`.
#[cfg(not(windows))]
fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// One collected stream: a bounded in-memory tail, plus a full-stream spill
/// file written eagerly and kept only when truncation occurred (the TS
/// `SubprocessCollect` with `spill`).
struct StreamCapture {
    cap: usize,
    tail: Vec<u8>,
    truncated: bool,
    spill_cap: usize,
    spill_dir: PathBuf,
    suggested_name: &'static str,
    spill: Option<std::fs::File>,
    spill_path: Option<PathBuf>,
    spill_written: usize,
    spill_discarded: bool,
    observer: Option<OutputObserver>,
}

impl StreamCapture {
    fn new(cap: usize, spill_cap: usize, spill_dir: PathBuf, suggested_name: &'static str) -> Self {
        Self {
            cap,
            tail: Vec::new(),
            truncated: false,
            spill_cap,
            spill_dir,
            suggested_name,
            spill: None,
            spill_path: None,
            spill_written: 0,
            spill_discarded: false,
            observer: None,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        if let Some(observer) = &self.observer {
            observer(bytes);
        }
        if self.tail.len() + bytes.len() > self.cap {
            self.truncated = true;
        }
        if self.truncated && !self.spill_discarded {
            self.spill_feed(bytes);
        }
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > self.cap {
            let cut = self.tail.len() - self.cap;
            self.tail.drain(..cut);
        }
    }

    /// Append to the full-stream spill file, opened lazily at the first
    /// over-cap feed (at that point the tail still holds the complete
    /// prefix, so the file receives the whole stream from byte zero); past
    /// the spill cap the incomplete file is discarded (the TS spill
    /// `maxBytes`).
    fn spill_feed(&mut self, bytes: &[u8]) {
        if self.spill.is_none() {
            if let Err(error) = std::fs::create_dir_all(&self.spill_dir) {
                tracing::warn!(
                    "dsh-shell: could not create spill dir {}: {error}",
                    self.spill_dir.display()
                );
                self.spill_discarded = true;
                return;
            }
            let path = self
                .spill_dir
                .join(spill::spill_file_name(self.suggested_name));
            match std::fs::File::create(&path) {
                Ok(file) => {
                    self.spill = Some(file);
                    self.spill_path = Some(path);
                }
                Err(error) => {
                    tracing::warn!(
                        "dsh-shell: could not open spill {}: {error}",
                        path.display()
                    );
                    self.spill_discarded = true;
                    return;
                }
            }
        }
        // Flush the complete retained prefix once, before the new bytes.
        if self.spill_written == 0 && !self.tail.is_empty() {
            let prefix = std::mem::take(&mut self.tail);
            if let Some(file) = self.spill.as_mut() {
                match file.write_all(&prefix) {
                    Ok(()) => self.spill_written += prefix.len(),
                    Err(error) => {
                        tracing::warn!("dsh-shell: spill write failed: {error}");
                        self.tail = prefix;
                        self.discard_spill();
                        return;
                    }
                }
            }
            self.tail = prefix;
        }
        if self.spill_written + bytes.len() > self.spill_cap {
            self.discard_spill();
            return;
        }
        if let Some(file) = self.spill.as_mut() {
            match file.write_all(bytes) {
                Ok(()) => self.spill_written += bytes.len(),
                Err(error) => {
                    tracing::warn!("dsh-shell: spill write failed: {error}");
                    self.discard_spill();
                }
            }
        }
    }

    fn discard_spill(&mut self) {
        self.spill = None;
        if let Some(path) = self.spill_path.take() {
            let _ = std::fs::remove_file(path);
        }
        self.spill_discarded = true;
    }

    fn finish(mut self) -> CollectedOutput {
        let text = String::from_utf8_lossy(&self.tail).into_owned();
        if !self.truncated {
            if let Some(path) = self.spill_path.take() {
                let _ = std::fs::remove_file(path);
            }
            return CollectedOutput {
                text,
                truncated: false,
                spill_path: None,
            };
        }
        CollectedOutput {
            text,
            truncated: true,
            spill_path: self
                .spill_path
                .take()
                .map(|path| path.to_string_lossy().replace('\\', "/")),
        }
    }
}

impl Drop for StreamCapture {
    fn drop(&mut self) {
        if self.spill_path.is_some() {
            self.discard_spill();
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn quote_for_bash_escapes_like_ts() {
        assert_eq!(quote_for_bash("plain"), "$'plain'");
        assert_eq!(quote_for_bash("it's"), "$'it\\'s'");
        assert_eq!(quote_for_bash("a\\b"), "$'a\\\\b'");
        assert_eq!(quote_for_bash("l1\nl2\r"), "$'l1\\nl2\\r'");
    }

    #[test]
    fn command_line_wraps_eval_cd_and_marker() {
        let spec = ShellExecSpec {
            command: "echo hi".to_string(),
            requested_workdir: Some(PathBuf::from("/root/sub")),
            timeout_ms: 1000,
            max_output_bytes: 64_000,
            max_spill_bytes: 1024,
        };
        let line = command_line(&spec, "__DSH_SHELL_END_ab", false);
        assert!(line.starts_with("{ cd -- $'/root/sub' && eval -- $'echo hi'; } < /dev/null;"));
        let completion = "builtin printf '\\036%s:%s:%s\\0' $'__DSH_SHELL_END_ab' \"$__dsh_shell_status\" \"$PWD\"";
        assert!(line.ends_with(&format!("{completion} >&2; {completion}\n")));
    }

    #[test]
    fn scan_frame_keeps_cwd_line_breaks_and_output_without_a_final_newline() {
        let mut capture = StreamCapture::new(1024, 1024, PathBuf::from("/tmp"), "bash-stdout.txt");
        let mut pending = b"hello\nworld\x1e__DSH_SHELL_END_x:3:/work/dir\nname\0".to_vec();
        let done = scan_frame(&mut pending, "\u{1e}__DSH_SHELL_END_x", &mut capture).expect("scan");
        assert_eq!(done, Some((3, "/work/dir\nname".to_string())));
        let output = capture.finish();
        assert_eq!(output.text, "hello\nworld");
        assert!(!output.truncated);
    }

    #[test]
    fn scan_frame_waits_for_a_complete_marker() {
        let mut capture = StreamCapture::new(1024, 1024, PathBuf::from("/tmp"), "bash-stdout.txt");
        let marker = "\u{1e}__DSH_SHELL_END_x";
        let mut pending = b"output\x1e__DSH_".to_vec();
        assert_eq!(
            scan_frame(&mut pending, marker, &mut capture).expect("scan"),
            None
        );
        assert_eq!(pending, b"\x1e__DSH_");
        pending.extend_from_slice(b"SHELL_END_x:0:/workspace\0");
        assert_eq!(
            scan_frame(&mut pending, marker, &mut capture).expect("scan"),
            Some((0, "/workspace".to_owned()))
        );
        assert_eq!(capture.finish().text, "output");
    }

    #[test]
    fn stream_capture_keeps_the_bounded_tail() {
        let mut capture = StreamCapture::new(8, 1024, PathBuf::from("/proc"), "bash-stdout.txt");
        capture.feed(b"0123456789");
        let output = capture.finish();
        assert!(output.truncated);
        assert_eq!(output.text, "23456789");
    }

    #[test]
    fn unspilled_capture_reports_no_path() {
        // /proc is not writable even for root: the spill degrades to the
        // in-memory tail.
        let mut capture =
            StreamCapture::new(8, 1024, PathBuf::from("/proc/dsh-nope"), "bash-stdout.txt");
        capture.feed(b"0123456789");
        let output = capture.finish();
        assert!(output.truncated);
        assert_eq!(output.spill_path, None);
    }
}
