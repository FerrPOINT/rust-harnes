//! The [`Tool`] trait — the ported `ToolDefinition`.
//!
//! `ToolDefinition` (`packages/core/tools/src/contracts.ts`) is a schema plus
//! an `execute` function and a mandatory canonical output declaration. The
//! Rust port keeps the same shape as a trait with mandatory `execute`/`render`
//! and optional, defaulted projections. Pure projections (`render`,
//! `presentation_meta`, `project_content`, `finalize_content`) are total Rust
//! functions: where TS catches projector exceptions and converts them to
//! `ToolOutputError`, a Rust signature simply cannot fail, so the failure
//! channel does not exist here.

use async_trait::async_trait;
use dsh_protocol::llm::ToolSchema;
use dsh_protocol::message::ContentBlock;
use serde_json::{Map, Value};

use crate::error::{RUN_CODE_NAME, RegistryError, ToolFailure};
use crate::pipeline::{ToolExecution, ToolRunContext};
use crate::result::ToolExecutionResult;

/// A registered tool: its schema plus the execution function.
///
/// Implementations must be `Send + Sync`: the registry shares one tool across
/// scopes, and exclusive/parallel scheduling is decided per call.
#[async_trait]
pub trait Tool: Send + Sync + 'static {
    /// Tool name; unique within one scope's own registrations.
    fn name(&self) -> &str;

    /// Tool description shown to the model.
    fn description(&self) -> &str;

    /// JSON Schema of the tool parameters (the model-facing `parameters`).
    fn parameters(&self) -> &Map<String, Value>;

    /// Marker: the full definition is loaded on demand (`deferLoading`).
    fn defer_loading(&self) -> bool {
        false
    }

    /// Run one accepted call and return its canonical lossless-JSON value.
    ///
    /// `args` is the snapshotted argument value as the model produced it
    /// (parsed JSON; the tool validates its own schema). Async work must
    /// observe `ctx.execution().cancel_token()` and settle only after its
    /// owned work reaches quiescence; the pipeline never abandons the future,
    /// but it cannot hard-kill same-process code.
    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure>;

    /// Pure projection from the validated arguments and the canonical value
    /// to model-facing content (`output.render`).
    fn render(&self, args: &Value, value: &Value) -> Vec<ContentBlock>;

    /// Pure replayable presentation projection (`output.presentationMeta`).
    fn presentation_meta(&self, _args: &Value, _value: &Value) -> Option<Value> {
        None
    }

    /// Whether this call may join a parallel group
    /// (`isConcurrencySafe`): only an exact `true` opts in.
    ///
    /// Opted-in executions must not mutate parent-owned state.
    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    /// Install execution-prepared content before post-execute policies
    /// (`projectContent`). Returning `None` preserves the renderer output;
    /// policy replacements remain authoritative.
    fn project_content(
        &self,
        _exec: &ToolExecution,
        _result: &ToolExecutionResult,
    ) -> Option<Vec<ContentBlock>> {
        None
    }

    /// Last-mile transform for model-facing content (`finalizeContent`),
    /// invoked exactly once for every normalized outcome — including pipeline
    /// failures that bypass post-execute — immediately before the durable
    /// projection is observed. Returning `None` preserves the content; every
    /// other result field remains pipeline-owned.
    fn finalize_content(
        &self,
        _exec: &ToolExecution,
        _result: &ToolExecutionResult,
    ) -> Option<Vec<ContentBlock>> {
        None
    }
}

/// Registration-time validation (`assertToolDefinition`).
pub(crate) fn validate_definition(tool: &dyn Tool) -> Result<(), RegistryError> {
    let name = tool.name();
    if name.is_empty() {
        return Err(RegistryError::InvalidDefinition {
            name: name.to_string(),
            reason: "tool name must not be empty".to_string(),
        });
    }
    if name == RUN_CODE_NAME {
        return Err(RegistryError::ReservedName {
            name: name.to_string(),
        });
    }
    Ok(())
}

/// The model-facing projection of a tool (`projectToolSchema`): only
/// `name`/`description`/`parameters`/`deferLoading` ever reach the wire;
/// execution and presentation callbacks never leak into a model request.
pub fn project_tool_schema(tool: &dyn Tool) -> ToolSchema {
    ToolSchema {
        name: tool.name().to_string(),
        description: tool.description().to_string(),
        parameters: tool.parameters().clone(),
        defer_loading: tool.defer_loading().then_some(true),
    }
}
