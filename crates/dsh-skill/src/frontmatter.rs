//! SKILL.md frontmatter parsing (`parseSkillFile`, `parseFrontmatter`, and
//! the invocation-policy readers of
//! `packages/skill/skill-filesystem/src/index.ts`).
//!
//! Posture ported from TS: a skill file that cannot be interpreted is
//! *rejected with a reason* ([`SkillFileIgnored`]) and skipped by discovery
//! with an operator-facing warning; discovery never half-parses a skill and
//! never lets one bad file hide its valid siblings.

use serde_json::{Map, Value};

use crate::types::{SkillInvocationPolicy, is_skill_name};
use crate::yaml_min::{YamlError, parse_yaml};

/// One parsed skill file: the frontmatter fields plus the trimmed body
/// (`ParsedSkill`).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedSkill {
    /// Kebab-case identifier from the frontmatter.
    pub name: String,
    /// Routing description from the frontmatter.
    pub description: String,
    /// Optional extra routing guidance.
    pub when_to_use: Option<String>,
    /// Resolved invocation controls.
    pub invocation: SkillInvocationPolicy,
    /// Optional metadata object from the frontmatter.
    pub metadata: Option<Map<String, Value>>,
    /// Markdown instruction body after frontmatter removal, trimmed.
    pub content: String,
}

/// Why a skill file was rejected; the display text is the exact TS warning
/// suffix after `skill file {path} ignored: `.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SkillFileIgnored(pub String);

/// Frontmatter split from the body (`parseFrontmatter` result).
#[derive(Debug, Clone, PartialEq)]
pub struct Frontmatter {
    /// The parsed mapping.
    pub data: Map<String, Value>,
    /// The markdown body after the closing delimiter.
    pub body: String,
}

/// Split and parse the YAML frontmatter (`parseFrontmatter`).
///
/// Returns `Ok(None)` when the file has no complete `---` fence or the parsed
/// YAML is not a mapping (the TS "missing YAML frontmatter" case), and `Err`
/// when the YAML itself is invalid.
pub fn parse_frontmatter(raw: &str) -> Result<Option<Frontmatter>, YamlError> {
    let Some(first_line_end) = raw.find('\n') else {
        return Ok(None);
    };
    let first_line = raw[..first_line_end]
        .strip_suffix('\r')
        .unwrap_or(&raw[..first_line_end]);
    if first_line != "---" {
        return Ok(None);
    }
    let start = first_line_end + 1;
    let Some(closing) = find_closing_frontmatter(raw, start) else {
        return Ok(None);
    };
    let parsed = parse_yaml(&raw[start..closing.start])?;
    match parsed {
        Value::Object(data) => Ok(Some(Frontmatter {
            data,
            body: raw[closing.body_start..].to_string(),
        })),
        _ => Ok(None),
    }
}

struct Closing {
    start: usize,
    body_start: usize,
}

/// Find the first later line that is exactly `---` (`findClosingFrontmatter`).
fn find_closing_frontmatter(raw: &str, start: usize) -> Option<Closing> {
    let mut line_start = start;
    while line_start <= raw.len() {
        let next_newline = raw[line_start..].find('\n').map(|index| line_start + index);
        let line_end = next_newline.unwrap_or(raw.len());
        let line = raw[line_start..line_end]
            .strip_suffix('\r')
            .unwrap_or(&raw[line_start..line_end]);
        if line == "---" {
            return Some(Closing {
                start: line_start,
                body_start: next_newline.map_or(raw.len(), |index| index + 1),
            });
        }
        line_start = next_newline? + 1;
    }
    None
}

/// Parse one skill file's text into a [`ParsedSkill`]
/// (`parseSkillFile`'s parsing half; reading belongs to the provider).
pub fn parse_skill_content(raw: &str) -> Result<ParsedSkill, SkillFileIgnored> {
    let parsed = match parse_frontmatter(raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            return Err(SkillFileIgnored(format!(
                "invalid YAML frontmatter: {error}"
            )));
        }
    };
    let Some(frontmatter) = parsed else {
        return Err(SkillFileIgnored("missing YAML frontmatter".to_string()));
    };
    let data = &frontmatter.data;
    let name = string_field(data, "name");
    let description = string_field(data, "description");
    let (Some(name), Some(description)) = (name, description) else {
        return Err(SkillFileIgnored(
            "frontmatter requires name and description".to_string(),
        ));
    };
    if !is_skill_name(&name) {
        return Err(SkillFileIgnored(format!("invalid skill name \"{name}\"")));
    }
    let invocation = parse_invocation_policy(data)
        .map_err(|error| SkillFileIgnored(format!("invalid invocation frontmatter: {error}")))?;
    Ok(ParsedSkill {
        name,
        description,
        when_to_use: optional_string(data, "whenToUse"),
        invocation,
        metadata: optional_metadata(data),
        content: frontmatter.body.trim().to_string(),
    })
}

fn string_field(data: &Map<String, Value>, key: &str) -> Option<String> {
    match data.get(key) {
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        _ => None,
    }
}

fn optional_string(data: &Map<String, Value>, key: &str) -> Option<String> {
    string_field(data, key)
}

fn optional_metadata(data: &Map<String, Value>) -> Option<Map<String, Value>> {
    match data.get("metadata") {
        Some(Value::Object(metadata)) => Some(metadata.clone()),
        _ => None,
    }
}

/// The invocation-policy frontmatter reader (`parseInvocationPolicy`).
fn parse_invocation_policy(data: &Map<String, Value>) -> Result<SkillInvocationPolicy, YamlError> {
    reject_legacy_invocation_key(data, "disableModelInvocation", "disable-model-invocation")?;
    reject_legacy_invocation_key(data, "modelInvocable", "disable-model-invocation")?;
    reject_legacy_invocation_key(data, "userInvocable", "user-invocable")?;
    let disable_model_invocation = frontmatter_boolean(data, "disable-model-invocation")?;
    let user_invocable = frontmatter_boolean(data, "user-invocable")?;
    Ok(SkillInvocationPolicy {
        model_invocable: disable_model_invocation != Some(true),
        user_invocable: user_invocable != Some(false),
    })
}

fn reject_legacy_invocation_key(
    data: &Map<String, Value>,
    legacy: &str,
    canonical: &str,
) -> Result<(), YamlError> {
    if data.contains_key(legacy) {
        return Err(YamlError(format!(
            "frontmatter field \"{legacy}\" is unsupported; use \"{canonical}\""
        )));
    }
    Ok(())
}

/// The documented boolean spellings (`frontmatterBoolean`): booleans, `1`/`0`
/// numbers and strings, and case-insensitive
/// `true`/`yes`/`on`/`false`/`no`/`off`.
fn frontmatter_boolean(data: &Map<String, Value>, key: &str) -> Result<Option<bool>, YamlError> {
    let Some(value) = data.get(key) else {
        return Ok(None);
    };
    let parsed = match value {
        Value::Bool(value) => Some(*value),
        Value::Number(number) if number.as_i64() == Some(1) => Some(true),
        Value::Number(number) if number.as_i64() == Some(0) => Some(false),
        Value::String(value) if value == "1" => Some(true),
        Value::String(value) if value == "0" => Some(false),
        Value::String(value) => match value.to_lowercase().as_str() {
            "true" | "yes" | "on" => Some(true),
            "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    };
    parsed
        .map(Some)
        .ok_or_else(|| YamlError(format!("frontmatter field \"{key}\" must be a boolean")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn skill_md(name: &str, description: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\n\nBody.\n")
    }

    #[test]
    fn parses_a_flat_skill_and_trims_the_body() {
        let parsed = parse_skill_content(&skill_md("demo", "A demo")).expect("valid skill");
        assert_eq!(parsed.name, "demo");
        assert_eq!(parsed.description, "A demo");
        assert_eq!(parsed.when_to_use, None);
        assert_eq!(parsed.invocation, SkillInvocationPolicy::all());
        assert_eq!(parsed.metadata, None);
        assert_eq!(parsed.content, "Body.");
    }

    #[test]
    fn parses_optional_fields() {
        let raw = "---\nname: demo\ndescription: A demo\nwhenToUse: When demoing\nmetadata:\n  marker: \"----\"\n---\n\nBody.\n";
        let parsed = parse_skill_content(raw).expect("valid skill");
        assert_eq!(parsed.when_to_use.as_deref(), Some("When demoing"));
        assert_eq!(
            parsed.metadata,
            Some(
                json!({"marker": "----"})
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
            )
        );
    }

    #[test]
    fn missing_frontmatter_is_rejected() {
        let error = parse_skill_content("# No frontmatter\n").expect_err("rejected");
        assert_eq!(error.to_string(), "missing YAML frontmatter");
    }

    #[test]
    fn invalid_yaml_is_rejected_loudly() {
        let error = parse_skill_content("---\nname: bad\ndescription: [unclosed\n---\n\nBad.\n")
            .expect_err("rejected");
        assert!(error.to_string().starts_with("invalid YAML frontmatter: "));
    }

    #[test]
    fn missing_name_or_description_is_rejected() {
        let error =
            parse_skill_content("---\nname: only-name\n---\n\nBody.\n").expect_err("rejected");
        assert_eq!(
            error.to_string(),
            "frontmatter requires name and description"
        );
    }

    #[test]
    fn invalid_name_is_rejected() {
        let error = parse_skill_content(&skill_md("Bad_Name", "A demo")).expect_err("rejected");
        assert_eq!(error.to_string(), "invalid skill name \"Bad_Name\"");
    }

    /// TS skill-filesystem.spec.ts: "accepts the documented boolean spellings
    /// for invocation frontmatter".
    #[test]
    fn accepts_the_documented_boolean_spellings() {
        let truthy = ["true", "TRUE", "\"true\"", "yes", "ON", "1", "\"1\""];
        let falsy = ["false", "FALSE", "\"false\"", "no", "OFF", "0", "\"0\""];
        for (index, value) in truthy.iter().enumerate() {
            let raw = format!(
                "---\nname: truthy-{index}\ndescription: Truthy\ndisable-model-invocation: {value}\n---\n\nTruthy.\n"
            );
            let parsed = parse_skill_content(&raw).expect("truthy spelling parses");
            assert!(!parsed.invocation.model_invocable, "{value}");
            assert!(parsed.invocation.user_invocable, "{value}");
        }
        for (index, value) in falsy.iter().enumerate() {
            let raw = format!(
                "---\nname: falsy-{index}\ndescription: Falsy\nuser-invocable: {value}\n---\n\nFalsy.\n"
            );
            let parsed = parse_skill_content(&raw).expect("falsy spelling parses");
            assert!(parsed.invocation.model_invocable, "{value}");
            assert!(!parsed.invocation.user_invocable, "{value}");
        }
    }

    /// TS skill-filesystem.spec.ts: "rejects legacy and invalid invocation
    /// frontmatter".
    #[test]
    fn rejects_legacy_and_invalid_invocation_frontmatter() {
        let invalid = [
            (
                "disableModelInvocation: true",
                "frontmatter field \"disableModelInvocation\" is unsupported; use \"disable-model-invocation\"",
            ),
            (
                "modelInvocable: false",
                "frontmatter field \"modelInvocable\" is unsupported; use \"disable-model-invocation\"",
            ),
            (
                "userInvocable: false",
                "frontmatter field \"userInvocable\" is unsupported; use \"user-invocable\"",
            ),
            (
                "disable-model-invocation: maybe",
                "frontmatter field \"disable-model-invocation\" must be a boolean",
            ),
            (
                "user-invocable: null",
                "frontmatter field \"user-invocable\" must be a boolean",
            ),
        ];
        for (field, message) in invalid {
            let raw = format!("---\nname: bad\ndescription: Bad\n{field}\n---\n\nBad.\n");
            let error = parse_skill_content(&raw).expect_err("rejected");
            assert_eq!(
                error.to_string(),
                format!("invalid invocation frontmatter: {message}")
            );
        }
    }

    /// TS skill-filesystem.spec.ts: "supports CRLF frontmatter and ignores
    /// delimiter-looking text inside YAML values".
    #[test]
    fn supports_crlf_and_delimiter_looking_text() {
        let crlf = [
            "---",
            "name: crlf-skill",
            "description: CRLF skill",
            "metadata:",
            "  marker: \"----\"",
            "---",
            "",
            "CRLF body.",
        ]
        .join("\r\n");
        let parsed = parse_skill_content(&crlf).expect("CRLF skill parses");
        assert_eq!(parsed.content, "CRLF body.");
        assert_eq!(
            parsed.metadata,
            Some(
                json!({"marker": "----"})
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
            )
        );

        let block = [
            "---",
            "name: block-skill",
            "description: |",
            "  Includes a ---- marker that is not a delimiter.",
            "---",
            "",
            "Block body.",
        ]
        .join("\n");
        let parsed = parse_skill_content(&block).expect("block skill parses");
        assert_eq!(
            parsed.description,
            "Includes a ---- marker that is not a delimiter.\n"
        );
        assert_eq!(parsed.content, "Block body.");
    }

    #[test]
    fn non_mapping_frontmatter_is_missing_frontmatter() {
        assert!(
            parse_frontmatter("---\n- a\n- b\n---\n\nBody.\n")
                .expect("parses")
                .is_none()
        );
    }

    #[test]
    fn unclosed_frontmatter_is_missing_frontmatter() {
        assert!(
            parse_frontmatter("---\nname: demo\n")
                .expect("parses")
                .is_none()
        );
        assert!(parse_frontmatter("---").expect("parses").is_none());
        assert!(parse_frontmatter("no newline").expect("parses").is_none());
    }
}
