//! Model-facing rendering of loaded skills (`renderSkillContent` and its
//! escaping helpers from `packages/skill/skill/src/index.ts`).
//!
//! The output is shared verbatim by the `skill` tool result and the
//! user-explicit invocation injection, so the model sees one canonical
//! `<skill_content>` shape on both paths.

use crate::types::{SkillDefinition, SkillResourceBase};

/// Render one loaded skill for the model (`renderSkillContent`). The name
/// rides an escaped attribute; the body is embedded verbatim (skills are
/// trusted local content).
pub fn render_skill_content(skill: &SkillDefinition) -> String {
    let mut lines = vec![
        format!(
            "<skill_content name=\"{}\">",
            escape_attr(&skill.summary.name)
        ),
        "<skill_resources>".to_string(),
    ];
    lines.extend(render_resource_hint(
        &skill.summary.provider,
        skill.summary.resource_base.as_ref(),
    ));
    lines.push("</skill_resources>".to_string());
    lines.push(String::new());
    lines.push("<skill_instructions>".to_string());
    lines.push(skill.content.clone());
    lines.push("</skill_instructions>".to_string());
    lines.push("</skill_content>".to_string());
    lines.join("\n")
}

fn render_resource_hint(provider: &str, base: Option<&SkillResourceBase>) -> Vec<String> {
    match base {
        None => vec![
            format!(
                "Resources for this skill are managed by provider \"{}\".",
                escape_text(provider)
            ),
            "Load referenced resources only as needed.".to_string(),
        ],
        Some(SkillResourceBase::Directory { path }) => vec![
            format!("Base directory for this skill: {}", escape_text(path)),
            "Resolve relative paths mentioned by this skill against the base directory before \
             using them. Load referenced resources only as needed."
                .to_string(),
        ],
        Some(SkillResourceBase::Url { url }) => vec![
            format!("Base URL for this skill: {}", escape_text(url)),
            "Resolve relative URLs mentioned by this skill against the base URL before using \
             them. Load referenced resources only as needed."
                .to_string(),
        ],
        Some(SkillResourceBase::Opaque { description }) => vec![
            format!("Resources for this skill: {}", escape_text(description)),
            "Load referenced resources only as needed.".to_string(),
        ],
    }
}

fn escape_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
}

/// Escape model-facing prose embedded inside skill markup so
/// provider-supplied text cannot open or close framing tags (`escapeText`).
pub fn escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{SkillInvocationPolicy, SkillSummary};

    fn definition(
        provider: &str,
        resource_base: Option<SkillResourceBase>,
        content: &str,
    ) -> SkillDefinition {
        SkillDefinition {
            summary: SkillSummary {
                path: None,
                name: "demo-skill".to_string(),
                description: "Demo".to_string(),
                when_to_use: None,
                invocation: SkillInvocationPolicy::all(),
                source: "custom".to_string(),
                provider: provider.to_string(),
                resource_base,
            },
            content: content.to_string(),
            metadata: None,
        }
    }

    /// TS skill.spec.ts: "renders a directory-based skill with the shared
    /// wrapper".
    #[test]
    fn renders_a_directory_based_skill_with_the_shared_wrapper() {
        let skill = definition(
            "filesystem",
            Some(SkillResourceBase::Directory {
                path: "/skills/demo-skill".to_string(),
            }),
            "Follow the demo instructions.",
        );
        assert_eq!(
            render_skill_content(&skill),
            [
                "<skill_content name=\"demo-skill\">",
                "<skill_resources>",
                "Base directory for this skill: /skills/demo-skill",
                "Resolve relative paths mentioned by this skill against the base directory before using them. Load referenced resources only as needed.",
                "</skill_resources>",
                "",
                "<skill_instructions>",
                "Follow the demo instructions.",
                "</skill_instructions>",
                "</skill_content>",
            ]
            .join("\n")
        );
    }

    /// TS skill.spec.ts: "renders url and opaque resource hints".
    #[test]
    fn renders_url_and_opaque_resource_hints() {
        let url = definition(
            "remote",
            Some(SkillResourceBase::Url {
                url: "https://skills.example/demo".to_string(),
            }),
            "Body.",
        );
        let rendered = render_skill_content(&url);
        assert!(rendered.contains("Base URL for this skill: https://skills.example/demo"));
        assert!(rendered.contains(
            "Resolve relative URLs mentioned by this skill against the base URL before using them. Load referenced resources only as needed."
        ));
        let opaque = definition(
            "remote",
            Some(SkillResourceBase::Opaque {
                description: "packaged with the provider".to_string(),
            }),
            "Body.",
        );
        assert!(
            render_skill_content(&opaque)
                .contains("Resources for this skill: packaged with the provider")
        );
    }

    /// TS skill.spec.ts: "falls back to the provider hint without a resource
    /// base".
    #[test]
    fn falls_back_to_the_provider_hint_without_a_resource_base() {
        let rendered = render_skill_content(&definition("registry", None, "Body."));
        assert!(
            rendered.contains("Resources for this skill are managed by provider \"registry\".")
        );
    }

    /// TS skill.spec.ts: "escapes hostile attribute names and keeps the body
    /// verbatim".
    #[test]
    fn escapes_hostile_attribute_names_and_keeps_the_body_verbatim() {
        let mut skill = definition("filesystem", None, "<script>alert(1)</script>");
        skill.summary.name = "a&\"<b".to_string();
        let rendered = render_skill_content(&skill);
        assert!(rendered.starts_with("<skill_content name=\"a&amp;&quot;&lt;b\">"));
        assert!(rendered.contains("<script>alert(1)</script>"));
    }

    #[test]
    fn escape_text_covers_amp_lt_gt() {
        assert_eq!(escape_text("a&<b>"), "a&amp;&lt;b&gt;");
    }
}
