//! The skill registry (`SkillRegistry` from
//! `packages/skill/skill/src/index.ts`): merges provider catalogs, resolves
//! the winning skill for a name, and exposes sorted invocation-neutral
//! summaries plus on-demand body loading.
//!
//! Ported semantics:
//!
//! - Providers register synchronously under a unique name; the `runtime`
//!   provider name is reserved for runtime skill registrations.
//! - Runtime skills ([`SkillRegistry::register`]) rank at
//!   [`crate::RUNTIME_RANK`]; project entries outrank them, custom and user
//!   entries do not. Same-name runtime registrations are first-wins with a
//!   warning.
//! - Candidate merge order is `(rank, provider registration order, provider
//!   local order)`; the first candidate under a duplicate name wins, the rest
//!   are dropped with a warning.
//! - Provider failures skip the provider with a warning and mark the
//!   observation incomplete; incomplete observations are reported, never
//!   silently treated as complete.
//!
//! Deliberately not ported (see the crate README): scope layers, the catalog
//! cache with revision retries, the `skills/change` event, and abort-signal
//! plumbing (Rust drops futures to cancel).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use crate::error::{SkillError, SkillRegistryError};
use crate::provider::SkillProvider;
use crate::types::{
    RUNTIME_PROVIDER, RUNTIME_RANK, SkillCandidate, SkillCatalogSnapshot, SkillDefinition,
    SkillInvocationPolicy, SkillLookupOptions, SkillProviderObservation, SkillRegistration,
    SkillSummary, is_skill_name,
};

/// One registration's position in its contribution table.
struct Entry<T> {
    id: u64,
    order: u64,
    value: T,
}

#[derive(Default)]
struct RegistryState {
    next_entry: u64,
    /// Providers in registration order (the rank tiebreak).
    providers: Vec<Entry<Arc<dyn SkillProvider>>>,
    /// Runtime skills by name, in insertion order.
    runtime: Vec<Entry<SkillDefinition>>,
}

impl RegistryState {
    fn next_id(&mut self) -> u64 {
        self.next_entry += 1;
        self.next_entry
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// What one [`Registration`] removes on drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegistrationKind {
    Provider,
    RuntimeSkill,
}

/// RAII handle of one provider or runtime-skill registration; dropping it
/// removes exactly that registration (the RAII port of the TS `ctx.effect()`
/// disposer). A duplicate runtime registration's handle is a no-op, so it
/// cannot remove the winner.
#[derive(Debug)]
#[must_use = "dropping the handle removes the registration"]
pub struct Registration {
    state: Weak<Mutex<RegistryState>>,
    kind: Option<(RegistrationKind, u64)>,
}

impl Registration {
    fn noop() -> Self {
        Self {
            state: Weak::new(),
            kind: None,
        }
    }

    /// Remove the registration now; equivalent to dropping the handle.
    pub fn unregister(self) {}
}

impl Drop for Registration {
    fn drop(&mut self) {
        let Some((kind, id)) = self.kind else {
            return;
        };
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut state = lock(&state);
        match kind {
            RegistrationKind::Provider => state.providers.retain(|entry| entry.id != id),
            RegistrationKind::RuntimeSkill => state.runtime.retain(|entry| entry.id != id),
        }
    }
}

/// One candidate with its merge provenance.
struct IndexedCandidate {
    candidate: SkillCandidate,
    provider: Arc<dyn SkillProvider>,
    provider_order: u64,
    local_order: u64,
}

/// The registry of skill providers and runtime skills.
///
/// Cloning a registry clones the handle: the clone shares the state.
#[derive(Clone, Default)]
pub struct SkillRegistry {
    state: Arc<Mutex<RegistryState>>,
}

impl SkillRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> MutexGuard<'_, RegistryState> {
        lock(&self.state)
    }

    fn handle(&self, kind: RegistrationKind, id: u64) -> Registration {
        Registration {
            state: Arc::downgrade(&self.state),
            kind: Some((kind, id)),
        }
    }

    /// Register a borrowed same-process provider (`registerProvider`).
    ///
    /// Duplicate names and the reserved `runtime` name fail loudly; dropping
    /// the returned handle unregisters the provider.
    pub fn register_provider(
        &self,
        provider: Arc<dyn SkillProvider>,
    ) -> Result<Registration, SkillRegistryError> {
        let name = provider.name().to_string();
        if name == RUNTIME_PROVIDER {
            return Err(SkillRegistryError::ReservedProviderName { name });
        }
        let mut state = self.state();
        if state
            .providers
            .iter()
            .any(|entry| entry.value.name() == name)
        {
            return Err(SkillRegistryError::DuplicateProviderName { name });
        }
        let id = state.next_id();
        let order = u64::try_from(state.providers.len()).unwrap_or(u64::MAX);
        state.providers.push(Entry {
            id,
            order,
            value: provider,
        });
        Ok(self.handle(RegistrationKind::Provider, id))
    }

    /// Register a borrowed readonly runtime skill (`register`).
    ///
    /// Same-name runtime skills are first-wins: a duplicate logs a warning and
    /// receives a no-op handle so it cannot remove the winner.
    pub fn register(&self, skill: SkillRegistration) -> Result<Registration, SkillError> {
        validate_runtime_skill(&skill)?;
        let definition = SkillDefinition {
            summary: SkillSummary {
                path: skill.path,
                name: skill.name,
                description: skill.description,
                when_to_use: skill.when_to_use,
                invocation: skill.invocation.unwrap_or_else(SkillInvocationPolicy::all),
                source: skill.source,
                provider: skill
                    .provider
                    .unwrap_or_else(|| RUNTIME_PROVIDER.to_string()),
                resource_base: skill.resource_base,
            },
            content: skill.content,
            metadata: skill.metadata,
        };
        let mut state = self.state();
        if state
            .runtime
            .iter()
            .any(|entry| entry.value.summary.name == definition.summary.name)
        {
            tracing::warn!(
                "runtime skill \"{}\" ignored because it is already registered",
                definition.summary.name
            );
            return Ok(Registration::noop());
        }
        let id = state.next_id();
        let order = u64::try_from(state.runtime.len()).unwrap_or(u64::MAX);
        state.runtime.push(Entry {
            id,
            order,
            value: definition,
        });
        Ok(self.handle(RegistrationKind::RuntimeSkill, id))
    }

    /// List invocation-neutral skill summaries for a workspace (`list`).
    pub async fn list(
        &self,
        options: &SkillLookupOptions,
    ) -> Result<Vec<SkillSummary>, SkillError> {
        Ok(self.snapshot(options).await?.skills)
    }

    /// Observe the current invocation-neutral catalog and whether discovery
    /// completed (`snapshot`).
    pub async fn snapshot(
        &self,
        options: &SkillLookupOptions,
    ) -> Result<SkillCatalogSnapshot, SkillError> {
        let collected = self.collect(options).await?;
        let mut skills: Vec<SkillSummary> = collected
            .entries
            .into_iter()
            .map(|entry| entry.candidate.summary)
            .collect();
        skills.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(SkillCatalogSnapshot {
            skills,
            complete: collected.cacheable,
        })
    }

    /// Load and validate the winning candidate (`get`).
    pub async fn get(
        &self,
        name: &str,
        options: &SkillLookupOptions,
    ) -> Result<Option<SkillDefinition>, SkillError> {
        if !is_skill_name(name) {
            return Ok(None);
        }
        let collected = self.collect(options).await?;
        let Some(entry) = collected
            .entries
            .into_iter()
            .find(|entry| entry.candidate.summary.name == name)
        else {
            return Ok(None);
        };
        let Some(definition) = entry.provider.get(&entry.candidate, options).await? else {
            return Ok(None);
        };
        validate_definition(&definition)?;
        if definition.summary.name != entry.candidate.summary.name {
            // A stale-definition invalidation is a no-op without a catalog
            // cache: the next lookup collects fresh candidates.
            return Ok(None);
        }
        Ok(Some(definition))
    }

    /// Merge runtime candidates with every provider's observation
    /// (`collect`/`collectLayer` without the cache).
    async fn collect(&self, options: &SkillLookupOptions) -> Result<CollectResult, SkillError> {
        let (runtime, providers) = {
            let state = self.state();
            let mut runtime: Vec<&Entry<SkillDefinition>> = state.runtime.iter().collect();
            runtime.sort_by(|left, right| left.value.summary.name.cmp(&right.value.summary.name));
            let runtime: Vec<SkillDefinition> = runtime
                .into_iter()
                .map(|entry| entry.value.clone())
                .collect();
            let providers: Vec<(u64, Arc<dyn SkillProvider>)> = state
                .providers
                .iter()
                .map(|entry| (entry.order, Arc::clone(&entry.value)))
                .collect();
            (runtime, providers)
        };
        let mut entries = Vec::new();
        let mut cacheable = true;
        for (local_order, skill) in runtime.iter().enumerate() {
            let candidate = runtime_candidate(skill)
                .map_err(|error| SkillError::invalid_definition(error.to_string()))?;
            entries.push(IndexedCandidate {
                candidate,
                provider: Arc::new(RuntimeSkillProvider),
                provider_order: 0,
                local_order: local_order as u64,
            });
        }
        for (provider_order, provider) in providers {
            // Runtime candidates carry provider order -1 in TS; shifting real
            // providers by +1 keeps the same relative order at u64.
            let provider_order = provider_order + 1;
            let observation = match provider.list(options).await {
                Ok(observation) => observation,
                Err(error) => {
                    cacheable = false;
                    tracing::warn!("skill provider \"{}\" skipped: {}", provider.name(), error);
                    continue;
                }
            };
            if !observation.complete {
                cacheable = false;
            }
            for (local_order, candidate) in observation.candidates.into_iter().enumerate() {
                validate_candidate(&candidate, provider.name())?;
                entries.push(IndexedCandidate {
                    candidate,
                    provider: Arc::clone(&provider),
                    provider_order,
                    local_order: local_order as u64,
                });
            }
        }
        entries.sort_by(|left, right| {
            left.candidate
                .rank
                .total_cmp(&right.candidate.rank)
                .then(left.provider_order.cmp(&right.provider_order))
                .then(left.local_order.cmp(&right.local_order))
        });
        let mut seen = HashSet::new();
        let mut winners = Vec::with_capacity(entries.len());
        for entry in entries {
            let skill = &entry.candidate.summary;
            if !seen.insert(skill.name.clone()) {
                tracing::warn!(
                    "skill \"{}\" from {} ignored because a higher-priority skill already exists",
                    skill.name,
                    skill.source
                );
                continue;
            }
            winners.push(entry);
        }
        Ok(CollectResult {
            entries: winners,
            cacheable,
        })
    }
}

struct CollectResult {
    entries: Vec<IndexedCandidate>,
    cacheable: bool,
}

/// The internal provider owning runtime-skill bodies
/// (`RUNTIME_SKILL_PROVIDER`).
struct RuntimeSkillProvider;

#[async_trait::async_trait]
impl SkillProvider for RuntimeSkillProvider {
    fn name(&self) -> &str {
        RUNTIME_PROVIDER
    }

    async fn list(
        &self,
        _options: &SkillLookupOptions,
    ) -> Result<SkillProviderObservation, SkillError> {
        Ok(SkillProviderObservation::complete(Vec::new()))
    }

    async fn get(
        &self,
        candidate: &SkillCandidate,
        _options: &SkillLookupOptions,
    ) -> Result<Option<SkillDefinition>, SkillError> {
        serde_json::from_value(candidate.locator.clone())
            .map(Some)
            .map_err(|error| {
                SkillError::invalid_definition(format!(
                    "runtime skill locator is malformed: {error}"
                ))
            })
    }
}

/// The candidate wrapping one runtime skill (`runtimeCandidate`).
fn runtime_candidate(skill: &SkillDefinition) -> Result<SkillCandidate, serde_json::Error> {
    Ok(SkillCandidate {
        summary: skill.summary.clone(),
        rank: RUNTIME_RANK,
        locator: serde_json::to_value(skill)?,
        metadata: skill.metadata.clone(),
    })
}

/// Registration-time validation of runtime skills (`validateRuntimeSkill`).
fn validate_runtime_skill(skill: &SkillRegistration) -> Result<(), SkillError> {
    if !is_skill_name(&skill.name) {
        return Err(SkillError::invalid_definition(format!(
            "invalid skill name \"{}\"",
            skill.name
        )));
    }
    if skill.description.is_empty() {
        return Err(SkillError::invalid_definition(format!(
            "skill \"{}\" requires a description",
            skill.name
        )));
    }
    Ok(())
}

/// Contract validation of provider candidates (`validateCandidate`; the
/// non-string checks of TS are compile-time in Rust).
fn validate_candidate(candidate: &SkillCandidate, provider_name: &str) -> Result<(), SkillError> {
    let skill = &candidate.summary;
    if !is_skill_name(&skill.name) {
        return Err(SkillError::invalid_definition(format!(
            "skill provider \"{provider_name}\" returned invalid skill name \"{}\"",
            skill.name
        )));
    }
    if skill.description.is_empty() {
        return Err(SkillError::invalid_definition(format!(
            "skill provider \"{provider_name}\" returned skill \"{}\" without a description",
            skill.name
        )));
    }
    if !candidate.rank.is_finite() {
        return Err(SkillError::invalid_definition(format!(
            "skill provider \"{provider_name}\" returned skill \"{}\" with an invalid rank",
            skill.name
        )));
    }
    if skill.provider != provider_name {
        return Err(SkillError::invalid_definition(format!(
            "skill provider \"{provider_name}\" returned skill \"{}\" for provider \"{}\"",
            skill.name, skill.provider
        )));
    }
    Ok(())
}

/// Validation of a definition loaded from a provider-controlled source
/// (`validateDefinition`; the type checks of TS are compile-time in Rust).
fn validate_definition(skill: &SkillDefinition) -> Result<(), SkillError> {
    let summary = &skill.summary;
    if !is_skill_name(&summary.name) {
        return Err(SkillError::invalid_definition(format!(
            "loaded skill has invalid name \"{}\"",
            summary.name
        )));
    }
    if summary.description.is_empty() {
        return Err(SkillError::invalid_definition(format!(
            "loaded skill \"{}\" requires a description",
            summary.name
        )));
    }
    Ok(())
}

/// Test support: an in-memory provider with scripted observations.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SkillResourceBase;
    use serde_json::{Map, Value};
    use std::collections::HashMap;

    struct MockProvider {
        name: String,
        source: String,
        rank: f64,
        skills: Vec<(String, String)>,
        fail: bool,
        complete: bool,
        bodies: HashMap<String, SkillDefinition>,
    }

    impl MockProvider {
        fn new(name: &str, rank: f64, skills: &[(&str, &str)]) -> Self {
            let mut bodies = HashMap::new();
            for (skill_name, description) in skills {
                bodies.insert(
                    (*skill_name).to_string(),
                    definition(
                        name,
                        skill_name,
                        description,
                        &format!("{skill_name} body."),
                    ),
                );
            }
            Self {
                name: name.to_string(),
                source: "custom".to_string(),
                rank,
                skills: skills
                    .iter()
                    .map(|(name, description)| ((*name).to_string(), (*description).to_string()))
                    .collect(),
                fail: false,
                complete: true,
                bodies,
            }
        }

        fn failing(mut self) -> Self {
            self.fail = true;
            self
        }

        fn incomplete(mut self) -> Self {
            self.complete = false;
            self
        }
    }

    fn definition(provider: &str, name: &str, description: &str, content: &str) -> SkillDefinition {
        SkillDefinition {
            summary: SkillSummary {
                path: None,
                name: name.to_string(),
                description: description.to_string(),
                when_to_use: None,
                invocation: SkillInvocationPolicy::all(),
                source: "custom".to_string(),
                provider: provider.to_string(),
                resource_base: None,
            },
            content: content.to_string(),
            metadata: None,
        }
    }

    #[async_trait::async_trait]
    impl SkillProvider for MockProvider {
        fn name(&self) -> &str {
            &self.name
        }

        async fn list(
            &self,
            _options: &SkillLookupOptions,
        ) -> Result<SkillProviderObservation, SkillError> {
            if self.fail {
                return Err(SkillError::read_failed(format!(
                    "provider {} is down",
                    self.name
                )));
            }
            let candidates = self
                .skills
                .iter()
                .map(|(name, description)| SkillCandidate {
                    summary: SkillSummary {
                        path: None,
                        name: name.clone(),
                        description: description.clone(),
                        when_to_use: None,
                        invocation: SkillInvocationPolicy::all(),
                        source: self.source.clone(),
                        provider: self.name.clone(),
                        resource_base: Some(SkillResourceBase::Opaque {
                            description: "mock".to_string(),
                        }),
                    },
                    rank: self.rank,
                    locator: Value::String(name.clone()),
                    metadata: None,
                })
                .collect();
            Ok(SkillProviderObservation {
                candidates,
                complete: self.complete,
            })
        }

        async fn get(
            &self,
            candidate: &SkillCandidate,
            _options: &SkillLookupOptions,
        ) -> Result<Option<SkillDefinition>, SkillError> {
            Ok(self.bodies.get(&candidate.summary.name).cloned())
        }
    }

    fn registration(name: &str, description: &str) -> SkillRegistration {
        SkillRegistration {
            name: name.to_string(),
            description: description.to_string(),
            when_to_use: None,
            invocation: None,
            source: "runtime".to_string(),
            provider: None,
            resource_base: None,
            path: None,
            content: format!("{name} runtime body."),
            metadata: None,
        }
    }

    fn options() -> SkillLookupOptions {
        SkillLookupOptions::default()
    }

    #[test]
    fn duplicate_and_reserved_provider_names_fail_loudly() {
        let registry = SkillRegistry::new();
        let _first = registry
            .register_provider(Arc::new(MockProvider::new("alpha", 300.0, &[])))
            .expect("first registration");
        let error = registry
            .register_provider(Arc::new(MockProvider::new("alpha", 300.0, &[])))
            .expect_err("duplicate rejected");
        assert_eq!(
            error.to_string(),
            "a skill provider named \"alpha\" is already registered"
        );
        let error = registry
            .register_provider(Arc::new(MockProvider::new("runtime", 300.0, &[])))
            .expect_err("reserved rejected");
        assert_eq!(
            error.to_string(),
            "\"runtime\" is reserved for runtime skill registrations"
        );
    }

    #[test]
    fn dropping_a_provider_registration_unregisters_it() {
        let registry = SkillRegistry::new();
        let handle = registry
            .register_provider(Arc::new(MockProvider::new("alpha", 300.0, &[])))
            .expect("registration");
        drop(handle);
        // The name is free again.
        let _reregistered = registry
            .register_provider(Arc::new(MockProvider::new("alpha", 300.0, &[])))
            .expect("re-registration");
    }

    #[tokio::test]
    async fn runtime_skills_validate_and_stay_first_wins() {
        let registry = SkillRegistry::new();
        let error = registry
            .register(registration("Bad Name", "desc"))
            .expect_err("invalid name rejected");
        assert_eq!(error.to_string(), "invalid skill name \"Bad Name\"");
        let error = registry
            .register(registration("empty-desc", ""))
            .expect_err("empty description rejected");
        assert_eq!(
            error.to_string(),
            "skill \"empty-desc\" requires a description"
        );
        let winner = registry
            .register(registration("demo", "Winner"))
            .expect("registration");
        let duplicate = registry
            .register(registration("demo", "Duplicate"))
            .expect("duplicate is a no-op handle");
        let skills = registry.list(&options()).await.expect("list");
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].description, "Winner");
        assert_eq!(skills[0].provider, "runtime");
        assert_eq!(skills[0].invocation, SkillInvocationPolicy::all());
        // Dropping the no-op handle keeps the winner.
        drop(duplicate);
        assert_eq!(registry.list(&options()).await.expect("list").len(), 1);
        // Dropping the winner removes it.
        drop(winner);
        assert!(registry.list(&options()).await.expect("list").is_empty());
    }

    /// TS skill.spec.ts: "registers providers, resolves duplicates
    /// first-wins, and disposes providers".
    #[tokio::test]
    async fn merges_by_rank_then_provider_order_then_local_order() {
        let registry = SkillRegistry::new();
        let _low = registry
            .register_provider(Arc::new(MockProvider::new(
                "low",
                500.0,
                &[("shared", "low shared"), ("low-only", "low only")],
            )))
            .expect("low");
        let _high = registry
            .register_provider(Arc::new(MockProvider::new(
                "high",
                100.0,
                &[("shared", "high shared"), ("high-only", "high only")],
            )))
            .expect("high");
        let snapshot = registry.snapshot(&options()).await.expect("snapshot");
        assert!(snapshot.complete);
        let names: Vec<&str> = snapshot
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(names, ["high-only", "low-only", "shared"]);
        let shared = &snapshot.skills[2];
        assert_eq!(shared.provider, "high");
        assert_eq!(shared.description, "high shared");
    }

    /// TS skill-filesystem.spec.ts: "lets project skills override runtime
    /// while runtime overrides custom and user skills".
    #[tokio::test]
    async fn runtime_rank_sits_between_project_and_custom() {
        let registry = SkillRegistry::new();
        let _runtime = registry
            .register(registration("project-skill", "runtime project"))
            .expect("runtime project");
        let _runtime = registry
            .register(registration("custom-skill", "runtime custom"))
            .expect("runtime custom");
        let _project = registry
            .register_provider(Arc::new(MockProvider::new(
                "project",
                crate::types::PROJECT_DSH_RANK,
                &[("project-skill", "project project")],
            )))
            .expect("project provider");
        let _custom = registry
            .register_provider(Arc::new(MockProvider::new(
                "custom",
                crate::types::CUSTOM_RANK,
                &[("custom-skill", "custom custom")],
            )))
            .expect("custom provider");
        let snapshot = registry.snapshot(&options()).await.expect("snapshot");
        let by_name: HashMap<&str, &SkillSummary> = snapshot
            .skills
            .iter()
            .map(|skill| (skill.name.as_str(), skill))
            .collect();
        assert_eq!(by_name["project-skill"].provider, "project");
        assert_eq!(by_name["custom-skill"].provider, "runtime");
    }

    #[tokio::test]
    async fn failing_providers_are_skipped_and_mark_incomplete() {
        let registry = SkillRegistry::new();
        let _down = registry
            .register_provider(Arc::new(MockProvider::new("down", 100.0, &[]).failing()))
            .expect("down");
        let _up = registry
            .register_provider(Arc::new(MockProvider::new(
                "up",
                300.0,
                &[("alive", "alive skill")],
            )))
            .expect("up");
        let snapshot = registry.snapshot(&options()).await.expect("snapshot");
        assert!(!snapshot.complete);
        assert_eq!(snapshot.skills.len(), 1);
        assert_eq!(snapshot.skills[0].name, "alive");
    }

    #[tokio::test]
    async fn incomplete_observations_propagate() {
        let registry = SkillRegistry::new();
        let _partial = registry
            .register_provider(Arc::new(
                MockProvider::new("partial", 300.0, &[("seen", "seen skill")]).incomplete(),
            ))
            .expect("partial");
        let snapshot = registry.snapshot(&options()).await.expect("snapshot");
        assert!(!snapshot.complete);
        assert_eq!(snapshot.skills.len(), 1);
    }

    #[tokio::test]
    async fn invalid_candidates_fail_the_lookup() {
        let registry = SkillRegistry::new();
        let bad = MockProvider::new("bad", 300.0, &[("Bad Name", "desc")]);
        let _bad = registry.register_provider(Arc::new(bad)).expect("bad");
        let error = registry.list(&options()).await.expect_err("rejected");
        assert_eq!(
            error.to_string(),
            "skill provider \"bad\" returned invalid skill name \"Bad Name\""
        );
    }

    #[tokio::test]
    async fn mismatched_candidate_provider_fails_the_lookup() {
        struct Alien;
        #[async_trait::async_trait]
        impl SkillProvider for Alien {
            fn name(&self) -> &str {
                "alien"
            }
            async fn list(
                &self,
                _options: &SkillLookupOptions,
            ) -> Result<SkillProviderObservation, SkillError> {
                Ok(SkillProviderObservation::complete(vec![SkillCandidate {
                    summary: SkillSummary {
                        path: None,
                        name: "x".to_string(),
                        description: "x".to_string(),
                        when_to_use: None,
                        invocation: SkillInvocationPolicy::all(),
                        source: "custom".to_string(),
                        provider: "other".to_string(),
                        resource_base: None,
                    },
                    rank: 300.0,
                    locator: Value::Null,
                    metadata: None,
                }]))
            }
            async fn get(
                &self,
                _candidate: &SkillCandidate,
                _options: &SkillLookupOptions,
            ) -> Result<Option<SkillDefinition>, SkillError> {
                Ok(None)
            }
        }
        let registry = SkillRegistry::new();
        let _alien = registry.register_provider(Arc::new(Alien)).expect("alien");
        let error = registry.list(&options()).await.expect_err("rejected");
        assert_eq!(
            error.to_string(),
            "skill provider \"alien\" returned skill \"x\" for provider \"other\""
        );
    }

    #[tokio::test]
    async fn get_loads_and_validates_definitions() {
        let registry = SkillRegistry::new();
        let _provider = registry
            .register_provider(Arc::new(MockProvider::new(
                "local",
                300.0,
                &[("demo", "A demo")],
            )))
            .expect("provider");
        // An invalid name and an unknown name resolve to None.
        assert!(
            registry
                .get("Not A Name", &options())
                .await
                .expect("get")
                .is_none()
        );
        assert!(
            registry
                .get("missing", &options())
                .await
                .expect("get")
                .is_none()
        );
        let loaded = registry.get("demo", &options()).await.expect("get");
        let loaded = loaded.expect("demo loads");
        assert_eq!(loaded.content, "demo body.");
        assert_eq!(loaded.summary.provider, "local");
    }

    #[tokio::test]
    async fn get_rejects_definitions_with_a_changed_identity() {
        struct Shifting;
        #[async_trait::async_trait]
        impl SkillProvider for Shifting {
            fn name(&self) -> &str {
                "shifting"
            }
            async fn list(
                &self,
                _options: &SkillLookupOptions,
            ) -> Result<SkillProviderObservation, SkillError> {
                Ok(SkillProviderObservation::complete(vec![SkillCandidate {
                    summary: SkillSummary {
                        path: None,
                        name: "demo".to_string(),
                        description: "demo".to_string(),
                        when_to_use: None,
                        invocation: SkillInvocationPolicy::all(),
                        source: "custom".to_string(),
                        provider: "shifting".to_string(),
                        resource_base: None,
                    },
                    rank: 300.0,
                    locator: Value::Null,
                    metadata: None,
                }]))
            }
            async fn get(
                &self,
                _candidate: &SkillCandidate,
                _options: &SkillLookupOptions,
            ) -> Result<Option<SkillDefinition>, SkillError> {
                Ok(Some(definition("shifting", "renamed", "renamed", "body")))
            }
        }
        let registry = SkillRegistry::new();
        let _shifting = registry
            .register_provider(Arc::new(Shifting))
            .expect("shifting");
        assert!(
            registry
                .get("demo", &options())
                .await
                .expect("get")
                .is_none()
        );
    }

    #[tokio::test]
    async fn summaries_sort_by_codepoint() {
        let registry = SkillRegistry::new();
        let _provider = registry
            .register_provider(Arc::new(MockProvider::new(
                "local",
                300.0,
                &[("zeta", "z"), ("alpha", "a"), ("mid", "m")],
            )))
            .expect("provider");
        let names: Vec<String> = registry
            .list(&options())
            .await
            .expect("list")
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
    }

    #[test]
    fn metadata_is_optional_object_only() {
        let mut metadata = Map::new();
        metadata.insert("k".to_string(), Value::from("v"));
        let skill = SkillRegistration {
            metadata: Some(metadata.clone()),
            ..registration("meta", "with metadata")
        };
        assert_eq!(skill.metadata, Some(metadata));
    }
}
