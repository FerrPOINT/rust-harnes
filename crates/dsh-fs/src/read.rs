//! The `read` tool: bounded UTF-8 reads with line-numbered output. Port of
//! `packages/fs/tool-fs/src/read.ts` without the streaming branch (the Rust
//! port reads whole files; the TS stream path exists to bound memory on
//! size-unknown backends) and without the observation emission (the
//! observation policy is not ported).

use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value, json};

use crate::FsContext;
use crate::args::{self, ParamKind, ParamSpec};
use crate::error::FsError;
use crate::language::lang_hint_for_path;
use crate::window::{ReadWindow, build_window, format_read_output};

/// How many leading bytes are sampled for the NUL binary check (the TS text
/// rule on the leading sample).
const BINARY_SAMPLE_BYTES: usize = 8192;

const DESCRIPTION: &str = "Read a UTF-8 text file and return line-numbered content.";

/// The `read` tool.
pub struct ReadTool {
    ctx: Arc<FsContext>,
    parameters: Map<String, Value>,
}

impl ReadTool {
    pub(crate) fn new(ctx: &Arc<FsContext>) -> Self {
        let caps = &ctx.config;
        let parameters = args::parameters_schema(&[
            ParamSpec {
                name: "file_path",
                kind: ParamKind::Str,
                required: true,
                description: "Path to read, resolved by the filesystem backend.".to_string(),
            },
            ParamSpec {
                name: "offset",
                kind: ParamKind::Num,
                required: false,
                description: "1-based first line to return. Defaults to 1.".to_string(),
            },
            ParamSpec {
                name: "limit",
                kind: ParamKind::Num,
                required: false,
                description: format!(
                    "Maximum number of lines to return. Defaults to {}.",
                    caps.read_limit
                ),
            },
        ]);
        Self {
            ctx: ctx.clone(),
            parameters,
        }
    }
}

/// Validated `read` arguments after defaulting (the TS `parseReadArgs`).
struct ReadInput {
    file_path: String,
    offset: u64,
    limit: u64,
}

fn parse_read_args(args: &Value, max_limit: u64) -> Result<ReadInput, ToolFailure> {
    let file_path = args::non_blank_file_path(args)?;
    let offset = match args.get("offset") {
        None => 1,
        Some(value) => args::positive_integer(value, "offset")?,
    };
    let limit = match args.get("limit") {
        None => max_limit,
        Some(value) => args::positive_integer(value, "limit")?,
    };
    if limit > max_limit {
        return Err(crate::error::args_error(vec![format!(
            "limit must be less than or equal to {max_limit}"
        )]));
    }
    Ok(ReadInput {
        file_path,
        offset,
        limit,
    })
}

/// Decode a regular file as UTF-8 text with the TS text rules: the leading
/// sample must not contain NUL, and the whole content must be valid UTF-8.
fn read_text(target: &crate::policy::ResolvedTarget) -> Result<String, FsError> {
    let bytes = std::fs::read(&target.absolute)
        .map_err(|error| FsError::from_io(&error, "read", &target.display))?;
    let sample = &bytes[..bytes.len().min(BINARY_SAMPLE_BYTES)];
    if sample.contains(&0) {
        return Err(FsError::NotText {
            verb: "read",
            path: target.display.clone(),
            reason: "binary file",
        });
    }
    String::from_utf8(bytes).map_err(|_| FsError::NotText {
        verb: "read",
        path: target.display.clone(),
        reason: "invalid UTF-8 text",
    })
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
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
                    name: "offset",
                    kind: ParamKind::Num,
                    required: false,
                    description: String::new(),
                },
                ParamSpec {
                    name: "limit",
                    kind: ParamKind::Num,
                    required: false,
                    description: String::new(),
                },
            ],
            args,
        )?;
        let input = parse_read_args(args, self.ctx.config.read_limit)?;
        let target = self.ctx.policy.resolve(&input.file_path)?;
        let metadata = std::fs::metadata(&target.absolute)
            .map_err(|error| FsError::from_io(&error, "read", &target.display))?;
        if !metadata.is_file() {
            return Err(FsError::NotRegularFile {
                verb: "read",
                path: target.display.clone(),
            }
            .into());
        }
        let text = read_text(&target)?;
        let window = build_window(
            &text,
            &ReadWindow {
                offset: input.offset,
                limit: input.limit,
                max_line_length: self.ctx.config.read_max_line_length,
                max_bytes: self.ctx.config.read_max_bytes,
            },
            &target.display,
        )?;
        Ok(json!({
            "path": target.display,
            "offset": input.offset,
            "lines": window
                .lines
                .iter()
                .map(|line| json!({ "number": line.number, "text": line.text }))
                .collect::<Vec<_>>(),
            "totalLines": window.total_lines,
        }))
    }

    fn render(&self, args: &Value, value: &Value) -> Vec<ContentBlock> {
        let Ok(input) = parse_read_args(args, self.ctx.config.read_limit) else {
            // A render on replayed obsolete args degrades to the raw value;
            // the pipeline only renders validated executions, so this is a
            // defensive branch.
            return vec![ContentBlock::Text {
                text: value.to_string(),
            }];
        };
        let outcome = crate::window::FileReadOutcome {
            offset: value.get("offset").and_then(Value::as_u64).unwrap_or(1),
            lines: value
                .get("lines")
                .and_then(Value::as_array)
                .map(|lines| {
                    lines
                        .iter()
                        .map(|line| crate::window::FileTextLine {
                            number: line.get("number").and_then(Value::as_u64).unwrap_or(0),
                            text: line
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            total_lines: value.get("totalLines").and_then(Value::as_u64).unwrap_or(0),
            truncated_by_bytes: lines_truncated(value, input.limit),
        };
        let display_path = value
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        vec![ContentBlock::Text {
            text: format_read_output(display_path, &outcome),
        }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        let mut meta = json!({
            "path": value.get("path"),
            "offset": value.get("offset"),
            "lines": value.get("lines"),
            "totalLines": value.get("totalLines"),
        });
        if let Some(lang) = value
            .get("path")
            .and_then(Value::as_str)
            .and_then(lang_hint_for_path)
        {
            meta.as_object_mut()
                .map(|object| object.insert("lang".to_string(), json!(lang)));
        }
        Some(meta)
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }
}

/// Reconstruct the byte-cap flag the way the TS render derives it: fewer
/// lines than requested while EOF was not reached.
fn lines_truncated(value: &Value, limit: u64) -> bool {
    let lines = value.get("lines").and_then(Value::as_array);
    let count = lines.map(Vec::len).unwrap_or_default() as u64;
    let offset = value.get("offset").and_then(Value::as_u64).unwrap_or(1);
    let end_line = lines
        .and_then(|lines| lines.last())
        .and_then(|line| line.get("number"))
        .and_then(Value::as_u64)
        .unwrap_or(offset.saturating_sub(1));
    let total = value.get("totalLines").and_then(Value::as_u64).unwrap_or(0);
    count < limit && end_line < total
}
