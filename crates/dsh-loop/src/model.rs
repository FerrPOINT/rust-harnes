//! Model selection projection and the `agent.model` facade
//! (`packages/core/agent/src/model-selection.ts`).

use dsh_protocol::events::{ModelSelectionData, SessionEvent, SessionEventKind};

use crate::error::LoopError;
use crate::session::LoopSession;

/// Durable fold of `model/selection` and `request/header`
/// (`ModelSelectionProjectionState`).
#[derive(Debug, Clone, Default)]
pub struct ModelFold {
    /// Selection of the latest logged request header.
    pub last_used: Option<ModelSelectionData>,
    /// Selection recorded but not yet used by a request.
    pub pending: Option<ModelSelectionData>,
}

impl ModelFold {
    /// Fold one event.
    pub fn apply(&mut self, event: &SessionEvent) {
        match &event.kind {
            SessionEventKind::ModelSelection(data) => {
                if self.pending.as_ref() != Some(data) {
                    self.pending = Some(data.clone());
                }
            }
            SessionEventKind::RequestHeader(data) => {
                let effort_adapter_defaulted = data
                    .header
                    .adapter_defaults
                    .as_ref()
                    .and_then(|defaults| defaults.reasoning_effort)
                    == Some(true);
                let last_used = ModelSelectionData {
                    provider: data.header.config.provider.clone(),
                    model: data.header.config.model.clone(),
                    reasoning_effort: if effort_adapter_defaulted {
                        None
                    } else {
                        data.header.config.reasoning_effort.clone()
                    },
                };
                self.last_used = Some(last_used.clone());
                if self.pending.as_ref() == Some(&last_used) {
                    self.pending = None;
                }
            }
            _ => {}
        }
    }
}

/// The `agent.model` facade (`AgentModel`).
pub struct AgentModel {
    session: LoopSession,
    options: ModelSelectionData,
}

impl AgentModel {
    /// The facade over one session and its creation options.
    pub fn new(
        session: LoopSession,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<dsh_protocol::ids::ReasoningEffortId>,
    ) -> Self {
        Self {
            session,
            options: ModelSelectionData {
                provider: provider.unwrap_or_default(),
                model: model.unwrap_or_default(),
                reasoning_effort,
            },
        }
    }

    /// The effective selection: pending, else last used, else creation options
    /// when they name provider and model.
    pub async fn current(&self) -> Option<ModelSelectionData> {
        let state = self.session.state().await;
        if let Some(pending) = state.model.pending {
            return Some(pending);
        }
        if let Some(last_used) = state.model.last_used {
            return Some(last_used);
        }
        let complete = !self.options.provider.is_empty() && !self.options.model.is_empty();
        complete.then(|| self.options.clone())
    }

    /// Record a selection; a no-op when it already is the effective one.
    pub async fn select(&self, selection: ModelSelectionData) -> Result<(), LoopError> {
        if self.current().await.as_ref() != Some(&selection) {
            self.session
                .append(SessionEventKind::ModelSelection(selection), None, None)
                .await?;
        }
        Ok(())
    }

    /// Apply a launcher's configured route, retaining a recorded effort only
    /// when the provider and model both agree and the launcher omits it.
    pub async fn select_route(&self, mut selection: ModelSelectionData) -> Result<(), LoopError> {
        if selection.reasoning_effort.is_none()
            && let Some(previous) = self.current().await
            && previous.provider == selection.provider
            && previous.model == selection.model
        {
            selection.reasoning_effort = previous.reasoning_effort;
        }
        self.select(selection).await
    }
}
