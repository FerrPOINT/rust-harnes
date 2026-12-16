//! Behavior tests of the five tools driven through the real registration and
//! guarded pipeline (`FsTools::register` + `ToolPipeline`), the same path the
//! agent loop takes.

mod common;

use dsh_fs::{FsTools, FsToolsConfig};
use dsh_tools::{ToolExecutionInput, ToolRegistry};
use serde_json::{Value, json};

use common::{result_text, seed};

/// A registered pipeline over one fresh workspace.
struct Rig {
    workspace: tempfile::TempDir,
    registry: ToolRegistry,
    // Keeps the registrations alive for the rig's lifetime.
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

    async fn run(&self, name: &str, args: Value) -> dsh_tools::ToolExecutionResult {
        dsh_tools::ToolPipeline::new(&self.registry)
            .run(ToolExecutionInput::new(
                dsh_protocol::ids::ToolCallId::new("call-test"),
                name,
                args,
            ))
            .await
    }

    fn root_display(&self) -> String {
        self.workspace
            .path()
            .canonicalize()
            .expect("canonical")
            .to_string_lossy()
            .replace('\\', "/")
    }
}

#[tokio::test]
async fn read_returns_numbered_lines_and_meta() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "a.txt", "alpha\nbeta\n");

    let result = rig.run("read", json!({"file_path": "a.txt"})).await;

    assert!(!result.is_error());
    assert_eq!(
        result_text(&result),
        format!(
            "<path>{0}/a.txt</path>\n<type>file</type>\n<content>\n1: alpha\n2: beta\n\n(End of file - total 2 lines)\n</content>",
            rig.root_display()
        )
    );
    assert_eq!(
        result.meta().cloned(),
        Some(json!({
            "path": format!("{}/a.txt", rig.root_display()),
            "offset": 1,
            "lines": [{"number": 1, "text": "alpha"}, {"number": 2, "text": "beta"}],
            "totalLines": 2,
        }))
    );
}

#[tokio::test]
async fn read_reports_missing_file_as_fs_not_found() {
    let rig = Rig::new(FsToolsConfig::default());

    let result = rig.run("read", json!({"file_path": "missing.txt"})).await;

    assert!(result.is_error());
    let error = result.error_info().cloned().expect("structured error");
    assert_eq!(error.name, "FsError");
    assert_eq!(error.code, "FS_NOT_FOUND");
    assert_eq!(
        result_text(&result),
        format!(
            "Error: cannot read \"{}/missing.txt\": not found",
            rig.root_display()
        )
    );
}

#[tokio::test]
async fn read_rejects_a_path_escaping_the_workspace() {
    let rig = Rig::new(FsToolsConfig::default());

    let result = rig.run("read", json!({"file_path": "../escape.txt"})).await;

    assert!(result.is_error());
    let error = result.error_info().cloned().expect("structured error");
    assert_eq!(error.name, "FsError");
    assert_eq!(error.code, "FS_OUTSIDE_ROOT");
}

#[cfg(unix)]
#[tokio::test]
async fn the_five_filesystem_tools_keep_operations_inside_the_workspace() {
    let rig = Rig::new(FsToolsConfig::default());
    let neighboring_workspace = tempfile::tempdir().expect("neighboring workspace");
    seed(neighboring_workspace.path(), "notes.txt", "neighbor\n");
    seed(rig.workspace.path(), "inside/notes.txt", "inside\n");
    std::os::unix::fs::symlink(
        neighboring_workspace.path(),
        rig.workspace.path().join("neighbor"),
    )
    .expect("neighbor path");
    std::os::unix::fs::symlink("inside", rig.workspace.path().join("alias"))
        .expect("internal alias");

    for (name, args) in [
        ("read", json!({"file_path": "neighbor/notes.txt"})),
        (
            "write",
            json!({"file_path": "neighbor/notes.txt", "content": "changed"}),
        ),
        (
            "write",
            json!({"file_path": "neighbor/sub/new.txt", "content": "created"}),
        ),
        (
            "edit",
            json!({"file_path": "neighbor/notes.txt", "old_string": "neighbor", "new_string": "changed"}),
        ),
        ("glob", json!({"path": "neighbor", "pattern": "*.txt"})),
        ("grep", json!({"path": "neighbor", "pattern": "neighbor"})),
    ] {
        let result = rig.run(name, args).await;
        assert!(
            result.is_error(),
            "{name} must not operate in a neighboring workspace"
        );
    }

    assert_eq!(
        std::fs::read_to_string(neighboring_workspace.path().join("notes.txt"))
            .expect("neighbor file"),
        "neighbor\n"
    );
    assert!(!neighboring_workspace.path().join("sub").exists());
    let result = rig
        .run("read", json!({"file_path": "alias/notes.txt"}))
        .await;
    assert!(!result.is_error());
    assert!(result_text(&result).contains("1: inside"));
    let result = rig
        .run("grep", json!({"path": ".", "pattern": "neighbor"}))
        .await;
    assert!(!result.is_error());
    assert!(!result_text(&result).contains("notes.txt"));
}

#[tokio::test]
async fn read_rejects_invalid_arguments_with_the_tool_args_identity() {
    let rig = Rig::new(FsToolsConfig::default());

    let result = rig.run("read", json!({})).await;

    assert!(result.is_error());
    let error = result.error_info().cloned().expect("structured error");
    assert_eq!(error.name, "ToolArgsError");
    assert_eq!(error.code, "INVALID_ARGS");
    assert_eq!(
        result_text(&result),
        "Error: invalid arguments: missing required property \"file_path\""
    );
}

#[tokio::test]
async fn write_creates_parent_directories_and_stores_content_verbatim() {
    let rig = Rig::new(FsToolsConfig::default());

    let result = rig
        .run(
            "write",
            json!({"file_path": "src/util.ts", "content": "export {}\n"}),
        )
        .await;

    assert!(!result.is_error());
    assert_eq!(
        std::fs::read_to_string(rig.workspace.path().join("src/util.ts")).expect("written file"),
        "export {}\n"
    );
    assert_eq!(
        result.meta().cloned(),
        Some(json!({
            "operation": "create",
            "path": format!("{}/src/util.ts", rig.root_display()),
            "diffs": [],
        }))
    );
}

#[tokio::test]
async fn write_then_read_roundtrips_the_stored_content() {
    let rig = Rig::new(FsToolsConfig::default());

    let write = rig
        .run(
            "write",
            json!({"file_path": "notes.txt", "content": "hello world"}),
        )
        .await;
    assert!(!write.is_error());
    let read = rig.run("read", json!({"file_path": "notes.txt"})).await;

    assert!(!read.is_error());
    assert_eq!(
        result_text(&read),
        format!(
            "<path>{0}/notes.txt</path>\n<type>file</type>\n<content>\n1: hello world\n\n(End of file - total 1 lines)\n</content>",
            rig.root_display()
        )
    );
}

#[tokio::test]
async fn edit_replaces_a_unique_occurrence() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(
        rig.workspace.path(),
        "config.txt",
        "mode=DEBUG\nlevel=info\n",
    );

    let result = rig
        .run(
            "edit",
            json!({"file_path": "config.txt", "old_string": "DEBUG", "new_string": "RELEASE"}),
        )
        .await;

    assert!(!result.is_error());
    assert_eq!(
        result_text(&result),
        format!(
            "The file {}/config.txt has been updated successfully.",
            rig.root_display()
        )
    );
    assert_eq!(
        std::fs::read_to_string(rig.workspace.path().join("config.txt")).expect("edited file"),
        "mode=RELEASE\nlevel=info\n"
    );
}

#[tokio::test]
async fn edit_requires_uniqueness_unless_replace_all() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "dups.txt", "x=1\nx=2\n");

    let ambiguous = rig
        .run(
            "edit",
            json!({"file_path": "dups.txt", "old_string": "x=", "new_string": "y="}),
        )
        .await;
    assert!(ambiguous.is_error());
    let error = ambiguous.error_info().cloned().expect("structured error");
    assert_eq!(error.name, "FsError");
    assert_eq!(error.code, "FS_AMBIGUOUS_EDIT");

    let all = rig
        .run(
            "edit",
            json!({"file_path": "dups.txt", "old_string": "x=", "new_string": "y=", "replace_all": true}),
        )
        .await;
    assert!(!all.is_error());
    assert_eq!(
        result_text(&all),
        format!(
            "The file {}/dups.txt has been updated. All occurrences were successfully replaced.",
            rig.root_display()
        )
    );
    assert_eq!(
        std::fs::read_to_string(rig.workspace.path().join("dups.txt")).expect("edited file"),
        "y=1\ny=2\n"
    );
}

#[tokio::test]
async fn edit_reports_a_missing_old_string() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "file.txt", "content\n");

    let result = rig
        .run(
            "edit",
            json!({"file_path": "file.txt", "old_string": "absent", "new_string": "other"}),
        )
        .await;

    assert!(result.is_error());
    let error = result.error_info().cloned().expect("structured error");
    assert_eq!(error.name, "FsError");
    assert_eq!(error.code, "FS_EDIT_NOT_FOUND");
}

#[tokio::test]
async fn glob_finds_files_in_modification_time_order() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "old.txt", "old\n");
    seed(rig.workspace.path(), "dir/new.txt", "new\n");
    seed(rig.workspace.path(), "other.md", "md\n");
    filetime::set_file_mtime(
        rig.workspace.path().join("old.txt"),
        filetime::FileTime::from_unix_time(1_000, 0),
    )
    .expect("mtime");
    filetime::set_file_mtime(
        rig.workspace.path().join("dir/new.txt"),
        filetime::FileTime::from_unix_time(2_000, 0),
    )
    .expect("mtime");

    let result = rig.run("glob", json!({"pattern": "*.txt"})).await;

    assert!(!result.is_error());
    assert_eq!(result_text(&result), "dir/new.txt\nold.txt");
    assert_eq!(
        result.meta().cloned(),
        Some(json!({
            "shape": "paths",
            "paths": ["dir/new.txt", "old.txt"],
            "truncated": false,
            "total": 2,
        }))
    );
}

#[tokio::test]
async fn glob_reports_no_files_found() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "a.md", "md\n");

    let result = rig.run("glob", json!({"pattern": "*.rs"})).await;

    assert!(!result.is_error());
    assert_eq!(result_text(&result), "No files found");
}

#[tokio::test]
async fn glob_groups_a_bare_pattern_across_the_tree() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "top.ts", "top\n");
    seed(rig.workspace.path(), "deep/nested.ts", "nested\n");

    let result = rig.run("glob", json!({"pattern": "*.ts"})).await;

    assert!(!result.is_error());
    let text = result_text(&result);
    let mut paths: Vec<&str> = text.lines().collect();
    paths.sort_unstable();
    assert_eq!(paths, ["deep/nested.ts", "top.ts"]);
}

#[tokio::test]
async fn grep_groups_matches_by_file() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "a.txt", "needle here\nother\n");
    seed(rig.workspace.path(), "b.txt", "also needle\n");

    let result = rig.run("grep", json!({"pattern": "needle"})).await;

    assert!(!result.is_error());
    assert_eq!(
        result_text(&result),
        "Found 2 matches\n\na.txt\nLine 1: needle here\n\nb.txt\nLine 1: also needle"
    );
    assert_eq!(
        result.meta().cloned(),
        Some(json!({
            "shape": "matches",
            "files": [
                {"path": "a.txt", "matches": [{"lineNumber": 1, "line": "needle here"}]},
                {"path": "b.txt", "matches": [{"lineNumber": 1, "line": "also needle"}]},
            ],
            "truncated": false,
            "total": 2,
        }))
    );
}

#[tokio::test]
async fn grep_filters_by_include() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "a.txt", "needle\n");
    seed(rig.workspace.path(), "b.md", "needle\n");

    let result = rig
        .run("grep", json!({"pattern": "needle", "include": "*.txt"}))
        .await;

    assert!(!result.is_error());
    assert_eq!(
        result_text(&result),
        "Found 1 match\n\na.txt\nLine 1: needle"
    );
}

#[tokio::test]
async fn grep_reports_no_matches_and_rejects_a_bad_pattern() {
    let rig = Rig::new(FsToolsConfig::default());
    seed(rig.workspace.path(), "a.txt", "alpha\n");

    let empty = rig.run("grep", json!({"pattern": "zzz"})).await;
    assert!(!empty.is_error());
    assert_eq!(result_text(&empty), "No matches found");

    let invalid = rig.run("grep", json!({"pattern": "["})).await;
    assert!(invalid.is_error());
    let error = invalid.error_info().cloned().expect("structured error");
    assert_eq!(error.name, "SearchError");
    assert_eq!(error.code, "SEARCH_INVALID_PATTERN");
}

#[tokio::test]
async fn over_cap_glob_spills_the_complete_result_and_rewrites_the_footer() {
    let spill = tempfile::tempdir().expect("spill tempdir");
    let config = FsToolsConfig {
        glob_max_results: 1,
        spill_root: Some(spill.path().to_path_buf()),
        ..FsToolsConfig::default()
    };
    let rig = Rig::new(config);
    seed(rig.workspace.path(), "one.txt", "1\n");
    seed(rig.workspace.path(), "two.txt", "2\n");

    let result = rig.run("glob", json!({"pattern": "*.txt"})).await;

    assert!(!result.is_error());
    let text = result_text(&result);
    assert!(text.contains("(Showing 1 of 2 paths. Full sorted result stored at: "));
    assert!(text.contains("Use read with offset/limit, or grep this path to search within it.)"));
    let spilled: Vec<_> = std::fs::read_dir(spill.path())
        .expect("spill dir")
        .filter_map(|entry| entry.ok())
        .collect();
    assert_eq!(spilled.len(), 1, "one spill artifact");
    let content = std::fs::read_to_string(spilled[0].path()).expect("spill content");
    let mut lines: Vec<&str> = content.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["one.txt", "two.txt"]);
}

#[tokio::test]
async fn over_cap_grep_without_a_spill_root_reports_the_unsaved_remainder() {
    let config = FsToolsConfig {
        grep_max_matches: 1,
        ..FsToolsConfig::default()
    };
    let rig = Rig::new(config);
    seed(rig.workspace.path(), "a.txt", "needle\nneedle\n");

    let result = rig.run("grep", json!({"pattern": "needle"})).await;

    assert!(!result.is_error());
    assert_eq!(
        result_text(&result),
        "Found 1 of 2 matches\n\na.txt\nLine 1: needle\n\n(The complete result could not be saved; narrow pattern, path, or include to see more.)"
    );
}
