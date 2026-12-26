//! Integration tests of `LocalSandboxProvider` through the real `confine()`
//! path with REAL spawned probes: fake `landlock-run` / `sandbox-exec`
//! scripts pin the launcher CLI contract (probe-report parsing, exit codes,
//! probe timeout) exactly as the TS `local.spec.ts` default-probe suites do.
//!
//! These tests spawn `/bin/sh` scripts and run only on unix hosts (the fleet
//! gate container is Linux).

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dsh_sandbox::local::{
    BWRAP_PROGRAM, LAUNCHER_FAILURE_EXIT, LocalSandboxConfig, LocalSandboxProvider, Platform,
    Runner, SandboxInternals,
};
use dsh_sandbox::{
    ConfinedSandboxMode, SANDBOX_UNAVAILABLE, SandboxEnforcement, SandboxError, SandboxPolicy,
};

static BWRAP_PROBES: AtomicUsize = AtomicUsize::new(0);

fn bwrap_no() -> bool {
    BWRAP_PROBES.fetch_add(1, Ordering::SeqCst);
    false
}

fn policy() -> SandboxPolicy {
    SandboxPolicy {
        mode: ConfinedSandboxMode::ReadOnly,
        workspace_root: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
        additional_writable_roots: None,
        session_id: None,
    }
}

fn argv(command: &[&str]) -> Vec<String> {
    command.iter().map(|part| (*part).to_string()).collect()
}

fn provider(internals: SandboxInternals) -> LocalSandboxProvider {
    let mut provider =
        LocalSandboxProvider::new(LocalSandboxConfig::default()).expect("config mounts");
    provider.internals = internals;
    provider
}

/// Write an executable fake `landlock-run` that answers `--probe` with
/// `report` and refuses everything else with the launcher failure exit.
fn fake_launcher(dir: &Path, report: &str) -> PathBuf {
    let launcher = dir.join("landlock-run");
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--probe\" ]; then echo \"{report}\"; exit 0; fi\nexit {LAUNCHER_FAILURE_EXIT}\n"
        ),
    )
    .expect("write launcher");
    std::fs::set_permissions(
        &launcher,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("chmod");
    launcher
}

/// Write an executable fake `sandbox-exec` that exits `status` for any
/// invocation.
fn fake_seatbelt_exec(dir: &Path, status: i32) -> PathBuf {
    let exec = dir.join("sandbox-exec");
    std::fs::write(&exec, format!("#!/bin/sh\nexit {status}\n")).expect("write exec");
    std::fs::set_permissions(&exec, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("chmod");
    exec
}

#[tokio::test]
async fn the_default_landlock_probe_parses_a_fully_enforced_report() {
    let dir = tempfile::tempdir().expect("tempdir");
    let launcher = fake_launcher(dir.path(), "landlock: fully enforced");
    let provider = provider(SandboxInternals {
        chain: Some(vec![Runner::Landlock]),
        landlock_launcher: Some(launcher),
        ..SandboxInternals::default()
    });
    let confined = provider
        .confine(&argv(&["true"]), &policy(), None)
        .await
        .expect("confined");
    assert_eq!(confined.enforcement, SandboxEnforcement::Full);
}

#[tokio::test]
async fn the_default_landlock_probe_parses_a_partial_report() {
    let dir = tempfile::tempdir().expect("tempdir");
    let launcher = fake_launcher(dir.path(), "landlock: partially enforced (older ABI)");
    let provider = provider(SandboxInternals {
        chain: Some(vec![Runner::Landlock]),
        landlock_launcher: Some(launcher),
        ..SandboxInternals::default()
    });
    let confined = provider
        .confine(&argv(&["true"]), &policy(), None)
        .await
        .expect("confined");
    assert_eq!(confined.enforcement, SandboxEnforcement::Partial);
}

#[tokio::test]
async fn a_failing_launcher_probes_unusable_and_the_chain_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let launcher = dir.path().join("landlock-run");
    std::fs::write(
        &launcher,
        format!("#!/bin/sh\nexit {LAUNCHER_FAILURE_EXIT}\n"),
    )
    .expect("write launcher");
    std::fs::set_permissions(
        &launcher,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("chmod");
    let provider = provider(SandboxInternals {
        chain: Some(vec![Runner::Landlock]),
        landlock_launcher: Some(launcher),
        ..SandboxInternals::default()
    });
    let error = provider
        .confine(&argv(&["true"]), &policy(), None)
        .await
        .expect_err("fails closed");
    assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_probe_timeout_bounds_the_default_landlock_probe() {
    // The same 1s launcher reads usable under a generous budget and unusable
    // under a 250ms one — the config demonstrably reaches the probe spawn.
    let dir = tempfile::tempdir().expect("tempdir");
    let launcher = dir.path().join("landlock-run");
    std::fs::write(
        &launcher,
        "#!/bin/sh\nsleep 1\necho \"landlock: fully enforced\"\nexit 0\n",
    )
    .expect("write launcher");
    std::fs::set_permissions(
        &launcher,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("chmod");

    let patient = {
        let mut provider = LocalSandboxProvider::new(LocalSandboxConfig {
            probe_timeout: Duration::from_millis(15_000),
            ..LocalSandboxConfig::default()
        })
        .expect("config mounts");
        provider.internals = SandboxInternals {
            chain: Some(vec![Runner::Landlock]),
            landlock_launcher: Some(launcher.clone()),
            ..SandboxInternals::default()
        };
        provider
    };
    let confined = patient
        .confine(&argv(&["true"]), &policy(), None)
        .await
        .expect("confined");
    assert_eq!(confined.enforcement, SandboxEnforcement::Full);

    let impatient = {
        let mut provider = LocalSandboxProvider::new(LocalSandboxConfig {
            probe_timeout: Duration::from_millis(250),
            ..LocalSandboxConfig::default()
        })
        .expect("config mounts");
        provider.internals = SandboxInternals {
            chain: Some(vec![Runner::Landlock]),
            landlock_launcher: Some(launcher),
            ..SandboxInternals::default()
        };
        provider
    };
    let error = impatient
        .confine(&argv(&["true"]), &policy(), None)
        .await
        .expect_err("fails closed");
    assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
}

#[tokio::test]
async fn the_default_seatbelt_probe_selects_a_working_executable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let exec = fake_seatbelt_exec(dir.path(), 0);
    let provider = provider(SandboxInternals {
        chain: Some(vec![
            dsh_sandbox::local::Runner::Bwrap,
            dsh_sandbox::local::Runner::Seatbelt,
        ]),
        probe_bwrap: Some(bwrap_no),
        seatbelt_exec: Some(exec.clone()),
        ..SandboxInternals::default()
    });
    let confined = provider
        .confine(&argv(&["true"]), &policy(), None)
        .await
        .expect("confined");
    assert_eq!(confined.argv[0], exec.display().to_string());
    assert_eq!(confined.enforcement, SandboxEnforcement::Full);
    assert_eq!(confined.denial_signatures, ["operation not permitted"]);
}

#[tokio::test]
async fn the_default_seatbelt_probe_reads_a_failing_executable_as_unusable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let exec = fake_seatbelt_exec(dir.path(), 1);
    let provider = provider(SandboxInternals {
        chain: Some(vec![
            dsh_sandbox::local::Runner::Bwrap,
            dsh_sandbox::local::Runner::Seatbelt,
        ]),
        probe_bwrap: Some(bwrap_no),
        seatbelt_exec: Some(exec),
        ..SandboxInternals::default()
    });
    let error = provider
        .confine(&argv(&["true"]), &policy(), None)
        .await
        .expect_err("fails closed");
    assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
}

#[tokio::test]
async fn the_real_linux_chain_probes_or_fails_closed() {
    // The real Bubblewrap binary decides availability in the current kernel.
    let provider = provider(SandboxInternals {
        platform: Some(Platform::Linux),
        ..SandboxInternals::default()
    });
    match provider.confine(&argv(&["true"]), &policy(), None).await {
        Ok(confined) => assert_eq!(confined.argv[0], BWRAP_PROGRAM),
        Err(error) => {
            assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
            println!(
                "Bubblewrap was refused by this environment: {}",
                error.code()
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires Bubblewrap and Linux user namespaces"]
async fn linux_bubblewrap_isolates_directory_grants() {
    let fixture = tempfile::tempdir().expect("fixture");
    let root = fixture.path().canonicalize().expect("physical fixture");
    let workspace = root.join("workspace");
    let journals = root.join("journals");
    let extra = root.join("extra");
    for path in [&workspace, &journals, &extra] {
        std::fs::create_dir(path).expect("fixture directory");
    }
    let private_record = journals.join("private.jsonl");
    std::fs::write(&private_record, b"private test record").expect("private fixture");
    std::fs::write(workspace.join("input"), b"workspace input").expect("workspace fixture");
    let provider = provider(SandboxInternals::default());

    for mode in [
        ConfinedSandboxMode::ReadOnly,
        ConfinedSandboxMode::WorkspaceWrite,
    ] {
        let script = match mode {
            ConfinedSandboxMode::ReadOnly => {
                r#"
                set -eu
                test "$(cat ./input)" = 'workspace input'
                test ! -e "$1"
                test ! -e "$2"
                if touch ./output || touch "$1"; then exit 1; fi
            "#
            }
            ConfinedSandboxMode::WorkspaceWrite => {
                r#"
                set -eu
                test "$(cat ./input)" = 'workspace input'
                test ! -e "$1"
                if touch "$1"; then exit 1; fi
                printf 'workspace output' > ./output
                printf 'extra output' > "$2"/output
                mkdir "$3"
            "#
            }
        };
        let fixture_id = root.file_name().expect("fixture name").to_string_lossy();
        let ephemeral = format!("/tmp/pdlc89-{fixture_id}");
        let confined = provider
            .confine(
                &argv(&[
                    "/bin/sh",
                    "-c",
                    script,
                    "--",
                    private_record.to_str().expect("private path"),
                    extra.to_str().expect("extra path"),
                    &ephemeral,
                ]),
                &SandboxPolicy {
                    mode,
                    workspace_root: workspace.clone(),
                    additional_writable_roots: Some(vec![extra.clone()]),
                    session_id: None,
                },
                None,
            )
            .await
            .expect("functional Bubblewrap runner");
        let output = std::process::Command::new(&confined.argv[0])
            .args(&confined.argv[1..])
            .output()
            .expect("spawn Bubblewrap");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!Path::new(&ephemeral).exists());
        assert_eq!(
            std::fs::read(&private_record).expect("private data"),
            b"private test record"
        );
        assert_eq!(
            workspace.join("output").exists(),
            mode == ConfinedSandboxMode::WorkspaceWrite
        );
        assert_eq!(
            extra.join("output").exists(),
            mode == ConfinedSandboxMode::WorkspaceWrite
        );
    }
}

#[tokio::test]
async fn the_real_platform_chain_walks_or_fails_closed() {
    let provider = provider(SandboxInternals::default());
    match provider.confine(&argv(&["true"]), &policy(), None).await {
        Ok(confined) => assert!(!confined.argv.is_empty()),
        Err(error) => {
            assert_eq!(error.name(), "SandboxUnavailableError");
            assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
        }
    }
}

#[tokio::test]
async fn a_sole_landlock_candidate_reports_its_wrap_after_probe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let launcher = fake_launcher(dir.path(), "landlock: fully enforced");
    let provider = provider(SandboxInternals {
        chain: Some(vec![Runner::Landlock]),
        landlock_launcher: Some(launcher.clone()),
        ..SandboxInternals::default()
    });
    let confined = provider
        .confine(&argv(&["true"]), &policy(), None)
        .await
        .expect("confined");
    assert_eq!(confined.argv[0], launcher.display().to_string());
    assert_eq!(confined.enforcement, SandboxEnforcement::Full);
}

/// `SandboxError` stays `Send`-safe across the async boundary (the provider
/// hands it through `spawn_blocking`).
#[test]
fn sandbox_error_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<SandboxError>();
}
