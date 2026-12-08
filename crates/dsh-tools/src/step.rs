//! Frozen per-step tool declarations (`ToolStep`).
//!
//! Port of `packages/core/tools/src/step.ts`: the root entries one model step
//! declares to its model. Calls from that step execute only the exact
//! declared entries; additions and replacements made while the model responds
//! take effect in the next step, and a declared tool that is removed or
//! replaced meanwhile fails the step's unstarted calls as `UNKNOWN_TOOL`
//! (enforced by the pipeline's dispatch-time recheck).

use std::collections::HashMap;
use std::sync::Arc;

use dsh_protocol::llm::ToolSchema;

use crate::error::RegistryError;
use crate::registry::ToolRegistry;
use crate::scope::ScopeId;
use crate::tool::{Tool, project_tool_schema};

/// The frozen declaration set of one model step.
///
/// Capture is strict: a registry offering several definitions under one name
/// fails the capture with [`RegistryError::InvalidToolComposition`].
pub struct ToolStep {
    scope: ScopeId,
    entries: Vec<Arc<dyn Tool>>,
    by_name: HashMap<String, usize>,
}

impl std::fmt::Debug for ToolStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolStep")
            .field("scope", &self.scope)
            .field(
                "entries",
                &self
                    .entries
                    .iter()
                    .map(|tool| tool.name())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl ToolStep {
    /// Capture the entries a registry offers `scope` now (`ToolStep.capture`).
    pub fn capture(registry: &ToolRegistry, scope: ScopeId) -> Result<Self, RegistryError> {
        let entries = registry.get_all(Some(scope))?;
        let by_name = entries
            .iter()
            .enumerate()
            .map(|(index, tool)| (tool.name().to_string(), index))
            .collect();
        Ok(Self {
            scope,
            entries,
            by_name,
        })
    }

    /// The scope whose model step this is.
    pub fn scope(&self) -> ScopeId {
        self.scope
    }

    /// Declared root entries in declaration order.
    pub fn declarations(&self) -> &[Arc<dyn Tool>] {
        &self.entries
    }

    /// Test whether this step declared one exact entry (`declares`):
    /// identity, not name equality — a replaced definition under the same
    /// name is not declared.
    pub fn declares(&self, tool: &dyn Tool) -> bool {
        self.by_name
            .get(tool.name())
            .is_some_and(|&index| std::ptr::eq(self.entries[index].as_ref(), tool))
    }

    /// The exact declared entry under `name`, when the step declared one.
    pub fn declared(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.by_name
            .get(name)
            .map(|&index| self.entries[index].clone())
    }

    /// The model-facing schema projection of every declaration
    /// (`projectToolSchema` over the declarations, in order).
    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.entries
            .iter()
            .map(|tool| project_tool_schema(tool.as_ref()))
            .collect()
    }
}
