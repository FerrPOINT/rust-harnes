//! The `glob` tool: discover files whose paths match a glob pattern, in
//! modification-time order. Port of
//! `packages/fs/tool-fs-search/src/glob.ts` with the ripgrep subprocess
//! replaced by an in-process walk: traversal includes hidden and ignored
//! files, prunes VCS metadata stores ([`GLOB_VCS_EXCLUDES`]), and matches
//! with gitignore-glob semantics (`globset`, the matcher ripgrep itself
//! uses). Symlinks are not followed.
//!
//! The directory-prefix pruning optimization (`--glob=!** {dirs}/`) is a
//! performance detail of the argv builder and is not ported. The over-cap
//! spill runs in a `tools/post-execute` hook like the TS plugin.

use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{
    PostReplacement, PostToolAccept, PostToolDecision, Tool, ToolFailure, ToolRunContext,
};
use serde_json::{Map, Value, json};

use crate::FsContext;
use crate::args::{self, ParamKind, ParamSpec};
use crate::error::SearchError;
use crate::spill::{self, SpillRef};

/// Directory names the walk never descends into: VCS metadata stores.
pub const GLOB_VCS_EXCLUDES: &[&str] = &[".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

const NAME: &str = "glob";

/// The `glob` tool.
pub struct GlobTool {
    ctx: Arc<FsContext>,
    parameters: Map<String, Value>,
    description: String,
}

impl GlobTool {
    pub(crate) fn new(ctx: &Arc<FsContext>) -> Self {
        let caps = &ctx.config;
        let over_cap = if caps.sample_over_cap_glob_results {
            "is sampled across top-level entries"
        } else {
            "keeps the first paths"
        };
        let parameters = args::parameters_schema(&[
            ParamSpec {
                name: "pattern",
                kind: ParamKind::Str,
                required: true,
                description: "Glob pattern to match file paths against (e.g. \"**/*.ts\", \"src/**/*.test.js\"). A pattern with no \"/\" matches the basename at any depth, so \"*\" and \"*.ts\" both search the whole tree; include a separator to anchor the depth."
                    .to_string(),
            },
            ParamSpec {
                name: "path",
                kind: ParamKind::Str,
                required: false,
                description: "Directory to search in. Defaults to the session workspace; a relative path resolves against it."
                    .to_string(),
            },
        ]);
        let description = format!(
            "Find files, not directories, whose paths match a glob pattern, including hidden and ignored files. \
             Returns up to {} paths in modification-time order; a larger result {over_cap} \
             and reports where the complete list was saved.",
            caps.glob_max_results
        );
        Self {
            ctx: ctx.clone(),
            parameters,
            description,
        }
    }
}

/// Validated `glob` arguments (the TS `parseGlobArgs`).
struct GlobInput {
    pattern: String,
    path: Option<String>,
}

fn parse_glob_args(args: &Value) -> Result<GlobInput, ToolFailure> {
    let pattern = args::get_string(args, "pattern");
    if pattern.trim().is_empty() {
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
    Ok(GlobInput { pattern, path })
}

/// One discovered file: its display path and modification time.
struct GlobHit {
    display: String,
    modified: SystemTime,
}

/// The display root of the canonical value (the TS value `root` field: the
/// path argument mapped to the workdir-relative display space, or `.`).
fn value_root(input: &GlobInput, ctx: &FsContext) -> String {
    match &input.path {
        None => ".".to_string(),
        Some(path) => ctx.policy.to_workdir_relative(path),
    }
}

/// Compile the gitignore-glob matcher (the semantics ripgrep's `--glob`
/// uses). A pattern without a `/` matches the basename at any depth (the
/// tool's documented contract), expressed as a `**/` prefix; slash-bearing
/// patterns stay anchored, with `*` never crossing separators.
fn compile_pattern(pattern: &str) -> Result<globset::GlobMatcher, SearchError> {
    let anchored = if pattern.contains('/') {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    };
    let glob = globset::GlobBuilder::new(&anchored)
        .literal_separator(true)
        .build()
        .map_err(|error| SearchError::InvalidPattern(format!("glob pattern rejected: {error}")))?;
    Ok(glob.compile_matcher())
}

/// Walk the search root collecting files the pattern admits, hidden and
/// ignored files included, VCS stores pruned, symlinks untouched.
fn collect_hits(
    ctx: &FsContext,
    search_root: &crate::policy::ResolvedTarget,
    matcher: &globset::GlobMatcher,
) -> Result<Vec<GlobHit>, SearchError> {
    let metadata = std::fs::metadata(&search_root.absolute).map_err(|error| {
        SearchError::Failed(format!(
            "glob could not search \"{}\": {error}",
            search_root.display
        ))
    })?;
    if !metadata.is_dir() {
        return Err(SearchError::Failed(format!(
            "glob could not search \"{}\": not a directory",
            search_root.display
        )));
    }
    let mut hits = Vec::new();
    let mut stack = vec![search_root.absolute.clone()];
    while let Some(directory) = stack.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!("glob skipped {}: {error}", directory.display());
                continue;
            }
        };
        let mut names = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => names.push(entry),
                Err(error) => {
                    tracing::warn!("glob skipped an entry in {}: {error}", directory.display());
                }
            }
        }
        names.sort_by_key(|entry| entry.file_name());
        for entry in names {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                let name = entry.file_name();
                if GLOB_VCS_EXCLUDES.contains(&name.to_string_lossy().as_ref()) {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Ok(relative) = path.strip_prefix(ctx.policy.root()) else {
                continue;
            };
            let display = crate::policy::display_of(relative);
            if !matcher.is_match(&display) {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            hits.push(GlobHit { display, modified });
        }
    }
    // Modification-time order, newest first (ripgrep --sort=modified);
    // ties break by display path for a deterministic result.
    hits.sort_by(|left, right| {
        right
            .modified
            .cmp(&left.modified)
            .then_with(|| left.display.cmp(&right.display))
    });
    Ok(hits)
}

/// The leading path segment of a display path relative to the search root —
/// the top-level entry the path sits under (`topLevelSegment`).
fn top_level_segment(path: &str, root: &str) -> String {
    let trimmed = if root == "." {
        path
    } else {
        path.strip_prefix(&format!("{root}/")).unwrap_or(path)
    };
    let trimmed = trimmed.trim_start_matches('/');
    match trimmed.find('/') {
        Some(index) => trimmed[..index].to_string(),
        None => trimmed.to_string(),
    }
}

/// The inline page of a capped result, plus how much of the complete
/// result's top level it reaches (the TS `GlobSample`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobSample {
    /// Paths to show inline, grouped by top-level entry.
    pub items: Vec<String>,
    /// Distinct top-level entries the shown paths reach.
    pub shown: usize,
    /// Distinct top-level entries across the complete result.
    pub total: usize,
}

/// Choose the inline page of an over-cap result by round-robin across the
/// complete result's top-level entries (the TS `sampleAcrossTopLevel`).
pub fn sample_across_top_level(paths: &[String], max_items: usize, root: &str) -> GlobSample {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for path in paths {
        let key = top_level_segment(path, root);
        match groups.iter_mut().find(|(group, _)| group == &key) {
            Some((_, items)) => items.push(path.clone()),
            None => groups.push((key, vec![path.clone()])),
        }
    }
    let mut taken: Vec<Vec<String>> = Vec::new();
    let mut count = 0_usize;
    let mut active: Vec<usize> = (0..groups.len()).collect();
    let mut cursor: Vec<usize> = vec![0; groups.len()];
    while !active.is_empty() && count < max_items {
        let mut next_active = Vec::new();
        for group_index in active {
            if count >= max_items {
                break;
            }
            let index = cursor[group_index];
            let path = groups[group_index].1[index].clone();
            count += 1;
            if group_index >= taken.len() {
                taken.resize(group_index + 1, Vec::new());
            }
            taken[group_index].push(path);
            if index + 1 < groups[group_index].1.len() {
                cursor[group_index] = index + 1;
                next_active.push(group_index);
            }
        }
        active = next_active;
    }
    let shown = taken.iter().filter(|group| !group.is_empty()).count();
    GlobSample {
        items: taken.into_iter().flatten().collect(),
        shown,
        total: groups.len(),
    }
}

/// Bound and format one canonical path list (the TS `renderGlobPaths`).
pub fn render_glob_paths(
    paths: &[String],
    config: &crate::config::FsToolsConfig,
    root: &str,
    spill_ref: Option<&SpillRef>,
) -> String {
    if paths.is_empty() {
        return "No files found".to_string();
    }
    if paths.len() <= config.glob_max_results {
        return paths.join("\n");
    }
    if !config.sample_over_cap_glob_results {
        return format_glob_page(
            &paths[..config.glob_max_results],
            paths.len(),
            spill_ref,
            ".",
        );
    }
    let sample = sample_across_top_level(paths, config.glob_max_results, root);
    format_glob_sample(&sample, paths.len(), spill_ref)
}

/// Format a capped sampled page and its complete-result recovery path (the
/// TS `formatGlobOutput`).
fn format_glob_sample(sample: &GlobSample, seen: usize, spill_ref: Option<&SpillRef>) -> String {
    let basis = if sample.total == seen {
        ".".to_string()
    } else {
        let mut basis = format!(
            ", sampled across {} of the {} top-level entries this pattern matched instead of taken in modification-time order.",
            sample.shown, sample.total
        );
        if sample.shown < sample.total {
            basis.push_str(" Narrow path to inspect a specific subtree.");
        }
        basis
    };
    format_glob_page(&sample.items, seen, spill_ref, &basis)
}

/// Format one bounded page and the recovery path for its complete result
/// (the TS `formatGlobPage`).
fn format_glob_page(
    items: &[String],
    seen: usize,
    spill_ref: Option<&SpillRef>,
    basis: &str,
) -> String {
    let recovery = match spill_ref {
        Some(spill_ref) => format!(
            "Full sorted result stored at: {}. {}",
            spill_ref.locator, spill_ref.retrieval_hint
        ),
        None => "The complete result could not be saved; narrow pattern or path to see more."
            .to_string(),
    };
    format!(
        "{}\n\n(Showing {} of {seen} paths{basis} {recovery})",
        items.join("\n"),
        items.len()
    )
}

/// The inline page a result shows, computed the same way for the text render
/// and the `meta` projection (the TS `globCardPage`).
fn card_page(
    paths: &[String],
    config: &crate::config::FsToolsConfig,
    root: &str,
) -> (Vec<String>, bool) {
    if paths.len() <= config.glob_max_results {
        return (paths.to_vec(), false);
    }
    if !config.sample_over_cap_glob_results {
        return (paths[..config.glob_max_results].to_vec(), true);
    }
    (
        sample_across_top_level(paths, config.glob_max_results, root).items,
        true,
    )
}

/// The serialized meta payload, byte-capped like the TS `capMetaBytes`.
fn paths_meta(page: Vec<String>, truncated: bool, total: usize, max_bytes: usize) -> Value {
    let mut meta = json!({
        "shape": "paths",
        "paths": page,
        "truncated": truncated,
        "total": total,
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
        let Some(paths) = meta.get_mut("paths").and_then(Value::as_array_mut) else {
            break;
        };
        if paths.len() <= 1 {
            break;
        }
        paths.pop();
    }
    meta
}

#[async_trait]
impl Tool for GlobTool {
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
            ],
            args,
        )?;
        let input = parse_glob_args(args)?;
        let matcher = compile_pattern(&input.pattern)?;
        let search_root = match &input.path {
            Some(path) => self.ctx.policy.resolve(path)?,
            None => self.ctx.policy.resolve(".")?,
        };
        let hits = collect_hits(&self.ctx, &search_root, &matcher)?;
        let paths: Vec<String> = hits.into_iter().map(|hit| hit.display).collect();
        Ok(json!({
            "root": value_root(&input, &self.ctx),
            "paths": paths,
        }))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let root = value.get("root").and_then(Value::as_str).unwrap_or(".");
        let paths = value
            .get("paths")
            .and_then(Value::as_array)
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        vec![ContentBlock::Text {
            text: render_glob_paths(&paths, &self.ctx.config, root, None),
        }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        let root = value.get("root").and_then(Value::as_str).unwrap_or(".");
        let paths = value
            .get("paths")
            .and_then(Value::as_array)
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let (page, truncated) = card_page(&paths, &self.ctx.config, root);
        Some(paths_meta(
            page,
            truncated,
            paths.len(),
            self.ctx.config.search_meta_max_bytes,
        ))
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }
}

/// The `tools/post-execute` spill hook of the glob tool (the TS over-cap
/// complete-result recovery). Only an accepted successful result of THIS
/// tool with more paths than the inline cap is rewritten; everything else
/// passes through.
pub(crate) fn glob_spill_hook(ctx: Arc<FsContext>) -> dsh_tools::PostExecuteHook {
    let hook: dsh_tools::PostExecuteHook = std::sync::Arc::new(move |exec, result, next| {
        let ctx = ctx.clone();
        crate::boxed(async move {
            let decision = next.run(exec, result).await;
            if !matches!(decision, PostToolDecision::Accept(_)) {
                return decision;
            }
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
            let root = result
                .value()
                .and_then(|value| value.get("root"))
                .and_then(Value::as_str)
                .unwrap_or(".")
                .to_string();
            let paths = result
                .value()
                .and_then(|value| value.get("paths"))
                .and_then(Value::as_array)
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if paths.len() <= ctx.config.glob_max_results {
                return decision;
            }
            let spill_ref =
                spill::save_formatted_result(&spill_root, "glob-results.txt", &paths.join("\n"));
            let text = render_glob_paths(&paths, &ctx.config, &root, spill_ref.as_ref());
            PostToolDecision::Accept(PostToolAccept {
                replacement: Some(PostReplacement::Content(vec![ContentBlock::Text { text }])),
                additional_contexts,
            })
        })
    });
    hook
}
