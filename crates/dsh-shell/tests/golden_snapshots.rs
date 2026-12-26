//! Golden `tool/result` envelopes of the recorded TS harness sessions
//! (`deepseek-harness/snapshots/session/bash-*`), replayed through
//! `ShellTools::register` + `ToolPipeline`. The checkout is optional: without
//! it each test reports SKIP, matching the dsh-snapshot-parity convention.
//!
//! Reproduced scenarios:
//! - `bash-tool-turn`: one `echo` round trip, content/meta/error envelope.
//! - `bash-spill`: the spill-policy retention of an over-budget result
//!   (200-token cap, head/`[...]`/tail + locator notice). The recorded
//!   command uses `node`; the replay substitutes a bash-builtin command
//!   producing the identical 2022-byte output (the container has no node).
//!
//! Job promotion uses the live CLI agent in `dsh-cli/tests/e2e.rs`.
//! The standalone pipeline's timeout is covered by `behavior.rs`.
//!
//! Pinned as open gates (see the crate README):
//! - `bash-same-mode-empty-justification`, `bash-weaker-mode`: both record a
//!   sandboxed composition; sandbox modes and escalation are track T3.8.

#![cfg(not(windows))]

mod common;

use std::path::{Path, PathBuf};

use dsh_protocol::events::SandboxMode;
use dsh_protocol::ids::ToolCallId;
use dsh_shell::{ShellTools, ShellToolsConfig};
use dsh_tools::{ToolExecutionInput, ToolExecutionResult, ToolPipeline, ToolRegistry};
use serde_json::Value;

use common::{
    assert_golden_envelope, golden_tool_result, normalize_stored_at, result_text, snapshots_root,
};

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

    /// Replay one call and compare its durable projection with the golden row.
    async fn replay(&self, scenario: &Path, call_id: &str, args: Value) -> ToolExecutionResult {
        let golden = golden_tool_result(scenario, call_id, &self.root_display());
        let result = self.run(call_id, args).await;
        assert_eq!(
            golden.error.is_some(),
            result.is_error(),
            "{}:{call_id} error flag",
            scenario.display()
        );
        assert_golden_envelope(&golden, &result, call_id);
        result
    }
}

/// The `session.v4.jsonl` of one scenario, or SKIP without a checkout.
fn scenario(name: &str) -> Option<PathBuf> {
    match snapshots_root() {
        Ok(root) => Some(root.join("session").join(name).join("session.v4.jsonl")),
        Err(skip) => {
            println!("SKIP {name}: {}", skip.reason);
            None
        }
    }
}

/// `bash-tool-turn`: `echo TERMINAL_OK` under the recorded arguments,
/// including the vacuous whitespace-only `justification` the model emitted.
#[tokio::test]
async fn bash_tool_turn_matches_the_golden_envelope() {
    let Some(session) = scenario("bash-tool-turn") else {
        return;
    };
    let rig = Rig::new(ShellToolsConfig::default());

    rig.replay(
        &session,
        "call_00_fkbBRJsUrGKd1pWVc4Gn8233",
        serde_json::json!({
            "command": "echo TERMINAL_OK",
            "description": "Echo TERMINAL_OK to verify terminal access",
            "justification": " \t\n ",
        }),
    )
    .await;
}

/// `bash-spill`: the recorded profile capped the inline result at 200 tokens
/// (`maxInlineTokens`) and stored the complete result under a 70-char
/// locator. The replay builds a spill root of the same locator length (the
/// notice price — and with it the retained head/tail split — depends on the
/// locator's character count) and tokenizes the random directory before the
/// text comparison.
#[tokio::test]
async fn bash_spill_matches_the_golden_envelope() {
    let Some(session) = scenario("bash-spill") else {
        return;
    };
    // The recorded locator is
    // `/tmp/dsh-acp-snap-ee77dff02/session-5e53dc8acfe4/2ce9d7a31a38-bash.txt`:
    // a 48-char root plus the 22-char file name.
    let base = tempfile::tempdir().expect("spill base");
    let base_len = base.path().to_string_lossy().len();
    let padding = 48_usize.checked_sub(base_len + 1);
    let Some(padding) = padding.filter(|padding| *padding > 0) else {
        println!("SKIP bash-spill: tempdir path too long for the 70-char locator replay");
        return;
    };
    let spill_root = base.path().join("a".repeat(padding));
    std::fs::create_dir_all(&spill_root).expect("spill root");
    assert_eq!(
        spill_root
            .join("xxxxxxxxxxxx-bash.txt")
            .to_string_lossy()
            .len(),
        70,
        "locator length matches the recording"
    );
    let rig = Rig::new(ShellToolsConfig {
        max_inline_tokens: Some(200),
        spill_root: Some(spill_root.clone()),
        ..ShellToolsConfig::default()
    });

    let golden = golden_tool_result(&session, "call_spill", &rig.root_display());
    // The recorded command is `node -e "process.stdout.write(...)"`; the
    // replay emits the identical bytes with bash builtins (no node in the
    // cargo container).
    let result = rig
        .run(
            "call_spill",
            serde_json::json!({
                "command": "printf 'SPILL_START-'; printf 'x%.0s' {1..2000}; printf -- '-SPILL_END'",
                "description": "Print large deterministic output",
            }),
        )
        .await;

    assert!(!result.is_error());
    assert_eq!(golden.meta.as_ref(), result.meta());
    let marker = "Full formatted result stored at: ";
    assert_eq!(
        normalize_stored_at(
            &golden
                .message
                .content
                .iter()
                .map(|block| match block {
                    dsh_protocol::message::ContentBlock::Text { text } => text.as_str(),
                    other => panic!("expected a text block, got {other:?}"),
                })
                .collect::<Vec<_>>()
                .join("\n"),
            marker,
        ),
        normalize_stored_at(&result_text(&result), marker),
    );
    assert_eq!(golden.error, result.error_info().cloned());

    // The complete result was persisted verbatim and is recoverable.
    let files: Vec<_> = std::fs::read_dir(&spill_root)
        .expect("spill dir")
        .collect::<Result<_, _>>()
        .expect("entries");
    assert_eq!(files.len(), 1, "one spill file");
    assert!(
        files[0]
            .file_name()
            .to_string_lossy()
            .ends_with("-bash.txt"),
        "spill file naming"
    );
    let complete = std::fs::read_to_string(files[0].path()).expect("spill content");
    assert_eq!(
        complete,
        format!("SPILL_START-{}-SPILL_END", "x".repeat(2000))
    );
}
