//! Golden replay of the TS `snapshots/session/skill-load` scenario: project
//! discovery over the recorded workspace must reproduce the durable
//! skill-catalog message and the `skill` tool result byte for byte (with the
//! fixture's `{{cwd}}` placeholder substituted).
//!
//! Reports SKIP when no `deepseek-harness` snapshot checkout is available
//! (`DSH_SNAPSHOTS_ROOT` or a sibling checkout), per the dsh-snapshot-parity
//! convention.

mod common;

use std::sync::Arc;

use dsh_protocol::ids::{MessageId, ToolCallId};
use dsh_protocol::message::ContentBlock;
use dsh_skill::{
    FileSystemSkillConfig, FileSystemSkillProvider, SkillLookupOptions, SkillRegistry, SkillTools,
    SkillToolsConfig, catalog_source_entries, is_model_invocable, render_catalog_message,
};
use dsh_tools::{ToolExecutionInput, ToolPipeline, ToolRegistry};

/// One parsed JSONL row of the recorded session.
fn rows(session: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(session)
        .expect("session reads")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("row parses"))
        .collect()
}

#[tokio::test]
async fn skill_load_snapshot_replays() {
    let root = match common::snapshots_root() {
        Ok(root) => root,
        Err(skip) => {
            println!("SKIP skill_load_snapshot_replays: {}", skip.reason);
            return;
        }
    };
    let fixture_workspace = root.join("session/skill-load/workspace");
    let session = root.join("session/skill-load/session.v4.jsonl");
    if !fixture_workspace.is_dir() || !session.is_file() {
        println!(
            "SKIP skill_load_snapshot_replays: {} or {} is missing",
            fixture_workspace.display(),
            session.display()
        );
        return;
    }

    // Materialize the workspace so `.git` of the snapshot checkout cannot
    // become the project root.
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("mkdir");
    common::copy_workspace(&fixture_workspace, &workspace);

    let skills = Arc::new(SkillRegistry::new());
    let provider = FileSystemSkillProvider::new(FileSystemSkillConfig {
        provider_name: None,
        include_default_roots: None,
        dsh_home: Some(temp.path().join("home/.dsh")),
        agents_home: Some(temp.path().join("home/.agents")),
        custom_skill_dirs: Vec::new(),
        bundled_skill_dir: None,
        project_workspace: None,
    })
    .expect("provider");
    let _provider = skills.register_provider(provider).expect("registers");

    let lookup = SkillLookupOptions {
        cwd: Some(workspace.clone()),
    };
    let catalog = skills.list(&lookup).await.expect("catalog");
    let model_invocable: Vec<_> = catalog
        .iter()
        .filter(|skill| is_model_invocable(*skill))
        .cloned()
        .collect();
    let names: Vec<&str> = model_invocable
        .iter()
        .map(|skill| skill.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "editing-cordis-compositions",
            "model-only-skill",
            "snapshot-skill"
        ],
        "the model catalog excludes the user-only skill and keeps sorted order"
    );

    let rows = rows(&session);

    // The durable catalog message: same entries, same text.
    let golden_catalog = rows
        .iter()
        .find(|row| {
            row.get("type").and_then(serde_json::Value::as_str) == Some("user/message")
                && row
                    .pointer("/data/source/kind")
                    .and_then(serde_json::Value::as_str)
                    == Some("skill-catalog")
        })
        .expect("golden catalog row");
    let golden_entries: Vec<dsh_skill::CatalogEntry> = serde_json::from_value(
        golden_catalog
            .pointer("/data/source/entries")
            .cloned()
            .expect("golden entries"),
    )
    .expect("entries deserialize");
    let entries = catalog_source_entries(&model_invocable, 500);
    assert_eq!(golden_entries, entries, "catalog entries");
    let expected_text = render_catalog_message(&entries, false);
    let golden_text = golden_catalog
        .pointer("/data/content/0/text")
        .and_then(serde_json::Value::as_str)
        .expect("golden catalog text");
    let expected_text = match &expected_text.content[0] {
        ContentBlock::Text { text } => text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert_eq!(golden_text, expected_text, "catalog message text");

    // The `skill` tool result of `call_skill_load`: run the real tool through
    // the pipeline and compare the durable text after `{{cwd}}` substitution.
    let golden_result = rows
        .iter()
        .find(|row| {
            row.get("type").and_then(serde_json::Value::as_str) == Some("tool/result")
                && row
                    .pointer("/data/message/toolCallId")
                    .and_then(serde_json::Value::as_str)
                    == Some("call_skill_load")
        })
        .expect("golden tool result row");
    let golden_result_text = golden_result
        .pointer("/data/message/content/0/text")
        .and_then(serde_json::Value::as_str)
        .expect("golden result text")
        .replace("{{cwd}}", &workspace.display().to_string());

    let tools = SkillTools::new(
        Arc::clone(&skills),
        SkillToolsConfig {
            cwd: Some(workspace.clone()),
            ..SkillToolsConfig::default()
        },
    )
    .expect("tools");
    let tool_registry = ToolRegistry::new();
    let _registrations = tools.register(&tool_registry, None).expect("registrations");
    let result = ToolPipeline::new(&tool_registry)
        .run(ToolExecutionInput::new(
            ToolCallId::new("call_skill_load"),
            "skill",
            serde_json::json!({"name": "editing-cordis-compositions"}),
        ))
        .await;
    assert!(!result.is_error(), "skill load succeeds: {result:?}");
    let message = result.to_result_message(
        &ToolCallId::new("call_skill_load"),
        MessageId::new("golden-message"),
    );
    let text = message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .expect("text content");
    assert_eq!(text, golden_result_text, "skill tool result text");
}
