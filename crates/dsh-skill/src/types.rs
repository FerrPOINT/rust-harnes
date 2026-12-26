//! The skill vocabulary: names, invocation policy, sources, summaries,
//! candidates, and definitions (`packages/skill/skill/src/index.ts` types).
//!
//! TS models the open `SkillSource` union as `string`; the Rust port keeps the
//! same contract with `String` fields plus constants for the known sources.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Rank of project `.dsh/skills` roots (`PROJECT_DSH_RANK`).
pub const PROJECT_DSH_RANK: f64 = 100.0;
/// Rank of project `.agents/skills` roots (`PROJECT_AGENTS_RANK`).
pub const PROJECT_AGENTS_RANK: f64 = 200.0;
/// Rank of runtime skills registered through the registry (`RUNTIME_RANK`).
pub const RUNTIME_RANK: f64 = 250.0;
/// Rank of configured custom skill roots (`CUSTOM_RANK`).
pub const CUSTOM_RANK: f64 = 300.0;
/// Rank of the user `$DSH_HOME/skills` root (`USER_DSH_RANK`).
pub const USER_DSH_RANK: f64 = 400.0;
/// Rank of the user `$DSH_AGENTS_HOME/skills` root (`USER_AGENTS_RANK`).
pub const USER_AGENTS_RANK: f64 = 500.0;
/// Standard precedence rank for packaged providers and local bundled roots
/// (`BUNDLED_SKILL_RANK`).
pub const BUNDLED_SKILL_RANK: f64 = 600.0;

/// Provider name reserved for runtime skill registrations
/// (`RUNTIME_PROVIDER`).
pub const RUNTIME_PROVIDER: &str = "runtime";

/// Source of a project `.dsh/skills` root (`project-dsh`).
pub const SOURCE_PROJECT_DSH: &str = "project-dsh";
/// Source of a project `.agents/skills` root (`project-agents`).
pub const SOURCE_PROJECT_AGENTS: &str = "project-agents";
/// Source of runtime skill registrations (`runtime`).
pub const SOURCE_RUNTIME: &str = "runtime";
/// Source of the user `$DSH_HOME/skills` root (`user-dsh`).
pub const SOURCE_USER_DSH: &str = "user-dsh";
/// Source of the user `$DSH_AGENTS_HOME/skills` root (`user-agents`).
pub const SOURCE_USER_AGENTS: &str = "user-agents";
/// Source of a configured custom root (`custom`).
pub const SOURCE_CUSTOM: &str = "custom";
/// Source of the bundled skill root (`bundled`).
pub const SOURCE_BUNDLED: &str = "bundled";

/// Return whether a string is a valid kebab-case skill name
/// (`SKILL_NAME`: `^[a-z0-9]+(?:-[a-z0-9]+)*$`).
pub fn is_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Invocation controls shared by skill discovery consumers
/// (`SkillInvocationPolicy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillInvocationPolicy {
    /// Whether model-facing catalogs and loaders include this skill.
    pub model_invocable: bool,
    /// Whether human-facing command catalogs and loaders include this skill.
    pub user_invocable: bool,
}

impl SkillInvocationPolicy {
    /// Both surfaces permitted (the TS default for omitted invocation).
    pub fn all() -> Self {
        Self {
            model_invocable: true,
            user_invocable: true,
        }
    }
}

impl Default for SkillInvocationPolicy {
    fn default() -> Self {
        Self::all()
    }
}

/// Return whether a skill may be advertised to and loaded by a model
/// (`isModelInvocable`).
pub fn is_model_invocable(skill: &impl HasInvocation) -> bool {
    skill.invocation().model_invocable
}

/// Return whether a skill may be advertised to and loaded by a human-facing
/// command (`isUserInvocable`).
pub fn is_user_invocable(skill: &impl HasInvocation) -> bool {
    skill.invocation().user_invocable
}

/// Access to the invocation policy of a summary or definition (the TS
/// `Pick<SkillSummary, 'invocation'>` helper target).
pub trait HasInvocation {
    /// The resolved invocation controls.
    fn invocation(&self) -> SkillInvocationPolicy;
}

/// Provider-specific base used by loaded skill bodies to resolve relative
/// resources (`SkillResourceBase`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SkillResourceBase {
    /// A host directory the skill's relative paths resolve against.
    Directory {
        /// Absolute base directory.
        path: String,
    },
    /// A base URL the skill's relative URLs resolve against.
    Url {
        /// Absolute base URL.
        url: String,
    },
    /// Provider-managed resources without a resolvable base.
    Opaque {
        /// Human-readable description of the resource location.
        description: String,
    },
}

/// Invocation-neutral skill metadata returned by catalog listing
/// (`SkillSummary`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSummary {
    /// Absolute instruction file path; absent for virtual skills.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Kebab-case identifier used to address the skill.
    pub name: String,
    /// Short routing description shown by discovery consumers.
    pub description: String,
    /// Optional extra routing guidance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    /// Resolved model and user invocation controls.
    pub invocation: SkillInvocationPolicy,
    /// Discovery source that produced this winning skill.
    pub source: String,
    /// Provider that owns this skill body.
    pub provider: String,
    /// Provider-specific base for relative resources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_base: Option<SkillResourceBase>,
}

impl HasInvocation for SkillSummary {
    fn invocation(&self) -> SkillInvocationPolicy {
        self.invocation
    }
}

impl HasInvocation for SkillDefinition {
    fn invocation(&self) -> SkillInvocationPolicy {
        self.summary.invocation
    }
}

impl HasInvocation for SkillCandidate {
    fn invocation(&self) -> SkillInvocationPolicy {
        self.summary.invocation
    }
}

/// Provider catalog entry used by the registry to merge and later load skills
/// (`SkillCandidate`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillCandidate {
    /// The shared summary fields.
    #[serde(flatten)]
    pub summary: SkillSummary,
    /// Lower ranks win duplicate skill names before provider registration
    /// order is considered.
    pub rank: f64,
    /// Opaque provider-owned handle passed back to `provider.get()`.
    pub locator: Value,
    /// Parsed optional metadata object from provider-specific skill
    /// frontmatter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// Complete parsed skill definition, including the loaded body
/// (`SkillDefinition`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDefinition {
    /// The shared summary fields.
    #[serde(flatten)]
    pub summary: SkillSummary,
    /// Markdown instruction body after any provider-specific metadata removal.
    pub content: String,
    /// Parsed optional metadata object from frontmatter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// Runtime skill contribution accepted by
/// [`crate::SkillRegistry::register`] (`SkillRegistration`): omission of
/// `invocation` and `provider` receives the TS defaults (both surfaces
/// permitted, the `runtime` provider).
#[derive(Debug, Clone, PartialEq)]
pub struct SkillRegistration {
    /// Kebab-case identifier used to address the skill.
    pub name: String,
    /// Short routing description shown by discovery consumers.
    pub description: String,
    /// Optional extra routing guidance.
    pub when_to_use: Option<String>,
    /// Invocation controls; `None` permits both model and user surfaces.
    pub invocation: Option<SkillInvocationPolicy>,
    /// Discovery source label (`runtime` for direct registrations).
    pub source: String,
    /// Provider label; `None` uses the registry-owned runtime provider.
    pub provider: Option<String>,
    /// Provider-specific base for relative resources.
    pub resource_base: Option<SkillResourceBase>,
    /// Absolute instruction file path when supplied.
    pub path: Option<String>,
    /// Markdown instruction body.
    pub content: String,
    /// Parsed optional metadata object.
    pub metadata: Option<Map<String, Value>>,
}

/// Caller context used for cwd-sensitive provider work
/// (`SkillLookupOptions`; the non-local `environment` and the abort signal are
/// not ported — see the crate README).
#[derive(Debug, Clone, Default)]
pub struct SkillLookupOptions {
    /// Workspace selector for the current lookup.
    pub cwd: Option<PathBuf>,
}

/// One catalog observation plus whether discovery completed
/// (`SkillCatalogSnapshot`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillCatalogSnapshot {
    /// Sorted invocation-neutral summaries collected in this observation.
    pub skills: Vec<SkillSummary>,
    /// Whether every registered provider completed its discovery.
    pub complete: bool,
}

/// Provider candidates plus whether the current discovery is authoritative
/// (`SkillProviderObservation`).
#[derive(Debug, Clone, PartialEq)]
pub struct SkillProviderObservation {
    /// Candidates available from the current provider discovery.
    pub candidates: Vec<SkillCandidate>,
    /// Whether discovery completed and these candidates may be trusted as
    /// complete.
    pub complete: bool,
}

impl SkillProviderObservation {
    /// A complete observation (the TS complete-array shorthand).
    pub fn complete(candidates: Vec<SkillCandidate>) -> Self {
        Self {
            candidates,
            complete: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_name_grammar() {
        for valid in ["a", "skill", "my-skill-2", "a1-b2"] {
            assert!(is_skill_name(valid), "{valid} should be valid");
        }
        for invalid in [
            "",
            "-",
            "a-",
            "-a",
            "a--b",
            "A",
            "skill_name",
            "skill name",
            "skill.name",
            "/skill",
            "ё",
        ] {
            assert!(!is_skill_name(invalid), "{invalid} should be invalid");
        }
    }

    #[test]
    fn invocation_defaults_permit_both_surfaces() {
        let policy = SkillInvocationPolicy::default();
        assert!(policy.model_invocable);
        assert!(policy.user_invocable);
    }
}
