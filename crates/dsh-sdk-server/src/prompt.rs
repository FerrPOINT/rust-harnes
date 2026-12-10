//! The SDK profile system prompt (`SdkSystemPrompt`): one `harness:identity`
//! instruction section plus the runtime-context contributions of the ported
//! composition.
//!
//! The TS composition renders 15 sections (13 tool sections, the persona
//! prefix, and the identity) and a fourth `subagent:identity` context; this
//! port ships neither tools nor subagents, so it contributes exactly what it
//! provides and does not claim capabilities the runtime lacks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use dsh_loop::LoopError;
use dsh_loop::prompt::{
    AssembleInput, AssembledContext, PromptAssembly, RenderedSection, SystemPromptService,
};
use dsh_protocol::llm::ToolSchema;

use crate::working_directory::{WorkingDirectory, json_quote};

/// The `harness:identity` section text (`SystemPrompt` harness opener).
pub const HARNESS_IDENTITY: &str = "You are an AI agent powered by DeepSeek Harness.";

/// The `sandbox:policy` runtime-context text of the `danger-full-access`
/// composition.
pub const SANDBOX_POLICY: &str = "Current DSH file policy: danger-full-access. The DSH file \
                                  sandbox does not restrict file modifications by available \
                                  operations.";

/// The `approval:policy` runtime-context text of a session without approval
/// prompts.
pub const APPROVAL_POLICY: &str = "Approval prompts are disabled in this session: actions that \
                                   require approval are rejected automatically — do not request \
                                   sandbox escalation (do not set `sandbox_permissions`).";

/// Live per-session working-directory registry shared between the server
/// (writer) and the prompt seam (reader). Values are cheaply locked; no
/// guard crosses an `.await`.
pub type CwdRegistry = Arc<Mutex<HashMap<String, Arc<WorkingDirectory>>>>;

fn lock<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The SDK profile prompt seam: renders the step assembly from the session's
/// live working directory.
pub struct SdkSystemPrompt {
    cwd_registry: CwdRegistry,
}

impl SdkSystemPrompt {
    /// A prompt seam reading working directories from the registry.
    pub fn new(cwd_registry: CwdRegistry) -> Self {
        Self { cwd_registry }
    }

    fn identity_section() -> RenderedSection {
        RenderedSection::Active {
            name: "harness:identity".to_string(),
            order: -1000.0,
            text: HARNESS_IDENTITY.to_string(),
            replacement: None,
            complete: false,
        }
    }
}

/// One step's assembly.
struct SdkAssembly {
    sections: Vec<RenderedSection>,
    contexts: Vec<AssembledContext>,
    tools: Vec<ToolSchema>,
}

impl PromptAssembly for SdkAssembly {
    fn sections(&self) -> &[RenderedSection] {
        &self.sections
    }

    fn contexts(&self) -> &[AssembledContext] {
        &self.contexts
    }

    fn tools(&self) -> &[ToolSchema] {
        &self.tools
    }
}

#[async_trait]
impl SystemPromptService for SdkSystemPrompt {
    async fn assemble(&self, input: &AssembleInput) -> Result<Arc<dyn PromptAssembly>, LoopError> {
        let session_id = input.session.id().await;
        let cwd = {
            let registry = lock(&self.cwd_registry);
            registry.get(session_id.as_str()).map(|wd| wd.current())
        };
        let mut contexts = Vec::with_capacity(3);
        match cwd {
            Some(cwd) => contexts.push(AssembledContext {
                name: "working-directory:current".to_string(),
                text: format!("Current working directory: {}.", json_quote(&cwd)),
            }),
            None => {
                tracing::warn!(
                    session = session_id.as_str(),
                    "no working directory registered for session; context skipped"
                );
            }
        }
        contexts.push(AssembledContext {
            name: "sandbox:policy".to_string(),
            text: SANDBOX_POLICY.to_string(),
        });
        contexts.push(AssembledContext {
            name: "approval:policy".to_string(),
            text: APPROVAL_POLICY.to_string(),
        });
        Ok(Arc::new(SdkAssembly {
            sections: vec![Self::identity_section()],
            contexts,
            tools: Vec::new(),
        }))
    }
}
