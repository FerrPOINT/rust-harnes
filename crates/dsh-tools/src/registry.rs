//! The scoped tool registry.
//!
//! Port of `ToolsService`'s contribution routing
//! (`packages/core/tools/src/index.ts`), the flat `ToolEntries`
//! (`entries.ts`), and `NativeToolRegistry` (`tool-registry-native`).
//!
//! Semantics kept from the TS registry:
//!
//! - Contributions live in a global layer plus per-scope layers linked by the
//!   scope parent chain; the nearest scope offering a name decides it, and
//!   nearer scopes shadow farther ones.
//! - Registering returns a [`Registration`] handle whose `Drop` removes
//!   exactly that registration (the RAII port of `ctx.effect()` disposers).
//! - A duplicate name in one scope's own registrations fails with
//!   [`RegistryError::DuplicateName`]; several different definitions offered
//!   under one name by the deciding place fail lookups with
//!   [`RegistryError::InvalidToolComposition`].
//! - Inclusions read the source at every query: the source keeps ownership of
//!   its definitions, and later additions/removals appear in the next query.
//! - [`ToolRestriction`]s filter only inherited tools, intersect across the
//!   chain, and never mask the restricting scope's own contributions.
//! - Guards are monotonic: they run after pre-execute policy and can only
//!   reduce permission.
//!
//! Deliberately not ported: root registry selection (`setRoot`), the PTC
//! program root, environment registries, and system-prompt guidance sections
//! (see the crate README).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use crate::error::{RUN_CODE_NAME, RegistryError};
use crate::hooks::{
    ExecuteWrapper, PostExecuteHook, PreExecuteHook, ResultObserver, ToolGuard, ToolGuardDenial,
};
use crate::pipeline::ToolExecution;
use crate::scope::{ScopeId, SourceId};
use crate::tool::{Tool, validate_definition};

/// Per-scope filter over inherited tools (`ToolRestriction`).
///
/// Restrictions intersect and do not affect the restricting scope's own
/// contributions. An `allow` name must be one the scope inherits; `deny`
/// accepts any name, so a scope can deny a tool before anything offers it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolRestriction {
    /// Inherited tool names that stay visible; every other inherited tool is
    /// removed.
    pub allow: Option<Vec<String>>,
    /// Inherited tool names removed from visibility.
    pub deny: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
struct CompiledRestriction {
    allow: Option<HashSet<String>>,
    deny: Option<HashSet<String>>,
}

impl CompiledRestriction {
    fn admits(&self, name: &str) -> bool {
        if let Some(allow) = &self.allow
            && !allow.contains(name)
        {
            return false;
        }
        if let Some(deny) = &self.deny
            && deny.contains(name)
        {
            return false;
        }
        true
    }
}

/// One registration in a layer table, with independent removal identity.
struct Entry<T> {
    id: u64,
    value: T,
}

struct RegisteredTool {
    definition: Arc<dyn Tool>,
    inherited: bool,
}

/// One scope's complete contribution (`ToolLayer` plus hooks and guards).
#[derive(Default)]
struct Layer {
    tools: Vec<Entry<RegisteredTool>>,
    includes: Vec<Entry<Arc<dyn ToolSource>>>,
    restrictions: Vec<Entry<CompiledRestriction>>,
    guards: Vec<Entry<ToolGuard>>,
    pre_execute: Vec<Entry<PreExecuteHook>>,
    execute_wrappers: Vec<Entry<ExecuteWrapper>>,
    post_execute: Vec<Entry<PostExecuteHook>>,
    result_observers: Vec<Entry<ResultObserver>>,
}

impl Layer {
    fn is_empty(&self) -> bool {
        self.tools.is_empty()
            && self.includes.is_empty()
            && self.restrictions.is_empty()
            && self.guards.is_empty()
            && self.pre_execute.is_empty()
            && self.execute_wrappers.is_empty()
            && self.post_execute.is_empty()
            && self.result_observers.is_empty()
    }

    fn remove(&mut self, kind: EntryKind, id: u64) {
        fn remove_from<T>(entries: &mut Vec<Entry<T>>, id: u64) {
            entries.retain(|entry| entry.id != id);
        }
        match kind {
            EntryKind::Tool => remove_from(&mut self.tools, id),
            EntryKind::Inclusion => remove_from(&mut self.includes, id),
            EntryKind::Restriction => remove_from(&mut self.restrictions, id),
            EntryKind::Guard => remove_from(&mut self.guards, id),
            EntryKind::PreExecute => remove_from(&mut self.pre_execute, id),
            EntryKind::ExecuteWrapper => remove_from(&mut self.execute_wrappers, id),
            EntryKind::PostExecute => remove_from(&mut self.post_execute, id),
            EntryKind::ResultObserver => remove_from(&mut self.result_observers, id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Tool,
    Inclusion,
    Restriction,
    Guard,
    PreExecute,
    ExecuteWrapper,
    PostExecute,
    ResultObserver,
}

struct RegistryState {
    label: String,
    next_entry: u64,
    next_scope: u64,
    /// Parent link of each scope created through [`ToolRegistry::new_scope`].
    parents: HashMap<ScopeId, Option<ScopeId>>,
    /// `None` keys the global layer, which always exists.
    layers: HashMap<Option<ScopeId>, Layer>,
}

impl RegistryState {
    fn entry_id(&mut self) -> u64 {
        self.next_entry += 1;
        self.next_entry
    }

    fn layer_mut(&mut self, scope: Option<ScopeId>) -> &mut Layer {
        self.layers.entry(scope).or_default()
    }
}

/// The read methods of a registry that another registry includes
/// (`ToolSource`).
///
/// `visited` is the inclusion-cycle detection stack: implementations must
/// reject (with [`RegistryError::InvalidToolComposition`]) when their own
/// [`SourceId`] is already present, push it before querying nested sources,
/// and pop it before returning.
pub trait ToolSource: Send + Sync {
    /// The stable identity used for inclusion-cycle detection.
    fn source_id(&self) -> SourceId;
    /// Resolve one entry as the viewing scope sees it.
    ///
    /// Strict: several different definitions under the name in the deciding
    /// place fail with [`RegistryError::InvalidToolComposition`].
    fn resolve(
        &self,
        name: &str,
        scope: Option<ScopeId>,
        visited: &mut Vec<SourceId>,
    ) -> Result<Option<Arc<dyn Tool>>, RegistryError>;
    /// List the entries the viewing scope sees, in offer order.
    ///
    /// Listing is conflict-preserving: a name with several definitions lists
    /// each of them, so a registry that includes this source decides the name
    /// in its own place.
    fn entries(
        &self,
        scope: Option<ScopeId>,
        visited: &mut Vec<SourceId>,
    ) -> Result<Vec<Arc<dyn Tool>>, RegistryError>;
}

/// RAII handle of one contribution; dropping it removes exactly that
/// registration, inclusion, restriction, guard, or hook.
///
/// The port of the disposer returned by `ctx.effect()` in TS. Removal is
/// idempotent and survives the registry: a handle dropped after its registry
/// is a no-op.
#[derive(Debug)]
#[must_use = "dropping the handle removes the registration"]
pub struct Registration {
    state: Weak<Mutex<RegistryState>>,
    layer: Option<ScopeId>,
    kind: EntryKind,
    id: u64,
}

impl Registration {
    /// Remove the contribution now; equivalent to dropping the handle.
    pub fn unregister(self) {}
}

impl Drop for Registration {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut state = lock(&state);
        let Some(layer) = state.layers.get_mut(&self.layer) else {
            return;
        };
        layer.remove(self.kind, self.id);
        // Reclaim a completely empty scoped layer (ScopedLayers semantics);
        // the global layer always stays.
        if self.layer.is_some() && layer.is_empty() {
            state.layers.remove(&self.layer);
        }
    }
}

fn lock(state: &Mutex<RegistryState>) -> MutexGuard<'_, RegistryState> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

/// A snapshot of one layer's tool-relevant tables, cloned under the lock so
/// source queries never run while the registry lock is held.
struct LayerSnapshot {
    tools: Vec<Arc<dyn Tool>>,
    includes: Vec<Arc<dyn ToolSource>>,
    restrictions: Vec<CompiledRestriction>,
}

impl LayerSnapshot {
    fn admits(&self, name: &str) -> bool {
        self.restrictions.iter().all(|filter| filter.admits(name))
    }
}

/// Insertion-ordered name → definitions map with ptr-dedup merging
/// (`ToolCandidate` collection).
struct Candidates {
    by_name: Vec<(String, Vec<Arc<dyn Tool>>)>,
}

impl Candidates {
    fn new() -> Self {
        Self {
            by_name: Vec::new(),
        }
    }

    /// Add one definition: the same definition reached twice stays one
    /// candidate; different definitions under one name conflict.
    fn add(&mut self, tool: Arc<dyn Tool>) {
        if let Some((_, definitions)) = self
            .by_name
            .iter_mut()
            .find(|(name, _)| name == tool.name())
        {
            if !definitions
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &tool))
            {
                definitions.push(tool);
            }
        } else {
            self.by_name.push((tool.name().to_string(), vec![tool]));
        }
    }

    /// Overlay another place's candidate under one name: nearer scopes
    /// replace (shadow) farther ones, keeping the first-seen position.
    fn overlay(&mut self, name: &str, definitions: Vec<Arc<dyn Tool>>) {
        if let Some((_, slot)) = self.by_name.iter_mut().find(|(key, _)| key == name) {
            *slot = definitions;
        } else {
            self.by_name.push((name.to_string(), definitions));
        }
    }

    fn get(&self, name: &str) -> Option<&[Arc<dyn Tool>]> {
        self.by_name
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, definitions)| definitions.as_slice())
    }
}

/// The scoped tool registry: contributions, inclusions, restrictions, guards,
/// and policy hooks.
///
/// Cloning a registry clones the handle: the clone shares the identity and
/// the state (it *is* the same registry), so inclusion-cycle detection still
/// recognizes it.
#[derive(Clone)]
pub struct ToolRegistry {
    id: SourceId,
    state: Arc<Mutex<RegistryState>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    /// A registry labelled `a tool registry` in cycle diagnostics.
    pub fn new() -> Self {
        Self::with_label("a tool registry")
    }

    /// A registry with a custom label used in duplicate/cycle diagnostics.
    pub fn with_label(label: impl Into<String>) -> Self {
        Self {
            id: SourceId::new(),
            state: Arc::new(Mutex::new(RegistryState {
                label: label.into(),
                next_entry: 0,
                next_scope: 0,
                parents: HashMap::new(),
                layers: HashMap::new(),
            })),
        }
    }

    fn state(&self) -> MutexGuard<'_, RegistryState> {
        lock(&self.state)
    }

    /// Create a scope; `parent` links it into the inheritance chain.
    ///
    /// Scope records are immutable and cheap; agents create one scope per
    /// agent and share it with every lookup and hook registration.
    pub fn new_scope(&self, parent: Option<ScopeId>) -> Result<ScopeId, RegistryError> {
        let mut state = self.state();
        if let Some(parent) = parent
            && !state.parents.contains_key(&parent)
        {
            return Err(RegistryError::composition(format!(
                "parent scope {parent} was not created through this registry"
            )));
        }
        state.next_scope += 1;
        let scope = ScopeId(state.next_scope);
        state.parents.insert(scope, parent);
        Ok(scope)
    }

    /// The parent link of a scope created through [`Self::new_scope`].
    pub fn parent_of(&self, scope: ScopeId) -> Option<ScopeId> {
        self.state().parents.get(&scope).copied().flatten()
    }

    /// Register one tool in `scope` (`None` = the global layer).
    ///
    /// The tool reaches every descendant scope unless restricted there.
    /// Fails loudly on a duplicate name within the scope's own registrations
    /// or when the scope's inclusions already offer another definition under
    /// the name.
    pub fn register(
        &self,
        scope: Option<ScopeId>,
        tool: Arc<dyn Tool>,
    ) -> Result<Registration, RegistryError> {
        self.publish_tools(scope, &[], vec![tool], true)?
            .pop()
            .ok_or_else(|| RegistryError::composition("missing tool registration"))
    }

    /// Atomically replace one owner's registrations in the same scope.
    ///
    /// A failed validation leaves the current definitions and handles intact.
    /// Callers may reuse the same tool instance for unchanged definitions.
    pub fn replace_tools(
        &self,
        scope: Option<ScopeId>,
        owned: &mut Vec<Registration>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> Result<(), RegistryError> {
        *owned = self.publish_tools(scope, owned, tools, true)?;
        Ok(())
    }

    /// Atomically replace one owner's tools visible only in this exact scope.
    pub fn replace_local_tools(
        &self,
        scope: ScopeId,
        owned: &mut Vec<Registration>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> Result<(), RegistryError> {
        *owned = self.publish_tools(Some(scope), owned, tools, false)?;
        Ok(())
    }

    fn publish_tools(
        &self,
        scope: Option<ScopeId>,
        owned: &[Registration],
        tools: Vec<Arc<dyn Tool>>,
        inherited: bool,
    ) -> Result<Vec<Registration>, RegistryError> {
        let owner = Arc::downgrade(&self.state);
        if owned.iter().any(|entry| {
            entry.kind != EntryKind::Tool || entry.layer != scope || !entry.state.ptr_eq(&owner)
        }) {
            return Err(RegistryError::composition(
                "replaced tools must belong to this registry and scope",
            ));
        }
        let removed: HashSet<_> = owned.iter().map(|entry| entry.id).collect();
        let mut names = HashSet::new();
        for tool in &tools {
            validate_definition(tool.as_ref())?;
            if !names.insert(tool.name()) {
                return Err(RegistryError::DuplicateName {
                    name: tool.name().to_owned(),
                    scope,
                });
            }
        }
        let check_existing = |layer: Option<&Layer>| {
            if let Some(entry) = layer.and_then(|layer| {
                layer.tools.iter().find(|entry| {
                    !removed.contains(&entry.id) && names.contains(entry.value.definition.name())
                })
            }) {
                return Err(RegistryError::DuplicateName {
                    name: entry.value.definition.name().to_owned(),
                    scope,
                });
            }
            Ok(())
        };
        let includes: Vec<Arc<dyn ToolSource>> = {
            let state = self.state();
            if !inherited && !scope.is_some_and(|scope| state.parents.contains_key(&scope)) {
                return Err(RegistryError::composition(
                    "local tools require a scope created by this registry",
                ));
            }
            let layer = state.layers.get(&scope);
            check_existing(layer)?;
            layer
                .map(|layer| {
                    layer
                        .includes
                        .iter()
                        .map(|entry| entry.value.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        // Conflict check against the inclusions' current unscoped view before
        // publishing, so a conflicting contribution fails at registration.
        for tool in &tools {
            for source in &includes {
                let mut visited = vec![self.id];
                if let Some(offered) = source.resolve(tool.name(), None, &mut visited)?
                    && !Arc::ptr_eq(&offered, tool)
                {
                    return Err(ambiguous_tool(tool.name(), [offered, tool.clone()]));
                }
            }
        }
        let mut state = self.state();
        check_existing(state.layers.get(&scope))?;
        let mut registrations = Vec::with_capacity(tools.len());
        let entries = tools
            .into_iter()
            .map(|tool| {
                let id = state.entry_id();
                registrations.push(self.handle(&state, scope, EntryKind::Tool, id));
                Entry {
                    id,
                    value: RegisteredTool {
                        definition: tool,
                        inherited,
                    },
                }
            })
            .collect::<Vec<_>>();
        let layer = state.layer_mut(scope);
        let first = layer
            .tools
            .iter()
            .position(|entry| removed.contains(&entry.id))
            .unwrap_or(layer.tools.len());
        layer.tools.retain(|entry| !removed.contains(&entry.id));
        layer.tools.splice(first..first, entries);
        Ok(registrations)
    }

    /// Include another source's entries in `scope`; each query reads the
    /// source, so the source keeps ownership of its definitions.
    ///
    /// Descendant scopes inherit the entries, so their restrictions apply;
    /// the including scope's own restrictions do not apply to them.
    pub fn include(
        &self,
        scope: Option<ScopeId>,
        source: Arc<dyn ToolSource>,
    ) -> Result<Registration, RegistryError> {
        if source.source_id() == self.id {
            return Err(RegistryError::inclusion_cycle(&self.state().label));
        }
        let (own, includes) = {
            let state = self.state();
            let layer = state.layers.get(&scope);
            let own: Vec<Arc<dyn Tool>> = layer
                .map(|layer| {
                    layer
                        .tools
                        .iter()
                        .map(|entry| entry.value.definition.clone())
                        .collect()
                })
                .unwrap_or_default();
            let includes: Vec<Arc<dyn ToolSource>> = layer
                .map(|layer| {
                    layer
                        .includes
                        .iter()
                        .map(|entry| entry.value.clone())
                        .collect()
                })
                .unwrap_or_default();
            (own, includes)
        };
        // Fail at inclusion time when the place would then offer two
        // definitions under one of the source's names, or when the source
        // cycles back into this registry.
        let mut visited = vec![self.id];
        let offered_names: HashSet<String> = source
            .entries(None, &mut visited)?
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        for name in offered_names {
            let mut candidates = Candidates::new();
            for tool in &own {
                if tool.name() == name {
                    candidates.add(tool.clone());
                }
            }
            for existing in includes.iter().chain([source.clone()].iter()) {
                let mut visited = vec![self.id];
                if let Some(tool) = existing.resolve(&name, None, &mut visited)? {
                    candidates.add(tool);
                }
            }
            if let Some((name, definitions)) = candidates
                .by_name
                .iter()
                .find(|(_, definitions)| definitions.len() > 1)
            {
                return Err(ambiguous_tool(name, definitions.iter().cloned()));
            }
        }
        let mut state = self.state();
        let id = state.entry_id();
        state
            .layer_mut(scope)
            .includes
            .push(Entry { id, value: source });
        Ok(self.handle(&state, scope, EntryKind::Inclusion, id))
    }

    /// Restrict inherited tools for `scope` (`ToolRestriction`).
    pub fn restrict(
        &self,
        scope: ScopeId,
        filter: ToolRestriction,
    ) -> Result<Registration, RegistryError> {
        if filter.allow.is_none() && filter.deny.is_none() {
            return Err(RegistryError::EmptyRestriction);
        }
        let named: Vec<&str> = filter
            .allow
            .iter()
            .flatten()
            .chain(filter.deny.iter().flatten())
            .map(String::as_str)
            .collect();
        if named.contains(&RUN_CODE_NAME) {
            return Err(RegistryError::ReservedName {
                name: RUN_CODE_NAME.to_string(),
            });
        }
        if let Some(allow) = &filter.allow {
            let restrictable = self.restrictable_names(scope)?;
            let mut unknown: Vec<String> = allow
                .iter()
                .filter(|name| !restrictable.contains(*name))
                .cloned()
                .collect();
            if !unknown.is_empty() {
                unknown.sort();
                let mut known: Vec<String> = restrictable.into_iter().collect();
                known.sort();
                return Err(RegistryError::UnknownRestrictionNames {
                    names: unknown,
                    known,
                });
            }
        }
        let compiled = CompiledRestriction {
            allow: filter.allow.map(|names| names.into_iter().collect()),
            deny: filter.deny.map(|names| names.into_iter().collect()),
        };
        let mut state = self.state();
        let id = state.entry_id();
        state.layer_mut(Some(scope)).restrictions.push(Entry {
            id,
            value: compiled,
        });
        Ok(self.handle(&state, Some(scope), EntryKind::Restriction, id))
    }

    /// Register a monotonic denial guard in `scope` (`None` = global).
    pub fn guard(&self, scope: Option<ScopeId>, guard: ToolGuard) -> Registration {
        let mut state = self.state();
        let id = state.entry_id();
        state
            .layer_mut(scope)
            .guards
            .push(Entry { id, value: guard });
        self.handle(&state, scope, EntryKind::Guard, id)
    }

    /// Register a `tools/pre-execute` waterfall hook in `scope`.
    pub fn on_pre_execute(&self, scope: Option<ScopeId>, hook: PreExecuteHook) -> Registration {
        let mut state = self.state();
        let id = state.entry_id();
        state
            .layer_mut(scope)
            .pre_execute
            .push(Entry { id, value: hook });
        self.handle(&state, scope, EntryKind::PreExecute, id)
    }

    /// Register a `tools/execute` around-dispatch wrapper in `scope`.
    pub fn wrap_execute(&self, scope: Option<ScopeId>, wrapper: ExecuteWrapper) -> Registration {
        let mut state = self.state();
        let id = state.entry_id();
        state
            .layer_mut(scope)
            .execute_wrappers
            .push(Entry { id, value: wrapper });
        self.handle(&state, scope, EntryKind::ExecuteWrapper, id)
    }

    /// Register a `tools/post-execute` waterfall hook in `scope`.
    pub fn on_post_execute(&self, scope: Option<ScopeId>, hook: PostExecuteHook) -> Registration {
        let mut state = self.state();
        let id = state.entry_id();
        state
            .layer_mut(scope)
            .post_execute
            .push(Entry { id, value: hook });
        self.handle(&state, scope, EntryKind::PostExecute, id)
    }

    /// Register a `tools/result` observer in `scope`.
    pub fn on_result(&self, scope: Option<ScopeId>, observer: ResultObserver) -> Registration {
        let mut state = self.state();
        let id = state.entry_id();
        state.layer_mut(scope).result_observers.push(Entry {
            id,
            value: observer,
        });
        self.handle(&state, scope, EntryKind::ResultObserver, id)
    }

    /// Resolve one entry as the viewing scope sees it.
    ///
    /// Strict: several different definitions under the name in the deciding
    /// place fail with [`RegistryError::InvalidToolComposition`].
    pub fn get(
        &self,
        name: &str,
        scope: Option<ScopeId>,
    ) -> Result<Option<Arc<dyn Tool>>, RegistryError> {
        let mut visited = vec![self.id];
        self.get_internal(name, scope, &mut visited)
    }

    /// List the entries the viewing scope sees, one per name, in offer order.
    pub fn get_all(&self, scope: Option<ScopeId>) -> Result<Vec<Arc<dyn Tool>>, RegistryError> {
        let mut visited = vec![self.id];
        let visible = self.visible(scope, &mut visited)?;
        let mut definitions = Vec::with_capacity(visible.by_name.len());
        for (name, candidates) in visible.by_name {
            if candidates.len() > 1 {
                return Err(ambiguous_tool(&name, candidates.into_iter()));
            }
            definitions.extend(candidates);
        }
        Ok(definitions)
    }

    /// Check global and inherited guards after pre-execute policy and
    /// approval resolve; the first denial wins (`checkGuards`).
    pub(crate) fn check_guards(&self, exec: &ToolExecution) -> Option<ToolGuardDenial> {
        let guards: Vec<ToolGuard> = {
            let state = self.state();
            snapshot_layers(&state, exec.agent())
                .into_iter()
                .flat_map(|layer| layer_guards(&state, layer))
                .collect()
        };
        for guard in guards {
            if let Some(denial) = guard(exec) {
                return Some(denial);
            }
        }
        None
    }

    /// The effective `pre-execute` hooks for a call scope: global layer first,
    /// then the scope chain farthest-ancestor-first, registration order within
    /// each layer.
    pub(crate) fn pre_execute_hooks(&self, scope: Option<ScopeId>) -> Vec<PreExecuteHook> {
        let state = self.state();
        snapshot_layers(&state, scope)
            .into_iter()
            .flat_map(|layer| pick(&state, &layer, |layer| &layer.pre_execute))
            .collect()
    }

    /// The effective `execute` wrappers for a call scope.
    pub(crate) fn execute_wrappers(&self, scope: Option<ScopeId>) -> Vec<ExecuteWrapper> {
        let state = self.state();
        snapshot_layers(&state, scope)
            .into_iter()
            .flat_map(|layer| pick(&state, &layer, |layer| &layer.execute_wrappers))
            .collect()
    }

    /// The effective `post-execute` hooks for a call scope.
    pub(crate) fn post_execute_hooks(&self, scope: Option<ScopeId>) -> Vec<PostExecuteHook> {
        let state = self.state();
        snapshot_layers(&state, scope)
            .into_iter()
            .flat_map(|layer| pick(&state, &layer, |layer| &layer.post_execute))
            .collect()
    }

    /// The effective `tools/result` observers for a call scope.
    pub(crate) fn result_observers(&self, scope: Option<ScopeId>) -> Vec<ResultObserver> {
        let state = self.state();
        snapshot_layers(&state, scope)
            .into_iter()
            .flat_map(|layer| pick(&state, &layer, |layer| &layer.result_observers))
            .collect()
    }

    fn handle(
        &self,
        _state: &RegistryState,
        layer: Option<ScopeId>,
        kind: EntryKind,
        id: u64,
    ) -> Registration {
        Registration {
            state: Arc::downgrade(&self.state),
            layer,
            kind,
            id,
        }
    }

    /// Snapshot the global layer and the chain overlays, farthest ancestor
    /// first and the exact scope last. Global is always first.
    fn snapshot_contributions(&self, scope: Option<ScopeId>) -> Vec<LayerSnapshot> {
        let state = self.state();
        snapshot_layers(&state, scope)
            .into_iter()
            .map(|key| snapshot_layer(&state, key, key == scope))
            .collect()
    }

    /// The candidate definitions one place offers under each name
    /// (`collectToolCandidates`): own registrations in registration order,
    /// then the entries of each included source read live for the viewing
    /// scope.
    fn candidates_of(
        &self,
        layer: &LayerSnapshot,
        scope: Option<ScopeId>,
        visited: &mut Vec<SourceId>,
    ) -> Result<Candidates, RegistryError> {
        let mut candidates = Candidates::new();
        for tool in &layer.tools {
            candidates.add(tool.clone());
        }
        for source in &layer.includes {
            for tool in source.entries(scope, visited)? {
                candidates.add(tool);
            }
        }
        Ok(candidates)
    }

    /// The definitions a scope sees (`visible`): restrictions intersect over
    /// inherited tools; the viewing scope's own contributions stay exempt.
    fn visible(
        &self,
        scope: Option<ScopeId>,
        visited: &mut Vec<SourceId>,
    ) -> Result<Candidates, RegistryError> {
        let snapshots = self.snapshot_contributions(scope);
        let (global, chain) = snapshots
            .split_first()
            .expect("snapshot_contributions always yields the global layer");
        let own = chain.last();
        let mut inherited = self.candidates_of(global, scope, visited)?;
        for layer in chain.iter().take(chain.len().saturating_sub(1)) {
            for (name, definitions) in self.candidates_of(layer, scope, visited)?.by_name {
                inherited.overlay(&name, definitions);
            }
        }
        let mut visible = Candidates::new();
        for (name, definitions) in inherited.by_name {
            if chain.iter().all(|layer| layer.admits(&name)) {
                visible.overlay(&name, definitions);
            }
        }
        if let Some(own) = own {
            for (name, definitions) in self.candidates_of(own, scope, visited)?.by_name {
                visible.overlay(&name, definitions);
            }
        }
        Ok(visible)
    }

    /// Resolve one registration as a scope sees it (`registered`): the scope's
    /// own candidate first; then, unless a restriction masks the name, the
    /// nearest ancestor's; the global layer last.
    fn get_internal(
        &self,
        name: &str,
        scope: Option<ScopeId>,
        visited: &mut Vec<SourceId>,
    ) -> Result<Option<Arc<dyn Tool>>, RegistryError> {
        let snapshots = self.snapshot_contributions(scope);
        let (global, chain) = snapshots
            .split_first()
            .expect("snapshot_contributions always yields the global layer");
        if let Some(own) = chain.last()
            && let Some(definitions) = self.candidates_of(own, scope, visited)?.get(name)
        {
            return resolve_one(name, definitions).map(Some);
        }
        if !chain.iter().all(|layer| layer.admits(name)) {
            return Ok(None);
        }
        // Nearest ancestor first; the viewing scope's own place was checked
        // above (it is the chain's last element when present).
        for layer in chain.iter().rev().skip(usize::from(scope.is_some())) {
            if let Some(definitions) = self.candidates_of(layer, scope, visited)?.get(name) {
                return resolve_one(name, definitions).map(Some);
            }
        }
        if let Some(definitions) = self.candidates_of(global, scope, visited)?.get(name) {
            return resolve_one(name, definitions).map(Some);
        }
        Ok(None)
    }

    /// The inherited names a restriction in `scope` may name
    /// (`names(scope).restrictable`): global plus ancestor contributions,
    /// including each inclusion's unscoped entries; the scope's own
    /// contributions are excluded.
    fn restrictable_names(&self, scope: ScopeId) -> Result<HashSet<String>, RegistryError> {
        let snapshots = self.snapshot_contributions(Some(scope));
        let mut names = HashSet::new();
        let mut visited = vec![self.id];
        // Drop the viewing scope's own layer (always the last snapshot).
        let inherited = snapshots.iter().take(snapshots.len().saturating_sub(1));
        for layer in inherited {
            for tool in &layer.tools {
                names.insert(tool.name().to_string());
            }
            for source in &layer.includes {
                for tool in source.entries(None, &mut visited)? {
                    names.insert(tool.name().to_string());
                }
            }
        }
        Ok(names)
    }
}

impl ToolSource for ToolRegistry {
    fn source_id(&self) -> SourceId {
        self.id
    }

    fn resolve(
        &self,
        name: &str,
        scope: Option<ScopeId>,
        visited: &mut Vec<SourceId>,
    ) -> Result<Option<Arc<dyn Tool>>, RegistryError> {
        if visited.contains(&self.id) {
            return Err(RegistryError::inclusion_cycle(&self.state().label));
        }
        visited.push(self.id);
        let result = self.get_internal(name, scope, visited);
        visited.pop();
        result
    }

    fn entries(
        &self,
        scope: Option<ScopeId>,
        visited: &mut Vec<SourceId>,
    ) -> Result<Vec<Arc<dyn Tool>>, RegistryError> {
        if visited.contains(&self.id) {
            return Err(RegistryError::inclusion_cycle(&self.state().label));
        }
        visited.push(self.id);
        let result = self.entries_listing(scope, visited);
        visited.pop();
        result
    }
}

impl ToolRegistry {
    /// Conflict-preserving listing (`listToolCandidates`): a name with several
    /// definitions lists each of them.
    fn entries_listing(
        &self,
        scope: Option<ScopeId>,
        visited: &mut Vec<SourceId>,
    ) -> Result<Vec<Arc<dyn Tool>>, RegistryError> {
        let visible = self.visible(scope, visited)?;
        Ok(visible
            .by_name
            .into_iter()
            .flat_map(|(_, definitions)| definitions)
            .collect())
    }
}

/// Resolve the deciding place's candidate for one name (`resolveToolCandidate`).
fn resolve_one(name: &str, definitions: &[Arc<dyn Tool>]) -> Result<Arc<dyn Tool>, RegistryError> {
    match definitions {
        [only] => Ok(only.clone()),
        [] => unreachable!("candidate lists are never empty"),
        several => Err(ambiguous_tool(name, several.iter().cloned())),
    }
}

/// The `INVALID_TOOL_COMPOSITION` failure for a name with several definitions
/// in the place that decides it; the message quotes the first line of each
/// definition's description so the registering plugins can be found.
fn ambiguous_tool(
    name: &str,
    definitions: impl IntoIterator<Item = Arc<dyn Tool>>,
) -> RegistryError {
    let described = definitions
        .into_iter()
        .map(|tool| serde_json::Value::String(summary_line(tool.description())).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    RegistryError::composition(format!(
        "tool {name:?} has several definitions in the scope that decides it (described as {described}); \
         register or include one definition per name"
    ))
}

/// The first line of a description, shortened for a diagnostic.
fn summary_line(description: &str) -> String {
    let line = description.split('\n').next().unwrap_or_default();
    if line.len() > 80 {
        format!("{}…", &line[..79])
    } else {
        line.to_string()
    }
}

/// Layer keys in resolution order: the global layer (`None`) first, then the
/// scope chain farthest-ancestor-first with the exact scope last.
fn snapshot_layers(state: &RegistryState, scope: Option<ScopeId>) -> Vec<Option<ScopeId>> {
    let mut keys = vec![None];
    let mut chain = Vec::new();
    let mut cursor = scope;
    while let Some(key) = cursor {
        chain.push(Some(key));
        cursor = state.parents.get(&key).copied().flatten();
    }
    chain.reverse();
    keys.extend(chain);
    keys
}

fn snapshot_layer(state: &RegistryState, key: Option<ScopeId>, own: bool) -> LayerSnapshot {
    let layer = state.layers.get(&key);
    LayerSnapshot {
        tools: layer
            .map(|layer| {
                layer
                    .tools
                    .iter()
                    .filter(|entry| own || entry.value.inherited)
                    .map(|entry| entry.value.definition.clone())
                    .collect()
            })
            .unwrap_or_default(),
        includes: layer
            .map(|layer| {
                layer
                    .includes
                    .iter()
                    .map(|entry| entry.value.clone())
                    .collect()
            })
            .unwrap_or_default(),
        restrictions: layer
            .map(|layer| {
                layer
                    .restrictions
                    .iter()
                    .map(|entry| entry.value.clone())
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn layer_guards(state: &RegistryState, key: Option<ScopeId>) -> Vec<ToolGuard> {
    state
        .layers
        .get(&key)
        .map(|layer| {
            layer
                .guards
                .iter()
                .map(|entry| entry.value.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn pick<T: Clone>(
    state: &RegistryState,
    key: &Option<ScopeId>,
    table: impl Fn(&Layer) -> &Vec<Entry<T>>,
) -> Vec<T> {
    state
        .layers
        .get(key)
        .map(|layer| {
            table(layer)
                .iter()
                .map(|entry| entry.value.clone())
                .collect()
        })
        .unwrap_or_default()
}
