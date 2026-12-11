//! The `grep` tool: search file contents with a regular expression. Port of
//! `packages/fs/tool-fs-search/src/grep.ts` with the ripgrep `--json`
//! subprocess replaced by an in-process walk over the same traversal rules as
//! [`crate::glob`]. The regex engine is the Rust `regex` crate (ripgrep's
//! syntax is its own dialect of it). Files with invalid UTF-8 are skipped —
//! the TS tool keeps a placeholder line for them; that placeholder route is
//! not ported.
//!
//! The over-cap spill runs in a `tools/post-execute` hook like the TS plugin.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{
    PostReplacement, PostToolAccept, PostToolDecision, Tool, ToolFailure, ToolRunContext,
};
use serde_json::{Map, Value, json};

use crate::FsContext;
use crate::args::{self, ParamKind, ParamSpec};
use crate::error::SearchError;
use crate::glob::GLOB_VCS_EXCLUDES;
use crate::spill::{self, SpillRef};

const NAME: &str = "grep";

/// One parsed match (the TS `GrepMatch`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepMatch {
    /// Display path of the file.
    pub path: String,
    /// 1-based line number.
    pub line_number: u64,
    /// The matched line text (trailing newline stripped).
    pub line: String,
}

/// The `grep` tool.
pub struct GrepTool {
    ctx: Arc<FsContext>,
    parameters: Map<String, Value>,
    description: String,
}

impl GrepTool {
    pub(crate) fn new(ctx: &Arc<FsContext>) -> Self {
        let caps = &ctx.config;
        let parameters = args::parameters_schema(&[
            ParamSpec {
                name: "pattern",
                kind: ParamKind::Str,
                required: true,
                description: "Regular expression to search for (ripgrep syntax).".to_string(),
            },
            ParamSpec {
                name: "path",
                kind: ParamKind::Str,
                required: false,
                description: "File or directory to search. Defaults to the session workspace; a relative path resolves against it."
                    .to_string(),
            },
            ParamSpec {
                name: "include",
                kind: ParamKind::Str,
                required: false,
                description: "One glob filter for which files to search (e.g. \"*.ts\", \"*.{js,jsx}\"). Not a list; negation is not supported."
                    .to_string(),
            },
        ]);
        let description = format!(
            "Search file contents with a ripgrep regular expression. Returns matching lines with line numbers, grouped by file. \
             Returns up to {} matches; a larger result reports where the complete match list was saved.",
            caps.grep_max_matches
        );
        Self {
            ctx: ctx.clone(),
            parameters,
            description,
        }
    }
}

/// Validated `grep` arguments (the TS `parseGrepArgs`).
struct GrepInput {
    pattern: String,
    path: Option<String>,
    include: Option<String>,
}

/// Reject an `include` that is not ONE positive glob filter (the TS
/// `validateInclude`): blank strings, negated patterns, and comma-separated
/// lists. A comma inside a brace group is fine.
fn validate_include(include: &str) -> Result<(), ToolFailure> {
    if include.trim().is_empty() {
        return Err(crate::error::args_error(vec![
            "include must be a non-empty glob when given".to_string(),
        ]));
    }
    if include.starts_with('!') {
        return Err(crate::error::args_error(vec![
            "include must be a positive glob filter; negated patterns (\"!…\") are not supported"
                .to_string(),
        ]));
    }
    let mut brace_depth = 0_i32;
    for char in include.chars() {
        if char == '{' {
            brace_depth += 1;
        } else if char == '}' {
            brace_depth = brace_depth.saturating_sub(1).max(0);
        } else if char == ',' && brace_depth == 0 {
            return Err(crate::error::args_error(vec![
                "include must be one glob, not a comma-separated list (use {a,b} alternation instead)"
                    .to_string(),
            ]));
        }
    }
    Ok(())
}

fn parse_grep_args(args: &Value) -> Result<GrepInput, ToolFailure> {
    let pattern = args::get_string(args, "pattern");
    if pattern.is_empty() {
        return Err(crate::error::args_error(vec![
            "pattern must be a non-empty string".to_string(),
        ]));
    }
    let path = args::get_optional_string(args, "path");
    if let Some(path) = &path
        && path.trim().is_empty()
    {
        return Err(crate::error::args_error(vec![
            "path must be a non-empty string when given".to_string(),
        ]));
    }
    // An exact empty include is treated as omitted; whitespace-only values
    // remain invalid.
    let include = args::get_optional_string(args, "include").filter(|include| !include.is_empty());
    if let Some(include) = &include {
        validate_include(include)?;
    }
    Ok(GrepInput {
        pattern,
        path,
        include,
    })
}

/// Bound one matched-line preview to `max_bytes` (UTF-8 boundary preserved)
/// and mark the cut (the TS `previewLine`).
fn preview_line(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    let mut cut = max_bytes;
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{} (line truncated)", &line[..cut])
}

/// Apply the shared inline cap: preview each retained line and keep the
/// first `max_matches` (the TS `retainGrepMatches`).
pub struct RetainedMatches {
    /// The retained page.
    pub items: Vec<GrepMatch>,
    /// Whether the complete result was capped.
    pub truncated: bool,
    /// How many matches the search found before the cap.
    pub seen: usize,
}

/// Retain the inline page of `matches` (the TS `retainGrepMatches`).
pub fn retain_grep_matches(
    matches: &[GrepMatch],
    max_matches: usize,
    max_line_bytes: usize,
) -> RetainedMatches {
    let kept = matches.len().min(max_matches);
    RetainedMatches {
        items: matches
            .iter()
            .take(kept)
            .map(|m| GrepMatch {
                path: m.path.clone(),
                line_number: m.line_number,
                line: preview_line(&m.line, max_line_bytes),
            })
            .collect(),
        truncated: kept < matches.len(),
        seen: matches.len(),
    }
}

/// Group flat matches by file (first-seen order) into the model-facing body
/// (the TS `formatGrepMatches`).
pub fn format_grep_matches(matches: &[GrepMatch]) -> String {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for m in matches {
        let line = format!("Line {}: {}", m.line_number, m.line);
        match groups.iter_mut().find(|(path, _)| path == &m.path) {
            Some((_, lines)) => lines.push(line),
            None => groups.push((m.path.clone(), vec![line])),
        }
    }
    groups
        .into_iter()
        .map(|(path, lines)| format!("{path}\n{}", lines.join("\n")))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `match` / `matches` for a count.
fn match_noun(count: usize) -> &'static str {
    if count == 1 { "match" } else { "matches" }
}

/// Format the model-facing `grep` result (the TS `formatGrepOutput`).
pub fn format_grep_output(retained: &RetainedMatches, spill_ref: Option<&SpillRef>) -> String {
    let header = if retained.truncated {
        format!(
            "Found {} of {} matches",
            retained.items.len(),
            retained.seen
        )
    } else {
        format!("Found {} {}", retained.seen, match_noun(retained.seen))
    };
    let body = format_grep_matches(&retained.items);
    if !retained.truncated {
        return format!("{header}\n\n{body}");
    }
    let recovery = match spill_ref {
        Some(spill_ref) => format!(
            "Full grep result stored at: {}. {}",
            spill_ref.locator, spill_ref.retrieval_hint
        ),
        None => {
            "The complete result could not be saved; narrow pattern, path, or include to see more."
                .to_string()
        }
    };
    format!("{header}\n\n{body}\n\n({recovery})")
}

/// Format one already-retained match list (the TS `formatRetainedGrep`).
fn format_retained_grep(retained: &RetainedMatches, spill_ref: Option<&SpillRef>) -> String {
    if retained.seen == 0 {
        return "No matches found".to_string();
    }
    format_grep_output(retained, spill_ref)
}

/// The serialized meta payload, byte-capped like the TS `capMetaBytes`.
fn matches_meta(retained: &RetainedMatches, max_bytes: usize) -> Value {
    let mut files: Vec<Value> = Vec::new();
    for m in &retained.items {
        let line = json!({ "lineNumber": m.line_number, "line": m.line });
        match files
            .iter_mut()
            .find(|file| file.get("path").and_then(Value::as_str) == Some(m.path.as_str()))
        {
            Some(file) => {
                if let Some(matches) = file.get_mut("matches").and_then(Value::as_array_mut) {
                    matches.push(line);
                }
            }
            None => files.push(json!({ "path": m.path, "matches": [line] })),
        };
    }
    let mut meta = json!({
        "shape": "matches",
        "files": files,
        "truncated": retained.truncated,
        "total": retained.seen,
    });
    let serialized = |meta: &Value| {
        serde_json::to_string(meta)
            .map(|text| text.len())
            .unwrap_or(0)
    };
    if serialized(&meta) <= max_bytes {
        return meta;
    }
    meta["truncated"] = json!(true);
    while serialized(&meta) > max_bytes {
        let Some(files) = meta.get_mut("files").and_then(Value::as_array_mut) else {
            break;
        };
        if files.len() <= 1 {
            break;
        }
        files.pop();
    }
    meta
}

/// Walk files under `root` collecting regex matches (hidden and ignored
/// files included, VCS stores pruned, symlinks untouched, NUL-containing and
/// invalid-UTF-8 files skipped).
fn collect_matches(
    ctx: &FsContext,
    search_root: &crate::policy::ResolvedTarget,
    regex: &regex::Regex,
    include: Option<&globset::GlobMatcher>,
) -> Result<Vec<GrepMatch>, SearchError> {
    let mut matches = Vec::new();
    let mut stack: Vec<std::path::PathBuf> = Vec::new();
    if search_root.absolute.is_dir() {
        stack.push(search_root.absolute.clone());
    } else if search_root.absolute.is_file() {
        // A file target is searched directly (ripgrep accepts a file path).
        stack.push(search_root.absolute.clone());
    } else {
        return Err(SearchError::Failed(format!(
            "grep could not search \"{}\": not found",
            search_root.display
        )));
    }
    while let Some(entry_path) = stack.pop() {
        if entry_path.is_dir() {
            let entries = match std::fs::read_dir(&entry_path) {
                Ok(entries) => entries,
                Err(error) => {
                    tracing::warn!("grep skipped {}: {error}", entry_path.display());
                    continue;
                }
            };
            let mut names = Vec::new();
            for entry in entries {
                match entry {
                    Ok(entry) => names.push(entry.path()),
                    Err(error) => {
                        tracing::warn!(
                            "grep skipped an entry in {}: {error}",
                            entry_path.display()
                        );
                    }
                }
            }
            names.sort();
            // LIFO stack: push in reverse so traversal pops ascending names
            // (a stable, first-seen file order for the match grouping).
            for path in names.into_iter().rev() {
                let is_dir = path.is_dir();
                let is_symlink = std::fs::symlink_metadata(&path)
                    .map(|metadata| metadata.file_type().is_symlink())
                    .unwrap_or(false);
                if is_symlink {
                    continue;
                }
                if is_dir {
                    let name = path.file_name().map(|name| name.to_string_lossy());
                    if let Some(name) = name
                        && GLOB_VCS_EXCLUDES.contains(&name.as_ref())
                    {
                        continue;
                    }
                    stack.push(path);
                    continue;
                }
                stack.push(path);
            }
            continue;
        }
        let Ok(relative) = entry_path.strip_prefix(ctx.policy.root()) else {
            continue;
        };
        let display = crate::policy::display_of(relative);
        if let Some(include) = include
            && !include.is_match(&display)
        {
            continue;
        }
        let bytes = match std::fs::read(&entry_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!("grep skipped {}: {error}", entry_path.display());
                continue;
            }
        };
        let sample = &bytes[..bytes.len().min(1024)];
        if sample.contains(&0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        for (index, line) in text.split('\n').enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if !regex.is_match(line) {
                continue;
            }
            matches.push(GrepMatch {
                path: display.clone(),
                line_number: index as u64 + 1,
                line: line.to_string(),
            });
        }
    }
    Ok(matches)
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, _ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        args::validate_args(
            &[
                ParamSpec {
                    name: "pattern",
                    kind: ParamKind::Str,
                    required: true,
                    description: String::new(),
                },
                ParamSpec {
                    name: "path",
                    kind: ParamKind::Str,
                    required: false,
                    description: String::new(),
                },
                ParamSpec {
                    name: "include",
                    kind: ParamKind::Str,
                    required: false,
                    description: String::new(),
                },
            ],
            args,
        )?;
        let input = parse_grep_args(args)?;
        let regex = regex::Regex::new(&input.pattern).map_err(|error| {
            SearchError::InvalidPattern(format!("grep pattern rejected: {error}"))
        })?;
        let include = input
            .include
            .as_deref()
            .map(|include| {
                let anchored = if include.contains('/') {
                    include.to_string()
                } else {
                    format!("**/{include}")
                };
                globset::GlobBuilder::new(&anchored)
                    .literal_separator(true)
                    .build()
                    .map(|glob| glob.compile_matcher())
                    .map_err(|error| {
                        SearchError::InvalidPattern(format!("grep include rejected: {error}"))
                    })
            })
            .transpose()?;
        let search_root = match &input.path {
            Some(path) => self.ctx.policy.resolve(path)?,
            None => self.ctx.policy.resolve(".")?,
        };
        let matches = collect_matches(&self.ctx, &search_root, &regex, include.as_ref())?;
        Ok(json!({
            "matches": matches
                .iter()
                .map(|m| json!({
                    "path": m.path,
                    "lineNumber": m.line_number,
                    "line": m.line,
                }))
                .collect::<Vec<_>>(),
        }))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let matches = value
            .get("matches")
            .and_then(Value::as_array)
            .map(|matches| {
                matches
                    .iter()
                    .map(|m| GrepMatch {
                        path: m
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        line_number: m.get("lineNumber").and_then(Value::as_u64).unwrap_or(0),
                        line: m
                            .get("line")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let retained = retain_grep_matches(
            &matches,
            self.ctx.config.grep_max_matches,
            self.ctx.config.grep_max_line_bytes,
        );
        vec![ContentBlock::Text {
            text: format_retained_grep(&retained, None),
        }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        let matches = value
            .get("matches")
            .and_then(Value::as_array)
            .map(|matches| {
                matches
                    .iter()
                    .map(|m| GrepMatch {
                        path: m
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        line_number: m.get("lineNumber").and_then(Value::as_u64).unwrap_or(0),
                        line: m
                            .get("line")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let retained = retain_grep_matches(
            &matches,
            self.ctx.config.grep_max_matches,
            self.ctx.config.grep_max_line_bytes,
        );
        Some(matches_meta(
            &retained,
            self.ctx.config.search_meta_max_bytes,
        ))
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }
}

/// The `tools/post-execute` spill hook of the grep tool (the TS over-cap
/// complete-result recovery). The spill artifact holds the COMPLETE result
/// with previewed lines and no inline cap.
pub(crate) fn grep_spill_hook(ctx: Arc<FsContext>) -> dsh_tools::PostExecuteHook {
    let hook: dsh_tools::PostExecuteHook = std::sync::Arc::new(move |exec, result, next| {
        let ctx = ctx.clone();
        crate::boxed(async move {
            let decision = next.run(exec, result).await;
            let PostToolDecision::Accept(accept) = &decision else {
                return decision;
            };
            let additional_contexts = accept.additional_contexts.clone();
            if exec.name() != NAME || result.is_error() {
                return decision;
            }
            let Some(spill_root) = ctx.config.spill_root.clone() else {
                return decision;
            };
            let matches = result
                .value()
                .and_then(|value| value.get("matches"))
                .and_then(Value::as_array)
                .map(|matches| {
                    matches
                        .iter()
                        .map(|m| GrepMatch {
                            path: m
                                .get("path")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            line_number: m.get("lineNumber").and_then(Value::as_u64).unwrap_or(0),
                            line: m
                                .get("line")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if matches.len() <= ctx.config.grep_max_matches {
                return decision;
            }
            let previewed_all: Vec<GrepMatch> = matches
                .iter()
                .map(|m| GrepMatch {
                    path: m.path.clone(),
                    line_number: m.line_number,
                    line: preview_line(&m.line, ctx.config.grep_max_line_bytes),
                })
                .collect();
            let spill_ref = spill::save_formatted_result(
                &spill_root,
                "grep-results.txt",
                &format!(
                    "Found {} {}\n\n{}",
                    matches.len(),
                    match_noun(matches.len()),
                    format_grep_matches(&previewed_all)
                ),
            );
            let retained = retain_grep_matches(
                &matches,
                ctx.config.grep_max_matches,
                ctx.config.grep_max_line_bytes,
            );
            let text = format_retained_grep(&retained, spill_ref.as_ref());
            PostToolDecision::Accept(PostToolAccept {
                replacement: Some(PostReplacement::Content(vec![ContentBlock::Text { text }])),
                additional_contexts,
            })
        })
    });
    hook
}
