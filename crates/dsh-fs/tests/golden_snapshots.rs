//! Golden `tool/result` envelopes of the recorded TS harness sessions
//! (`deepseek-harness/snapshots/session/fs-*`), replayed through
//! `FsTools::register` + `ToolPipeline`. The checkout is optional: without it
//! each test reports SKIP, matching the dsh-snapshot-parity convention.

mod common;

use std::path::{Path, PathBuf};

use dsh_fs::{FsTools, FsToolsConfig};
use dsh_protocol::ids::ToolCallId;
use dsh_tools::{ToolExecutionInput, ToolExecutionResult, ToolPipeline, ToolRegistry};
use serde_json::Value;

use common::{
    assert_golden_envelope, golden_tool_result, normalize_stored_at, result_text, seed,
    snapshots_root,
};

/// A fresh workspace with the five tools registered under `config`.
struct Rig {
    workspace: tempfile::TempDir,
    registry: ToolRegistry,
    _registrations: Vec<dsh_tools::Registration>,
}

impl Rig {
    fn new(config: FsToolsConfig) -> Self {
        let workspace = tempfile::tempdir().expect("workspace tempdir");
        let registry = ToolRegistry::new();
        let tools = FsTools::with_config(workspace.path(), config).expect("fs tools");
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
    async fn replay(&self, scenario: &Path, call_id: &str, name: &str, args: Value) {
        let golden = golden_tool_result(scenario, call_id, &self.root_display());
        let result = self.run(call_id, name, args).await;
        assert_eq!(
            golden.error.is_some(),
            result.is_error(),
            "{}:{call_id} error flag",
            scenario.display()
        );
        assert_golden_envelope(&golden, &result, call_id);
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

/// `fs-read`: a whole-file read.
#[tokio::test]
async fn fs_read_matches_the_golden_envelope() {
    let Some(session) = scenario("fs-read") else {
        return;
    };
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "greeting.txt", "hello\n");

    rig.replay(
        &session,
        "call_00_hHPZCcivsIkXAGS9jTGy8417",
        "read",
        serde_json::json!({"file_path": "greeting.txt"}),
    )
    .await;
}

/// `fs-read-window`: a bounded read with the continuation footer.
#[tokio::test]
async fn fs_read_window_matches_the_golden_envelope() {
    let Some(session) = scenario("fs-read-window") else {
        return;
    };
    let rig = Rig::new(FsToolsConfig::default());
    let lines: Vec<String> = (1..=10)
        .map(|n| {
            format!(
                "line {}",
                [
                    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
                ][n - 1]
            )
        })
        .collect();
    seed(
        rig.workspace.path(),
        "big.txt",
        &format!("{}\n", lines.join("\n")),
    );

    rig.replay(
        &session,
        "call_00_GIZwZS9a7vhWTFCIc7Z35497",
        "read",
        serde_json::json!({"file_path": "big.txt", "offset": 5, "limit": 4}),
    )
    .await;
}

/// `fs-write`: a create whose bytes land verbatim.
#[tokio::test]
async fn fs_write_matches_the_golden_envelope() {
    let Some(session) = scenario("fs-write") else {
        return;
    };
    let rig = Rig::new(FsToolsConfig::default());

    rig.replay(
        &session,
        "call_00_APMUCJJm9lrTSlVbg6dB0185",
        "write",
        serde_json::json!({"file_path": "notes.txt", "content": "hello world"}),
    )
    .await;

    assert_eq!(
        std::fs::read_to_string(rig.workspace.path().join("notes.txt")).expect("written file"),
        "hello world"
    );
}

/// `fs-write-overwrite`: read-then-replace with the diff meta.
#[tokio::test]
async fn fs_write_overwrite_matches_the_golden_envelopes() {
    let Some(session) = scenario("fs-write-overwrite") else {
        return;
    };
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "data.txt", "original contents\n");

    rig.replay(
        &session,
        "fs-overwrite-read",
        "read",
        serde_json::json!({"file_path": "data.txt"}),
    )
    .await;
    rig.replay(
        &session,
        "fs-overwrite-write",
        "write",
        serde_json::json!({"file_path": "data.txt", "content": "replaced"}),
    )
    .await;

    assert_eq!(
        std::fs::read_to_string(rig.workspace.path().join("data.txt")).expect("written file"),
        "replaced"
    );
}

/// `fs-edit`: read-then-edit with the diff meta.
#[tokio::test]
async fn fs_edit_matches_the_golden_envelopes() {
    let Some(session) = scenario("fs-edit") else {
        return;
    };
    let rig = Rig::new(FsToolsConfig::default());
    seed(
        rig.workspace.path(),
        "config.txt",
        "mode=DEBUG\nlevel=info\n",
    );

    rig.replay(
        &session,
        "fs-edit-read",
        "read",
        serde_json::json!({"file_path": "config.txt"}),
    )
    .await;
    rig.replay(
        &session,
        "fs-edit-replace",
        "edit",
        serde_json::json!({"file_path": "config.txt", "old_string": "DEBUG", "new_string": "RELEASE"}),
    )
    .await;

    assert_eq!(
        std::fs::read_to_string(rig.workspace.path().join("config.txt")).expect("edited file"),
        "mode=RELEASE\nlevel=info\n"
    );
}

/// `fs-delete-recreate`: read, external removal (the fixture's bash step,
/// performed here directly), the `FS_NOT_FOUND` re-read, and the recreate.
#[tokio::test]
async fn fs_delete_recreate_matches_the_golden_envelopes() {
    let Some(session) = scenario("fs-delete-recreate") else {
        return;
    };
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "deleted.txt", "original\n");

    rig.replay(
        &session,
        "fs-delete-read-before",
        "read",
        serde_json::json!({"file_path": "deleted.txt"}),
    )
    .await;
    std::fs::remove_file(rig.workspace.path().join("deleted.txt")).expect("external removal");
    rig.replay(
        &session,
        "fs-delete-read-after",
        "read",
        serde_json::json!({"file_path": "deleted.txt"}),
    )
    .await;
    rig.replay(
        &session,
        "fs-delete-recreate",
        "write",
        serde_json::json!({"file_path": "deleted.txt", "content": "fresh\n"}),
    )
    .await;

    assert_eq!(
        std::fs::read_to_string(rig.workspace.path().join("deleted.txt")).expect("recreated file"),
        "fresh\n"
    );
}

/// `fs-glob-sampling`: an over-cap sampled page with the spill locator. The
/// recorded workspace is not committed; the test builds the same tree with
/// fixed modification times (`filetime`) and the recorded caps
/// (`sampleOverCapGlobResults: true`, `globMaxResults: 4`). The spill locator
/// (a random directory) is tokenized before the text comparison.
#[tokio::test]
async fn fs_glob_sampling_matches_the_golden_envelope() {
    let Some(session) = scenario("fs-glob-sampling") else {
        return;
    };
    let spill = tempfile::tempdir().expect("spill tempdir");
    let rig = Rig::new(FsToolsConfig {
        glob_max_results: 4,
        sample_over_cap_glob_results: true,
        spill_root: Some(spill.path().to_path_buf()),
        ..FsToolsConfig::default()
    });
    let files: [(&str, i64); 8] = [
        ("tree/archive/a.ts", 1008),
        ("tree/docs/guide.md", 1007),
        ("tree/src/index.ts", 1006),
        ("tree/test/spec.ts", 1005),
        ("tree/misc/one.txt", 1004),
        ("tree/misc/two.txt", 1003),
        ("tree/vendor/three.txt", 1002),
        ("tree/vendor/four.txt", 1001),
    ];
    for (path, mtime) in files {
        seed(rig.workspace.path(), path, "x\n");
        filetime::set_file_mtime(
            rig.workspace.path().join(path),
            filetime::FileTime::from_unix_time(mtime, 0),
        )
        .expect("mtime");
    }

    let golden = golden_tool_result(
        &session,
        "call_00_1cLZjkCW0vxVw0e3xVfh3430",
        &rig.root_display(),
    );
    let result = rig
        .run(
            "call_00_1cLZjkCW0vxVw0e3xVfh3430",
            "glob",
            serde_json::json!({"pattern": "*", "path": "tree"}),
        )
        .await;

    assert!(!result.is_error());
    assert_eq!(golden.meta.as_ref(), result.meta());
    let golden_text = golden
        .message
        .content
        .iter()
        .map(|block| match block {
            dsh_protocol::message::ContentBlock::Text { text } => text.as_str(),
            other => panic!("expected a text block, got {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n");
    let marker = "Full sorted result stored at: ";
    assert_eq!(
        normalize_stored_at(&golden_text, marker),
        normalize_stored_at(&result_text(&result), marker),
    );
    assert_eq!(golden.error, result.error_info().cloned());
}
