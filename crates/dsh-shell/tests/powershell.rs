//! Native Windows qualification of the PowerShell tool and process ownership.

#![cfg(windows)]

use dsh_protocol::{events::SandboxMode, ids::ToolCallId};
use dsh_shell::ShellTools;
use dsh_tools::{ToolExecutionInput, ToolExecutionResult, ToolPipeline, ToolRegistry};
use serde_json::{Value, json};

async fn run(registry: &ToolRegistry, command: &str, extra: Value) -> ToolExecutionResult {
    let mut args = json!({"command": command, "description": "Run a PowerShell fixture"});
    args.as_object_mut()
        .expect("tool args")
        .extend(extra.as_object().expect("extra args").clone());
    ToolPipeline::new(registry)
        .run(ToolExecutionInput::new(
            ToolCallId::new("power-shell-fixture"),
            "pwsh",
            args,
        ))
        .await
}

#[tokio::test]
async fn each_command_has_a_fresh_process_and_native_working_directory() {
    let workspace = tempfile::tempdir().expect("workspace");
    let nested = workspace.path().join("nested directory");
    std::fs::create_dir(&nested).expect("nested directory");
    let tools = ShellTools::new(workspace.path()).expect("shell tools");
    let registry = ToolRegistry::new();
    let _tools = tools
        .register(
            &registry,
            None,
            workspace.path(),
            SandboxMode::DangerFullAccess,
            None,
        )
        .expect("tools registered");
    let result = run(
        &registry,
        "$env:DSH89_PWSH_TEST = 'attached'; \
         [IO.File]::WriteAllText('fixture.txt', 'проверка'); \
         Write-Output 'проверка'; [Console]::Error.WriteLine('warning'); exit 7",
        json!({"workdir":"nested directory"}),
    )
    .await;
    let value = result.value().expect("command result");
    assert_eq!(value["exitCode"], 7);
    assert_eq!(value["stdout"]["text"].as_str().unwrap().trim(), "проверка");
    assert_eq!(value["stderr"]["text"].as_str().unwrap().trim(), "warning");
    assert_eq!(
        std::fs::read_to_string(nested.join("fixture.txt")).expect("file in requested directory"),
        "проверка"
    );
    let next = run(
        &registry,
        "if ($env:DSH89_PWSH_TEST -or (Test-Path fixture.txt)) { exit 8 }; \
         Write-Output 'fresh shell'",
        json!({}),
    )
    .await;
    let value = next.value().expect("next command result");
    assert_eq!(value["exitCode"], 0);
    assert_eq!(
        value["stdout"]["text"].as_str().unwrap().trim(),
        "fresh shell"
    );
}

#[tokio::test]
async fn timeout_reaps_child_processes_and_keeps_partial_output() {
    let workspace = tempfile::tempdir().expect("workspace");
    let tools = ShellTools::new(workspace.path()).expect("shell tools");
    let registry = ToolRegistry::new();
    let _tools = tools
        .register(
            &registry,
            None,
            workspace.path(),
            SandboxMode::DangerFullAccess,
            None,
        )
        .expect("tools registered");
    let result = run(
        &registry,
        "$child = Start-Process -FilePath (Get-Process -Id $PID).Path \
         -ArgumentList '-NoLogo -NoProfile -NonInteractive -Command Start-Sleep -Seconds 30' \
         -NoNewWindow -PassThru; Write-Output $child.Id; $child.WaitForExit()",
        json!({"timeoutMs":4000}),
    )
    .await;
    let value = result.value().expect("timeout result");
    assert_eq!(value["timedOut"], true);
    let child: u32 = value["stdout"]["text"]
        .as_str()
        .expect("partial stdout")
        .trim()
        .parse()
        .expect("owned child PID");
    let next = run(
        &registry,
        &format!("if (Get-Process -Id {child} -ErrorAction SilentlyContinue) {{ exit 8 }}"),
        json!({}),
    )
    .await;
    assert_eq!(next.value().expect("verification result")["exitCode"], 0);
}

#[tokio::test]
async fn restricted_modes_refuse_before_command_execution() {
    let workspace = tempfile::tempdir().expect("workspace");
    let tools = ShellTools::new(workspace.path()).expect("shell tools");
    let registry = ToolRegistry::new();
    for mode in [SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite] {
        let _tools = tools
            .register(&registry, None, workspace.path(), mode, None)
            .expect("tools registered");
        let result = run(
            &registry,
            "Set-Content -LiteralPath 'must-not-exist' -Value unsafe",
            json!({}),
        )
        .await;
        assert_eq!(
            result.error_info().expect("sandbox refusal").code,
            "SANDBOX_UNAVAILABLE",
        );
        assert!(!workspace.path().join("must-not-exist").exists());
    }
}
