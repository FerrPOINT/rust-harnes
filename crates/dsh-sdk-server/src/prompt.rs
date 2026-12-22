//! The SDK profile system prompt (`SdkSystemPrompt`): one `harness:identity`
//! instruction section plus the runtime-context contributions of the ported
//! composition.
//!
//! The model receives the tool schemas captured for the same step that will
//! execute its calls.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dsh_attachment::AttachmentStore;
use dsh_fs::{AttachmentReader, FsError};
use dsh_loop::LoopError;
use dsh_loop::LoopSession;
use dsh_loop::prompt::{
    AssembleInput, AssembledContext, PromptAssembly, RenderedSection, StepToolBindings,
    SystemPromptService,
};
use dsh_mcp::{McpManager, McpPromptSection};
use dsh_protocol::events::{ApprovalPolicy, SandboxMode};
use dsh_protocol::ids::FLEET_RUN_PREFIX;
use dsh_protocol::llm::ToolSchema;
use dsh_protocol::message::UserMessage;
use dsh_remote::lsp::{GUIDANCE as LSP_GUIDANCE, LspTools};
use dsh_shell::persistent::PersistentShell;
use dsh_shell::{ShellApprover, ShellTools};
use dsh_skill::FileSystemSkillConfig;
use dsh_tools::{ScopeId, Tool, ToolRegistry, ToolRestriction};

#[cfg(target_os = "linux")]
use crate::ptc::{ProgramTool, ProgramWorld};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::ptc::{PtcConfig, PtcWorkers};
use crate::questions::QuestionTool;
use crate::skills::SdkSkills;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::working_directory::SshWorkspace;
use crate::working_directory::{WorkspaceFiles, json_quote};

/// The `harness:identity` section text (`SystemPrompt` harness opener).
pub const HARNESS_IDENTITY: &str = "You are an AI agent powered by DeepSeek Harness.";

/// The `sandbox:policy` runtime-context text of the `danger-full-access`
/// composition.
const SANDBOX_POLICY: &str = "Current DSH file policy: danger-full-access. The DSH file \
                              sandbox does not restrict file modifications by available \
                              operations.";

/// The `approval:policy` runtime-context text of a session without approval
/// prompts.
pub const APPROVAL_POLICY: &str = "Approval prompts are disabled in this session: actions that \
                                   require approval are rejected automatically — do not request \
                                   sandbox escalation (do not set `sandbox_permissions`).";

/// The SDK profile prompt seam: renders the step assembly from the session's
/// committed working directory.
pub struct SdkSystemPrompt {
    workspace: Option<Arc<WorkspaceFiles>>,
    shell: ShellCapability,
    lsp: Option<Arc<LspTools>>,
    mcp: Option<Arc<McpManager>>,
    run_hooks: Mutex<HashMap<ScopeId, dsh_events::agent::Subscription>>,
    skills: Option<SdkSkills>,
    approver: Option<Arc<ShellApprover>>,
    attachments: AttachmentStore,
    questions: Option<Arc<QuestionTool>>,
    goals: bool,
    session_tools: SessionTools,
    persona: Option<String>,
    #[cfg(target_os = "linux")]
    local_ptc: Option<PtcConfig>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ptc_workers: PtcWorkers,
}

enum ShellCapability {
    Managed(ShellTools),
    Persistent(Arc<PersistentShell>),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Ssh(Arc<SshWorkspace>),
}

pub(crate) enum SessionTools {
    Ordinary,
    Workflow(Vec<Arc<dyn Tool>>),
    Research(Option<Arc<dyn Tool>>),
}

impl SdkSystemPrompt {
    /// Compose an agent over the file capability granted to this session.
    pub fn new(
        workspace: Arc<WorkspaceFiles>,
        approver: Option<Arc<ShellApprover>>,
        attachments: AttachmentStore,
    ) -> Result<Self, LoopError> {
        Self::new_with_profile(workspace, approver, attachments, None)
    }

    pub(crate) fn new_with_profile(
        workspace: Arc<WorkspaceFiles>,
        approver: Option<Arc<ShellApprover>>,
        attachments: AttachmentStore,
        profile: Option<&crate::server::fleet::FleetPromptConfig>,
    ) -> Result<Self, LoopError> {
        let shell = ShellTools::new(workspace.origin())
            .map_err(|error| LoopError::composition(error.to_string()))?;
        let skills = if let Some(profile) = profile {
            SdkSkills::from_config(FileSystemSkillConfig {
                include_default_roots: Some(false),
                custom_skill_dirs: vec![profile.skills_dir.clone()],
                ..FileSystemSkillConfig::default()
            })?
        } else {
            SdkSkills::new(&workspace)?
        };
        Ok(Self {
            workspace: Some(workspace),
            shell: ShellCapability::Managed(shell),
            lsp: None,
            mcp: None,
            run_hooks: Mutex::new(HashMap::new()),
            skills: Some(skills),
            approver,
            attachments,
            questions: None,
            goals: false,
            session_tools: SessionTools::Ordinary,
            persona: profile.and_then(|profile| profile.persona.clone()),
            #[cfg(target_os = "linux")]
            local_ptc: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ptc_workers: PtcWorkers::default(),
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn for_ssh(
        workspace: Arc<SshWorkspace>,
        attachments: AttachmentStore,
    ) -> Result<Self, LoopError> {
        let skills = SdkSkills::from_provider(workspace.skill_provider())?;
        Ok(Self {
            workspace: None,
            shell: ShellCapability::Ssh(workspace),
            lsp: None,
            mcp: None,
            run_hooks: Mutex::new(HashMap::new()),
            skills: Some(skills),
            approver: None,
            attachments,
            questions: None,
            goals: false,
            session_tools: SessionTools::Ordinary,
            persona: None,
            #[cfg(target_os = "linux")]
            local_ptc: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ptc_workers: PtcWorkers::default(),
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn ptc_config(&self) -> Option<&PtcConfig> {
        match &self.shell {
            ShellCapability::Ssh(ssh) => ssh.ptc_config(),
            #[cfg(target_os = "linux")]
            _ => self.local_ptc.as_ref(),
            #[cfg(target_os = "macos")]
            _ => None,
        }
    }

    pub(crate) async fn retire_tools_for_policy_change(
        &self,
        scope: ScopeId,
    ) -> Result<(), LoopError> {
        match &self.shell {
            ShellCapability::Managed(shell) => {
                if !shell.retire_shell_for_policy_change(scope).await {
                    return Err(LoopError::composition(
                        "permission changes require background shell jobs to finish",
                    ));
                }
            }
            ShellCapability::Persistent(bash) => {
                bash.close(scope)
                    .await
                    .map_err(|error| LoopError::composition(error.to_string()))?;
                bash.attach(scope);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ShellCapability::Ssh(_) => {
                return Err(LoopError::composition(
                    "an SSH workspace has a fixed process policy",
                ));
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.ptc_workers
            .close(scope)
            .await
            .map_err(|error| LoopError::composition(error.to_string()))?;
        if let Some(lsp) = &self.lsp {
            lsp.close(scope).await;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn with_local_ptc(mut self, ptc: Option<PtcConfig>) -> Self {
        self.local_ptc = ptc;
        self
    }

    pub(crate) fn with_questions(mut self, questions: QuestionTool) -> Self {
        self.questions = Some(Arc::new(questions));
        self
    }

    pub(crate) fn with_session_tools(mut self, tools: SessionTools) -> Self {
        self.session_tools = tools;
        self
    }

    pub(crate) fn with_goals(mut self, enabled: bool) -> Self {
        self.goals = enabled;
        self
    }

    pub fn with_lsp(mut self, lsp: Option<Arc<LspTools>>) -> Self {
        self.lsp = lsp;
        self
    }

    /// Mount guidance from the same MCP registrations the agent can execute.
    pub fn with_mcp(mut self, mcp: Option<Arc<McpManager>>) -> Self {
        self.mcp = mcp;
        self
    }

    pub fn with_persistent_shell(mut self, bash: Option<Arc<PersistentShell>>) -> Self {
        if let Some(bash) = bash {
            self.shell = ShellCapability::Persistent(bash);
        }
        self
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

/// Open only a referenced file from this session's committed journal.
struct SessionAttachmentReader {
    session: LoopSession,
    store: AttachmentStore,
}

#[async_trait]
impl AttachmentReader for SessionAttachmentReader {
    async fn open(&self, path: &str) -> Result<Option<std::fs::File>, FsError> {
        let candidate = Path::new(path);
        let reference = self
            .session
            .file_attachments()
            .await
            .into_iter()
            .find(|reference| {
                self.store
                    .file_path(reference)
                    .is_ok_and(|allowed| allowed == candidate)
            });
        let Some(reference) = reference else {
            return Ok(None);
        };
        let store = self.store.clone();
        let failure = |detail| FsError::Io {
            verb: "read",
            path: path.to_owned(),
            detail,
        };
        tokio::task::spawn_blocking(move || store.open_file(&reference))
            .await
            .map_err(|error| failure(error.to_string()))?
            .map(Some)
            .map_err(|error| match error {
                dsh_attachment::AttachmentError::Io(error) => {
                    FsError::from_io(&error, "read", path)
                }
                error => failure(error.to_string()),
            })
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
    async fn attach_agent(&self, agent: &dsh_loop::Agent) {
        if !matches!(&self.session_tools, SessionTools::Research(_)) {
            let scope = agent.scope();
            let terminal = match &self.shell {
                ShellCapability::Managed(shell) => {
                    shell.attach_agent(agent).await;
                    None
                }
                ShellCapability::Persistent(bash) => {
                    bash.attach(scope);
                    Some(bash.clone())
                }
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                ShellCapability::Ssh(ssh) => {
                    ssh.attach(scope);
                    None
                }
            };
            if (self.lsp.is_some() || terminal.is_some())
                && agent
                    .session()
                    .id()
                    .await
                    .as_str()
                    .starts_with(FLEET_RUN_PREFIX)
            {
                let lsp = self.lsp.clone();
                let subscription = agent.channels().turn_ending.on_fn(move |_| {
                    let lsp = lsp.clone();
                    let terminal = terminal.clone();
                    Box::pin(async move {
                        if let Some(lsp) = lsp {
                            lsp.close(scope).await;
                        }
                        if let Some(terminal) = terminal {
                            terminal
                                .close(scope)
                                .await
                                .map_err(|error| LoopError::composition(error.to_string()))?;
                        }
                        Ok(None)
                    })
                });
                self.run_hooks
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(scope, subscription);
            }
        }
    }

    async fn close_agent(&self, agent: &dsh_loop::Agent) {
        if let Some(mcp) = &self.mcp {
            mcp.release_agent(agent.scope()).await;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Err(error) = self.ptc_workers.close(agent.scope()).await {
            tracing::warn!(%error, scope = %agent.scope(), "PTC worker cleanup failed");
        }
        match &self.shell {
            ShellCapability::Managed(shell) => shell.close_agent(agent.scope()).await,
            ShellCapability::Persistent(bash) => {
                if let Err(error) = bash.close(agent.scope()).await {
                    tracing::warn!(%error, scope = %agent.scope(), "persistent Bash cleanup failed");
                }
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ShellCapability::Ssh(workspace) => {
                if let Err(error) = workspace.close().await {
                    tracing::warn!(%error, "SSH workspace cleanup failed");
                }
            }
        }
        if let Some(lsp) = &self.lsp {
            lsp.close(agent.scope()).await;
        }
        self.run_hooks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&agent.scope());
    }

    async fn step_messages(
        &self,
        input: &AssembleInput,
        messages: &[UserMessage],
    ) -> Result<Vec<UserMessage>, LoopError> {
        match &self.skills {
            Some(skills) if !matches!(self.session_tools, SessionTools::Research(_)) => {
                skills.step_messages(input, messages).await
            }
            _ => Ok(messages.to_vec()),
        }
    }

    async fn bind_step_tools(
        &self,
        session: &LoopSession,
        registry: &ToolRegistry,
        agent_scope: ScopeId,
        model: &str,
        accepts_images: bool,
    ) -> Result<StepToolBindings, LoopError> {
        let workspace = session.workspace().await?;
        if let SessionTools::Research(tool) = &self.session_tools {
            let mut registrations = vec![
                registry
                    .restrict(
                        agent_scope,
                        ToolRestriction {
                            allow: Some(Vec::new()),
                            deny: None,
                        },
                    )
                    .map_err(|error| LoopError::composition(error.to_string()))?,
            ];
            if let Some(tool) = tool {
                registrations.push(
                    registry
                        .register(Some(agent_scope), tool.clone())
                        .map_err(|error| LoopError::composition(error.to_string()))?,
                );
            }
            return Ok(StepToolBindings {
                workspace: Some(workspace),
                registrations,
                program: None,
            });
        }
        if let Some(mcp) = &self.mcp {
            mcp.refresh_tools()
                .await
                .map_err(|error| LoopError::composition(error.to_string()))?;
        }
        let mut registrations = if let Some(files) = &self.workspace {
            if workspace.environment.is_some() {
                return Err(LoopError::composition(
                    "session requires a remote working environment",
                ));
            }
            let tools = files
                .at(&workspace.current)
                .map_err(|error| LoopError::composition(error.to_string()))?
                .with_attachment_reader(Arc::new(SessionAttachmentReader {
                    session: session.clone(),
                    store: self.attachments.clone(),
                }));
            let mut registrations = tools
                .register_with_access(
                    registry,
                    Some(agent_scope),
                    workspace.sandbox_mode != SandboxMode::ReadOnly,
                )
                .map_err(|error| LoopError::composition(error.to_string()))?;
            registrations.push(
                tools
                    .register_image_reader(
                        registry,
                        agent_scope,
                        self.attachments.clone(),
                        model,
                        accepts_images,
                    )
                    .map_err(|error| LoopError::composition(error.to_string()))?,
            );
            match &self.shell {
                ShellCapability::Managed(shell) => registrations.extend(
                    shell
                        .register(
                            registry,
                            Some(agent_scope),
                            Path::new(&workspace.current),
                            workspace.sandbox_mode,
                            if workspace.approval_policy == ApprovalPolicy::Ask {
                                self.approver.clone()
                            } else {
                                None
                            },
                        )
                        .map_err(|error| LoopError::composition(error.to_string()))?,
                ),
                ShellCapability::Persistent(bash) => registrations.push(
                    bash.register(
                        registry,
                        agent_scope,
                        Path::new(&workspace.current),
                        workspace.sandbox_mode,
                    )
                    .map_err(|error| LoopError::composition(error.to_string()))?,
                ),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                ShellCapability::Ssh(_) => {
                    return Err(LoopError::composition(
                        "SSH tools cannot use a local workspace",
                    ));
                }
            }
            if let Some(lsp) = &self.lsp {
                registrations.push(
                    lsp.register(
                        registry,
                        agent_scope,
                        Arc::new(tools),
                        Path::new(&workspace.current),
                        workspace.sandbox_mode,
                    )
                    .await
                    .map_err(|error| LoopError::composition(error.to_string()))?,
                );
            }
            registrations
        } else {
            match &self.shell {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                ShellCapability::Ssh(ssh) => {
                    let mut registrations = ssh.register(registry, agent_scope, &workspace)?;
                    registrations.push(
                        registry
                            .register(
                                Some(agent_scope),
                                ssh.image_tool(
                                    &workspace,
                                    self.attachments.clone(),
                                    model,
                                    accepts_images,
                                ),
                            )
                            .map_err(|error| LoopError::composition(error.to_string()))?,
                    );
                    registrations
                }
                _ => return Err(LoopError::composition("missing workspace capability")),
            }
        };
        if let Some(skills) = &self.skills {
            registrations.extend(skills.register(
                registry,
                agent_scope,
                Path::new(&workspace.current),
            )?);
        }
        if let Some(questions) = &self.questions {
            registrations.push(
                registry
                    .register(Some(agent_scope), questions.clone())
                    .map_err(|error| LoopError::composition(error.to_string()))?,
            );
            if session.state().await.plan.entered {
                registrations.push(
                    registry
                        .register(
                            Some(agent_scope),
                            Arc::new(crate::plan::PlanReview::new(
                                session.clone(),
                                questions.clone(),
                            )),
                        )
                        .map_err(|error| LoopError::composition(error.to_string()))?,
                );
            }
        }
        if self.goals {
            registrations.extend(crate::goal::register(session, registry, agent_scope)?);
        }
        if matches!(self.session_tools, SessionTools::Ordinary) {
            registrations.push(
                dsh_todo_plan_goal::TodoWriteTool::new(
                    Arc::new(session.clone()),
                    dsh_todo_plan_goal::TodoConfig {
                        allow_parallel_in_progress: true,
                    },
                )
                .register(registry, Some(agent_scope))
                .map_err(|error| LoopError::composition(error.to_string()))?,
            );
        }
        if let SessionTools::Workflow(workflow) = &self.session_tools {
            for tool in workflow {
                registrations.push(
                    registry
                        .register(Some(agent_scope), tool.clone())
                        .map_err(|error| LoopError::composition(error.to_string()))?,
                );
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let program = match &self.shell {
            ShellCapability::Ssh(ssh) => ssh.program(&workspace, session, registry),
            #[cfg(target_os = "linux")]
            _ => match (&self.local_ptc, &self.workspace) {
                (Some(launch), Some(files)) => {
                    let relative = Path::new(&workspace.current)
                        .strip_prefix(files.origin())
                        .map_err(|_| {
                            LoopError::composition("PTC directory is outside the workspace")
                        })?;
                    let cwd = files.canonical_root().join(relative);
                    let cwd = cwd.to_str().ok_or_else(|| {
                        LoopError::composition("the PTC directory path must be UTF-8")
                    })?;
                    Some(ProgramTool::new(
                        ProgramWorld::Local {
                            workspace: files.clone(),
                            mode: workspace.sandbox_mode,
                        },
                        launch.clone(),
                        cwd.into(),
                        session.clone(),
                        registry.clone(),
                    ))
                }
                _ => None,
            },
            #[cfg(target_os = "macos")]
            _ => None,
        }
        .map(|program| self.ptc_workers.bind(agent_scope, program));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let program = None;
        Ok(StepToolBindings {
            workspace: Some(workspace),
            registrations,
            program,
        })
    }

    async fn assemble(&self, input: &AssembleInput) -> Result<Arc<dyn PromptAssembly>, LoopError> {
        let workspace = input
            .workspace
            .as_ref()
            .ok_or_else(|| LoopError::composition("missing step working directory"))?;
        let sandbox_policy = match workspace.sandbox_mode {
            SandboxMode::WorkspaceWrite => {
                "Current DSH file policy: workspace-write. File tools can access the working directory and its descendants."
            }
            SandboxMode::DangerFullAccess => SANDBOX_POLICY,
            SandboxMode::ReadOnly => "Current DSH file policy: read-only.",
        };
        let contexts = vec![
            AssembledContext {
                name: "working-directory:current".to_string(),
                text: format!(
                    "Current working directory: {}.",
                    json_quote(&workspace.current)
                ),
            },
            AssembledContext {
                name: "sandbox:policy".to_string(),
                text: sandbox_policy.to_string(),
            },
            AssembledContext {
                name: "approval:policy".to_string(),
                text:
                    if workspace.approval_policy == ApprovalPolicy::Ask && self.approver.is_some() {
                        "Approval prompts are available for guarded actions in this session."
                    } else {
                        APPROVAL_POLICY
                    }
                    .to_string(),
            },
        ];
        let state = input.session.state().await;
        let mut sections = vec![Self::identity_section()];
        sections.extend(crate::plan::section(&state));
        if self.goals {
            sections.push(crate::goal::section());
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(bindings) = input.tool_step.program_bindings() {
            let config = self.ptc_config().ok_or_else(|| {
                LoopError::composition("missing settings for the admitted PTC tool")
            })?;
            sections.push(RenderedSection::Active {
                name: "tool:ptc".to_owned(),
                order: 2150.0,
                text: crate::ptc::guidance(config, bindings)
                    .map_err(|error| LoopError::composition(error.to_string()))?,
                replacement: None,
                complete: false,
            });
        }
        let tools = input
            .tool_step
            .program_bindings()
            .unwrap_or_else(|| input.tool_step.declarations());
        if tools.iter().any(|tool| tool.name() == "lsp") {
            sections.push(RenderedSection::Active {
                name: "tool:lsp".to_owned(),
                order: 2200.0,
                text: LSP_GUIDANCE.to_owned(),
                replacement: None,
                complete: false,
            });
        }
        let mcp_sections = match &self.mcp {
            Some(mcp) => mcp.prompt_sections(tools).await,
            None => Vec::new(),
        };
        for committed in &state.sections.sections {
            if let Some(notice) = McpPromptSection::retirement(&committed.name)
                && !mcp_sections
                    .iter()
                    .any(|section| section.name == committed.name)
            {
                sections.push(RenderedSection::Retired {
                    name: committed.name.clone(),
                    order: committed.order,
                    notice,
                    complete: false,
                });
            }
        }
        sections.extend(
            mcp_sections
                .into_iter()
                .map(|section| RenderedSection::Active {
                    name: section.name,
                    order: 3100.0,
                    text: section.text,
                    replacement: section.replacement,
                    complete: false,
                }),
        );
        if let Some(persona) = &self.persona {
            sections.push(RenderedSection::Active {
                name: "fleet:persona".to_owned(),
                order: -900.0,
                text: persona.clone(),
                replacement: None,
                complete: false,
            });
        }
        Ok(Arc::new(SdkAssembly {
            sections,
            contexts,
            tools: input.tool_step.schemas(),
        }))
    }
}
