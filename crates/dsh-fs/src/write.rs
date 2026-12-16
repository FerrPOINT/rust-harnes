//! The `write` tool: create or fully replace a UTF-8 text file. Port of
//! `packages/fs/tool-fs/src/write.ts` without the sandbox escalation (the
//! escalation fields are not advertised, and the open parameter root still
//! tolerates them) and without the observation intent waterfall — a write is
//! an unconditional atomic create-or-overwrite.
//!
//! The TS provider stages writes through a private temp directory and renames
//! (atomic publication with Win32 ACL preservation); the Rust port writes
//! directly, keeping the model-facing outcomes identical.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value, json};

use crate::FsContext;
use crate::args::{self, ParamKind, ParamSpec};
use crate::diff::{DiffHunk, compute_hunk_diffs};
use crate::error::FsError;

const DESCRIPTION: &str = "Create or fully replace a UTF-8 text file.";

/// The `write` tool.
pub struct WriteTool {
    ctx: Arc<FsContext>,
    parameters: Map<String, Value>,
}

impl WriteTool {
    pub(crate) fn new(ctx: &Arc<FsContext>) -> Self {
        let parameters = args::parameters_schema(&[
            ParamSpec {
                name: "file_path",
                kind: ParamKind::Str,
                required: true,
                description: "Path to write, resolved by the filesystem backend. Provide `file_path` before `content` in the arguments."
                    .to_string(),
            },
            ParamSpec {
                name: "content",
                kind: ParamKind::Str,
                required: true,
                description: "Full UTF-8 text content to write.".to_string(),
            },
        ]);
        Self {
            ctx: ctx.clone(),
            parameters,
        }
    }
}

/// Validated `write` arguments (the TS `parseWriteArgs`): only a non-blank
/// `file_path`; an empty `content` is legitimate.
fn parse_write_args(args: &Value) -> Result<(String, String), ToolFailure> {
    let file_path = args::non_blank_file_path(args)?;
    let content = args::get_string(args, "content");
    Ok((file_path, content))
}

/// Format a write outcome as one model-facing text block (the TS
/// `formatWriteOutput`).
fn format_write_output(display_path: &str, operation: &str) -> String {
    let verb = if operation == "create" {
        "Created"
    } else {
        "Updated"
    };
    format!("<path>{display_path}</path>\n<type>file</type>\n<content>\n{verb} file\n</content>")
}

/// Decode the current file content for the diff basis, or report `create`.
/// Returns `(operation, before)`.
fn read_before(
    dir: &cap_std::fs::Dir,
    target: &crate::policy::ResolvedTarget,
) -> Result<(&'static str, Option<String>), FsError> {
    let exists = dir.metadata(&target.relative);
    let metadata = match exists {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(("create", None));
        }
        Err(error) => return Err(FsError::from_io(&error, "write", &target.display)),
    };
    if !metadata.is_file() {
        return Err(FsError::NotRegularFile {
            verb: "write",
            path: target.display.clone(),
        });
    }
    let bytes = dir
        .read(&target.relative)
        .map_err(|error| FsError::from_io(&error, "read", &target.display))?;
    let text = String::from_utf8(bytes).map_err(|_| FsError::NotText {
        verb: "read",
        path: target.display.clone(),
        reason: "invalid UTF-8 text",
    })?;
    Ok(("update", Some(text)))
}

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, _ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        args::validate_args(
            &[
                ParamSpec {
                    name: "file_path",
                    kind: ParamKind::Str,
                    required: true,
                    description: String::new(),
                },
                ParamSpec {
                    name: "content",
                    kind: ParamKind::Str,
                    required: true,
                    description: String::new(),
                },
            ],
            args,
        )?;
        let (file_path, content) = parse_write_args(args)?;
        let target = self.ctx.policy.resolve(&file_path)?;
        let dir = &self.ctx.policy.dir;
        let (operation, before) = read_before(dir, &target)?;
        // The TS staged writer publishes into missing directories too (the
        // golden corpus records a create under a fresh `src/`).
        if let Some(parent) = target.relative.parent()
            && !parent.as_os_str().is_empty()
        {
            dir.create_dir_all(parent)
                .map_err(|error| FsError::from_io(&error, "write", &target.display))?;
        }
        dir.write(&target.relative, &content)
            .map_err(|error| FsError::from_io(&error, "write", &target.display))?;
        Ok(json!({
            "path": target.display,
            "operation": operation,
            "before": before.map(|text| lf_basis(&text)),
            "after": lf_basis(&content),
        }))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let display_path = value
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let operation = value
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or_default();
        vec![ContentBlock::Text {
            text: format_write_output(display_path, operation),
        }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        let path = value
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let operation = value
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let diffs = match value.get("before") {
            Some(Value::Null) | None => Vec::new(),
            Some(before) => {
                let after = value
                    .get("after")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                compute_hunk_diffs(path, before.as_str().unwrap_or_default(), after)
            }
        };
        Some(meta_json(operation, path, diffs))
    }
}

/// The LF-normalized diff basis (the backend stores text after CRLF
/// normalization for diffing).
fn lf_basis(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// The `write`/`edit` `meta` payload: `{operation?, path, diffs}` with
/// camelCase `oldText`/`newText` entries (the TS `FsDiffMeta`).
pub(crate) fn meta_json(operation: &str, path: &str, diffs: Vec<DiffHunk>) -> Value {
    let mut meta = Map::new();
    if !operation.is_empty() {
        meta.insert("operation".to_string(), json!(operation));
    }
    meta.insert("path".to_string(), json!(path));
    meta.insert(
        "diffs".to_string(),
        Value::Array(
            diffs
                .into_iter()
                .map(|hunk| {
                    json!({
                        "path": hunk.path,
                        "oldText": hunk.old_text,
                        "newText": hunk.new_text,
                    })
                })
                .collect(),
        ),
    );
    Value::Object(meta)
}
