//! Local sandbox backend (port of `packages/sandbox/sandbox-local`). It
//! selects the platform runner (Linux Bubblewrap, macOS Seatbelt),
//! functionally probes Bubblewrap, and reports each
//! wrap's enforcement and stderr classification facts. Missing or unusable
//! confinement fails closed rather than returning the original argv.
//!
//! Windows uses the sibling native ACL launcher. Its write restrictions are
//! partial: reads and hard-linked files retain the host boundaries.
//!
//! The standalone Landlock profile covers host write effects. The Linux
//! runtime requires a private mount namespace and uses Bubblewrap.

mod probes;
mod profiles;

use std::path::{Path, PathBuf};
use std::time::Duration;

use dsh_tools::CancelToken;
use tokio::sync::OnceCell;

pub use probes::ProbeVerdict;
pub use profiles::{
    BWRAP_DENIAL_SIGNATURES, BWRAP_PROGRAM, LAUNCHER_BIN, LAUNCHER_FAILURE_EXIT,
    bwrap_profile_args, bwrap_runner_argv, bwrap_runner_failure_rules, landlock_grant_args,
    landlock_profile_args, landlock_runner_failure_rules, seatbelt_profile_args,
    seatbelt_runner_failure_rules,
};

use crate::error::{SandboxConfigError, SandboxError};
use crate::policy::{
    ConfinedArgv, ConfinedSandboxMode, RunnerFailureRule, SandboxEnforcement, SandboxPolicy,
    SandboxProvider,
};

/// The default per-probe timeout (TS `probeTimeoutMs` default 5000).
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Plugin config (TS `sandbox-local` `Config`). All fields optional —
/// [`Default`] supplies the defaults.
#[derive(Debug, Clone)]
pub struct LocalSandboxConfig {
    /// Override the runner argv; bwrap-compatible profile arguments are
    /// appended. A non-empty override asserts full enforcement and skips
    /// built-in selection and probing. A runner that starts but refuses its
    /// profile must be identifiable by `runner_failure_signatures`.
    pub runner_command: Vec<String>,
    /// Case-insensitive stderr substrings emitted when a configured
    /// `runner_command` refuses its profile before executing the wrapped
    /// command. Required and non-empty with `runner_command`; rejected
    /// without it. Each entry is a non-empty, single-line substring covering
    /// the executable runner's own failure dialect.
    pub runner_failure_signatures: Vec<String>,
    /// Positive timeout for each functional probe; zero would mean unbounded,
    /// the opposite of what the field promises.
    pub probe_timeout: Duration,
}

impl Default for LocalSandboxConfig {
    fn default() -> Self {
        Self {
            runner_command: Vec::new(),
            runner_failure_signatures: Vec::new(),
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }
}

/// The runner vocabulary of the ported chains (TS
/// `SelectedRunner['runner']`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runner {
    /// Linux bubblewrap.
    Bwrap,
    /// Linux Landlock launcher (`landlock-run`).
    Landlock,
    /// macOS Seatbelt (`sandbox-exec`).
    Seatbelt,
    /// Windows restricted-token ACL launcher.
    WindowsAcl,
}

/// The platform a chain is selected for (TS `internals.platform` takes the
/// raw `process.platform`; the closed set is what has a chain).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// `linux`.
    Linux,
    /// `darwin`.
    MacOS,
    /// Windows.
    Windows,
    /// Every other platform: no chain, fail closed.
    Other,
}

impl Platform {
    /// The host this process runs on.
    pub fn host() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::MacOS
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

/// Test hook (mirrors the bash executors' `internals` and the TS
/// `SandboxInternals` subset that survives the port): inject probe verdicts,
/// a fake launcher / `sandbox-exec`, or a platform/chain without real
/// runners. Function pointers keep the hooks `Send` and free of closures.
#[derive(Clone, Default)]
pub struct SandboxInternals {
    /// Replaces the host platform for chain selection.
    pub platform: Option<Platform>,
    /// Replaces the platform's chain wholesale (walk mechanics).
    pub chain: Option<Vec<Runner>>,
    /// Replaces the functional `bwrap` probe (the Linux chain's first rung).
    pub probe_bwrap: Option<fn() -> bool>,
    /// Replaces the functional Landlock launcher probe (the Linux chain's
    /// second rung).
    pub probe_landlock: Option<fn(&Path) -> ProbeVerdict>,
    /// Replaces the functional Seatbelt probe (consulted only when a chain
    /// reaches the rung probed).
    pub probe_seatbelt: Option<fn(&Path) -> bool>,
    /// Replaces the Landlock launcher path (a fake launcher script).
    pub landlock_launcher: Option<PathBuf>,
    /// Replaces the `sandbox-exec` executable the probe and wraps invoke.
    pub seatbelt_exec: Option<PathBuf>,
}

impl std::fmt::Debug for SandboxInternals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxInternals")
            .field("platform", &self.platform)
            .field("chain", &self.chain)
            .field("probe_bwrap", &self.probe_bwrap.map(|_| "<hook>"))
            .field("probe_landlock", &self.probe_landlock.map(|_| "<hook>"))
            .field("probe_seatbelt", &self.probe_seatbelt.map(|_| "<hook>"))
            .field("landlock_launcher", &self.landlock_launcher)
            .field("seatbelt_exec", &self.seatbelt_exec)
            .finish()
    }
}

/// The chain's verdict: which runner confines, and how completely it
/// enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChainVerdict {
    Selected(Runner, SandboxEnforcement),
    Unavailable,
}

/// Built-in process runners for supported platforms.
fn platform_chain(platform: Platform) -> Vec<Runner> {
    match platform {
        Platform::Linux => vec![Runner::Bwrap],
        Platform::MacOS => vec![Runner::Seatbelt],
        Platform::Windows => vec![Runner::WindowsAcl],
        Platform::Other => Vec::new(),
    }
}

/// The denial dialect each runner's kernel speaks (TS `DENIAL_SIGNATURES`) —
/// the case-insensitive stderr substrings a denied file effect produces under
/// it, carried on every wrap.
fn denial_signatures(runner: Runner) -> Vec<String> {
    let signatures: &[&str] = match runner {
        Runner::Bwrap => &BWRAP_DENIAL_SIGNATURES,
        Runner::Landlock => &["permission denied"],
        Runner::Seatbelt => &["operation not permitted"],
        Runner::WindowsAcl => &["access is denied", "access denied"],
    };
    signatures
        .iter()
        .map(|signature| (*signature).to_string())
        .collect()
}

/// The denial signatures of an operator-configured runner: its kernel
/// mechanism is unknown, so both Linux file-denial dialects, never bare EPERM.
fn runner_command_denial_signatures() -> Vec<String> {
    vec![
        "read-only file system".to_string(),
        "permission denied".to_string(),
    ]
}

/// Runner-owned fatal diagnostics (TS `RUNNER_FAILURE_RULES`). Bubblewrap's
/// current fatal paths exit 1 but its public contract does not reserve that
/// status, while sandbox-exec publishes no launcher-failure status; those
/// backends remain signature-only. Landlock has the versioned exit-125 plus
/// fatal-line contract.
fn runner_failure_rules(runner: Runner) -> Vec<RunnerFailureRule> {
    match runner {
        Runner::Bwrap => bwrap_runner_failure_rules(),
        Runner::Landlock => landlock_runner_failure_rules(),
        Runner::Seatbelt => seatbelt_runner_failure_rules(),
        Runner::WindowsAcl => vec![RunnerFailureRule {
            allowed_exit_codes: Some(vec![127]),
            fatal_signatures: vec!["windows-acl-run: ".into()],
            informational_lines: None,
        }],
    }
}

/// One rung's functional probe (each at most once, via the chain walk).
/// bwrap's mount profile and Seatbelt's deny-file-write* profile govern every
/// promised file effect by construction, so their passing probes are always
/// full enforcement; the Landlock launcher's probe report distinguishes full
/// from per-ABI-partial.
fn probe_runner(runner: Runner, internals: &SandboxInternals, timeout: Duration) -> ProbeVerdict {
    match runner {
        Runner::Bwrap => {
            let usable = match internals.probe_bwrap {
                Some(probe) => probe(),
                None => probes::default_probe_bwrap(timeout),
            };
            if usable {
                ProbeVerdict::Full
            } else {
                ProbeVerdict::Unusable
            }
        }
        Runner::Landlock => {
            let Some(launcher) = internals.landlock_launcher.as_deref() else {
                // The Rust kernel ships no bundled launcher binary.
                return ProbeVerdict::Unusable;
            };
            match internals.probe_landlock {
                Some(probe) => probe(launcher),
                None => probes::default_probe_landlock(launcher, timeout),
            }
        }
        Runner::Seatbelt => {
            let exec = internals
                .seatbelt_exec
                .clone()
                .unwrap_or_else(|| PathBuf::from("sandbox-exec"));
            let usable = match internals.probe_seatbelt {
                Some(probe) => probe(&exec),
                None => probes::default_probe_seatbelt(&exec, timeout),
            };
            if usable {
                ProbeVerdict::Full
            } else {
                ProbeVerdict::Unusable
            }
        }
        Runner::WindowsAcl => {
            let Some(runner) = windows_runner_path() else {
                return ProbeVerdict::Unusable;
            };
            if probes::default_probe_windows_acl(&runner, timeout) {
                ProbeVerdict::Partial
            } else {
                ProbeVerdict::Unusable
            }
        }
    }
}

fn windows_runner_path() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let path = std::env::current_exe()
        .ok()?
        .parent()?
        .join("dsh-windows-sandbox-run.exe");
    path.is_file().then_some(path)
}

/// Probe the configured runner. A sole Seatbelt candidate applies its
/// policy at execution time.
fn chain_verdict(internals: &SandboxInternals, timeout: Duration) -> ChainVerdict {
    let chain = internals
        .chain
        .clone()
        .unwrap_or_else(|| platform_chain(internals.platform.unwrap_or_else(Platform::host)));
    if chain == [Runner::Seatbelt] {
        return ChainVerdict::Selected(Runner::Seatbelt, SandboxEnforcement::Full);
    }
    for runner in chain {
        let verdict = probe_runner(runner, internals, timeout);
        let enforcement = match verdict {
            ProbeVerdict::Full => SandboxEnforcement::Full,
            ProbeVerdict::Partial => SandboxEnforcement::Partial,
            ProbeVerdict::Unusable => continue,
        };
        return ChainVerdict::Selected(runner, enforcement);
    }
    ChainVerdict::Unavailable
}

/// Local process-sandbox provider (TS `LocalSandboxProvider`). Caches the
/// chain verdict for the provider's lifetime; the one-time probes spawn
/// nothing else.
pub struct LocalSandboxProvider {
    runner_command: Option<Vec<String>>,
    runner_failure_signatures: Vec<String>,
    probe_timeout: Duration,
    /// Cached chain verdict; `None` until the first confined wrap needs it.
    selected: OnceCell<ChainVerdict>,
    /// Test hook (mirrors the TS `internals`).
    pub internals: SandboxInternals,
}

impl std::fmt::Debug for LocalSandboxProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalSandboxProvider")
            .field("runner_command", &self.runner_command)
            .field("probe_timeout", &self.probe_timeout)
            .finish_non_exhaustive()
    }
}

impl LocalSandboxProvider {
    /// Mount the provider, validating the configuration (TS constructor).
    ///
    /// # Errors
    ///
    /// [`SandboxConfigError`] when `runner_command` and
    /// `runner_failure_signatures` are not paired, a signature is blank or
    /// multi-line, or the probe timeout is zero.
    pub fn new(config: LocalSandboxConfig) -> Result<Self, SandboxConfigError> {
        if config.runner_command.is_empty() && !config.runner_failure_signatures.is_empty() {
            return Err(SandboxConfigError(
                "sandbox-local: runnerFailureSignatures requires runnerCommand".to_string(),
            ));
        }
        if !config.runner_command.is_empty() && config.runner_failure_signatures.is_empty() {
            return Err(SandboxConfigError(
                "sandbox-local: runnerCommand requires at least one runnerFailureSignatures entry"
                    .to_string(),
            ));
        }
        if config
            .runner_failure_signatures
            .iter()
            .any(|signature| signature.trim().is_empty() || signature.contains(['\r', '\n']))
        {
            return Err(SandboxConfigError(
                "sandbox-local: runnerFailureSignatures entries must be non-empty single-line strings"
                    .to_string(),
            ));
        }
        if config.probe_timeout.is_zero() {
            return Err(SandboxConfigError(
                "sandbox-local: probeTimeoutMs must be a positive finite number".to_string(),
            ));
        }
        Ok(Self {
            runner_command: (!config.runner_command.is_empty()).then_some(config.runner_command),
            runner_failure_signatures: config.runner_failure_signatures,
            probe_timeout: config.probe_timeout,
            selected: OnceCell::new(),
            internals: SandboxInternals::default(),
        })
    }

    /// Wrap `argv` in the selected runner's invocation for `policy` (TS
    /// `confine`) — the configured `runner_command` when present (the
    /// operator's assertion, no probe), else the platform chain's runner
    /// speaking its own profile dialect.
    ///
    /// # Errors
    ///
    /// The fail-closed `SANDBOX_UNAVAILABLE` error when the platform has no
    /// usable runner; `SANDBOX_INVALID_ROOT` when a `workspace-write` extra
    /// root cannot be enforced; `Aborted` when the call is already cancelled.
    pub async fn confine(
        &self,
        argv: &[String],
        policy: &SandboxPolicy,
        cancel: Option<&CancelToken>,
    ) -> Result<ConfinedArgv, SandboxError> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(SandboxError::Aborted);
        }
        if let Some(runner_command) = &self.runner_command {
            let mut wrapped = runner_command.clone();
            wrapped.extend(bwrap_profile_args(policy)?);
            wrapped.push("--".to_string());
            wrapped.extend(argv.iter().cloned());
            return Ok(ConfinedArgv {
                argv: wrapped,
                enforcement: SandboxEnforcement::Full,
                denial_signatures: runner_command_denial_signatures(),
                runner_failure_rules: vec![RunnerFailureRule {
                    allowed_exit_codes: None,
                    fatal_signatures: self.runner_failure_signatures.clone(),
                    informational_lines: None,
                }],
            });
        }
        let (runner, enforcement) = self.selected_runner(policy.mode).await?;
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(SandboxError::Aborted);
        }
        let mut wrapped = self.runner_argv(runner, policy)?;
        wrapped.push("--".to_string());
        wrapped.extend(argv.iter().cloned());
        Ok(ConfinedArgv {
            argv: wrapped,
            enforcement,
            denial_signatures: denial_signatures(runner),
            runner_failure_rules: runner_failure_rules(runner),
        })
    }

    /// Resolve the platform runner once, including concurrent callers. An
    /// unavailable runner gives the same denial until the provider restarts.
    async fn selected_runner(
        &self,
        mode: ConfinedSandboxMode,
    ) -> Result<(Runner, SandboxEnforcement), SandboxError> {
        let verdict = self
            .selected
            .get_or_try_init(|| async {
                let internals = self.internals.clone();
                let timeout = self.probe_timeout;
                tokio::task::spawn_blocking(move || chain_verdict(&internals, timeout))
                    .await
                    .map_err(|error| {
                        SandboxError::unavailable(
                            mode,
                            Some(format!("the runner probe task failed: {error}")),
                        )
                    })
            })
            .await?;
        match *verdict {
            ChainVerdict::Selected(runner, enforcement) => Ok((runner, enforcement)),
            ChainVerdict::Unavailable => Err(SandboxError::unavailable(mode, None)),
        }
    }

    /// The selected rung's runner invocation (program + profile arguments)
    /// for one policy.
    fn runner_argv(
        &self,
        runner: Runner,
        policy: &SandboxPolicy,
    ) -> Result<Vec<String>, SandboxError> {
        match runner {
            Runner::Bwrap => bwrap_runner_argv(policy),
            Runner::Landlock => {
                let launcher = self.internals.landlock_launcher.clone().ok_or_else(|| {
                    // Unreachable: the Landlock rung is only selected by a
                    // probe that required a launcher. Fail closed anyway.
                    SandboxError::unavailable(policy.mode, None)
                })?;
                let mut argv = vec![launcher.display().to_string()];
                argv.extend(landlock_profile_args(policy)?);
                Ok(argv)
            }
            Runner::Seatbelt => {
                let exec = self
                    .internals
                    .seatbelt_exec
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("sandbox-exec"));
                let mut argv = vec![exec.display().to_string()];
                argv.extend(seatbelt_profile_args(policy)?);
                Ok(argv)
            }
            Runner::WindowsAcl => {
                let runner = windows_runner_path().ok_or_else(|| {
                    SandboxError::unavailable(
                        policy.mode,
                        Some("Windows ACL launcher is absent".into()),
                    )
                })?;
                let workspace = policy.workspace_root.canonicalize().map_err(|error| {
                    SandboxError::invalid_root(
                        policy.workspace_root.display().to_string(),
                        error.to_string(),
                        "sandbox workspace",
                    )
                })?;
                if !workspace.is_dir() || workspace != policy.workspace_root {
                    return Err(SandboxError::invalid_root(
                        policy.workspace_root.display().to_string(),
                        "expected a physical directory",
                        "sandbox workspace",
                    ));
                }
                let runner = runner.to_str().ok_or_else(|| {
                    SandboxError::unavailable(
                        policy.mode,
                        Some("Windows ACL launcher path must be Unicode".into()),
                    )
                })?;
                let workspace = workspace.to_str().ok_or_else(|| {
                    SandboxError::invalid_root(
                        policy.workspace_root.display().to_string(),
                        "expected a Unicode directory path",
                        "sandbox workspace",
                    )
                })?;
                let mut argv = vec![
                    runner.to_owned(),
                    "--workspace".into(),
                    workspace.to_owned(),
                    "--mode".into(),
                    match policy.mode {
                        ConfinedSandboxMode::ReadOnly => "read-only",
                        ConfinedSandboxMode::WorkspaceWrite => "workspace-write",
                    }
                    .into(),
                ];
                if policy.mode == ConfinedSandboxMode::WorkspaceWrite {
                    for root in policy.additional_writable_roots.as_deref().unwrap_or(&[]) {
                        let physical = root.canonicalize().map_err(|error| {
                            SandboxError::invalid_root(
                                root.display().to_string(),
                                error.to_string(),
                                "additional writable directory",
                            )
                        })?;
                        if !physical.is_dir() || &physical != root {
                            return Err(SandboxError::invalid_root(
                                root.display().to_string(),
                                "expected a physical directory",
                                "additional writable directory",
                            ));
                        }
                        let physical = physical.to_str().ok_or_else(|| {
                            SandboxError::invalid_root(
                                root.display().to_string(),
                                "expected a Unicode directory path",
                                "additional writable directory",
                            )
                        })?;
                        argv.extend(["--root".into(), physical.to_owned()]);
                    }
                }
                Ok(argv)
            }
        }
    }
}

#[async_trait::async_trait]
impl SandboxProvider for LocalSandboxProvider {
    async fn confine(
        &self,
        argv: &[String],
        policy: &SandboxPolicy,
        cancel: Option<&CancelToken>,
    ) -> Result<ConfinedArgv, SandboxError> {
        LocalSandboxProvider::confine(self, argv, policy, cancel).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::error::SANDBOX_UNAVAILABLE;
    use crate::policy::SandboxPolicy;

    const RO_ROOT: &str = env!("CARGO_MANIFEST_DIR");

    fn policy(mode: ConfinedSandboxMode) -> SandboxPolicy {
        SandboxPolicy {
            mode,
            workspace_root: PathBuf::from(RO_ROOT),
            additional_writable_roots: None,
            session_id: None,
        }
    }

    fn argv(command: &[&str]) -> Vec<String> {
        command.iter().map(|part| (*part).to_string()).collect()
    }

    static BWRAP_PROBES: AtomicUsize = AtomicUsize::new(0);
    static LANDLOCK_PROBES: AtomicUsize = AtomicUsize::new(0);
    static SEATBELT_PROBES: AtomicUsize = AtomicUsize::new(0);
    static PROBE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn reset_counters() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = PROBE_TESTS.lock().await;
        BWRAP_PROBES.store(0, Ordering::SeqCst);
        LANDLOCK_PROBES.store(0, Ordering::SeqCst);
        SEATBELT_PROBES.store(0, Ordering::SeqCst);
        guard
    }

    fn bwrap_yes() -> bool {
        BWRAP_PROBES.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn bwrap_no() -> bool {
        BWRAP_PROBES.fetch_add(1, Ordering::SeqCst);
        false
    }
    fn landlock_full(_launcher: &Path) -> ProbeVerdict {
        LANDLOCK_PROBES.fetch_add(1, Ordering::SeqCst);
        ProbeVerdict::Full
    }
    fn landlock_unusable(_launcher: &Path) -> ProbeVerdict {
        LANDLOCK_PROBES.fetch_add(1, Ordering::SeqCst);
        ProbeVerdict::Unusable
    }
    fn seatbelt_yes(_exec: &Path) -> bool {
        SEATBELT_PROBES.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn provider(config: LocalSandboxConfig, internals: SandboxInternals) -> LocalSandboxProvider {
        let mut provider = LocalSandboxProvider::new(config).expect("config mounts");
        // `internals` is a pub field assigned after construction in TS; the
        // Rust port replaces the whole struct.
        provider.internals = internals;
        provider
    }

    #[test]
    fn config_requires_paired_runner_fields_and_usable_signatures() {
        let error = LocalSandboxProvider::new(LocalSandboxConfig {
            runner_command: vec!["fake-runner".to_string()],
            ..LocalSandboxConfig::default()
        })
        .expect_err("rejected");
        assert!(
            error
                .to_string()
                .contains("runnerCommand requires at least one runnerFailureSignatures entry")
        );

        let error = LocalSandboxProvider::new(LocalSandboxConfig {
            runner_failure_signatures: vec!["profile rejected".to_string()],
            ..LocalSandboxConfig::default()
        })
        .expect_err("rejected");
        assert!(
            error
                .to_string()
                .contains("runnerFailureSignatures requires runnerCommand")
        );

        for signature in ["  ", "fatal\ncontinued", "fatal\rcontinued"] {
            let error = LocalSandboxProvider::new(LocalSandboxConfig {
                runner_command: vec!["fake-runner".to_string()],
                runner_failure_signatures: vec![signature.to_string()],
                ..LocalSandboxConfig::default()
            })
            .expect_err("rejected");
            assert!(
                error.to_string().contains(
                    "runnerFailureSignatures entries must be non-empty single-line strings"
                )
            );
        }
    }

    #[test]
    fn config_rejects_a_zero_probe_timeout() {
        let error = LocalSandboxProvider::new(LocalSandboxConfig {
            probe_timeout: Duration::ZERO,
            ..LocalSandboxConfig::default()
        })
        .expect_err("rejected");
        assert!(
            error
                .to_string()
                .contains("probeTimeoutMs must be a positive finite number")
        );
    }

    #[tokio::test]
    async fn a_configured_runner_skips_the_chain_and_asserts_full_enforcement() {
        let _guard = reset_counters().await;
        let provider = provider(
            LocalSandboxConfig {
                runner_command: argv(&["fake-runner", "--flag"]),
                runner_failure_signatures: vec!["fake-runner: profile rejected".to_string()],
                ..LocalSandboxConfig::default()
            },
            SandboxInternals {
                platform: Some(Platform::Linux),
                probe_bwrap: Some(bwrap_no),
                probe_landlock: Some(landlock_unusable),
                probe_seatbelt: Some(seatbelt_yes),
                ..SandboxInternals::default()
            },
        );
        let confined = provider
            .confine(
                &argv(&["bash", "-c", "echo hi"]),
                &policy(ConfinedSandboxMode::WorkspaceWrite),
                None,
            )
            .await
            .expect("confined");
        let mut expected = argv(&["fake-runner", "--flag"]);
        expected.extend(
            bwrap_profile_args(&policy(ConfinedSandboxMode::WorkspaceWrite)).expect("profile"),
        );
        expected.extend(argv(&["--", "bash", "-c", "echo hi"]));
        assert_eq!(confined.argv, expected);
        assert_eq!(confined.enforcement, SandboxEnforcement::Full);
        assert_eq!(
            confined.denial_signatures,
            ["read-only file system", "permission denied"]
        );
        assert_eq!(
            confined.runner_failure_rules,
            vec![RunnerFailureRule {
                allowed_exit_codes: None,
                fatal_signatures: vec!["fake-runner: profile rejected".to_string()],
                informational_lines: None,
            }]
        );
        assert_eq!(BWRAP_PROBES.load(Ordering::SeqCst), 0);
        assert_eq!(LANDLOCK_PROBES.load(Ordering::SeqCst), 0);
        assert_eq!(SEATBELT_PROBES.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_empty_runner_command_means_unconfigured() {
        let _guard = reset_counters().await;
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::Linux),
                probe_bwrap: Some(bwrap_no),
                probe_landlock: Some(landlock_unusable),
                ..SandboxInternals::default()
            },
        );
        let error = provider
            .confine(
                &argv(&["true"]),
                &policy(ConfinedSandboxMode::ReadOnly),
                None,
            )
            .await
            .expect_err("fails closed");
        assert_eq!(error.name(), "SandboxUnavailableError");
        assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
        assert_eq!(BWRAP_PROBES.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn linux_probes_bwrap() {
        let _guard = reset_counters().await;
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::Linux),
                probe_bwrap: Some(bwrap_yes),
                probe_landlock: Some(landlock_full),
                ..SandboxInternals::default()
            },
        );
        let confined = provider
            .confine(
                &argv(&["true"]),
                &policy(ConfinedSandboxMode::ReadOnly),
                None,
            )
            .await
            .expect("confined");
        let mut expected = vec![BWRAP_PROGRAM.to_string()];
        expected
            .extend(bwrap_profile_args(&policy(ConfinedSandboxMode::ReadOnly)).expect("profile"));
        expected.extend(argv(&["--", "true"]));
        assert_eq!(confined.argv, expected);
        assert_eq!(confined.enforcement, SandboxEnforcement::Full);
        assert_eq!(confined.denial_signatures, ["read-only file system"]);
        assert_eq!(confined.runner_failure_rules, bwrap_runner_failure_rules());
        assert_eq!(LANDLOCK_PROBES.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_landlock_probe_uses_its_own_dialect_when_selected() {
        let _guard = reset_counters().await;
        let launcher = PathBuf::from("/opt/launchers/landlock-run");
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::Linux),
                chain: Some(vec![Runner::Landlock]),
                probe_bwrap: Some(bwrap_no),
                probe_landlock: Some(landlock_full),
                landlock_launcher: Some(launcher.clone()),
                ..SandboxInternals::default()
            },
        );
        let confined = provider
            .confine(
                &argv(&["bash", "-c", "echo hi"]),
                &policy(ConfinedSandboxMode::WorkspaceWrite),
                None,
            )
            .await
            .expect("confined");
        let mut expected = vec![launcher.display().to_string()];
        expected.extend(
            landlock_profile_args(&policy(ConfinedSandboxMode::WorkspaceWrite)).expect("profile"),
        );
        expected.extend(argv(&["--", "bash", "-c", "echo hi"]));
        assert_eq!(confined.argv, expected);
        assert_eq!(confined.enforcement, SandboxEnforcement::Full);
        assert_eq!(confined.denial_signatures, ["permission denied"]);
        assert_eq!(
            confined.runner_failure_rules,
            landlock_runner_failure_rules()
        );
        assert_eq!(LANDLOCK_PROBES.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn linux_refuses_a_command_when_bwrap_is_unavailable() {
        let _guard = reset_counters().await;
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::Linux),
                probe_bwrap: Some(bwrap_no),
                probe_landlock: Some(landlock_full),
                landlock_launcher: Some(PathBuf::from("/opt/launchers/landlock-run")),
                ..SandboxInternals::default()
            },
        );
        let error = provider
            .confine(
                &argv(&["true"]),
                &policy(ConfinedSandboxMode::ReadOnly),
                None,
            )
            .await
            .expect_err("Linux requires a mount namespace");
        assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
        assert_eq!(LANDLOCK_PROBES.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn darwin_selects_its_sole_candidate_without_probing() {
        let _guard = reset_counters().await;
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::MacOS),
                ..SandboxInternals::default()
            },
        );
        let confined = provider
            .confine(
                &argv(&["true"]),
                &policy(ConfinedSandboxMode::ReadOnly),
                None,
            )
            .await
            .expect("confined");
        let mut expected = vec!["sandbox-exec".to_string()];
        expected.extend(
            seatbelt_profile_args(&policy(ConfinedSandboxMode::ReadOnly)).expect("profile"),
        );
        expected.extend(argv(&["--", "true"]));
        assert_eq!(confined.argv, expected);
        assert_eq!(confined.enforcement, SandboxEnforcement::Full);
        assert_eq!(confined.denial_signatures, ["operation not permitted"]);
        assert_eq!(
            confined.runner_failure_rules,
            seatbelt_runner_failure_rules()
        );
        assert_eq!(SEATBELT_PROBES.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_platform_with_no_chain_fails_closed_without_a_probe() {
        let _guard = reset_counters().await;
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::Other),
                probe_bwrap: Some(bwrap_yes),
                probe_landlock: Some(landlock_full),
                probe_seatbelt: Some(seatbelt_yes),
                ..SandboxInternals::default()
            },
        );
        let error = provider
            .confine(
                &argv(&["true"]),
                &policy(ConfinedSandboxMode::ReadOnly),
                None,
            )
            .await
            .expect_err("fails closed");
        assert_eq!(error.name(), "SandboxUnavailableError");
        assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
        assert_eq!(BWRAP_PROBES.load(Ordering::SeqCst), 0);
        assert_eq!(LANDLOCK_PROBES.load(Ordering::SeqCst), 0);
        assert_eq!(SEATBELT_PROBES.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_verdict_is_cached_for_the_provider_lifetime() {
        let _guard = reset_counters().await;
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::Linux),
                probe_bwrap: Some(bwrap_yes),
                ..SandboxInternals::default()
            },
        );
        let command = argv(&["true"]);
        let read_only = policy(ConfinedSandboxMode::ReadOnly);
        let workspace_write = policy(ConfinedSandboxMode::WorkspaceWrite);
        let (reader, writer) = tokio::join!(
            provider.confine(&command, &read_only, None),
            provider.confine(&command, &workspace_write, None),
        );
        reader.expect("read-only command confined");
        writer.expect("workspace command confined");
        assert_eq!(BWRAP_PROBES.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_unavailable_verdict_is_cached_too() {
        let _guard = reset_counters().await;
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::Linux),
                probe_bwrap: Some(bwrap_no),
                probe_landlock: Some(landlock_unusable),
                ..SandboxInternals::default()
            },
        );
        for _ in 0..2 {
            let error = provider
                .confine(
                    &argv(&["true"]),
                    &policy(ConfinedSandboxMode::ReadOnly),
                    None,
                )
                .await
                .expect_err("fails closed");
            assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
        }
        assert_eq!(BWRAP_PROBES.load(Ordering::SeqCst), 1);
        assert_eq!(LANDLOCK_PROBES.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_multi_rung_chain_probes_a_seatbelt_rung_like_any_other() {
        let _guard = reset_counters().await;
        let exec = PathBuf::from("/opt/fake/sandbox-exec");
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                chain: Some(vec![Runner::Bwrap, Runner::Seatbelt]),
                probe_bwrap: Some(bwrap_no),
                probe_seatbelt: Some(seatbelt_yes),
                seatbelt_exec: Some(exec.clone()),
                ..SandboxInternals::default()
            },
        );
        let confined = provider
            .confine(
                &argv(&["true"]),
                &policy(ConfinedSandboxMode::ReadOnly),
                None,
            )
            .await
            .expect("confined");
        assert_eq!(confined.argv[0], exec.display().to_string());
        assert_eq!(confined.enforcement, SandboxEnforcement::Full);
        assert_eq!(BWRAP_PROBES.load(Ordering::SeqCst), 1);
        assert_eq!(SEATBELT_PROBES.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_landlock_rung_without_a_launcher_probes_unusable() {
        let _guard = reset_counters().await;
        // No launcher configured and none injected: the rung cannot be
        // trusted, so a Linux host without bwrap fails closed.
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::Linux),
                probe_bwrap: Some(bwrap_no),
                ..SandboxInternals::default()
            },
        );
        let error = provider
            .confine(
                &argv(&["true"]),
                &policy(ConfinedSandboxMode::ReadOnly),
                None,
            )
            .await
            .expect_err("fails closed");
        assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
    }

    #[tokio::test]
    async fn a_cancelled_call_is_refused_before_any_probe() {
        let _guard = reset_counters().await;
        let token = CancelToken::new();
        token.cancel();
        let provider = provider(
            LocalSandboxConfig::default(),
            SandboxInternals {
                platform: Some(Platform::Linux),
                probe_bwrap: Some(bwrap_yes),
                ..SandboxInternals::default()
            },
        );
        let error = provider
            .confine(
                &argv(&["true"]),
                &policy(ConfinedSandboxMode::ReadOnly),
                Some(&token),
            )
            .await
            .expect_err("aborted");
        assert!(matches!(error, SandboxError::Aborted));
        assert_eq!(BWRAP_PROBES.load(Ordering::SeqCst), 0);
    }
}
