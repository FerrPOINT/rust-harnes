use std::collections::HashMap;
use std::path::Path;

use dsh_protocol::lsp::{Location, QueryResult};
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use super::config::Limits;

pub(super) fn format(result: &Value, limits: &Limits) -> String {
    let (label, text) = match QueryResult::deserialize(result) {
        Ok(QueryResult::Locations {
            locations,
            resolved_workspace_uri,
        }) => (
            "locations",
            format_locations(locations, &resolved_workspace_uri, limits.locations),
        ),
        Ok(QueryResult::Hover { hover }) => (
            "hover",
            hover.map_or("No hover information.".into(), |doc| doc.contents),
        ),
        Err(_) => return "The language server response could not be rendered.".into(),
    };
    if text.encode_utf16().count() <= limits.result_chars {
        return text;
    }
    let cap = limits.result_chars;
    let notice = format!("\n… {label} truncated (limit {cap} characters).");
    let available = cap.saturating_sub(notice.encode_utf16().count());
    format!(
        "{}{}",
        utf16_prefix(&text, available),
        utf16_prefix(&notice, cap)
    )
}

fn format_locations(locations: Vec<Location>, workspace: &str, cap: usize) -> String {
    if locations.is_empty() {
        return "No results.".into();
    }
    let workspace = file_path(workspace);
    let omitted = locations.len().saturating_sub(cap);
    let mut keys = HashMap::new();
    let mut groups: Vec<Vec<String>> = Vec::new();
    for location in locations.into_iter().take(cap) {
        let path = file_path(&location.uri).map_or(location.uri, |path| {
            let relative = workspace
                .as_deref()
                .and_then(|root| path.strip_prefix(root).ok());
            let display = match relative {
                Some(path) if path.as_os_str().is_empty() => Path::new("."),
                Some(path) => path,
                None => &path,
            };
            display.to_string_lossy().replace('\\', "/")
        });
        let line = u64::from(location.range.start.line) + 1;
        let column = u64::from(location.range.start.character) + 1;
        let entry = format!("{path}:{line}:{column}");
        let index = keys.entry(path).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[*index].push(entry);
    }
    let mut lines: Vec<_> = groups.into_iter().flatten().collect();
    if omitted != 0 {
        let noun = if omitted == 1 {
            "location"
        } else {
            "locations"
        };
        lines.push(format!("… {omitted} more {noun} omitted (limit {cap})."));
    }
    lines.join("\n")
}

fn file_path(uri: &str) -> Option<std::path::PathBuf> {
    let url = Url::parse(uri).ok()?;
    let lower = url.path().to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%00") || cfg!(windows) && lower.contains("%5c") {
        return None;
    }
    url.to_file_path().ok()
}

fn utf16_prefix(text: &str, mut remaining: usize) -> &str {
    for (offset, ch) in text.char_indices() {
        let Some(next) = remaining.checked_sub(ch.len_utf16()) else {
            return &text[..offset];
        };
        remaining = next;
    }
    text
}
