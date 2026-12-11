//! The persistent bash shell process: one long-lived `bash` per calling
//! agent, driven through a completion-marker protocol over pipes.
//!
//! Port of the execution mechanics of
//! `packages/shell/tool-bash-persistent/src/index.ts` (persistent state,
//! marker protocol, per-command serialization, shell reset on timeout)
//! without its PTY backend: this port pipes stdin/stdout/stderr instead of a
//! terminal, so each command's stderr is redirected to a per-command scratch
//! file and the completion marker line carries the exit status and the
//! resulting `$PWD`. The per-stream bounded tails and spill files port
//! `packages/subprocess/subprocess-local/src/output.ts`.
//!
//! Simplifications against the TS stack (see the crate README): no PTY
//! scrollback, no `stdin_read` partial-return path (a command reading stdin
//! gets `/dev/null`), no SIGTERM→SIGKILL grace (a timeout SIGKILLs the whole
//! shell, which the next call respawns from the workspace root), and no
//! signal classification of the command (the marker reports its exit
//! status).

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use dsh_tools::{CancelToken, ScopeId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout};

use crate::error::ShellError;
use crate::render::CollectedOutput;
use crate::request::ShellExecSpec;
use crate::spill;

/// Model-friendly environment overrides: disable colors, pagers, and
/// interactive terminal features that would garble tool output (the TS
/// `ENV_OVERRIDES` of `bash-local`).
const ENV_OVERRIDES: &[(&str, &str)] = &[
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
];

/// Read chunk size of the marker scan loop.
const READ_CHUNK: usize = 8192;
/// Retained bytes of the shell's own stderr, for diagnostics.
const SHELL_STDERR_TAIL: usize = 4096;

/// The outcome of one command (the foreground arm of the TS
/// `ShellRunResult` plus the working directory it ran in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRunResult {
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
    shells: Mutex<HashMap<Option<ScopeId>, Arc<tokio::sync::Mutex<PersistentShell>>>>,
}

impl ShellRegistry {
    pub fn new() -> Self {
        Self {
            shells: Mutex::new(HashMap::new()),
        }
    }

    /// The persistent shell of one agent scope, created on first use.
    pub fn get(
        &self,
        agent: Option<ScopeId>,
        root: &Path,
    ) -> Arc<tokio::sync::Mutex<PersistentShell>> {
        let mut shells = match self.shells.lock() {
            Ok(shells) => shells,
            Err(poisoned) => poisoned.into_inner(),
        };
        shells
            .entry(agent)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(PersistentShell::new(root))))
            .clone()
    }
}

/// One long-lived bash process with piped stdio, reused across calls.
pub struct PersistentShell {
    /// The workspace root: the spawn directory of a fresh shell and the
    /// reset point after a kill (the TS shell reset).
    root: PathBuf,
    /// The shell's tracked current directory (the marker keeps it exact).
    cwd: PathBuf,
    /// Scratch directory of per-command stderr files; removed on kill/drop.
    scratch: PathBuf,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    /// Bounded tail of the shell's own stderr (diagnostics only).
    shell_stderr: Arc<Mutex<String>>,
    stderr_drain: Option<tokio::task::JoinHandle<()>>,
}

impl PersistentShell {
    /// A shell handle bound to `root`; the process spawns lazily on the
    /// first command.
    pub fn new(root: &Path) -> Self {
        let scratch = std::env::temp_dir().join(format!(
            "dsh-shell-cmd-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        Self {
            root: root.to_path_buf(),
            cwd: root.to_path_buf(),
            scratch,
            child: None,
            stdin: None,
            stdout: None,
            shell_stderr: Arc::new(Mutex::new(String::new())),
            stderr_drain: None,
        }
    }

    /// Spawn the bash process at the tracked cwd, with the model-friendly
    /// environment and a drained diagnostics stderr.
    fn spawn(&mut self) -> Result<(), ShellError> {
        if let Err(error) = std::fs::create_dir_all(&self.scratch) {
            return Err(ShellError::Io {
                detail: format!("cannot create {}: {error}", self.scratch.display()),
            });
        }
        let mut command = tokio::process::Command::new("bash");
        command
            .arg("--norc")
            .current_dir(&self.cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .envs(ENV_OVERRIDES.iter().copied());
        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ShellError::SpawnNotFound {
                    detail: error.to_string(),
                }
            } else {
                ShellError::SpawnFailed {
                    detail: error.to_string(),
                }
            }
        })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
            return Err(ShellError::SpawnFailed {
                detail: "piped stdio was not created".to_string(),
            });
        };
        let tail = self.shell_stderr.clone();
        self.stderr_drain = Some(tokio::spawn(async move {
            let mut stderr = stderr;
            let mut chunk = [0_u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let text = String::from_utf8_lossy(&chunk[..read]);
                        let mut tail = match tail.lock() {
                            Ok(tail) => tail,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        tail.push_str(&text);
                        if tail.len() > SHELL_STDERR_TAIL {
                            let cut = tail.len() - SHELL_STDERR_TAIL;
                            let mut boundary = cut;
                            while boundary < tail.len() && !tail.is_char_boundary(boundary) {
                                boundary += 1;
                            }
                            tail.drain(..boundary);
                        }
                    }
                }
            }
        }));
        self.stdin = Some(stdin);
        self.stdout = Some(stdout);
        self.child = Some(child);
        Ok(())
    }

    /// Kill the shell process and drop its state; the next command respawns
    /// from the workspace root (the TS shell reset).
    async fn kill(&mut self) {
        self.stdin = None;
        self.stdout = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        if let Some(drain) = self.stderr_drain.take() {
            drain.abort();
        }
        let _ = std::fs::remove_dir_all(&self.scratch);
        self.cwd = self.root.clone();
    }

    /// Run one resolved spec to completion, timeout, or cancellation.
    pub async fn run(
        &mut self,
        spec: &ShellExecSpec,
        cancel: &CancelToken,
        spill_dir: &Path,
    ) -> Result<ShellRunResult, ShellError> {
        if self.child.is_none() {
            self.spawn()?;
        }
        let nonce = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let end_marker = format!("__DSH_SHELL_END_{nonce}");
        let stderr_path = self.scratch.join(format!("stderr-{nonce}.log"));
        let line = command_line(spec, &end_marker, &stderr_path);

        let mut stdin = self.stdin.take().ok_or(ShellError::ShellDied)?;
        let written = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        }
        .await;
        match written {
            Ok(()) => self.stdin = Some(stdin),
            Err(error) => {
                self.kill().await;
                return Err(ShellError::Io {
                    detail: error.to_string(),
                });
            }
        }

        let result = self
            .read_until_marker(spec, cancel, spill_dir, &end_marker, &stderr_path)
            .await;
        let _ = std::fs::remove_file(&stderr_path);
        result
    }

    /// Read stdout until the completion marker line; on timeout or
    /// cancellation kill the shell and classify the first cause.
    async fn read_until_marker(
        &mut self,
        spec: &ShellExecSpec,
        cancel: &CancelToken,
        spill_dir: &Path,
        end_marker: &str,
        stderr_path: &Path,
    ) -> Result<ShellRunResult, ShellError> {
        let mut stdout = self.stdout.take().ok_or(ShellError::ShellDied)?;
        let mut capture = StreamCapture::new(
            spec.max_output_bytes,
            spec.max_spill_bytes,
            spill_dir.to_path_buf(),
            "bash-stdout.txt",
        );
        let mut pending: Vec<u8> = Vec::new();
        let mut chunk = [0_u8; READ_CHUNK];
        let deadline = tokio::time::sleep(std::time::Duration::from_millis(spec.timeout_ms));
        tokio::pin!(deadline);

        let completion: Result<(i32, String), ShellError> = loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    let stderr = self.finish_stderr(spec, spill_dir, stderr_path);
                    let stdout_output = capture.finish();
                    self.kill().await;
                    return Ok(ShellRunResult {
                        cwd: self.cwd.display().to_string(),
                        exit_code: None,
                        signal: None,
                        timed_out: false,
                        aborted: true,
                        timeout_ms: spec.timeout_ms,
                        stdout: stdout_output,
                        stderr,
                    });
                }
                () = &mut deadline => {
                    let stderr = self.finish_stderr(spec, spill_dir, stderr_path);
                    let stdout_output = capture.finish();
                    self.kill().await;
                    return Ok(ShellRunResult {
                        cwd: self.cwd.display().to_string(),
                        exit_code: None,
                        signal: None,
                        timed_out: true,
                        aborted: false,
                        timeout_ms: spec.timeout_ms,
                        stdout: stdout_output,
                        stderr,
                    });
                }
                read = stdout.read(&mut chunk) => {
                    match read {
                        Ok(0) => {
                            self.kill().await;
                            return Err(ShellError::ShellDied);
                        }
                        Ok(count) => {
                            pending.extend_from_slice(&chunk[..count]);
                            match scan_lines(&mut pending, end_marker, &mut capture) {
                                Ok(Some(done)) => break Ok(done),
                                Ok(None) => {}
                                Err(error) => {
                                    self.kill().await;
                                    return Err(error);
                                }
                            }
                        }
                        Err(error) => {
                            self.kill().await;
                            return Err(ShellError::Io {
                                detail: error.to_string(),
                            });
                        }
                    }
                }
            }
        };

        self.stdout = Some(stdout);
        let (exit_code, cwd) = completion?;
        self.cwd = PathBuf::from(&cwd);
        Ok(ShellRunResult {
            cwd,
            exit_code: Some(exit_code),
            signal: None,
            timed_out: false,
            aborted: false,
            timeout_ms: spec.timeout_ms,
            stdout: capture.finish(),
            stderr: self.finish_stderr(spec, spill_dir, stderr_path),
        })
    }

    /// Collect the per-command stderr scratch file into a bounded tail with
    /// spill (best-effort; a vanished file is empty stderr).
    fn finish_stderr(
        &self,
        spec: &ShellExecSpec,
        spill_dir: &Path,
        stderr_path: &Path,
    ) -> CollectedOutput {
        let mut capture = StreamCapture::new(
            spec.max_output_bytes,
            spec.max_spill_bytes,
            spill_dir.to_path_buf(),
            "bash-stderr.txt",
        );
        match std::fs::read(stderr_path) {
            Ok(bytes) => capture.feed(&bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    "dsh-shell: could not read {}: {error}",
                    stderr_path.display()
                );
            }
        }
        capture.finish()
    }
}

impl Drop for PersistentShell {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.scratch);
    }
}

/// The one physical line sent to the shell: run the command (after an
/// optional persistent `cd`) with stderr redirected to the scratch file and
/// stdin detached, then print the completion marker with the exit status
/// and the resulting `$PWD`.
///
/// Port of `wrapCommand` with the start marker dropped (pipe reads are
/// naturally aligned) and ANSI-C quoting preserved (`quoteForBash`).
fn command_line(spec: &ShellExecSpec, end_marker: &str, stderr_path: &Path) -> String {
    let stderr_display = stderr_path.display().to_string();
    let mut line = String::from("{ ");
    if let Some(workdir) = &spec.requested_workdir {
        line.push_str("cd -- ");
        line.push_str(&quote_for_bash(&workdir.display().to_string()));
        line.push_str(" && ");
    }
    line.push_str("eval -- ");
    line.push_str(&quote_for_bash(&spec.command));
    line.push_str("; } 2> ");
    line.push_str(&quote_for_bash(&stderr_display));
    line.push_str(" < /dev/null");
    line.push_str("; __dsh_shell_status=$?; printf '%s:%s:%s\\n' ");
    line.push_str(&quote_for_bash(end_marker));
    line.push_str(" \"$__dsh_shell_status\" \"$PWD\"\n");
    line
}

/// ANSI-C `$'...'` quoting (the TS `quoteForBash`).
pub(crate) fn quote_for_bash(value: &str) -> String {
    let mut quoted = String::from("$'");
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '\'' => quoted.push_str("\\'"),
            '\r' => quoted.push_str("\\r"),
            '\n' => quoted.push_str("\\n"),
            other => quoted.push(other),
        }
    }
    quoted.push('\'');
    quoted
}

/// Drain the pending buffer into the capture; the completion marker ends
/// the command with its exit status and `$PWD`.
///
/// The marker is a substring, not a line anchor (the TS `lastIndexOf`
/// semantics): a command whose output does not end with a newline gets the
/// marker appended to its last line, and the bytes before the marker are
/// the command's output.
fn scan_lines(
    pending: &mut Vec<u8>,
    end_marker: &str,
    capture: &mut StreamCapture,
) -> Result<Option<(i32, String)>, ShellError> {
    if let Some(marker_at) = find_subsequence(pending, end_marker.as_bytes()) {
        if marker_at > 0 {
            let head: Vec<u8> = pending.drain(..marker_at).collect();
            capture.feed(&head);
        }
        // The marker line is complete only with its terminating newline.
        let Some(newline) = pending.iter().position(|byte| *byte == b'\n') else {
            return Ok(None);
        };
        let line: Vec<u8> = pending.drain(..=newline).collect();
        let line = String::from_utf8_lossy(&line);
        let text = line.trim_end_matches(['\n', '\r']);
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
    // No marker yet: feed the complete lines, keep the partial tail pending.
    while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
        let line: Vec<u8> = pending.drain(..=newline).collect();
        capture.feed(&line);
    }
    // A single line can be arbitrarily long; flush the partial line except
    // the overlap window the marker scan needs.
    let keep = end_marker.len().saturating_sub(1);
    if pending.len() > keep {
        let flush = pending.len() - keep;
        let bytes: Vec<u8> = pending.drain(..flush).collect();
        capture.feed(&bytes);
    }
    Ok(None)
}

/// Find the first occurrence of `needle` in `haystack`.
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
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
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
                .map(|path| path.to_string_lossy().replace('\\', "/")),
        }
    }
}

#[cfg(test)]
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
            default_workdir: PathBuf::from("/root"),
            requested_workdir: Some(PathBuf::from("/root/sub")),
            timeout_ms: 1000,
            max_output_bytes: 64_000,
            max_spill_bytes: 1024,
        };
        let line = command_line(&spec, "__DSH_SHELL_END_ab", Path::new("/tmp/err.log"));
        assert_eq!(
            line,
            "{ cd -- $'/root/sub' && eval -- $'echo hi'; } 2> $'/tmp/err.log' < /dev/null; \
             __dsh_shell_status=$?; printf '%s:%s:%s\\n' $'__DSH_SHELL_END_ab' \"$__dsh_shell_status\" \"$PWD\"\n"
        );
    }

    #[test]
    fn scan_lines_captures_output_and_parses_marker() {
        let mut capture = StreamCapture::new(1024, 1024, PathBuf::from("/tmp"), "bash-stdout.txt");
        let mut pending = b"hello\nworld\n__DSH_SHELL_END_x:3:/work/dir\n".to_vec();
        let done = scan_lines(&mut pending, "__DSH_SHELL_END_x", &mut capture).expect("scan");
        assert_eq!(done, Some((3, "/work/dir".to_string())));
        let output = capture.finish();
        assert_eq!(output.text, "hello\nworld\n");
        assert!(!output.truncated);
    }

    #[test]
    fn scan_lines_waits_for_a_complete_marker_line() {
        let mut capture = StreamCapture::new(1024, 1024, PathBuf::from("/tmp"), "bash-stdout.txt");
        let mut pending = b"partial".to_vec();
        assert_eq!(
            scan_lines(&mut pending, "__DSH_SHELL_END_x", &mut capture).expect("scan"),
            None
        );
        assert_eq!(pending, b"partial");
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
