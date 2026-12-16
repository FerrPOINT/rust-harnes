//! One-shot native PowerShell with a Windows job owning the whole process tree.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use dsh_sandbox::{ConfinedSandboxMode, SandboxError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};

use super::{
    LiveCapture, READ_CHUNK, ShellBinding, ShellRunResult, StreamCapture, inherit_environment,
    pipe_error,
};
use crate::{ShellError, ShellExecSpec};
use dsh_protocol::events::SandboxMode;
use dsh_tools::CancelToken;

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
    cancel: &CancelToken,
    spill_dir: &Path,
    live: Option<LiveCapture<'_>>,
) -> Result<ShellRunResult, ShellError> {
    let confinement = match binding.mode {
        SandboxMode::DangerFullAccess => None,
        SandboxMode::ReadOnly => Some(ConfinedSandboxMode::ReadOnly),
        SandboxMode::WorkspaceWrite => Some(ConfinedSandboxMode::WorkspaceWrite),
    };
    if let Some(mode) = confinement {
        return Err(SandboxError::unavailable(
            mode,
            Some("an enforcing Windows process runner is required".to_owned()),
        )
        .into());
    }
    if cancel.is_cancelled() {
        return Err(SandboxError::Aborted.into());
    }
    let directory = spec.requested_workdir.as_ref().unwrap_or(&binding.cwd);
    let cwd = directory.display().to_string();
    let job = Job::new().map_err(pipe_error)?;
    let mut child = Command::new(program()?)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            BOOTSTRAP,
        ])
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| inherit_environment(name)))
        .env("NO_COLOR", "1")
        .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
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
    Ok(ShellRunResult {
        sandbox_denial: None,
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
