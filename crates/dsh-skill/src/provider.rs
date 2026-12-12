//! The provider seam (`SkillProvider` from
//! `packages/skill/skill/src/index.ts`): one borrowed same-process source of
//! skills, such as local directories or a remote registry.

use async_trait::async_trait;

use crate::error::SkillError;
use crate::types::{SkillCandidate, SkillDefinition, SkillLookupOptions, SkillProviderObservation};

/// Provider interface for one source of skills (`SkillProvider`).
///
/// Implementations are registered in the [`crate::SkillRegistry`] and must
/// settle promptly; cancellation follows the Rust drop model (dropping the
/// future cancels it at the next await point), so the TS `AbortSignal` option
/// has no counterpart here.
#[async_trait]
pub trait SkillProvider: Send + Sync + 'static {
    /// Unique provider name in the registry.
    fn name(&self) -> &str;

    /// List available skill candidates for the current lookup context
    /// (`list`). Returning an incomplete observation keeps usable candidates
    /// while marking the catalog not authoritative.
    async fn list(
        &self,
        options: &SkillLookupOptions,
    ) -> Result<SkillProviderObservation, SkillError>;

    /// Load a complete skill body for a previously listed candidate (`get`);
    /// `None` when the candidate is no longer loadable.
    async fn get(
        &self,
        candidate: &SkillCandidate,
        options: &SkillLookupOptions,
    ) -> Result<Option<SkillDefinition>, SkillError>;
}
