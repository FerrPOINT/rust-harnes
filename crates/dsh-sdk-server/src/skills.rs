//! Skills shared by the headless CLI and the SDK agent.

use std::path::Path;
use std::sync::Arc;

use dsh_loop::LoopError;
use dsh_loop::prompt::AssembleInput;
use dsh_protocol::ids::MessageId;
use dsh_protocol::message::{ContentBlock, Message, MessageSource, UserMessage, UserRole};
use dsh_skill::{
    CATALOG_SOURCE_KIND, FileSystemSkillConfig, FileSystemSkillProvider, SKILL_TOOL_NAME,
    SkillCatalogSnapshot, SkillLookupOptions, SkillProvider, SkillRegistry, SkillTools,
    SkillToolsConfig, catalog_source_entries, digest_catalog_entries, invocation_source_json,
    invoked_skill_names, is_model_invocable, is_user_invocable, read_catalog_entries,
    render_catalog_message, render_catalog_update, render_skill_content,
};
use dsh_tools::{Registration, ScopeId, ToolRegistry};

use crate::working_directory::WorkspaceFiles;

pub(crate) struct SdkSkills {
    registry: Arc<SkillRegistry>,
    _provider: dsh_skill::Registration,
}

impl SdkSkills {
    pub(crate) fn new(workspace: &WorkspaceFiles) -> Result<Self, LoopError> {
        Self::from_config(FileSystemSkillConfig {
            project_workspace: Some((
                workspace.origin().to_owned(),
                workspace.file_tools().shared_workspace_policy(),
            )),
            ..FileSystemSkillConfig::default()
        })
    }

    pub(crate) fn from_config(config: FileSystemSkillConfig) -> Result<Self, LoopError> {
        let provider = FileSystemSkillProvider::new(config)
            .map_err(|error| LoopError::composition(error.to_string()))?;
        Self::from_provider(provider)
    }

    pub(crate) fn from_provider(provider: Arc<dyn SkillProvider>) -> Result<Self, LoopError> {
        let registry = Arc::new(SkillRegistry::new());
        let provider = registry
            .register_provider(provider)
            .map_err(|error| LoopError::composition(error.to_string()))?;
        Ok(Self {
            registry,
            _provider: provider,
        })
    }

    pub(crate) fn register(
        &self,
        registry: &ToolRegistry,
        scope: ScopeId,
        cwd: &Path,
    ) -> Result<Vec<Registration>, LoopError> {
        let tools = SkillTools::new(
            Arc::clone(&self.registry),
            SkillToolsConfig {
                cwd: Some(cwd.to_owned()),
                ..SkillToolsConfig::default()
            },
        )
        .map_err(|error| LoopError::composition(error.to_string()))?;
        tools
            .register(registry, Some(scope))
            .map_err(|error| LoopError::composition(error.to_string()))
    }

    pub(crate) async fn step_messages(
        &self,
        input: &AssembleInput,
        messages: &[UserMessage],
    ) -> Result<Vec<UserMessage>, LoopError> {
        let workspace = input
            .workspace
            .as_ref()
            .ok_or_else(|| LoopError::composition("missing step working directory"))?;
        let lookup = SkillLookupOptions {
            cwd: Some(workspace.current.clone().into()),
        };
        let snapshot = if input
            .tool_step
            .schemas()
            .iter()
            .any(|schema| schema.name == SKILL_TOOL_NAME)
        {
            self.registry
                .snapshot(&lookup)
                .await
                .map_err(|error| LoopError::composition(error.to_string()))?
        } else {
            SkillCatalogSnapshot {
                skills: Vec::new(),
                complete: true,
            }
        };
        let model_skills: Vec<_> = snapshot
            .skills
            .into_iter()
            .filter(is_model_invocable)
            .collect();
        let entries = catalog_source_entries(
            &model_skills,
            dsh_skill::DEFAULT_CATALOG_DESCRIPTION_MAX_LENGTH,
        );
        let incomplete = !snapshot.complete;
        let digest = digest_catalog_entries(&entries, incomplete);
        let session = input.session.state().await;
        let visible = session
            .surface
            .nodes()
            .iter()
            .filter_map(|node| {
                let Message::User(message) = &node.message else {
                    return None;
                };
                catalog_digest(&message.source).map(|digest| (node.seq.0, digest))
            })
            .max_by_key(|(seq, _)| *seq)
            .map(|(_, digest)| digest);
        let published = session.has_published_catalog(CATALOG_SOURCE_KIND);
        let mut guidance = Vec::new();
        if visible.as_ref() != Some(&digest) && (published || !entries.is_empty() || incomplete) {
            guidance.push(if published {
                render_catalog_update(&entries, incomplete)
            } else {
                render_catalog_message(&entries, incomplete)
            });
        }
        for name in invoked_skill_names(messages) {
            let skill = self
                .registry
                .get(&name, &lookup)
                .await
                .map_err(|error| LoopError::composition(error.to_string()))?;
            if let Some(skill) = skill.filter(is_user_invocable) {
                guidance.push(UserMessage {
                    role: UserRole::default(),
                    id: MessageId::new(uuid::Uuid::new_v4().to_string()),
                    content: vec![ContentBlock::Text {
                        text: render_skill_content(&skill),
                    }],
                    source: MessageSource::Unknown(invocation_source_json(&name)),
                });
            }
        }
        Ok(guidance)
    }
}

fn catalog_digest(source: &MessageSource) -> Option<String> {
    let MessageSource::Unknown(value) = source else {
        return None;
    };
    if value.get("kind")?.as_str()? != CATALOG_SOURCE_KIND {
        return None;
    }
    let entries = read_catalog_entries(source)?;
    let incomplete = value.get("incomplete").and_then(serde_json::Value::as_bool) == Some(true);
    Some(digest_catalog_entries(&entries, incomplete))
}
