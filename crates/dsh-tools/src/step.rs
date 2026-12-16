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

use dsh_attachment::AttachmentStore;
use dsh_protocol::llm::ToolSchema;

use crate::error::{RUN_CODE_NAME, RegistryError};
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
    program: Option<Arc<dyn Tool>>,
    image_attachments: Result<AttachmentStore, ImageInputUnavailable>,
}

/// Why an invocation cannot admit a model-visible image.
#[derive(Debug, thiserror::Error)]
pub enum ImageInputUnavailable {
    #[error("no attachment store is mounted")]
    NoStore,
    #[error("model {0:?} does not declare image input")]
    UnsupportedModel(String),
}

impl std::fmt::Debug for ToolStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolStep")
            .field("scope", &self.scope)
            .field(
                "entries",
                &self
                    .declarations()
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
            program: None,
            image_attachments: Err(ImageInputUnavailable::NoStore),
        })
    }

    /// Bind image admission to the selected model route and session catalog.
    pub fn with_image_input(
        mut self,
        model: &str,
        accepts_images: bool,
        store: Option<&AttachmentStore>,
    ) -> Self {
        self.image_attachments = match store {
            None => Err(ImageInputUnavailable::NoStore),
            Some(store) if accepts_images => Ok(store.clone()),
            Some(_) => Err(ImageInputUnavailable::UnsupportedModel(model.to_owned())),
        };
        self
    }

    /// The authorized store for model-visible images from this step.
    pub fn image_attachments(&self) -> Result<&AttachmentStore, &ImageInputUnavailable> {
        self.image_attachments.as_ref()
    }

    /// Present this step as a program. The captured registry entries remain
    /// available only as bindings inside the reserved root.
    pub fn with_program(mut self, program: Arc<dyn Tool>) -> Result<Self, RegistryError> {
        if program.name() != RUN_CODE_NAME {
            return Err(RegistryError::InvalidDefinition {
                name: program.name().to_owned(),
                reason: format!("program entry must be {RUN_CODE_NAME}"),
            });
        }
        self.program = Some(program);
        Ok(self)
    }

    /// The captured program-only bindings, in registration order.
    pub fn program_bindings(&self) -> Option<&[Arc<dyn Tool>]> {
        self.program.as_ref().map(|_| self.entries.as_slice())
    }

    pub(crate) fn binding(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.program.as_ref()?;
        self.by_name
            .get(name)
            .map(|&index| self.entries[index].clone())
    }

    /// The scope whose model step this is.
    pub fn scope(&self) -> ScopeId {
        self.scope
    }

    /// Declared root entries in declaration order.
    pub fn declarations(&self) -> &[Arc<dyn Tool>] {
        self.program
            .as_ref()
            .map_or(self.entries.as_slice(), std::slice::from_ref)
    }

    /// Test whether this step declared one exact entry (`declares`):
    /// identity, not name equality — a replaced definition under the same
    /// name is not declared.
    pub fn declares(&self, tool: &dyn Tool) -> bool {
        self.declared(tool.name())
            .is_some_and(|entry| std::ptr::eq(entry.as_ref(), tool))
    }

    /// The exact declared entry under `name`, when the step declared one.
    pub fn declared(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if let Some(program) = &self.program {
            return (name == RUN_CODE_NAME).then(|| program.clone());
        }
        self.by_name
            .get(name)
            .map(|&index| self.entries[index].clone())
    }

    /// The model-facing schema projection of every declaration
    /// (`projectToolSchema` over the declarations, in order).
    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.declarations()
            .iter()
            .map(|tool| project_tool_schema(tool.as_ref()))
            .collect()
    }
}
