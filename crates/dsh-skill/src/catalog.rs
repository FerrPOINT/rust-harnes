//! The model-facing session skill catalog (`packages/skill/tool-skill`'s
//! catalog renderers): durable name-and-description entries, the
//! `<available_skills>` reminder text, the catalog digest, and the
//! user-explicit `/name` invocation gesture scan.
//!
//! These are the pure projections of the TS `agent/pre-step` listeners; the
//! listener wiring itself belongs to the agent loop and is an open gate (see
//! the crate README). Texts and digests match TS byte for byte so a future
//! loop integration reuses them unchanged.

use dsh_protocol::ids::MessageId;
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::render::escape_text;
use crate::types::{SkillSummary, is_skill_name};

/// Default maximum normalized description length rendered in the session
/// catalog (`DEFAULT_CATALOG_DESCRIPTION_MAX_LENGTH`).
pub const DEFAULT_CATALOG_DESCRIPTION_MAX_LENGTH: usize = 500;

/// One durable catalog entry mirroring the rendered catalog lines
/// (`SkillCatalogSource['entries']`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    /// Skill name.
    pub name: String,
    /// Normalized, length-capped routing description.
    pub description: String,
}

/// The catalog source payload (`skill-catalog`), serialized as a
/// [`MessageSource::Unknown`] plugin source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogSourceOptions {
    /// Marks a replacement catalog rather than the first publication.
    pub update: bool,
    /// Some discovery failed; entries contain only confirmed skills.
    pub incomplete: bool,
}

/// The durable source kind of catalog messages (`skill-catalog`).
pub const CATALOG_SOURCE_KIND: &str = "skill-catalog";
/// The durable source kind of user-explicit invocation injections
/// (`skill-invocation`).
pub const INVOCATION_SOURCE_KIND: &str = "skill-invocation";

/// Normalize and cap a description for the catalog (`catalogDescription`):
/// whitespace collapses to single spaces, then the text is capped at
/// `max_length` with a `...` marker.
///
/// TS counts UTF-16 code units; this port counts Unicode scalar values. The
/// counts differ only for astral-plane characters.
pub fn catalog_description(value: &str, max_length: usize) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_length {
        return normalized;
    }
    let truncated: String = normalized.chars().take(max_length - 3).collect();
    format!("{truncated}...")
}

/// Durable entries mirroring the rendered catalog lines
/// (`catalogSourceEntries`).
pub fn catalog_source_entries(
    skills: &[SkillSummary],
    description_max_length: usize,
) -> Vec<CatalogEntry> {
    skills
        .iter()
        .map(|skill| CatalogEntry {
            name: skill.name.clone(),
            description: catalog_description(&skill.description, description_max_length),
        })
        .collect()
}

/// Model-facing catalog lines (`renderCatalogEntries`). Names are
/// `is_skill_name`-validated and carry no escapable character; descriptions
/// are escaped so provider text cannot break the frame.
pub fn render_catalog_entries(entries: &[CatalogEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| format!("- `{}`: {}", entry.name, escape_text(&entry.description)))
        .collect()
}

/// The notice appended to incomplete catalogs (`incompleteCatalogNotice`).
pub fn incomplete_catalog_notice() -> &'static str {
    "Some skills could not be checked. Only confirmed skills are listed; a lower-priority \
     definition of the same name may be selected when a preferred source is unavailable. \
     Discovery will be retried on the next request."
}

/// The first publication of the session catalog (`renderCatalogMessage`).
pub fn render_catalog_message(entries: &[CatalogEntry], incomplete: bool) -> UserMessage {
    let availability = if entries.is_empty() {
        "Wait for an updated catalog before calling the `skill` tool. Do not infer skill \
         instructions from an empty catalog."
    } else {
        "If the user names a skill, or the task clearly matches a skill's description, call the \
         `skill` tool with the exact skill name before taking task actions. Load all applicable \
         skills, then follow their full instructions. This catalog contains summaries only; do \
         not infer or follow a skill's instructions until it has been loaded."
    };
    let mut lines = vec![
        "<system-reminder>".to_string(),
        if entries.is_empty() {
            "No skills could be confirmed in this discovery attempt.".to_string()
        } else {
            "A skill is a reusable set of task-specific instructions. The following skills are \
             available in this session:"
                .to_string()
        },
        String::new(),
        "<available_skills>".to_string(),
    ];
    lines.extend(render_catalog_entries(entries));
    lines.push("</available_skills>".to_string());
    lines.push(String::new());
    if incomplete {
        lines.push(incomplete_catalog_notice().to_string());
        lines.push(String::new());
    }
    lines.push(availability.to_string());
    lines.push(
        "A user may also invoke a skill directly; its <skill_content> block then appears in \
         this conversation. Follow it, and do not call the `skill` tool again for that skill."
            .to_string(),
    );
    lines.push("</system-reminder>".to_string());
    catalog_message(lines.join("\n"), entries, incomplete, false)
}

/// A replacement catalog (`renderCatalogUpdate`).
pub fn render_catalog_update(entries: &[CatalogEntry], incomplete: bool) -> UserMessage {
    let availability: Vec<String> = if entries.is_empty() {
        vec![
            if incomplete {
                "No skills could be confirmed in this discovery attempt. Do not use names from \
                 earlier skill catalogs."
                    .to_string()
            } else {
                "No skills are currently available through the `skill` tool. Do not use names \
                 from earlier skill catalogs."
                    .to_string()
            },
            "A user may still invoke a skill directly; its <skill_content> block then appears \
             in this conversation. Follow it, and do not call the `skill` tool for it."
                .to_string(),
        ]
    } else {
        vec![
            "Use only names in this replacement catalog. If the user names a listed skill, or \
             the task clearly matches its description, call the `skill` tool with the exact \
             name before acting."
                .to_string(),
            "A user may also invoke a skill directly; its <skill_content> block then appears \
             in this conversation. Follow it, and do not call the `skill` tool again for that \
             skill."
                .to_string(),
        ]
    };
    let mut lines = vec![
        "<system-reminder>".to_string(),
        if incomplete {
            "Skill discovery is incomplete. This catalog of currently available skills \
             replaces every earlier available-skills list in this session:"
                .to_string()
        } else {
            "The available skill catalog changed. This complete catalog replaces every earlier \
             available-skills list in this session:"
                .to_string()
        },
        String::new(),
        "<available_skills>".to_string(),
    ];
    lines.extend(render_catalog_entries(entries));
    lines.push("</available_skills>".to_string());
    lines.push(String::new());
    if incomplete {
        lines.push(incomplete_catalog_notice().to_string());
        lines.push(String::new());
    }
    lines.extend(availability);
    lines.push("</system-reminder>".to_string());
    catalog_message(lines.join("\n"), entries, incomplete, true)
}

fn catalog_message(
    text: String,
    entries: &[CatalogEntry],
    incomplete: bool,
    update: bool,
) -> UserMessage {
    UserMessage {
        role: UserRole::default(),
        id: MessageId::new(uuid::Uuid::new_v4().to_string()),
        content: vec![ContentBlock::Text { text }],
        source: MessageSource::Unknown(catalog_source_json(entries, incomplete, update)),
    }
}

fn catalog_source_json(entries: &[CatalogEntry], incomplete: bool, update: bool) -> Value {
    let mut source = Map::new();
    source.insert(
        "kind".to_string(),
        Value::String(CATALOG_SOURCE_KIND.to_string()),
    );
    source.insert("form".to_string(), Value::String("catalog".to_string()));
    if update {
        source.insert("update".to_string(), Value::Bool(true));
    }
    source.insert(
        "entries".to_string(),
        serde_json::to_value(entries).unwrap_or(Value::Array(Vec::new())),
    );
    if incomplete {
        source.insert("incomplete".to_string(), Value::Bool(true));
    }
    Value::Object(source)
}

/// The injection source of a user-explicit skill invocation
/// (`SkillInvocationSource`).
pub fn invocation_source_json(name: &str) -> Value {
    let mut source = Map::new();
    source.insert(
        "kind".to_string(),
        Value::String(INVOCATION_SOURCE_KIND.to_string()),
    );
    source.insert("name".to_string(), Value::String(name.to_string()));
    source.insert(
        "form".to_string(),
        Value::String("instructions".to_string()),
    );
    Value::Object(source)
}

/// Catalog identity including completeness so recovery clears a discovery
/// warning even when the entries are unchanged (`digestCatalogEntries`).
pub fn digest_catalog_entries(entries: &[CatalogEntry], incomplete: bool) -> String {
    // JSON per entry rather than a separator character: every separator is
    // itself a legal description character, so only quoting makes the
    // boundary exact.
    let canonical = entries
        .iter()
        .map(|entry| {
            serde_json::to_string(&Value::Array(vec![
                Value::String(entry.name.clone()),
                Value::String(entry.description.clone()),
            ]))
            .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut hasher = Sha256::new();
    if incomplete {
        hasher.update(b"incomplete\n");
    }
    hasher.update(canonical.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Entries of one durable catalog message, or `None` when the record is not
/// a usable catalog (`readCatalogEntries`): an unreadable record is treated
/// as "not this plugin's catalog" rather than failing the step.
pub fn read_catalog_entries(source: &MessageSource) -> Option<Vec<CatalogEntry>> {
    let MessageSource::Unknown(value) = source else {
        return None;
    };
    let entries = value.get("entries")?.as_array()?;
    let mut readable = Vec::with_capacity(entries.len());
    for entry in entries {
        let name = entry.get("name")?.as_str()?;
        if name.is_empty() {
            return None;
        }
        let description = entry.get("description")?.as_str()?;
        readable.push(CatalogEntry {
            name: name.to_string(),
            description: description.to_string(),
        });
    }
    Some(readable)
}

/// `/name` gesture tokens from the claimed user messages, deduplicated in
/// first-seen order (`invokedSkillNames`). Only direct user input is scanned;
/// a token is a whitespace-bounded `/<skill-name>`, so file paths
/// (`/usr/bin`) and fractions (`5/8`) never match.
pub fn invoked_skill_names(messages: &[UserMessage]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for message in messages {
        if !matches!(message.source, MessageSource::User { .. }) {
            continue;
        }
        for block in &message.content {
            let ContentBlock::Text { text } = block else {
                continue;
            };
            for name in scan_gestures(text) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    names
}

/// The `SKILL_GESTURE` scan: a whitespace-bounded `/name` token anywhere in
/// the text. A second `/` or any non-boundary character breaks the match.
fn scan_gestures(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut start = 0;
    while let Some(offset) = text[start..].find('/') {
        let slash = start + offset;
        let boundary_before = text[..slash]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);
        let name_start = slash + 1;
        let name_end = text[name_start..]
            .find(|ch: char| !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'))
            .map_or(text.len(), |width| name_start + width);
        let boundary_after = text[name_end..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace);
        if boundary_before && boundary_after {
            let candidate = &text[name_start..name_end];
            if is_skill_name(candidate) {
                names.push(candidate.to_string());
            }
        }
        start = if name_end > slash {
            name_end
        } else {
            slash + 1
        };
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SkillInvocationPolicy;

    fn entry(name: &str, description: &str) -> CatalogEntry {
        CatalogEntry {
            name: name.to_string(),
            description: description.to_string(),
        }
    }

    fn user_message(text: &str) -> UserMessage {
        UserMessage {
            role: UserRole::default(),
            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            source: MessageSource::User {
                client_time_zone: None,
                rpc_id: None,
            },
        }
    }

    fn text_of(message: &UserMessage) -> &str {
        match &message.content[0] {
            ContentBlock::Text { text } => text,
            _ => panic!("text block"),
        }
    }

    #[test]
    fn description_normalizes_and_caps() {
        assert_eq!(
            catalog_description("  plain  text\n here ", 500),
            "plain text here"
        );
        let long = "a".repeat(600);
        assert_eq!(catalog_description(&long, 10), "aaaaaaa...");
        assert_eq!(catalog_description("exact", 5), "exact");
    }

    /// The exact TS first-publication text with entries.
    #[test]
    fn first_catalog_message_matches_ts() {
        let message = render_catalog_message(
            &[entry("alpha", "A skill."), entry("beta", "B <b>.")],
            false,
        );
        assert_eq!(
            text_of(&message),
            [
                "<system-reminder>",
                "A skill is a reusable set of task-specific instructions. The following skills are available in this session:",
                "",
                "<available_skills>",
                "- `alpha`: A skill.",
                "- `beta`: B &lt;b&gt;.",
                "</available_skills>",
                "",
                "If the user names a skill, or the task clearly matches a skill's description, call the `skill` tool with the exact skill name before taking task actions. Load all applicable skills, then follow their full instructions. This catalog contains summaries only; do not infer or follow a skill's instructions until it has been loaded.",
                "A user may also invoke a skill directly; its <skill_content> block then appears in this conversation. Follow it, and do not call the `skill` tool again for that skill.",
                "</system-reminder>",
            ]
            .join("\n")
        );
        let MessageSource::Unknown(source) = &message.source else {
            panic!("plugin source");
        };
        assert_eq!(
            source.get("kind").and_then(Value::as_str),
            Some("skill-catalog")
        );
        assert_eq!(source.get("form").and_then(Value::as_str), Some("catalog"));
        assert!(source.get("update").is_none());
        assert!(source.get("incomplete").is_none());
    }

    #[test]
    fn empty_first_catalog_message_matches_ts() {
        let message = render_catalog_message(&[], true);
        assert_eq!(
            text_of(&message),
            [
                "<system-reminder>",
                "No skills could be confirmed in this discovery attempt.",
                "",
                "<available_skills>",
                "</available_skills>",
                "",
                "Some skills could not be checked. Only confirmed skills are listed; a lower-priority definition of the same name may be selected when a preferred source is unavailable. Discovery will be retried on the next request.",
                "",
                "Wait for an updated catalog before calling the `skill` tool. Do not infer skill instructions from an empty catalog.",
                "A user may also invoke a skill directly; its <skill_content> block then appears in this conversation. Follow it, and do not call the `skill` tool again for that skill.",
                "</system-reminder>",
            ]
            .join("\n")
        );
    }

    #[test]
    fn catalog_update_variants_match_ts() {
        let complete = render_catalog_update(&[entry("alpha", "A skill.")], false);
        let text = text_of(&complete);
        assert!(text.starts_with(
            "<system-reminder>\nThe available skill catalog changed. This complete catalog replaces every earlier available-skills list in this session:\n"
        ));
        assert!(text.contains(
            "Use only names in this replacement catalog. If the user names a listed skill, or the task clearly matches its description, call the `skill` tool with the exact name before acting."
        ));
        let MessageSource::Unknown(source) = &complete.source else {
            panic!("plugin source");
        };
        assert_eq!(source.get("update").and_then(Value::as_bool), Some(true));

        let empty_complete = render_catalog_update(&[], false);
        assert!(text_of(&empty_complete).contains(
            "No skills are currently available through the `skill` tool. Do not use names from earlier skill catalogs."
        ));
        let empty_incomplete = render_catalog_update(&[], true);
        let text = text_of(&empty_incomplete);
        assert!(text.contains(
            "Skill discovery is incomplete. This catalog of currently available skills replaces every earlier available-skills list in this session:"
        ));
        assert!(text.contains(
            "No skills could be confirmed in this discovery attempt. Do not use names from earlier skill catalogs."
        ));
        assert!(text.contains(
            "A user may still invoke a skill directly; its <skill_content> block then appears in this conversation. Follow it, and do not call the `skill` tool for it."
        ));
    }

    #[test]
    fn digest_includes_completeness() {
        let entries = [entry("alpha", "A skill.")];
        let complete = digest_catalog_entries(&entries, false);
        let incomplete = digest_catalog_entries(&entries, true);
        assert_ne!(complete, incomplete);
        assert_eq!(complete.len(), 64);
        assert_eq!(complete, digest_catalog_entries(&entries, false));
        // JSON quoting makes the boundary exact: ["a","b"]["c","d"] differs
        // from ["a","b"]["c","d"] only through the entry split.
        let split_a = digest_catalog_entries(&[entry("a", "b"), entry("c", "d")], false);
        let split_b = digest_catalog_entries(&[entry("a", "bc"), entry("d", "")], false);
        assert_ne!(split_a, split_b);
    }

    #[test]
    fn read_catalog_entries_is_tolerant() {
        let MessageSource::Unknown(source) =
            render_catalog_message(&[entry("a", "b")], false).source
        else {
            panic!("plugin source");
        };
        assert_eq!(
            read_catalog_entries(&MessageSource::Unknown(source)),
            Some(vec![entry("a", "b")])
        );
        assert_eq!(
            read_catalog_entries(&MessageSource::User {
                client_time_zone: None,
                rpc_id: None
            }),
            None
        );
        assert_eq!(
            read_catalog_entries(&MessageSource::Unknown(
                serde_json::json!({"entries": "no"})
            )),
            None
        );
        assert_eq!(
            read_catalog_entries(&MessageSource::Unknown(serde_json::json!({
                "entries": [{"name": "", "description": "x"}]
            }))),
            None
        );
    }

    /// TS tool-skill.spec.ts: "recognizes a mid-sentence gesture but not
    /// paths, fractions, or broken boundaries".
    #[test]
    fn gesture_scan_matches_ts_boundaries() {
        let found = scan_gestures("Please run /alpha now, then /beta-2.");
        // `/beta-2.` — the trailing `.` breaks the boundary, so only alpha.
        assert_eq!(found, ["alpha"]);
        assert_eq!(scan_gestures("open /usr/bin please"), Vec::<String>::new());
        assert_eq!(scan_gestures("compute 5/8 now"), Vec::<String>::new());
        assert_eq!(scan_gestures("/alpha"), vec!["alpha"]);
        assert_eq!(scan_gestures("x/alpha /beta y/ /gamma/delta"), vec!["beta"]);
        assert_eq!(scan_gestures("/a--b /-c /d-"), Vec::<String>::new());
        assert_eq!(scan_gestures("tab\t/name\nnewline/other/"), vec!["name"]);
    }

    /// TS tool-skill.spec.ts: "never scans non-user sources and dedupes
    /// repeated gestures".
    #[test]
    fn gestures_scan_only_user_sources_and_dedupe() {
        let mut catalog = render_catalog_message(&[entry("alpha", "A skill.")], false);
        catalog.content.push(ContentBlock::Text {
            text: "mention /alpha here".to_string(),
        });
        assert!(invoked_skill_names(&[catalog]).is_empty());
        let messages = vec![
            user_message("run /alpha and /alpha again"),
            user_message("also /beta"),
        ];
        assert_eq!(invoked_skill_names(&messages), ["alpha", "beta"]);
    }

    #[test]
    fn invocation_source_matches_ts() {
        assert_eq!(
            invocation_source_json("demo"),
            serde_json::json!({"kind": "skill-invocation", "name": "demo", "form": "instructions"})
        );
    }

    #[test]
    fn source_entries_project_summaries() {
        let skills = vec![SkillSummary {
            path: None,
            name: "alpha".to_string(),
            description: "  spaced   description ".to_string(),
            when_to_use: None,
            invocation: SkillInvocationPolicy::all(),
            source: "custom".to_string(),
            provider: "static".to_string(),
            resource_base: None,
        }];
        assert_eq!(
            catalog_source_entries(&skills, 500),
            vec![entry("alpha", "spaced description")]
        );
    }
}
