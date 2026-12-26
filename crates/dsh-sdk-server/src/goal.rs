//! Compose the same-session goal tools for ordinary SDK sessions.

use std::sync::Arc;

use dsh_loop::prompt::RenderedSection;
use dsh_loop::{LoopError, LoopSession};
use dsh_todo_plan_goal::{GoalTools, GoalToolsConfig};
use dsh_tools::{Registration, ScopeId, ToolRegistry};

pub(crate) fn section() -> RenderedSection {
    RenderedSection::Active {
        name: "tool:goal".into(),
        order: 2400.0,
        text: concat!(
            "Use create_goal when a direct human request establishes a persistent objective. ",
            "After session restore, the objective is disarmed. A user request to resume can ",
            "rearm an active goal through update_goal. The user must resume paused goals. ",
            "Get the current identifier and revision before updating a goal. Mark it complete ",
            "after verifying the objective. Report a concrete blocker only after at least ",
            "three consecutive automatic rounds encounter it."
        )
        .into(),
        replacement: None,
        complete: false,
    }
}

pub(crate) fn register(
    session: &LoopSession,
    registry: &ToolRegistry,
    scope: ScopeId,
) -> Result<Vec<Registration>, LoopError> {
    let tools = GoalTools::new(Arc::new(session.clone()), GoalToolsConfig::default())
        .map_err(|error| LoopError::composition(error.to_string()))?;
    tools
        .register(registry, Some(scope))
        .map_err(|error| LoopError::composition(error.to_string()))
}
