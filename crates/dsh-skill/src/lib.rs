//! dsh-skill — загрузка SKILL.md, discovery по каталогам и модельный
//! инструмент `skill` для Rust-ядра харнесса.
//!
//! Rust port of the TypeScript skill packages (`packages/skill/`):
//!
//! - the capability seam `dsh-skill` (`packages/skill/skill`): the skill
//!   vocabulary, the provider trait, the merging [`SkillRegistry`], the
//!   canonical [`render_skill_content`] output, and the typed `SkillError`
//!   (`SKILL_*` codes);
//! - the filesystem provider (`packages/skill/skill-filesystem`):
//!   [`FileSystemSkillProvider`] discovers directory-bundle and flat Markdown
//!   skills from project, custom, user, and bundled roots and parses their
//!   frontmatter;
//! - the model-facing `skill` loader tool (`packages/skill/tool-skill`):
//!   [`SkillTool`] registers in the [`dsh_tools::ToolRegistry`] via
//!   [`SkillTools::register`]; catalog rendering and the `/name` invocation
//!   gesture live in [`catalog`].
//!
//! Deliberately not ported (see the crate README): the Cordis plugin
//! mechanics and scope layers, the catalog cache and `skills/change` event,
//! the file watchers and host-mutation invalidation, non-local environment
//! roots, and `presentCall` UI projections. The CLI and SDK composition
//! publishes the catalog and user invocations in the loop's journal.

mod catalog;
mod error;
mod frontmatter;
mod fs_provider;
mod provider;
mod registry;
mod render;
mod tool;
mod types;
mod yaml_min;

pub use catalog::{
    CATALOG_SOURCE_KIND, CatalogEntry, CatalogSourceOptions,
    DEFAULT_CATALOG_DESCRIPTION_MAX_LENGTH, INVOCATION_SOURCE_KIND, catalog_description,
    catalog_source_entries, digest_catalog_entries, incomplete_catalog_notice,
    invocation_source_json, invoked_skill_names, read_catalog_entries, render_catalog_entries,
    render_catalog_message, render_catalog_update,
};
pub use error::{
    ARGS_ERROR_NAME, INVALID_ARGS, SKILL_ERROR_NAME, SKILL_INVALID_DEFINITION, SKILL_NOT_FOUND,
    SKILL_NOT_MODEL_INVOCABLE, SKILL_READ_FAILED, SkillError, SkillErrorCode, SkillRegistryError,
    args_error,
};
pub use frontmatter::{
    Frontmatter, ParsedSkill, SkillFileIgnored, parse_frontmatter, parse_skill_content,
};
pub use fs_provider::{FileSystemSkillConfig, FileSystemSkillProvider};
pub use provider::SkillProvider;
pub use registry::{Registration, SkillRegistry};
pub use render::{escape_text, render_skill_content};
pub use tool::{SKILL_TOOL_NAME, SkillTool, SkillTools, SkillToolsConfig};
pub use types::{
    BUNDLED_SKILL_RANK, CUSTOM_RANK, HasInvocation, PROJECT_AGENTS_RANK, PROJECT_DSH_RANK,
    RUNTIME_PROVIDER, RUNTIME_RANK, SOURCE_BUNDLED, SOURCE_CUSTOM, SOURCE_PROJECT_AGENTS,
    SOURCE_PROJECT_DSH, SOURCE_RUNTIME, SOURCE_USER_AGENTS, SOURCE_USER_DSH, SkillCandidate,
    SkillCatalogSnapshot, SkillDefinition, SkillInvocationPolicy, SkillLookupOptions,
    SkillProviderObservation, SkillRegistration, SkillResourceBase, SkillSummary, USER_AGENTS_RANK,
    USER_DSH_RANK, is_model_invocable, is_skill_name, is_user_invocable,
};
pub use yaml_min::{YamlError, parse_yaml};
