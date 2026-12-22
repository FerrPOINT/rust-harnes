//! Functional runner probes of the local sandbox provider (port of the
//! `defaultProbe*` functions of `packages/sandbox/sandbox-local` and the
//! `landlock-run` entry's `probe`). Each probe spawns the real runner with
//! the real `read-only` profile (or the launcher's `--probe`) and trusts only
//! a zero exit — `--version`-style checks would miss a runner that starts but
//! refuses enforcement.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::profiles::{BWRAP_PROGRAM, bwrap_runtime_args, probe_policy, seatbelt_profile_args};

/// The verdict of a functional probe (TS `SandboxEnforcement | 'unusable'`
/// and the `landlock-run` entry's `LandlockEnforcement`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeVerdict {
    /// The runner enforces every promised file effect.
    Full,
    /// The runner enforces a per-ABI subset (still confined for everything it
    /// supports).
    Partial,
    /// Nothing can be enforced — a missing binary, an unenforcing kernel, or
    /// a timed-out probe, all indistinguishable on purpose because the
    /// consumer's answer is the same: do not trust this runner.
    Unusable,
}

/// What one probe child reported.
struct ProbeOutput {
    /// The exit status; `None` on signal termination.
    status: Option<i32>,
    /// Captured stdout (empty when not piped).
    stdout: Vec<u8>,
}

/// Spawn one probe child with a bounded wait. `None` covers a failed spawn
/// and a timeout alike (both read as an unusable rung). Probe contracts print
/// at most one short line, so stdout is drained after exit.
fn run_probe(
    program: &Path,
    args: &[String],
    timeout: Duration,
    capture_stdout: bool,
) -> Option<ProbeOutput> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(if capture_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    // A timed-out probe proves nothing about enforcement.
                    child.kill().ok()?;
                    child.wait().ok()?;
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }?;
    let mut stdout = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        pipe.read_to_end(&mut stdout).ok()?;
    }
    Some(ProbeOutput {
        status: status.code(),
        stdout,
    })
}

/// Probe whether `bwrap` can create the profile (TS `defaultProbeBwrap`); the
/// provider caches the bounded result.
pub fn default_probe_bwrap(timeout: Duration) -> bool {
    let mut args = bwrap_runtime_args();
    args.extend(
        [
            "--remount-ro",
            "/tmp",
            "--remount-ro",
            "/",
            "--chdir",
            "/",
            "--",
            "/bin/true",
        ]
        .map(str::to_owned),
    );
    run_probe(Path::new(BWRAP_PROGRAM), &args, timeout, false)
        .is_some_and(|output| output.status == Some(0))
}

/// Check the actual restricted token launch without changing any directory ACL.
pub fn default_probe_windows_acl(runner: &Path, timeout: Duration) -> bool {
    let Some(root) = std::env::current_dir()
        .ok()
        .and_then(|path| path.canonicalize().ok())
    else {
        return false;
    };
    let Some(system) = std::env::var_os("SystemRoot") else {
        return false;
    };
    let executable = std::path::PathBuf::from(system)
        .join("System32")
        .join("whoami.exe");
    let args = [
        "--workspace".into(),
        root.display().to_string(),
        "--mode".into(),
        "read-only".into(),
        "--".into(),
        executable.display().to_string(),
    ];
    run_probe(runner, &args, timeout, false).is_some_and(|output| output.status == Some(0))
}

/// Functional Seatbelt probe (TS `defaultProbeSeatbelt`): apply the real
/// `read-only` profile through `sandbox-exec -p` and run `true` under it —
/// exit 0 means the kernel accepted and enforced the profile. A missing
/// `sandbox-exec` (every non-macOS host) fails the spawn and probes
/// unusable, exactly like the other rungs' absent binaries.
pub fn default_probe_seatbelt(seatbelt_exec: &Path, timeout: Duration) -> bool {
    let mut args = match seatbelt_profile_args(&probe_policy()) {
        Ok(args) => args,
        Err(_) => return false,
    };
    args.push("--".to_string());
    args.push("true".to_string());
    run_probe(seatbelt_exec, &args, timeout, false).is_some_and(|output| output.status == Some(0))
}

/// Functional Landlock probe (TS `landlock-run`'s `probe`):
/// `landlock-run --probe` builds and enforces a maximal ruleset in a
/// short-lived child and exits 0 only when the running kernel actually
/// enforces it. The probe's one report line distinguishes complete from
/// per-ABI-subset enforcement; a zero exit without the partial marker reads
/// as `full`. A failed or timed-out spawn probes `unusable`.
pub fn default_probe_landlock(launcher: &Path, timeout: Duration) -> ProbeVerdict {
    let Some(output) = run_probe(launcher, &["--probe".to_string()], timeout, true) else {
        return ProbeVerdict::Unusable;
    };
    if output.status != Some(0) {
        return ProbeVerdict::Unusable;
    }
    if String::from_utf8_lossy(&output.stdout).contains("partially enforced") {
        ProbeVerdict::Partial
    } else {
        ProbeVerdict::Full
    }
}
