//! Bounded subprocess execution for the installed Fleet tools.

use std::future::Future;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::error::SdkError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProcessError {
    #[error("Fleet command could not start")]
    Spawn,
    #[error("Fleet command pipe failed")]
    Pipe,
    #[error("Fleet command output is too large")]
    OutputLimit,
    #[error("Fleet command was cancelled")]
    Cancelled,
    #[error("Fleet command timed out")]
    Timeout,
}

pub(crate) struct Captured {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(crate) fn verify_program(path: &Path) -> Result<(), SdkError> {
    let executable = path.metadata().is_ok_and(|metadata| metadata.is_file());
    #[cfg(unix)]
    let executable = executable && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok();
    if executable {
        Ok(())
    } else {
        Err(SdkError::validation(format!(
            "Installed Fleet executable is unavailable: {}",
            path.display()
        )))
    }
}

pub(crate) async fn read_policy(path: &Path, digest: &str) -> Result<String, SdkError> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| SdkError::validation("Fleet command policy is unavailable"))?;
    if format!("{:x}", Sha256::digest(&bytes)) != digest {
        return Err(SdkError::validation(
            "Fleet command policy digest does not match the deployment",
        ));
    }
    String::from_utf8(bytes).map_err(|_| SdkError::validation("Fleet command policy is not UTF-8"))
}

pub(crate) async fn capture(
    mut command: Command,
    input: Option<String>,
    timeout: Duration,
    limit: usize,
    cancelled: impl Future<Output = ()>,
) -> Result<Captured, ProcessError> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|_| ProcessError::Spawn)?;
    #[cfg(unix)]
    let process_group = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw);
    let stdout = child.stdout.take().ok_or(ProcessError::Pipe)?;
    let stderr = child.stderr.take().ok_or(ProcessError::Pipe)?;
    let stdin = child.stdin.take();
    let collect = async {
        let (status, stdout, stderr, ()) = tokio::try_join!(
            child.wait(),
            read_limited(stdout, limit),
            read_limited(stderr, limit),
            async {
                if let (Some(mut pipe), Some(input)) = (stdin, input)
                    && let Err(error) = pipe.write_all(input.as_bytes()).await
                    && error.kind() != io::ErrorKind::BrokenPipe
                {
                    return Err(error);
                }
                Ok(())
            }
        )
        .map_err(|error| match error.kind() {
            io::ErrorKind::FileTooLarge => ProcessError::OutputLimit,
            _ => ProcessError::Pipe,
        })?;
        Ok(Captured {
            status,
            stdout,
            stderr,
        })
    };
    let result = tokio::select! {
        biased;
        () = cancelled => Err(ProcessError::Cancelled),
        () = tokio::time::sleep(timeout) => Err(ProcessError::Timeout),
        result = collect => result,
    };
    if result.is_err() {
        #[cfg(unix)]
        if let Some(group) = process_group {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = child.kill().await;
    }
    result
}

async fn read_limited(pipe: impl AsyncRead + Unpin, limit: usize) -> io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    pipe.take((limit + 1) as u64)
        .read_to_end(&mut buffer)
        .await?;
    if buffer.len() > limit {
        return Err(io::Error::new(io::ErrorKind::FileTooLarge, "output limit"));
    }
    Ok(buffer)
}
