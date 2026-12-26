//! Registry provider backed by the SSH helper's project capability.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_skill::{
    PROJECT_AGENTS_RANK, PROJECT_DSH_RANK, SKILL_INVALID_DEFINITION, SOURCE_PROJECT_AGENTS,
    SOURCE_PROJECT_DSH, SkillCandidate, SkillDefinition, SkillError, SkillLookupOptions,
    SkillProvider, SkillProviderObservation,
};
use serde_json::Value;

use super::{HelperConnection, SSH_SKILL_PROVIDER, SshError};

pub struct SshSkillProvider {
    connection: Arc<HelperConnection>,
}

impl SshSkillProvider {
    pub fn new(connection: Arc<HelperConnection>) -> Self {
        Self { connection }
    }
}

fn lookup_cwd(options: &SkillLookupOptions) -> Result<String, SkillError> {
    options
        .cwd
        .as_deref()
        .and_then(std::path::Path::to_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            SkillError::invalid_definition("SSH skills require a UTF-8 workspace directory")
        })
}

fn skill_error(error: SshError) -> SkillError {
    match error {
        SshError::Remote(error) if error.code.as_deref() == Some(SKILL_INVALID_DEFINITION) => {
            SkillError::invalid_definition(error.message)
        }
        error => SkillError::read_failed(error.to_string()),
    }
}

#[async_trait]
impl SkillProvider for SshSkillProvider {
    fn name(&self) -> &str {
        SSH_SKILL_PROVIDER
    }

    async fn list(
        &self,
        options: &SkillLookupOptions,
    ) -> Result<SkillProviderObservation, SkillError> {
        let snapshot = self
            .connection
            .list_skills(lookup_cwd(options)?)
            .await
            .map_err(skill_error)?;
        let candidates = snapshot
            .skills
            .into_iter()
            .map(|summary| {
                let rank = match summary.source.as_str() {
                    SOURCE_PROJECT_DSH => PROJECT_DSH_RANK,
                    SOURCE_PROJECT_AGENTS => PROJECT_AGENTS_RANK,
                    _ => {
                        return Err(SkillError::invalid_definition(
                            "SSH returned a non-project skill source",
                        ));
                    }
                };
                Ok(SkillCandidate {
                    summary,
                    rank,
                    locator: Value::Null,
                    metadata: None,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SkillProviderObservation {
            candidates,
            complete: snapshot.complete,
        })
    }

    async fn get(
        &self,
        candidate: &SkillCandidate,
        options: &SkillLookupOptions,
    ) -> Result<Option<SkillDefinition>, SkillError> {
        self.connection
            .get_skill(lookup_cwd(options)?, candidate.summary.name.clone())
            .await
            .map_err(skill_error)
    }
}
