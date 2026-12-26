//! One-shot native PowerShell with a Windows job owning the whole process tree.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use dsh_sandbox::diagnostics::{classify_runner_failure, matches_signature};
use dsh_sandbox::local::{LocalSandboxConfig, LocalSandboxProvider};
use dsh_sandbox::{ConfinedArgv, ConfinedSandboxMode, SandboxError, SandboxPolicy};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};

use super::{
    FramedOutput, LiveCapture, READ_CHUNK, ShellBinding, ShellRunResult, StreamCapture,
    inherit_environment, pipe_error,
};
use crate::{ShellError, ShellExecSpec};
use dsh_protocol::events::SandboxMode;
use dsh_tools::CancelToken;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

// Only this program-owned bootstrap starts outside the job. The model's script
// is sent over stdin after assignment succeeds. The final NUL commits it.
const BOOTSTRAP: &str = concat!(
    "[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false); ",
    "[Console]::OutputEncoding = [Console]::InputEncoding; ",
    "$OutputEncoding = [Console]::OutputEncoding; ",
    "$source = [Console]::In.ReadToEnd(); ",
    "if ($source.Length -eq 0 -or [int]$source[-1] -ne 0) { exit 1 }; ",
    "Invoke-Expression ($source.Substring(0, $source.Length - 1) + [Environment]::NewLine + ",
    "'if ($?) { exit 0 }; exit 1')",
);

struct Job(OwnedHandle);

impl Job {
    fn new() -> io::Result<Self> {
        // SAFETY: null arguments request an unnamed job with default security.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateJobObjectW transferred ownership of a valid handle.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the live job handle and the sized buffer match the class.
        let result = unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        };
        checked(result)?;
        Ok(job)
    }

    fn assign(&self, child: &Child) -> io::Result<()> {
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("PowerShell does not have a live process handle"))?;
        // SAFETY: both handles remain owned and open throughout this call.
        checked(unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) })
    }

    async fn stop(&self) -> io::Result<()> {
        // SAFETY: the handle identifies only this command's job.
        checked(unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) })?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
                // SAFETY: the live job handle and the sized buffer match the class.
                checked(unsafe {
                    QueryInformationJobObject(
                        self.0.as_raw_handle(),
                        JobObjectBasicAccountingInformation,
                        (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                        std::mem::size_of_val(&accounting) as u32,
                        std::ptr::null_mut(),
                    )
                })?;
                if accounting.ActiveProcesses == 0 {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "PowerShell job did not stop"))?
    }
}

fn checked(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn program() -> Result<PathBuf, ShellError> {
    let standard = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .map(|dir| dir.join(r"PowerShell\7\pwsh.exe"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    standard
        .into_iter()
        .chain(std::env::split_paths(&path).map(|dir| dir.join("pwsh.exe")))
        .find(|path| path.is_absolute() && path.is_file())
        .ok_or_else(|| ShellError::SpawnNotFound {
            detail:
                "PowerShell 7 (pwsh.exe) is absent from the installation and absolute PATH entries"
                    .to_owned(),
        })
}

async fn command(
    binding: &ShellBinding,
    runner: &LocalSandboxProvider,
    cancel: &CancelToken,
    bootstrap: &str,
) -> Result<(Command, Option<(ConfinedSandboxMode, ConfinedArgv)>), ShellError> {
    let program = program()?;
    let program = program.to_str().ok_or_else(|| ShellError::SpawnFailed {
        detail: "PowerShell path must be Unicode".into(),
    })?;
    let argv = [
        program,
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        bootstrap,
    ]
    .map(str::to_owned);
    let mode = match binding.mode {
        SandboxMode::DangerFullAccess => None,
        SandboxMode::ReadOnly => Some(ConfinedSandboxMode::ReadOnly),
        SandboxMode::WorkspaceWrite => Some(ConfinedSandboxMode::WorkspaceWrite),
    };
    let confinement = if let Some(mode) = mode {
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
    let argv = confinement
        .as_ref()
        .map_or(argv.as_slice(), |(_, sandbox)| &sandbox.argv);
    let [program, args @ ..] = argv else {
        return Err(ShellError::SpawnFailed {
            detail: "empty sandbox command".into(),
        });
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&binding.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| inherit_environment(name)))
        .env("NO_COLOR", "1")
        .env("POWERSHELL_TELEMETRY_OPTOUT", "1");
    Ok((command, confinement))
}

// The bootstrap waits for input. No command is sent before the process has
// been assigned to its job.
const PERSISTENT_BOOTSTRAP: &str = concat!(
    "[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false); ",
    "[Console]::OutputEncoding = [Console]::InputEncoding; ",
    "$OutputEncoding = [Console]::OutputEncoding; ",
    "while ($null -ne ($__dsh_line = [Console]::In.ReadLine())) { ",
    "Invoke-Expression $__dsh_line }"
);

struct PersistentProcess {
    binding: ShellBinding,
    child: Child,
    job: Job,
    input: ChildStdin,
    out: ChildStdout,
    err: ChildStderr,
    confinement: Option<(ConfinedSandboxMode, ConfinedArgv)>,
}

/// One PowerShell process per owner, confined through the local sandbox runner
/// when the binding requires it.
#[derive(Default)]
pub(crate) struct PersistentPwsh {
    process: Option<PersistentProcess>,
}

impl PersistentPwsh {
    pub(crate) async fn close(&mut self) {
        if let Some(mut process) = self.process.take() {
            // Let the launcher reap PowerShell and revoke its private temp grant
            // before terminating the job. A running command may not read EOF.
            drop(process.input);
            let _ = tokio::time::timeout(Duration::from_secs(2), process.child.wait()).await;
            if let Err(error) = process.job.stop().await {
                tracing::warn!(%error, "could not stop persistent PowerShell job");
                let _ = process.child.start_kill();
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), process.child.wait()).await;
        }
    }

    async fn spawn(
        binding: &ShellBinding,
        cancel: &CancelToken,
    ) -> Result<PersistentProcess, ShellError> {
        let runner = LocalSandboxProvider::new(LocalSandboxConfig::default())?;
        let (mut command, confinement) =
            command(binding, &runner, cancel, PERSISTENT_BOOTSTRAP).await?;
        let job = Job::new().map_err(pipe_error)?;
        let mut child = command.spawn().map_err(|error| ShellError::SpawnFailed {
            detail: error.to_string(),
        })?;
        if let Err(error) = job.assign(&child) {
            let _ = child.start_kill();
            return Err(ShellError::SpawnFailed {
                detail: format!("PowerShell job: {error}"),
            });
        }
        let (Some(input), Some(out), Some(err)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(ShellError::SpawnFailed {
                detail: "PowerShell requires piped stdio".into(),
            });
        };
        Ok(PersistentProcess {
            binding: binding.clone(),
            child,
            job,
            input,
            out,
            err,
            confinement,
        })
    }

    pub(crate) async fn run(
        &mut self,
        spec: &ShellExecSpec,
        binding: &ShellBinding,
        cancel: &CancelToken,
        spill_dir: &Path,
    ) -> Result<(ShellRunResult, bool), ShellError> {
        if cancel.is_cancelled() {
            return Err(SandboxError::Aborted.into());
        }
        if self
            .process
            .as_ref()
            .is_some_and(|process| process.binding != *binding)
        {
            self.close().await;
        }
        if self.process.is_none() {
            self.process = Some(Self::spawn(binding, cancel).await?);
        }
        let process = self.process.as_mut().ok_or(ShellError::ShellDied)?;
        let marker = format!("__DSH_SHELL_END_{}", uuid::Uuid::new_v4().simple());
        let line = persistent_line(spec, &marker);
        let frame_marker = format!("\u{1e}{marker}");
        let mut stdout = FramedOutput::new(spec, spill_dir, "pwsh-stdout.txt");
        let mut stderr = FramedOutput::new(spec, spill_dir, "pwsh-stderr.txt");
        let exchange = async {
            process
                .input
                .write_all(line.as_bytes())
                .await
                .map_err(pipe_error)?;
            process.input.flush().await.map_err(pipe_error)?;
            let (out, err) = tokio::join!(
                stdout.read(&mut process.out, &frame_marker),
                stderr.read(&mut process.err, &frame_marker)
            );
            match (out, err) {
                (Ok(out), Ok(err)) if out == err => Ok(out),
                (Ok(_), Ok(_)) => Err(ShellError::Desync {
                    detail: "PowerShell streams disagree".into(),
                }),
                (Err(error), _) | (_, Err(error)) => Err(error),
            }
        };
        let completion = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            result = tokio::time::timeout(Duration::from_millis(spec.timeout_ms), exchange) => Some(result),
        };
        let (cwd, exit_code, timed_out, aborted, reset) = match completion {
            Some(Ok(Ok((code, cwd)))) => (cwd, Some(code), false, false, false),
            Some(Ok(Err(ShellError::ShellDied))) => {
                let code = tokio::time::timeout(Duration::from_secs(1), process.child.wait())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(|status| status.code());
                if let Some((mode, sandbox)) = &process.confinement {
                    if let Some(failure) = classify_runner_failure(
                        code,
                        &String::from_utf8_lossy(&stderr.capture.tail),
                        &sandbox.runner_failure_rules,
                    ) {
                        let error = SandboxError::unavailable(*mode, Some(failure.detail));
                        self.close().await;
                        return Err(error.into());
                    }
                }
                self.close().await;
                (binding.cwd.display().to_string(), code, false, false, true)
            }
            other => {
                self.close().await;
                if let Some(Ok(Err(error))) = other {
                    return Err(error);
                }
                (
                    binding.cwd.display().to_string(),
                    None,
                    other.is_some(),
                    other.is_none(),
                    true,
                )
            }
        };
        let sandbox_denial = self.process.as_ref().and_then(|process| {
            let (mode, sandbox) = process.confinement.as_ref()?;
            (exit_code.is_some_and(|code| code != 0)
                && matches_signature(exit_code, &stderr.diagnostic(), &sandbox.denial_signatures))
            .then_some((*mode).into())
        });
        Ok((
            ShellRunResult {
                sandbox_denial,
                cwd,
                exit_code,
                signal: None,
                timed_out,
                aborted,
                timeout_ms: spec.timeout_ms,
                stdout: stdout.finish(),
                stderr: stderr.finish(),
            },
            reset,
        ))
    }
}

fn quote_pwsh(value: &str) -> String {
    let mut quoted = String::from("\"");
    for ch in value.chars() {
        match ch {
            '`' => quoted.push_str("``"),
            '"' => quoted.push_str("`\""),
            '$' => quoted.push_str("`$"),
            '\r' => quoted.push_str("`r"),
            '\n' => quoted.push_str("`n"),
            '\u{1b}' => quoted.push_str("`e"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

fn persistent_line(spec: &ShellExecSpec, marker: &str) -> String {
    let mut line = String::from("$global:LASTEXITCODE = $null; $__dsh_code = 1; try { ");
    if let Some(directory) = &spec.requested_workdir {
        line.push_str("Set-Location -LiteralPath ");
        line.push_str(&quote_pwsh(&directory.to_string_lossy()));
        line.push_str(" -ErrorAction Stop; ");
    }
    line.push_str("Invoke-Expression ");
    line.push_str(&quote_pwsh(&spec.command));
    line.push_str(" | Out-Default; $__dsh_ok = $?; if ($null -ne $LASTEXITCODE) { $__dsh_code = [int]$LASTEXITCODE } elseif ($__dsh_ok) { $__dsh_code = 0 } } catch { [Console]::Error.WriteLine($_.ToString()); $__dsh_code = 1 }; ");
    let frame = format!("([char]30 + '{marker}:' + $__dsh_code + ':' + $PWD.Path + [char]0)");
    line.push_str(&format!(
        "[Console]::Out.Write({frame}); [Console]::Error.Write({frame})\n"
    ));
    line
}

async fn collect(
    stream: &mut (impl AsyncRead + Unpin),
    capture: &mut StreamCapture,
) -> io::Result<()> {
    let mut buffer = [0; READ_CHUNK];
    loop {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        capture.feed(&buffer[..read]);
    }
}

pub(crate) async fn run(
    spec: &ShellExecSpec,
    binding: &ShellBinding,
    runner: &LocalSandboxProvider,
    cancel: &CancelToken,
    spill_dir: &Path,
    live: Option<LiveCapture<'_>>,
) -> Result<ShellRunResult, ShellError> {
    if cancel.is_cancelled() {
        return Err(SandboxError::Aborted.into());
    }
    let directory = spec.requested_workdir.as_ref().unwrap_or(&binding.cwd);
    let cwd = directory.display().to_string();
    let job = Job::new().map_err(pipe_error)?;
    let (mut command, confinement) = command(binding, runner, cancel, BOOTSTRAP).await?;
    let mut child =
        command
            .current_dir(directory)
            .spawn()
            .map_err(|error| ShellError::SpawnFailed {
                detail: format!("PowerShell: {error}"),
            })?;
    if let Err(error) = job.assign(&child) {
        let _ = child.kill().await;
        return Err(ShellError::SpawnFailed {
            detail: format!("could not place PowerShell in its process job: {error}"),
        });
    }
    let (Some(mut input), Some(mut out), Some(mut err)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(ShellError::SpawnFailed {
            detail: "PowerShell must have three piped streams".to_owned(),
        });
    };
    let mut stdout = StreamCapture::new(
        spec.max_output_bytes,
        spec.max_spill_bytes,
        spill_dir.to_path_buf(),
        "pwsh-stdout.txt",
    );
    let mut stderr = StreamCapture::new(
        spec.max_output_bytes,
        spec.max_spill_bytes,
        spill_dir.to_path_buf(),
        "pwsh-stderr.txt",
    );
    let managed = live.is_some();
    if let Some(LiveCapture {
        streams: [out, err],
        started_in,
        ..
    }) = live
    {
        stdout.observer = Some(out);
        stderr.observer = Some(err);
        let _ = started_in.set(cwd.clone());
    }
    let exchange = async {
        input.write_all(spec.command.as_bytes()).await?;
        input.write_all(&[0]).await?;
        drop(input);
        let process = async {
            let status = child.wait().await?;
            job.stop().await?;
            Ok::<_, io::Error>(status)
        };
        let (status, (), ()) = tokio::try_join!(
            process,
            collect(&mut out, &mut stdout),
            collect(&mut err, &mut stderr),
        )?;
        Ok::<_, io::Error>(status)
    };
    let completion = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        result = async {
            if managed {
                Ok(exchange.await)
            } else {
                tokio::time::timeout(Duration::from_millis(spec.timeout_ms), exchange).await
            }
        } => Some(result),
    };
    let timed_out = completion.as_ref().is_some_and(Result::is_err);
    let aborted = completion.is_none();
    let status = match completion {
        Some(Ok(Ok(status))) => status,
        other => {
            job.stop().await.map_err(pipe_error)?;
            let (status, (), ()) = tokio::try_join!(
                child.wait(),
                collect(&mut out, &mut stdout),
                collect(&mut err, &mut stderr),
            )
            .map_err(pipe_error)?;
            if let Some(Ok(Err(error))) = other {
                return Err(pipe_error(error));
            }
            status
        }
    };
    let sandbox_denial = confinement
        .as_ref()
        .map(|(mode, sandbox)| {
            let diagnostic = String::from_utf8_lossy(&stderr.tail);
            if let Some(failure) =
                classify_runner_failure(status.code(), &diagnostic, &sandbox.runner_failure_rules)
            {
                return Err(SandboxError::unavailable(*mode, Some(failure.detail)));
            }
            Ok((status.code().is_some_and(|code| code != 0)
                && matches_signature(status.code(), &diagnostic, &sandbox.denial_signatures))
            .then_some((*mode).into()))
        })
        .transpose()?
        .flatten();
    Ok(ShellRunResult {
        sandbox_denial,
        cwd,
        exit_code: status.code(),
        signal: None,
        timed_out,
        aborted,
        timeout_ms: spec.timeout_ms,
        stdout: stdout.finish(),
        stderr: stderr.finish(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn persistent_pwsh_keeps_state_and_resets_after_timeout() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir(workspace.path().join("nested")).expect("nested");
        let binding = ShellBinding {
            cwd: workspace.path().to_owned(),
            mode: SandboxMode::DangerFullAccess,
        };
        let mut shell = PersistentPwsh::default();
        let cancel = CancelToken::new();
        let mut spec = ShellExecSpec {
            command: "$env:DSH_TEST_VALUE = 'проверка'; Set-Location -LiteralPath nested".into(),
            requested_workdir: None,
            timeout_ms: 10_000,
            max_output_bytes: 4096,
            max_spill_bytes: 4096,
        };
        let (first, _) = shell
            .run(&spec, &binding, &cancel, workspace.path())
            .await
            .expect("first");
        assert_eq!(first.exit_code, Some(0));
        spec.command = "Write-Output $env:DSH_TEST_VALUE; Write-Output $PWD.Path".into();
        let (second, _) = shell
            .run(&spec, &binding, &cancel, workspace.path())
            .await
            .expect("second");
        assert!(second.stdout.text.contains("проверка"), "{second:?}");
        assert!(second.cwd.ends_with("nested"), "{second:?}");
        let mut independent = PersistentPwsh::default();
        let (other, _) = independent
            .run(&spec, &binding, &cancel, workspace.path())
            .await
            .expect("independent shell");
        assert!(!other.stdout.text.contains("проверка"), "{other:?}");
        assert_eq!(other.cwd, binding.cwd.display().to_string());
        independent.close().await;
        spec.command = r#"Write-Output 'a $literal'; Write-Output 'second line'"#.into();
        let (quoted, _) = shell
            .run(&spec, &binding, &cancel, workspace.path())
            .await
            .expect("quoted");
        assert!(quoted.stdout.text.contains("a $literal"), "{quoted:?}");
        assert!(quoted.stdout.text.contains("second line"), "{quoted:?}");
        spec.command = "Write-Output 'before exit'; exit 7".into();
        let (exited, was_reset) = shell
            .run(&spec, &binding, &cancel, workspace.path())
            .await
            .expect("exit");
        assert!(was_reset);
        assert_eq!(exited.exit_code, Some(7));
        assert!(exited.stdout.text.contains("before exit"), "{exited:?}");
        spec.command = "Start-Sleep -Seconds 30".into();
        spec.timeout_ms = 500;
        let (timeout, was_reset) = shell
            .run(&spec, &binding, &cancel, workspace.path())
            .await
            .expect("timeout");
        assert!(timeout.timed_out);
        assert!(was_reset);
        spec.command = "Write-Output ([string]$env:DSH_TEST_VALUE)".into();
        spec.timeout_ms = 10_000;
        let (reset, _) = shell
            .run(&spec, &binding, &cancel, workspace.path())
            .await
            .expect("reset");
        assert!(!reset.stdout.text.contains("проверка"), "{reset:?}");
        shell.close().await;
    }

    #[tokio::test]
    async fn persistent_pwsh_refuses_unavailable_sandbox() {
        let workspace = tempfile::tempdir().expect("workspace");
        let binding = ShellBinding {
            cwd: workspace.path().join("missing"),
            mode: SandboxMode::ReadOnly,
        };
        let spec = ShellExecSpec {
            command: "Write-Output 'must not run'".into(),
            requested_workdir: None,
            timeout_ms: 10_000,
            max_output_bytes: 4096,
            max_spill_bytes: 4096,
        };
        assert!(matches!(
            PersistentPwsh::default()
                .run(&spec, &binding, &CancelToken::new(), workspace.path())
                .await,
            Err(ShellError::Sandbox(_))
        ));
    }

    #[tokio::test]
    async fn bootstrap_does_not_evaluate_an_incomplete_command() {
        let mut child = Command::new(program().expect("PowerShell installed"))
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                BOOTSTRAP,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("PowerShell starts");
        let mut input = child.stdin.take().expect("input pipe");
        input
            .write_all(b"Write-Output 'must not run'; exit 11")
            .await
            .expect("write script without final NUL");
        drop(input);
        let output = tokio::time::timeout(Duration::from_secs(8), child.wait_with_output())
            .await
            .expect("PowerShell checks the input")
            .expect("PowerShell exits");
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty(), "{output:?}");
    }
}
