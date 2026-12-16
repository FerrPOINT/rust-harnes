//! The `edit` tool: literal text replacement, unique-match by default. Port
//! of `packages/fs/tool-fs/src/edit.ts` plus the edit semantics of
//! `packages/util/file-operations` (`editText`): matching runs on
//! LF-normalized content and the file is stored back in its own line-ending
//! style. Sandbox escalation and the observation intent waterfall are not
//! ported (a call is an unconditional atomic edit).

use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value, json};

use crate::FsContext;
use crate::args::{self, ParamKind, ParamSpec};
use crate::diff::compute_hunk_diffs;
use crate::error::FsError;
use crate::write::meta_json;

const DESCRIPTION: &str = "Edit an existing UTF-8 text file by replacing literal text.";

/// The `edit` tool.
pub struct EditTool {
    ctx: Arc<FsContext>,
    parameters: Map<String, Value>,
}

impl EditTool {
    pub(crate) fn new(ctx: &Arc<FsContext>) -> Self {
        let parameters = args::parameters_schema(&[
            ParamSpec {
                name: "file_path",
                kind: ParamKind::Str,
                required: true,
                description: "Path to edit, resolved by the filesystem backend. Provide `file_path` before `old_string` and `new_string` in the arguments."
                    .to_string(),
            },
            ParamSpec {
                name: "old_string",
                kind: ParamKind::Str,
                required: true,
                description: "Literal text to replace.".to_string(),
            },
            ParamSpec {
                name: "new_string",
                kind: ParamKind::Str,
                required: true,
                description:
                    "Literal replacement text. Use an empty string to delete the match."
                        .to_string(),
            },
            ParamSpec {
                name: "replace_all",
                kind: ParamKind::Bool,
                required: false,
                description: "Replace all matches. Defaults to false; when false, old_string must appear exactly once."
                    .to_string(),
            },
        ]);
        Self {
            ctx: ctx.clone(),
            parameters,
        }
    }
}

/// Validated `edit` arguments after defaulting (the TS `parseEditArgs`).
struct EditInput {
    file_path: String,
    old_string: String,
    new_string: String,
    replace_all: bool,
}

fn parse_edit_args(args: &Value) -> Result<EditInput, ToolFailure> {
    let file_path = args::non_blank_file_path(args)?;
    let old_string = args::get_string(args, "old_string");
    let new_string = args::get_string(args, "new_string");
    if old_string.is_empty() {
        return Err(crate::error::args_error(vec![
            "old_string must be a non-empty string".to_string(),
        ]));
    }
    if old_string == new_string {
        return Err(crate::error::args_error(vec![
            "old_string and new_string must differ".to_string(),
        ]));
    }
    Ok(EditInput {
        file_path,
        old_string,
        new_string,
        replace_all: args::get_optional_bool(args, "replace_all").unwrap_or(false),
    })
}

/// Format an edit success (the TS `formatEditOutput`).
fn format_edit_output(display_path: &str, replace_all: bool) -> String {
    if replace_all {
        format!(
            "The file {display_path} has been updated. All occurrences were successfully replaced."
        )
    } else {
        format!("The file {display_path} has been updated successfully.")
    }
}

/// Decode the file and split content from its line-ending style; matching
/// runs on the LF-normalized content (the TS `editText` rule).
fn read_edit_basis(
    dir: &cap_std::fs::Dir,
    target: &crate::policy::ResolvedTarget,
) -> Result<(String, bool), FsError> {
    let bytes = dir
        .read(&target.relative)
        .map_err(|error| FsError::from_io(&error, "edit", &target.display))?;
    let text = String::from_utf8(bytes).map_err(|_| FsError::NotText {
        verb: "edit",
        path: target.display.clone(),
        reason: "invalid UTF-8 text",
    })?;
    let crlf = text.contains("\r\n");
    Ok((text.replace("\r\n", "\n"), crlf))
}

/// Count non-overlapping occurrences of `needle` in `haystack` (the TS
/// `editText` match loop).
fn count_matches(haystack: &str, needle: &str) -> u64 {
    let mut matches = 0_u64;
    let mut from = 0_usize;
    while let Some(index) = haystack[from..].find(needle) {
        matches += 1;
        from += index + needle.len();
    }
    matches
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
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
                    name: "old_string",
                    kind: ParamKind::Str,
                    required: true,
                    description: String::new(),
                },
                ParamSpec {
                    name: "new_string",
                    kind: ParamKind::Str,
                    required: true,
                    description: String::new(),
                },
                ParamSpec {
                    name: "replace_all",
                    kind: ParamKind::Bool,
                    required: false,
                    description: String::new(),
                },
            ],
            args,
        )?;
        let input = parse_edit_args(args)?;
        let target = self.ctx.policy.resolve(&input.file_path)?;
        let dir = &self.ctx.policy.dir;
        let metadata = dir
            .metadata(&target.relative)
            .map_err(|error| FsError::from_io(&error, "edit", &target.display))?;
        if !metadata.is_file() {
            return Err(FsError::NotRegularFile {
                verb: "edit",
                path: target.display.clone(),
            }
            .into());
        }
        let (before, crlf) = read_edit_basis(dir, &target)?;
        let matches = count_matches(&before, &input.old_string);
        if matches == 0 {
            return Err(FsError::EditNotFound {
                path: target.display.clone(),
            }
            .into());
        }
        if !input.replace_all && matches > 1 {
            return Err(FsError::AmbiguousEdit {
                path: target.display.clone(),
                matches,
            }
            .into());
        }
        let after = before.replace(&input.old_string, &input.new_string);
        let stored = if crlf {
            after.replace('\n', "\r\n")
        } else {
            after.clone()
        };
        dir.write(&target.relative, &stored)
            .map_err(|error| FsError::from_io(&error, "edit", &target.display))?;
        Ok(json!({
            "path": target.display,
            "before": before,
            "after": after,
        }))
    }

    fn render(&self, args: &Value, value: &Value) -> Vec<ContentBlock> {
        let display_path = value
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let replace_all = args
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        vec![ContentBlock::Text {
            text: format_edit_output(display_path, replace_all),
        }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        let path = value
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let before = value
            .get("before")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let after = value
            .get("after")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Some(meta_json("", path, compute_hunk_diffs(path, before, after)))
    }
}
