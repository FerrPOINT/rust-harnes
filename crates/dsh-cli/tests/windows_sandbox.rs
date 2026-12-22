#![cfg(windows)]

use std::path::Path;
use std::process::{Command, Output};

fn literal(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

fn run(workspace: &Path, mode: &str, script: &str) -> Output {
    let runner = std::env::var_os("DSH_WINDOWS_SANDBOX_RUNNER")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_dsh-windows-sandbox-run").into());
    Command::new(runner)
        .args([
            "--workspace",
            workspace.to_str().expect("Unicode workspace"),
            "--mode",
            mode,
            "--",
            "pwsh.exe",
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .output()
        .expect("runner starts")
}

#[test]
fn restricted_token_enforces_workspace_and_read_only() {
    let fixture = tempfile::tempdir().expect("fixture");
    let workspace = fixture.path().join("workspace");
    std::fs::create_dir(&workspace).expect("workspace");
    let inside = workspace.join("inside.txt");
    let outside = fixture.path().join("outside.txt");
    let attempt = |path: &Path| {
        format!(
            "$ErrorActionPreference = 'Stop'; try {{ [IO.File]::WriteAllText({}, 'written'); exit 7 }} catch {{ exit 0 }}",
            literal(path)
        )
    };
    let read = run(&workspace, "read-only", &attempt(&inside));
    assert_eq!(
        read.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert!(!inside.exists());
    let write = run(&workspace, "workspace-write", &attempt(&inside));
    assert_eq!(
        write.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&write.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&inside).expect("written file"),
        "written"
    );
    let denied = run(&workspace, "workspace-write", &attempt(&outside));
    assert_eq!(
        denied.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&denied.stderr)
    );
    assert!(!outside.exists());
    let downgrade = run(&workspace, "read-only", &attempt(&inside));
    assert_eq!(
        downgrade.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&downgrade.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&inside).expect("unchanged"),
        "written"
    );
}

#[test]
fn invalid_policy_never_launches_the_command() {
    let fixture = tempfile::tempdir().expect("fixture");
    let output = run(fixture.path(), "unknown", "exit 0");
    assert_eq!(output.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&output.stderr).contains("windows-acl-run:"));
}

#[test]
fn workspace_write_removes_its_private_temp_after_exit() {
    let fixture = tempfile::tempdir().expect("fixture");
    let workspace = fixture.path().join("workspace");
    std::fs::create_dir(&workspace).expect("workspace");
    let output = run(&workspace, "workspace-write", "[Console]::Write($env:TEMP)");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let temp = String::from_utf8(output.stdout).expect("UTF-8 temp path");
    assert!(!temp.is_empty());
    assert!(!Path::new(&temp).exists(), "private temp was not removed");
}
