//! Golden `tool/result` envelopes of the committed rust-harnes fixtures,
//! replayed through `FsTools::register` + `ToolPipeline`: the model-facing
//! content, structured error identity, and `meta` must match the TS harness
//! recordings byte for byte (`{{cwd}}` resolves against the test workspace).

mod common;

use std::path::PathBuf;

use dsh_fs::FsTools;
use dsh_protocol::ids::ToolCallId;
use dsh_tools::{ToolExecutionInput, ToolExecutionResult, ToolPipeline, ToolRegistry};
use serde_json::Value;

use common::{assert_golden_envelope, golden_tool_result, seed};

fn fixtures_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .expect("fixtures directory must exist")
}

/// A fresh workspace with the five tools registered, plus its display root.
struct Rig {
    workspace: tempfile::TempDir,
    registry: ToolRegistry,
    _registrations: Vec<dsh_tools::Registration>,
}

impl Rig {
    fn new() -> Self {
        let workspace = tempfile::tempdir().expect("workspace tempdir");
        let registry = ToolRegistry::new();
        let tools = FsTools::new(workspace.path()).expect("fs tools");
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

    async fn run(&self, call_id: &str, name: &str, args: Value) -> ToolExecutionResult {
        ToolPipeline::new(&self.registry)
            .run(ToolExecutionInput::new(
                ToolCallId::new(call_id),
                name,
                args,
            ))
            .await
    }

    /// Replay one call and compare its durable projection with the golden row.
    async fn replay(&self, fixture: &str, call_id: &str, name: &str, args: Value) {
        let golden = golden_tool_result(
            &fixtures_root().join(fixture),
            call_id,
            &self.root_display(),
        );
        let result = self.run(call_id, name, args).await;
        assert_eq!(
            golden.error.is_some(),
            result.is_error(),
            "{fixture}:{call_id} error flag"
        );
        assert_golden_envelope(&golden, &result, call_id);
    }
}

/// `fixtures/session/parallel-tool-calls`: two `read` calls of one step.
#[tokio::test]
async fn parallel_tool_calls_reads_match_the_golden_envelopes() {
    let fixture = "session/parallel-tool-calls/session.v4.jsonl";
    let rig = Rig::new();
    seed(rig.workspace.path(), "a.txt", "alpha\n");
    seed(rig.workspace.path(), "b.txt", "beta\n");

    rig.replay(
        fixture,
        "call_read_a",
        "read",
        serde_json::json!({"file_path": "a.txt"}),
    )
    .await;
    rig.replay(
        fixture,
        "call_read_b",
        "read",
        serde_json::json!({"file_path": "b.txt"}),
    )
    .await;
}

/// `fixtures/web/changed-files-turn`: read with a `lang` hint, an edit with
/// the diff meta, and two creates (one under a fresh `src/` directory).
#[tokio::test]
async fn changed_files_turn_fs_calls_match_the_golden_envelopes() {
    let fixture = "web/changed-files-turn/session.v4.jsonl";
    let rig = Rig::new();
    seed(
        rig.workspace.path(),
        "intro.md",
        "# 示例项目\n\n一个用于演示的仓库。\n",
    );

    rig.replay(
        fixture,
        "call_00_3gp2TeezOtikxb78rEPY4058",
        "read",
        serde_json::json!({"file_path": "intro.md"}),
    )
    .await;
    rig.replay(
        fixture,
        "call_00_z383sJwOMP6vmJp9Hag77052",
        "edit",
        serde_json::json!({"file_path": "intro.md", "old_string": "# 示例项目", "new_string": "# 项目说明"}),
    )
    .await;
    rig.replay(
        fixture,
        "call_01_eusCmPFbiHy81iokiVY05329",
        "write",
        serde_json::json!({"file_path": "src/util.ts", "content": "export function add(a: number, b: number): number {\n  return a + b;\n}\n"}),
    )
    .await;
    rig.replay(
        fixture,
        "call_02_V7z2GSt4h4I0sCnJg4990423",
        "write",
        serde_json::json!({"file_path": "app.local", "content": "mode=demo\n"}),
    )
    .await;

    assert_eq!(
        std::fs::read_to_string(rig.workspace.path().join("intro.md")).expect("edited file"),
        "# 项目说明\n\n一个用于演示的仓库。\n"
    );
}

/// `fixtures/acp/fs-escalation-approved`: the escalation fields the open
/// parameter root tolerates pass through an ordinary create.
#[tokio::test]
async fn escalation_approved_write_matches_the_golden_envelope() {
    let fixture = "acp/fs-escalation-approved/session.v4.jsonl";
    let rig = Rig::new();

    rig.replay(
        fixture,
        "call_00_Fnymmavpr4klMDy4Fdej3227",
        "write",
        serde_json::json!({
            "file_path": "escalated.md",
            "content": "escalated",
            "sandbox_permissions": "danger-full-access",
            "justification": "the user asked to escalate this write",
        }),
    )
    .await;
}
