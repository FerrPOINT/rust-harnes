//! Behavioral tests of the `bash` tool against a real bash inside the
//! container: persistent state, exit codes, stderr sections, timeouts,
//! executor-level spill, and the argument contract. These tests run shell
//! commands and require a Linux environment with `bash` (the cargo container).

#![cfg(not(windows))]

use dsh_protocol::events::SandboxMode;
use dsh_protocol::ids::ToolCallId;
use dsh_shell::{ShellTools, ShellToolsConfig};
use dsh_tools::{ToolExecutionInput, ToolExecutionResult, ToolPipeline, ToolRegistry};
use serde_json::Value;

/// A fresh workspace with the `bash` tool registered under `config`.
struct Rig {
    workspace: tempfile::TempDir,
    registry: ToolRegistry,
    _registrations: Vec<dsh_tools::Registration>,
}

impl Rig {
    fn new(config: ShellToolsConfig) -> Self {
        let workspace = tempfile::tempdir().expect("workspace tempdir");
        let registry = ToolRegistry::new();
        let tools = ShellTools::with_config(workspace.path(), config).expect("shell tools");
        let registrations = tools
            .register(
                &registry,
                None,
                workspace.path(),
                SandboxMode::DangerFullAccess,
                None,
            )
            .expect("registrations");
        Self {
            workspace,
            registry,
            _registrations: registrations,
        }
    }

    fn root_display(&self) -> String {
        self.workspace
            .path()
            .canonicalize()
            .expect("canonical")
            .to_string_lossy()
            .replace('\\', "/")
    }

    async fn run(&self, call_id: &str, args: Value) -> ToolExecutionResult {
        ToolPipeline::new(&self.registry)
            .run(ToolExecutionInput::new(
                ToolCallId::new(call_id),
                "bash",
                args,
            ))
            .await
    }

    async fn run_text(&self, call_id: &str, args: Value) -> String {
        let result = self.run(call_id, args).await;
        let blocks = result.content();
        assert_eq!(blocks.len(), 1, "one text block");
        match &blocks[0] {
            dsh_protocol::message::ContentBlock::Text { text } => text.clone(),
            other => panic!("expected a text block, got {other:?}"),
        }
    }
}

fn call(command: &str) -> Value {
    serde_json::json!({"command": command, "description": "Run a test command"})
}

#[tokio::test]
async fn narrowed_permissions_discard_the_previous_shell() {
    let workspace = tempfile::tempdir().expect("workspace");
    let tools = ShellTools::new(workspace.path()).expect("tools");
    let registry = ToolRegistry::new();
    let run = |id, command| ToolExecutionInput::new(ToolCallId::new(id), "bash", call(command));

    let previous = tools
        .register(
            &registry,
            None,
            workspace.path(),
            SandboxMode::DangerFullAccess,
            None,
        )
        .expect("full access");
    #[cfg(unix)]
    let initial_command = "printf original > granted.txt; \
        ( for ((i=0; i<100; i++)); do \
            if [[ -f release ]]; then printf late > late.txt; break; fi; sleep 0.02; \
        done ) </dev/null >/dev/null 2>&1 &";
    #[cfg(not(unix))]
    let initial_command = "printf original > granted.txt";
    let result = ToolPipeline::new(&registry)
        .run(run("before", initial_command))
        .await;
    assert_eq!(result.value().expect("full-access result")["exitCode"], 0);
    drop(previous);

    let _current = tools
        .register(
            &registry,
            None,
            workspace.path(),
            SandboxMode::ReadOnly,
            None,
        )
        .expect("read-only access");
    let result = ToolPipeline::new(&registry)
        .run(run("after", "printf changed > granted.txt"))
        .await;
    if let Some(value) = result.value() {
        assert_eq!(value["exitCode"], 1);
    } else {
        assert_eq!(
            result.error_info().expect("sandbox error").code,
            "SANDBOX_UNAVAILABLE"
        );
    }
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("granted.txt")).expect("original fixture"),
        "original"
    );
    #[cfg(unix)]
    {
        std::fs::write(workspace.path().join("release"), b"").expect("release fixture");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(!workspace.path().join("late.txt").exists());
    }
}

#[tokio::test]
async fn large_stderr_is_drained_while_stdout_waits_for_completion() {
    let spill = tempfile::tempdir().expect("spill fixture");
    let rig = Rig::new(ShellToolsConfig {
        max_output_bytes: 32,
        spill_root: Some(spill.path().to_path_buf()),
        ..ShellToolsConfig::default()
    });
    let result = rig
        .run(
            "streams",
            call("head -c 262144 /dev/zero | tr '\\000' x >&2; printf complete"),
        )
        .await;
    let value = result.value().expect("stream result");
    assert_eq!(value["exitCode"], 0);
    assert_eq!(value["stdout"]["text"], "complete");
    assert_eq!(value["stderr"]["text"], "x".repeat(32));
    let path = value["stderr"]["spillPath"]
        .as_str()
        .expect("full stderr spill");
    assert_eq!(std::fs::metadata(path).expect("spill file").len(), 262144);
}

#[tokio::test]
async fn echo_round_trip() {
    let rig = Rig::new(ShellToolsConfig::default());
    let result = rig.run("c1", call("echo hi")).await;
    assert!(!result.is_error());
    let value = result.value().expect("success value");
    assert_eq!(value["exitCode"], 0);
    assert_eq!(value["stdout"]["text"], "hi\n");
    assert_eq!(value["cwd"], Value::from(rig.root_display()));
    let expected_meta = serde_json::json!({"cwd": rig.root_display()});
    assert_eq!(result.meta(), Some(&expected_meta));
}

#[test]
fn persistent_shell_uses_scrubbed_parent_environment() {
    const CHILD: &str = "SHELL_ENV_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let fixture = tempfile::tempdir().expect("environment fixture");
        let startup = fixture.path().join("startup.sh");
        std::fs::write(&startup, "export SHELL_ENV_TEST_STARTED=yes\n").expect("startup fixture");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "persistent_shell_uses_scrubbed_parent_environment",
            ])
            .env(CHILD, "yes")
            .env("DEEPSEEK_API_KEY", "synthetic-key")
            .env("shell_env_test_password", "synthetic-password")
            .env("SHELL_ENV_TEST_SECRET", "synthetic-secret")
            .env("SHELL_ENV_TEST_TOKEN", "synthetic-token")
            .env("dsh_shell_env_test_identity", "previous-session")
            .env("SHELL_ENV_TEST_PLAIN", "visible")
            .env("BASH_ENV", startup)
            .output()
            .expect("isolated test process");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            let rig = Rig::new(ShellToolsConfig::default());
            let output = rig
                .run_text("env", call(concat!(
                    "test -n \"$PATH\" && test \"$SHELL_ENV_TEST_PLAIN\" = visible && ",
                    "test -z \"${DEEPSEEK_API_KEY+x}${shell_env_test_password+x}",
                    "${SHELL_ENV_TEST_SECRET+x}${SHELL_ENV_TEST_TOKEN+x}",
                    "${dsh_shell_env_test_identity+x}${BASH_ENV+x}${SHELL_ENV_TEST_STARTED+x}\" && ",
                    "printf 'environment verified'"
                )))
                .await;
            assert_eq!(output, "environment verified");
        });
}

#[tokio::test]
async fn cwd_and_env_persist_across_calls() {
    let rig = Rig::new(ShellToolsConfig::default());
    std::fs::create_dir_all(rig.workspace.path().join("sub")).expect("subdir");

    rig.run_text("c1", call("cd sub && export DSH_TEST_VAR=hello"))
        .await;
    let pwd = rig.run_text("c2", call("pwd")).await;
    assert_eq!(pwd, format!("{}/sub\n", rig.root_display()));
    let echoed = rig.run_text("c3", call("echo $DSH_TEST_VAR")).await;
    assert_eq!(echoed, "hello\n");
}

#[tokio::test]
async fn explicit_workdir_changes_the_persistent_cwd() {
    let rig = Rig::new(ShellToolsConfig::default());
    std::fs::create_dir_all(rig.workspace.path().join("sub")).expect("subdir");

    let text = rig
        .run_text(
            "c1",
            serde_json::json!({
                "command": "pwd",
                "description": "Show the working directory",
                "workdir": "sub",
            }),
        )
        .await;
    assert_eq!(text, format!("{}/sub\n", rig.root_display()));
    // The cd persists: the next call without a workdir stays there.
    let pwd = rig.run_text("c2", call("pwd")).await;
    assert_eq!(pwd, format!("{}/sub\n", rig.root_display()));
}

#[tokio::test]
async fn stderr_is_a_marked_section() {
    let rig = Rig::new(ShellToolsConfig::default());
    let text = rig.run_text("c1", call("echo out; echo err >&2")).await;
    assert_eq!(text, "out\n[stderr]\nerr\n");
}

#[tokio::test]
async fn nonzero_exit_is_reported_not_errored() {
    let rig = Rig::new(ShellToolsConfig::default());
    let result = rig.run("c1", call("(exit 3)")).await;
    assert!(!result.is_error());
    let blocks = result.content();
    match &blocks[0] {
        dsh_protocol::message::ContentBlock::Text { text } => {
            assert_eq!(text, "(no output)\n[exit code: 3]");
        }
        other => panic!("expected a text block, got {other:?}"),
    }
}

#[tokio::test]
async fn timeout_kills_and_the_next_call_respawns() {
    let rig = Rig::new(ShellToolsConfig::default());
    let result = rig
        .run(
            "c1",
            serde_json::json!({
                "command": "echo before; sleep 30",
                "description": "Run a command that times out",
                "timeoutMs": 300,
            }),
        )
        .await;
    assert!(!result.is_error());
    let value = result.value().expect("success value");
    assert_eq!(value["timedOut"], true);
    assert_eq!(value["exitCode"], Value::Null);
    let blocks = result.content();
    match &blocks[0] {
        dsh_protocol::message::ContentBlock::Text { text } => {
            assert!(
                text.contains("[timed out after 300ms]"),
                "timeout marker in {text:?}"
            );
            assert!(text.contains("before"), "partial output in {text:?}");
        }
        other => panic!("expected a text block, got {other:?}"),
    }
    // The shell was killed; the next call starts a fresh one from the root.
    let text = rig.run_text("c2", call("pwd")).await;
    assert_eq!(text, format!("{}\n", rig.root_display()));
}

#[tokio::test]
async fn over_cap_output_spills_the_full_stream() {
    let spill = tempfile::tempdir().expect("spill tempdir");
    let rig = Rig::new(ShellToolsConfig {
        max_output_bytes: 64,
        spill_root: Some(spill.path().to_path_buf()),
        ..ShellToolsConfig::default()
    });
    let result = rig.run("c1", call("printf 'x%.0s' {1..200}")).await;
    assert!(!result.is_error());
    let value = result.value().expect("success value");
    assert_eq!(value["stdout"]["truncated"], true);
    let text = value["stdout"]["text"].as_str().expect("tail text");
    assert!(text.len() <= 64, "bounded tail, got {}", text.len());
    assert!(text.chars().all(|ch| ch == 'x'));
    let spill_path = value["stdout"]["spillPath"].as_str().expect("spill path");
    let complete = std::fs::read_to_string(spill_path).expect("spill file");
    assert_eq!(complete, "x".repeat(200));
    let blocks = result.content();
    match &blocks[0] {
        dsh_protocol::message::ContentBlock::Text { text } => {
            assert!(
                text.contains("[output truncated; full output: "),
                "truncation notice in {text:?}"
            );
        }
        other => panic!("expected a text block, got {other:?}"),
    }
}

#[tokio::test]
async fn retention_hook_replaces_over_budget_results() {
    let spill = tempfile::tempdir().expect("spill tempdir");
    let rig = Rig::new(ShellToolsConfig {
        spill_root: Some(spill.path().to_path_buf()),
        max_inline_tokens: Some(200),
        ..ShellToolsConfig::default()
    });
    let text = rig.run_text("c1", call("printf 'x%.0s' {1..2000}")).await;
    assert!(text.contains("\n\n[...]\n\n"), "gap in {text:?}");
    assert!(text.contains("(Omitted "), "notice in {text:?}");
    assert!(
        text.contains("Full formatted result stored at: "),
        "locator in {text:?}"
    );
    // The complete text was persisted verbatim.
    let files: Vec<_> = std::fs::read_dir(spill.path())
        .expect("spill dir")
        .collect::<Result<_, _>>()
        .expect("entries");
    assert_eq!(files.len(), 1, "one spill file");
    let complete = std::fs::read_to_string(files[0].path()).expect("spill content");
    assert_eq!(complete, "x".repeat(2000));
}

#[tokio::test]
async fn retention_hook_keeps_under_budget_results() {
    let rig = Rig::new(ShellToolsConfig {
        max_inline_tokens: Some(200),
        ..ShellToolsConfig::default()
    });
    let text = rig.run_text("c1", call("echo small")).await;
    assert_eq!(text, "small\n");
}

#[tokio::test]
async fn invalid_arguments_are_rejected_verbatim() {
    let rig = Rig::new(ShellToolsConfig::default());
    let cases: [(Value, &str); 4] = [
        (
            serde_json::json!({"command": "  ", "description": "d"}),
            "invalid command: expected a non-empty string",
        ),
        (
            serde_json::json!({"command": "echo hi", "description": " "}),
            "invalid description: expected a non-empty string",
        ),
        (
            serde_json::json!({"command": "echo hi", "description": "d", "timeoutMs": 0}),
            "invalid timeoutMs: expected a positive number, got 0",
        ),
        (
            serde_json::json!({"command": "echo hi", "description": "d", "sandbox_permissions": "danger-full-access"}),
            "sandbox_permissions and justification are not available in this composition (no sandboxing executor to escalate)",
        ),
    ];
    for (index, (args, message)) in cases.into_iter().enumerate() {
        let result = rig.run(&format!("c{index}"), args).await;
        assert!(result.is_error());
        let error = result.error().expect("failure");
        assert_eq!(
            error.message,
            format!("invalid arguments: {message}"),
            "case {index}"
        );
    }
}

#[tokio::test]
async fn non_empty_justification_without_sandbox_is_rejected() {
    let rig = Rig::new(ShellToolsConfig::default());
    let result = rig
        .run(
            "c1",
            serde_json::json!({
                "command": "echo hi",
                "description": "d",
                "justification": "need it",
            }),
        )
        .await;
    assert!(result.is_error());
    let error = result.error().expect("failure");
    assert!(
        error
            .message
            .contains("sandbox_permissions and justification")
    );
}

#[tokio::test]
async fn whitespace_only_justification_rides_through() {
    let rig = Rig::new(ShellToolsConfig::default());
    let result = rig
        .run(
            "c1",
            serde_json::json!({
                "command": "echo hi",
                "description": "d",
                "justification": " \t\n ",
            }),
        )
        .await;
    assert!(!result.is_error());
}

#[tokio::test]
async fn background_calls_require_a_bound_agent() {
    let rig = Rig::new(ShellToolsConfig::default());
    let result = rig
        .run(
            "c1",
            serde_json::json!({
                "command": "echo hi",
                "description": "d",
                "run_in_background": true,
            }),
        )
        .await;
    assert!(result.is_error());
    let error = result.error().expect("failure");
    assert!(
        error.message.contains("background jobs unavailable"),
        "got {}",
        error.message
    );
}

#[tokio::test]
async fn shell_exit_is_a_loud_failure_and_the_next_call_recovers() {
    let rig = Rig::new(ShellToolsConfig::default());
    let result = rig.run("c1", call("echo partial; exit 0")).await;
    assert!(result.is_error());
    let error = result.error().expect("failure");
    assert!(
        error
            .message
            .contains("exited before the command completed"),
        "got {}",
        error.message
    );
    let text = rig.run_text("c2", call("echo alive")).await;
    assert_eq!(text, "alive\n");
}
