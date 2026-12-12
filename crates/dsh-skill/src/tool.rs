//! The model-facing `skill` loader tool
//! (`packages/skill/tool-skill/src/index.ts`): schema, argument validation,
//! invocation policy checks, and the canonical `<skill_content>` output.
//!
//! The tool registers in the [`dsh_tools::ToolRegistry`] through
//! [`SkillTools::register`] and runs through the standard `ToolPipeline`, so
//! durable `tool/call` → `tool/result` events follow the `dsh-protocol`
//! contracts. Failures carry the TS identities: `SkillError`/`SKILL_*` for
//! lookup and policy failures, `ToolArgsError`/`INVALID_ARGS` for a malformed
//! name argument.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Registration, RegistryError, ScopeId, Tool, ToolFailure, ToolRegistry};
use serde_json::{Map, Value};

use crate::error::{SkillError, SkillRegistryError, args_error};
use crate::registry::SkillRegistry;
use crate::render::render_skill_content;
use crate::types::{
    SkillDefinition, SkillInvocationPolicy, SkillLookupOptions, SkillResourceBase, SkillSummary,
    is_model_invocable, is_skill_name,
};

/// The tool name (`skill`).
pub const SKILL_TOOL_NAME: &str = "skill";

/// The model-facing description (`tool-skill`).
const SKILL_TOOL_DESCRIPTION: &str = "Load the full instructions for a skill. Call it before \
                                      acting on a task that names or clearly matches a skill in \
                                      the session skill catalog.";

/// Model-facing catalog and loader configuration
/// (`tool-skill` `Config` plus the lookup cwd the TS tool resolves through
/// the working-directory service).
#[derive(Debug, Clone)]
pub struct SkillToolsConfig {
    /// Maximum normalized description length rendered in the session catalog;
    /// minimum 3 (`catalogDescriptionMaxLength`, default 500).
    pub catalog_description_max_length: usize,
    /// Exact skill names omitted from catalogs, named loads, and user
    /// invocations (`excludedSkills`).
    pub excluded_skills: Vec<String>,
    /// Workspace selector for skill lookups. The TS tool resolves it
    /// per-agent through the working-directory service; until that service
    /// lands in the Rust core, the cwd is configured at registration.
    pub cwd: Option<PathBuf>,
}

impl Default for SkillToolsConfig {
    fn default() -> Self {
        Self {
            catalog_description_max_length: crate::catalog::DEFAULT_CATALOG_DESCRIPTION_MAX_LENGTH,
            excluded_skills: Vec::new(),
            cwd: None,
        }
    }
}

/// The skill tool suite over one [`SkillRegistry`].
pub struct SkillTools {
    skills: Arc<SkillRegistry>,
    config: SkillToolsConfig,
    excluded: HashSet<String>,
}

impl SkillTools {
    /// Validate the configuration; misconfiguration fails loud before any
    /// registration (the TS startup asserts).
    pub fn new(
        skills: Arc<SkillRegistry>,
        config: SkillToolsConfig,
    ) -> Result<Self, SkillRegistryError> {
        if config.catalog_description_max_length < 3 {
            return Err(SkillRegistryError::InvalidConfig(
                "tool-skill: catalogDescriptionMaxLength must be an integer greater than or \
                 equal to 3"
                    .to_string(),
            ));
        }
        for name in &config.excluded_skills {
            if !is_skill_name(name) {
                return Err(SkillRegistryError::InvalidConfig(format!(
                    "invalid excluded skill name \"{name}\""
                )));
            }
        }
        let excluded = config.excluded_skills.iter().cloned().collect();
        Ok(Self {
            skills,
            config,
            excluded,
        })
    }

    /// The validated configuration.
    pub fn config(&self) -> &SkillToolsConfig {
        &self.config
    }

    /// The skill registry the tools execute against.
    pub fn skills(&self) -> &Arc<SkillRegistry> {
        &self.skills
    }

    /// Register the `skill` tool in `scope` (`None` = the global layer).
    pub fn register(
        &self,
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
    ) -> Result<Vec<Registration>, RegistryError> {
        Ok(vec![registry.register(
            scope,
            Arc::new(SkillTool::new(
                Arc::clone(&self.skills),
                SkillLookupOptions {
                    cwd: self.config.cwd.clone(),
                },
                self.excluded.clone(),
            )),
        )?])
    }
}

/// The `skill` tool: load the full instructions of one catalog skill.
pub struct SkillTool {
    skills: Arc<SkillRegistry>,
    lookup: SkillLookupOptions,
    excluded: HashSet<String>,
    parameters: Map<String, Value>,
}

impl SkillTool {
    /// The tool over one registry with its lookup context and exclusions.
    pub fn new(
        skills: Arc<SkillRegistry>,
        lookup: SkillLookupOptions,
        excluded: HashSet<String>,
    ) -> Self {
        let mut name_schema = Map::new();
        name_schema.insert("type".to_string(), Value::String("string".to_string()));
        name_schema.insert(
            "description".to_string(),
            Value::String("The exact skill name from the available skills list.".to_string()),
        );
        let mut properties = Map::new();
        properties.insert("name".to_string(), Value::Object(name_schema));
        let mut parameters = Map::new();
        parameters.insert("type".to_string(), Value::String("object".to_string()));
        parameters.insert("additionalProperties".to_string(), Value::Bool(false));
        parameters.insert("properties".to_string(), Value::Object(properties));
        parameters.insert(
            "required".to_string(),
            Value::Array(vec![Value::String("name".to_string())]),
        );
        Self {
            skills,
            lookup,
            excluded,
            parameters,
        }
    }
}

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        SKILL_TOOL_NAME
    }

    fn description(&self) -> &str {
        SKILL_TOOL_DESCRIPTION
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(
        &self,
        args: &Value,
        ctx: &dsh_tools::ToolRunContext<'_>,
    ) -> Result<Value, ToolFailure> {
        let name_arg = args.get("name").and_then(Value::as_str);
        let name = name_arg.unwrap_or_default();
        if !is_skill_name(name) {
            let displayed = match name_arg {
                Some(name) => name.to_string(),
                None => ts_display(args.get("name")),
            };
            return Err(args_error(vec![format!(
                "invalid skill name \"{displayed}\""
            )]));
        }
        let cancel = ctx.cancel_token().clone();
        let summaries = tokio::select! {
            () = cancel.cancelled() => return Err(ToolFailure::aborted()),
            result = self.skills.list(&self.lookup) => result,
        }
        .map_err(|error| error.to_tool_failure())?;
        let summary = summaries
            .into_iter()
            .find(|skill| skill.name == name)
            .filter(|_| !self.excluded.contains(name));
        let Some(summary) = summary else {
            return Err(SkillError::not_found(name).to_tool_failure());
        };
        if !is_model_invocable(&summary) {
            return Err(SkillError::not_model_invocable(name).to_tool_failure());
        }
        let skill = tokio::select! {
            () = cancel.cancelled() => return Err(ToolFailure::aborted()),
            result = self.skills.get(name, &self.lookup) => result,
        }
        .map_err(|error| error.to_tool_failure())?;
        let Some(skill) = skill else {
            return Err(SkillError::not_found(name).to_tool_failure());
        };
        if !is_model_invocable(&skill) {
            return Err(SkillError::not_model_invocable(name).to_tool_failure());
        }
        let mut value = Map::new();
        value.insert("name".to_string(), Value::String(skill.summary.name));
        value.insert(
            "provider".to_string(),
            Value::String(skill.summary.provider),
        );
        if let Some(resource_base) = &skill.summary.resource_base {
            value.insert(
                "resourceBase".to_string(),
                serde_json::to_value(resource_base).unwrap_or(Value::Null),
            );
        }
        value.insert("content".to_string(), Value::String(skill.content));
        Ok(Value::Object(value))
    }

    /// The model-facing projection (`output.render`): the canonical
    /// `<skill_content>` block shared with user-explicit invocations.
    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: render_skill_content(&definition_from_value(value)),
        }]
    }
}

/// The TS template-literal rendering of an argument value (`${value}`).
fn ts_display(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// Rebuild the definition view the renderer needs from the canonical value
/// (`render`'s `value` input); the tool produced it, so fields are present.
fn definition_from_value(value: &Value) -> SkillDefinition {
    let get_str = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    SkillDefinition {
        summary: SkillSummary {
            path: None,
            name: get_str("name"),
            description: String::new(),
            when_to_use: None,
            invocation: SkillInvocationPolicy::all(),
            source: String::new(),
            provider: get_str("provider"),
            resource_base: value
                .get("resourceBase")
                .cloned()
                .and_then(|base| serde_json::from_value::<SkillResourceBase>(base).ok()),
        },
        content: get_str("content"),
        metadata: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SkillProvider;
    use crate::types::{RUNTIME_RANK, SkillCandidate, SkillProviderObservation};
    use dsh_protocol::ids::ToolCallId;
    use dsh_tools::{ToolExecutionInput, ToolPipeline};

    struct StaticProvider {
        skills: Vec<SkillDefinition>,
    }

    #[async_trait]
    impl SkillProvider for StaticProvider {
        fn name(&self) -> &str {
            "static"
        }

        async fn list(
            &self,
            _options: &SkillLookupOptions,
        ) -> Result<SkillProviderObservation, SkillError> {
            Ok(SkillProviderObservation::complete(
                self.skills
                    .iter()
                    .map(|skill| SkillCandidate {
                        summary: skill.summary.clone(),
                        rank: RUNTIME_RANK,
                        locator: Value::String(skill.summary.name.clone()),
                        metadata: None,
                    })
                    .collect(),
            ))
        }

        async fn get(
            &self,
            candidate: &SkillCandidate,
            _options: &SkillLookupOptions,
        ) -> Result<Option<SkillDefinition>, SkillError> {
            Ok(self
                .skills
                .iter()
                .find(|skill| skill.summary.name == candidate.summary.name)
                .cloned())
        }
    }

    fn definition(name: &str, model_invocable: bool, content: &str) -> SkillDefinition {
        SkillDefinition {
            summary: SkillSummary {
                path: None,
                name: name.to_string(),
                description: format!("{name} description"),
                when_to_use: None,
                invocation: SkillInvocationPolicy {
                    model_invocable,
                    user_invocable: true,
                },
                source: "custom".to_string(),
                provider: "static".to_string(),
                resource_base: Some(SkillResourceBase::Directory {
                    path: format!("/skills/{name}"),
                }),
            },
            content: content.to_string(),
            metadata: None,
        }
    }

    async fn run_tool(tools: &SkillTools, args: Value) -> dsh_tools::ToolExecutionResult {
        let registry = ToolRegistry::new();
        let _registrations = tools.register(&registry, None).expect("registrations");
        ToolPipeline::new(&registry)
            .run(ToolExecutionInput::new(
                ToolCallId::new("call_1"),
                SKILL_TOOL_NAME,
                args,
            ))
            .await
    }

    struct RegistryGuard {
        registry: Arc<SkillRegistry>,
        _provider: crate::Registration,
    }

    fn registry_with(skills: Vec<SkillDefinition>) -> RegistryGuard {
        let registry = Arc::new(SkillRegistry::new());
        let provider = registry
            .register_provider(Arc::new(StaticProvider { skills }))
            .expect("provider");
        RegistryGuard {
            registry,
            _provider: provider,
        }
    }

    #[tokio::test]
    async fn loads_a_model_invocable_skill() {
        let guard = registry_with(vec![definition("demo", true, "Demo body.")]);
        let tools = SkillTools::new(Arc::clone(&guard.registry), SkillToolsConfig::default())
            .expect("tools");
        let result = run_tool(&tools, serde_json::json!({"name": "demo"})).await;
        assert!(!result.is_error(), "unexpected error: {result:?}");
        let message = result.to_result_message(
            &ToolCallId::new("call_1"),
            dsh_protocol::ids::MessageId::new("m1"),
        );
        let text = message
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .expect("text content");
        assert_eq!(
            text,
            [
                "<skill_content name=\"demo\">",
                "<skill_resources>",
                "Base directory for this skill: /skills/demo",
                "Resolve relative paths mentioned by this skill against the base directory before using them. Load referenced resources only as needed.",
                "</skill_resources>",
                "",
                "<skill_instructions>",
                "Demo body.",
                "</skill_instructions>",
                "</skill_content>",
            ]
            .join("\n")
        );
    }

    /// TS tool-skill.spec.ts: "returns isError for unknown, invalid, and
    /// model-disabled skills".
    #[tokio::test]
    async fn failure_identities_match_the_ts_contract() {
        let guard = registry_with(vec![
            definition("model-disabled", false, "Hidden."),
            definition("demo", true, "Demo body."),
        ]);
        let tools = SkillTools::new(Arc::clone(&guard.registry), SkillToolsConfig::default())
            .expect("tools");

        let unknown = run_tool(&tools, serde_json::json!({"name": "missing"})).await;
        assert_failure(&unknown, "SkillError", "SKILL_NOT_FOUND");
        assert_eq!(
            unknown.message_text(),
            "Error: skill \"missing\" is unknown or no longer available"
        );

        let disabled = run_tool(&tools, serde_json::json!({"name": "model-disabled"})).await;
        assert_failure(&disabled, "SkillError", "SKILL_NOT_MODEL_INVOCABLE");
        assert_eq!(
            disabled.message_text(),
            "Error: skill \"model-disabled\" is not available for model invocation"
        );

        let invalid = run_tool(&tools, serde_json::json!({"name": "Not A Name"})).await;
        assert_failure(&invalid, "ToolArgsError", "INVALID_ARGS");
        assert_eq!(
            invalid.message_text(),
            "Error: invalid arguments: invalid skill name \"Not A Name\""
        );
    }

    #[tokio::test]
    async fn excluded_skills_are_not_found() {
        let guard = registry_with(vec![definition("demo", true, "Demo body.")]);
        let config = SkillToolsConfig {
            excluded_skills: vec!["demo".to_string()],
            ..SkillToolsConfig::default()
        };
        let tools = SkillTools::new(Arc::clone(&guard.registry), config).expect("tools");
        let result = run_tool(&tools, serde_json::json!({"name": "demo"})).await;
        assert_failure(&result, "SkillError", "SKILL_NOT_FOUND");
    }

    #[test]
    fn config_validation_fails_loud() {
        let guard = registry_with(vec![]);
        let error = match SkillTools::new(
            Arc::clone(&guard.registry),
            SkillToolsConfig {
                catalog_description_max_length: 2,
                ..SkillToolsConfig::default()
            },
        ) {
            Err(error) => error,
            Ok(_) => panic!("cap below 3 must be rejected"),
        };
        assert_eq!(
            error.to_string(),
            "tool-skill: catalogDescriptionMaxLength must be an integer greater than or equal to 3"
        );
        let error = match SkillTools::new(
            Arc::clone(&guard.registry),
            SkillToolsConfig {
                excluded_skills: vec!["Bad Name".to_string()],
                ..SkillToolsConfig::default()
            },
        ) {
            Err(error) => error,
            Ok(_) => panic!("invalid excluded name must be rejected"),
        };
        assert_eq!(
            error.to_string(),
            "invalid excluded skill name \"Bad Name\""
        );
    }

    fn assert_failure(result: &dsh_tools::ToolExecutionResult, name: &str, code: &str) {
        assert!(result.is_error(), "expected an error result: {result:?}");
        let info = result.error_info().expect("structured error");
        assert_eq!(info.name, name);
        assert_eq!(info.code, code);
    }

    trait MessageText {
        fn message_text(&self) -> String;
    }

    impl MessageText for dsh_tools::ToolExecutionResult {
        fn message_text(&self) -> String {
            let message = self.to_result_message(
                &ToolCallId::new("call_1"),
                dsh_protocol::ids::MessageId::new("m1"),
            );
            message
                .content
                .iter()
                .find_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .unwrap_or_default()
        }
    }
}
