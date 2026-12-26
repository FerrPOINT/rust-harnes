//! System-prompt seam: the assembly contract, the committed-section fold
//! (`system-prompt/projection.ts`), and the admission builder
//! (`system-prompt/admission.ts` + `SystemPrompt.systemUpdates`).

use async_trait::async_trait;
use dsh_protocol::events::{SessionEvent, SessionEventKind};
use dsh_protocol::ids::{MessageId, SessionSeq};
use dsh_protocol::llm::ToolSchema;
use dsh_protocol::message::{
    ContentBlock, SystemMessage, SystemPromptSectionState, SystemPromptSource,
    SystemPromptSourceKind, SystemRole, UserMessage,
};
use dsh_tools::{Registration, ScopeId, ToolRegistry, ToolStep};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::driver::Agent;
use crate::error::LoopError;
use crate::runtime_context::ContextSnapshotSection;
use crate::session::{LoopSession, Workspace};

/// One effective instruction contribution of one assembly, rendered and
/// trimmed (`RenderedSection`).
#[derive(Debug, Clone, PartialEq)]
pub enum RenderedSection {
    /// A section that joins the active prompt.
    Active {
        /// Section name (owner-qualified).
        name: String,
        /// Sort order.
        order: f64,
        /// Rendered instruction text.
        text: String,
        /// Explicit replacement notice for committed text changes.
        replacement: Option<String>,
        /// Marker: this section carries the complete prompt.
        complete: bool,
    },
    /// A section retired from the prompt.
    Retired {
        /// Section name.
        name: String,
        /// Sort order.
        order: f64,
        /// Retirement notice.
        notice: String,
        /// Marker: this section carries the complete prompt.
        complete: bool,
    },
}

impl RenderedSection {
    fn name(&self) -> &str {
        match self {
            Self::Active { name, .. } | Self::Retired { name, .. } => name,
        }
    }

    fn complete(&self) -> bool {
        match self {
            Self::Active { complete, .. } | Self::Retired { complete, .. } => *complete,
        }
    }
}

/// Reject contributions that cannot be attributed to one named source
/// (`assertDistinctSections`).
pub fn assert_distinct_sections(sections: &[RenderedSection]) -> Result<(), LoopError> {
    let mut names = std::collections::HashSet::new();
    for section in sections {
        if section.name().is_empty() {
            return Err(LoopError::composition(
                "assembled prompt section name must be nonempty",
            ));
        }
        if !names.insert(section.name().to_string()) {
            return Err(LoopError::composition(format!(
                "duplicate assembled prompt section \"{}\"",
                section.name()
            )));
        }
    }
    Ok(())
}

/// One committed section of the durable fold (`CommittedSection`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommittedSection {
    /// Section name.
    pub name: String,
    /// Sort order.
    pub order: f64,
    /// Committed instruction text.
    pub text: String,
}

/// Committed system sections and pending compaction recovery
/// (`SectionAdmissions`, `stateVersion` 4).
#[derive(Debug, Clone, Default)]
pub struct SectionAdmissions {
    /// Committed sections in first-commit order.
    pub sections: Vec<CommittedSection>,
    /// Whether the committed prompt is complete.
    pub complete: bool,
    /// Whether a compaction or sectionless system message requires a reset.
    pub needs_rebuild: bool,
}

impl SectionAdmissions {
    /// Fold one committed event (`sectionAdmissionsDefinition.apply`).
    pub fn apply(&mut self, event: &SessionEvent) -> Result<(), LoopError> {
        if matches!(&event.kind, SessionEventKind::CompactionSummary(_)) {
            self.needs_rebuild = true;
            return Ok(());
        }
        let SessionEventKind::SystemMessage(data) = &event.kind else {
            return Ok(());
        };
        let message = &data.message;
        let source = &message.source;
        let Some(sections) = &source.sections else {
            *self = Self {
                sections: Vec::new(),
                complete: false,
                needs_rebuild: true,
            };
            return Ok(());
        };
        let reset = source.reset == Some(true);
        if !reset && sections.is_empty() {
            return Ok(());
        }
        let mut folded: Vec<CommittedSection> = if reset {
            Vec::new()
        } else {
            self.sections.clone()
        };
        for section in sections {
            match section {
                SystemPromptSectionState::Retired { name, .. } => {
                    folded.retain(|committed| committed.name != *name);
                }
                SystemPromptSectionState::Active {
                    name,
                    order,
                    content_index,
                    ..
                } => {
                    let index = usize::try_from(*content_index).map_err(|_| {
                        LoopError::projection(format!(
                            "system/message section \"{name}\" has a negative contentIndex"
                        ))
                    })?;
                    let Some(ContentBlock::Text { text }) = message.content.get(index) else {
                        return Err(LoopError::projection(format!(
                            "system/message section \"{name}\" contentIndex {content_index} does \
                             not address a text block"
                        )));
                    };
                    let committed = CommittedSection {
                        name: name.clone(),
                        order: *order,
                        text: text.clone(),
                    };
                    match folded.iter().position(|entry| entry.name == *name) {
                        Some(position) => folded[position] = committed,
                        None => folded.push(committed),
                    }
                }
            }
        }
        *self = Self {
            sections: folded,
            complete: source.complete == Some(true),
            needs_rebuild: if reset { false } else { self.needs_rebuild },
        };
        Ok(())
    }
}

/// One runtime-context contribution after interpolation
/// (`renderContextSections` output over a pre-rendered assembly).
#[derive(Debug, Clone, PartialEq)]
pub struct AssembledContext {
    /// Contributing context provider.
    pub name: String,
    /// Rendered text (empty texts are dropped by the renderer).
    pub text: String,
}

/// The completed model inputs of one prompt assembly (`PromptAssembly`).
///
/// Sections and contexts arrive already rendered and interpolated; the Rust
/// port keeps provider registration and the presentation waterfall outside
/// the loop (the `SystemPromptService` seam).
pub trait PromptAssembly: Send + Sync {
    /// The effective instruction contributions, in canonical order.
    fn sections(&self) -> &[RenderedSection];
    /// The runtime-context contributions that rendered non-empty.
    fn contexts(&self) -> &[AssembledContext];
    /// Tool schemas offered to the model.
    fn tools(&self) -> &[ToolSchema];
}

/// Render the runtime-context snapshot contributions
/// (`renderContextSections`; contexts arrive pre-interpolated in this port).
pub fn render_context_sections(assembly: &dyn PromptAssembly) -> Vec<ContextSnapshotSection> {
    assembly
        .contexts()
        .iter()
        .filter(|context| !context.text.is_empty())
        .map(|context| ContextSnapshotSection {
            name: context.name.clone(),
            text: context.text.clone(),
        })
        .collect()
}

/// Inputs the prompt seam assembles from (`AssembleContext`).
pub struct AssembleInput {
    /// The driven session.
    pub session: LoopSession,
    /// The agent's registry scope.
    pub agent_scope: ScopeId,
    /// The model selection fixed for the step.
    pub model_selection: dsh_protocol::events::ModelSelectionData,
    /// The step's captured tool declarations.
    pub tool_step: std::sync::Arc<ToolStep>,
    /// Workspace and file policy captured with the step's tool bindings.
    pub workspace: Option<Workspace>,
    /// Cancellation of the owning activity.
    pub signal: CancellationToken,
}

/// Scoped registrations owned by one model step and its tool batch.
#[derive(Default)]
pub struct StepToolBindings {
    /// Workspace and file policy shared by the tools and the prompt.
    pub workspace: Option<Workspace>,
    /// Registrations retained until the step and its tool calls settle.
    pub registrations: Vec<Registration>,
    /// The reserved program root selected by the profile for this step.
    pub program: Option<std::sync::Arc<dyn dsh_tools::Tool>>,
}

/// The system-prompt service seam (`SystemPrompt`): builds the assembly one
/// step consumes. `refreshContext` of TS re-evaluates registered context
/// providers per attempt; this port reuses the accepted assembly (see README).
#[async_trait]
pub trait SystemPromptService: Send + Sync {
    /// Bind capabilities owned by the newly created agent.
    async fn attach_agent(&self, _agent: &Agent) {}

    /// Drain those capabilities before the session writer is closed.
    async fn close_agent(&self, _agent: &Agent) {}

    /// Build model-visible messages from the admitted input and captured bindings.
    async fn step_messages(
        &self,
        _input: &AssembleInput,
        _messages: &[UserMessage],
    ) -> Result<Vec<UserMessage>, LoopError> {
        Ok(Vec::new())
    }

    /// Bind tools that depend on the session's current environment before
    /// the driver captures the declarations for this step.
    async fn bind_step_tools(
        &self,
        _session: &LoopSession,
        _registry: &ToolRegistry,
        _agent_scope: ScopeId,
        _model: &str,
        _accepts_images: bool,
    ) -> Result<StepToolBindings, LoopError> {
        Ok(StepToolBindings::default())
    }

    /// Assemble the step's prompt inputs.
    async fn assemble(
        &self,
        input: &AssembleInput,
    ) -> Result<std::sync::Arc<dyn PromptAssembly>, LoopError>;
}

/// Surface intent of one `system/message` write (`SurfaceIntent`).
#[derive(Debug, Clone, PartialEq)]
pub enum SystemUpdateIntent {
    /// Append a new surface node.
    Append,
    /// Replace an existing span, citing the shadowed seqs.
    Replace {
        /// First shadowed seq.
        start: SessionSeq,
        /// Last shadowed seq.
        end: SessionSeq,
    },
}

/// One `system/message` write that admits captured sections into a session
/// (`SystemUpdate`).
#[derive(Debug, Clone)]
pub struct SystemUpdate {
    /// The message to commit.
    pub message: SystemMessage,
    /// Its surface intent.
    pub intent: SystemUpdateIntent,
}

#[derive(Default)]
struct MessageParts {
    content: Vec<ContentBlock>,
    sections: Vec<SystemPromptSectionState>,
}

impl MessageParts {
    fn new() -> Self {
        Self::default()
    }

    fn append_text(&mut self, text: &str) -> i64 {
        let index = self.content.len() as i64;
        self.content.push(ContentBlock::Text {
            text: text.trim().to_string(),
        });
        index
    }

    fn append_section(&mut self, name: &str, order: f64, text: &str, notice: Option<&str>) {
        let notice_index = match notice {
            Some(notice) if !notice.is_empty() => Some(vec![self.append_text(notice)]),
            _ => None,
        };
        let content_index = self.append_text(text);
        self.sections.push(SystemPromptSectionState::Active {
            name: name.to_string(),
            notice_index,
            order,
            content_index,
        });
    }

    fn append_retirement(&mut self, name: &str, notice: &str) {
        let notice_index = vec![self.append_text(notice)];
        self.sections.push(SystemPromptSectionState::Retired {
            name: name.to_string(),
            notice_index: Some(notice_index),
        });
    }
}

fn system_message(parts: MessageParts, reset: bool, complete: bool) -> SystemMessage {
    SystemMessage {
        role: SystemRole::Expected,
        id: MessageId::new(uuid::Uuid::new_v4().to_string()),
        content: parts.content,
        source: SystemPromptSource {
            kind: SystemPromptSourceKind::Expected,
            complete: complete.then_some(true),
            reset: reset.then_some(true),
            sections: Some(parts.sections),
        },
    }
}

fn supersession(complete: bool, has_instructions: bool) -> &'static str {
    if !has_instructions {
        return "From this point onward, none of the earlier system-prompt sections apply.";
    }
    if complete {
        return "From this point onward, the following complete system prompt replaces all earlier \
                system-prompt sections.";
    }
    "From this point onward, the following system-prompt sections replace all earlier \
     system-prompt sections."
}

fn is_active(section: &RenderedSection) -> bool {
    matches!(section, RenderedSection::Active { .. })
}

/// A whole-prompt replacement (`replaceSystemPrompt`).
fn replace_system_prompt(
    state: &SectionAdmissions,
    presentation: &[RenderedSection],
    contributions: &[&RenderedSection],
) -> SystemMessage {
    let mut parts = MessageParts::new();
    let complete = presentation.iter().any(|section| section.complete());
    if !state.sections.is_empty() {
        let has_instructions = presentation.iter().any(
            |section| matches!(section, RenderedSection::Active { text, .. } if !text.is_empty()),
        );
        parts.append_text(supersession(complete, has_instructions));
    }
    for section in contributions {
        match section {
            RenderedSection::Retired { name, notice, .. } => {
                parts.append_retirement(name, notice);
            }
            RenderedSection::Active {
                name, order, text, ..
            } => {
                if complete || !text.is_empty() {
                    parts.append_section(name, *order, text, None);
                }
            }
        }
    }
    system_message(parts, true, complete)
}

/// Rebuild only effective instructions (`rebuildSystemPrompt`); prior notices
/// disappear with the old system nodes.
fn rebuild_system_prompt(
    state: &SectionAdmissions,
    eligible: &[&RenderedSection],
    complete: bool,
) -> SystemMessage {
    let mut parts = MessageParts::new();
    let known: std::collections::HashSet<&str> = state
        .sections
        .iter()
        .map(|section| section.name.as_str())
        .collect();
    for section in eligible {
        if let RenderedSection::Active {
            name, order, text, ..
        } = section
            && (complete || !text.is_empty() || known.contains(name.as_str()))
        {
            parts.append_section(name, *order, text, None);
        }
    }
    system_message(parts, true, complete)
}

/// Compare captured contributions with the committed state
/// (`assembleSystemAdmission`): append deltas or one rebuilt head.
enum Admission {
    Append(Vec<SystemMessage>),
    Rebuild(SystemMessage),
}

fn assemble_system_admission(state: &SectionAdmissions, sections: &[RenderedSection]) -> Admission {
    let committed_of = |name: &str| state.sections.iter().find(|section| section.name == name);
    let eligible: Vec<&RenderedSection> = sections
        .iter()
        .filter(|section| is_active(section) || committed_of(section.name()).is_some())
        .collect();
    let complete = sections.iter().any(|section| section.complete());
    if state.needs_rebuild {
        return Admission::Rebuild(rebuild_system_prompt(state, &eligible, complete));
    }
    if complete != state.complete {
        return Admission::Append(vec![replace_system_prompt(state, sections, &eligible)]);
    }
    let mut updates: Vec<&RenderedSection> = Vec::new();
    for section in &eligible {
        match section {
            RenderedSection::Retired { .. } => updates.push(section),
            RenderedSection::Active { name, text, .. } => match committed_of(name) {
                None => {
                    if complete || !text.is_empty() {
                        updates.push(section);
                    }
                }
                Some(committed) => {
                    let order = match section {
                        RenderedSection::Active { order, .. } => *order,
                        RenderedSection::Retired { order, .. } => *order,
                    };
                    if committed.text != *text || committed.order != order {
                        updates.push(section);
                    }
                }
            },
        }
    }
    if updates.is_empty() {
        return Admission::Append(Vec::new());
    }
    if complete {
        return Admission::Append(vec![replace_system_prompt(state, sections, &updates)]);
    }
    let mut parts = MessageParts::new();
    for section in updates {
        match section {
            RenderedSection::Retired { name, notice, .. } => {
                parts.append_retirement(name, notice);
            }
            RenderedSection::Active {
                name,
                order,
                text,
                replacement,
                ..
            } => {
                let committed = committed_of(name);
                if committed.is_none() || committed.is_some_and(|entry| entry.text == *text) {
                    // New sections and order-only updates need no replacement notice.
                    parts.append_section(name, *order, text, None);
                    continue;
                }
                let notice = match replacement {
                    Some(replacement) => replacement.clone(),
                    None if text.is_empty() => {
                        format!("The earlier instructions from {name} no longer apply.")
                    }
                    None => {
                        format!("The following replaces the earlier instructions from {name}.")
                    }
                };
                parts.append_section(name, *order, text, Some(&notice));
            }
        }
    }
    Admission::Append(vec![system_message(parts, false, false)])
}

/// Writes that bring a session's committed sections to one assembly's
/// captured sections (`SystemPrompt.systemUpdates`).
///
/// `surface_nodes_empty` and `system_nodes` describe the committed surface:
/// `(seq, is_empty)` pairs of system nodes in surface order.
pub fn system_updates(
    state: &SectionAdmissions,
    sections: &[RenderedSection],
    retry: bool,
    surface_nodes_empty: bool,
    system_nodes: &[(SessionSeq, bool)],
) -> Vec<SystemUpdate> {
    // System changes that another writer logs between attempts wait for the next assembly.
    if retry && !state.needs_rebuild {
        return Vec::new();
    }
    match assemble_system_admission(state, sections) {
        Admission::Append(messages) => {
            // The first commitment reserves a system head even without instructions.
            let messages = if messages.is_empty() && surface_nodes_empty {
                vec![system_message(MessageParts::new(), false, false)]
            } else {
                messages
            };
            messages
                .into_iter()
                .map(|message| SystemUpdate {
                    message,
                    intent: SystemUpdateIntent::Append,
                })
                .collect()
        }
        Admission::Rebuild(message) => {
            let mut updates = Vec::new();
            let mut iter = system_nodes.iter();
            let head = iter.next();
            for (seq, is_empty) in iter {
                if *is_empty {
                    continue;
                }
                updates.push(SystemUpdate {
                    message: system_message(MessageParts::new(), false, false),
                    intent: SystemUpdateIntent::Replace {
                        start: *seq,
                        end: *seq,
                    },
                });
            }
            // A head reset completes recovery; write it last so interrupted
            // cleanup stays pending.
            updates.push(SystemUpdate {
                message,
                intent: match head {
                    None => SystemUpdateIntent::Append,
                    Some((seq, _)) => SystemUpdateIntent::Replace {
                        start: *seq,
                        end: *seq,
                    },
                },
            });
            updates
        }
    }
}
