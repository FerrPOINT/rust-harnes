//! Behavioral tests of the `bash` tool against a real bash inside the
//! container: persistent state, exit codes, stderr sections, timeouts,
//! executor-level spill, and the argument contract. These tests run shell
//! commands and require a Linux environment with `bash` (the cargo container).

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
        let registrations = tools.register(&registry, None).expect("registrations");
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
async fn background_calls_name_the_unported_jobs_registry() {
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
