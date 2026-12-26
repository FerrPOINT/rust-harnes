use std::path::{Component, Path};
use std::sync::Arc;

use async_trait::async_trait;
use dsh_attachment::AttachmentStore;
use dsh_fs::{ReadImageSource, ReadImageTool, image_attachment_failure};
use dsh_loop::{LoopError, LoopSession, session::Workspace};
use dsh_protocol::{
    events::{SandboxMode, SessionEventKind, WorkspaceEnvironment, WorkspaceRootChangeData},
    llm::ToolSchema,
    lsp::LspConfig,
    message::{ContentBlock, ImageAttachmentRef, ImageMediaType},
    session::{SessionHeader, SessionRecord},
    ssh::{FileToolCall, LspCall, ToolResult},
};
use dsh_remote::ssh::{HelperConnection, SshConfig, SshError, SshSkillProvider};
use dsh_session::SessionHandle;
use dsh_shell::persistent::{PersistentShell, PersistentShellConfig};
use dsh_tools::{
    CancelToken, Registration, ScopeId, Tool, ToolFailure, ToolRegistry, ToolRunContext,
};
use serde_json::{Map, Value};

use crate::error::SdkError;
use crate::ptc::{ProgramTool, ProgramWorld, PtcConfig};

/// SSH inputs resolved by the trusted launch profile.
#[derive(Clone, Debug)]
pub struct SshProfile {
    pub connection: SshConfig,
    pub bash: Option<PersistentShellConfig>,
    pub lsp: Option<LspConfig>,
    pub ptc: Option<PtcConfig>,
}

/// A session-owned SSH connection selected by a trusted profile.
pub struct SshWorkspace {
    profile: SshProfile,
    connection: Arc<HelperConnection>,
    bash: Option<Arc<PersistentShell>>,
    id: String,
    mode: SandboxMode,
    tools: Vec<ToolSchema>,
}

impl SshWorkspace {
    pub async fn connect(profile: &SshProfile) -> Result<Self, SdkError> {
        let config = &profile.connection;
        let connection = Arc::new(HelperConnection::connect(config).await.map_err(ssh_error)?);
        if let Some(ptc) = &profile.ptc {
            ptc.validate().map_err(SdkError::validation)?;
            if connection.terminal_mode().is_none() {
                return Err(SdkError::validation(
                    "SSH PTC requires a Linux process policy",
                ));
            }
        }
        let bash = profile
            .bash
            .as_ref()
            .map(|config| PersistentShell::over_ssh(config.clone(), connection.clone()))
            .transpose()
            .map_err(|error| SdkError::validation(error.to_string()))?
            .map(Arc::new);
        let mut tools = connection.file_tools().await.map_err(ssh_error)?;
        if let Some(lsp) = &profile.lsp {
            tools.push(
                connection
                    .configure_lsp(lsp.clone())
                    .await
                    .map_err(ssh_error)?,
            );
        }
        Ok(Self {
            profile: profile.clone(),
            connection,
            bash,
            id: format!("ssh:{}", config.host),
            mode: config.process_mode.unwrap_or(SandboxMode::ReadOnly),
            tools,
        })
    }

    pub(crate) fn skill_provider(&self) -> Arc<SshSkillProvider> {
        Arc::new(SshSkillProvider::new(self.connection.clone()))
    }

    pub fn origin(&self) -> &str {
        self.connection.workspace()
    }

    pub fn binding(&self, cwd: &str) -> WorkspaceRootChangeData {
        WorkspaceRootChangeData {
            cwd: cwd.into(),
            environment: Some(WorkspaceEnvironment {
                id: self.id.clone(),
                cwd: cwd.into(),
            }),
        }
    }

    fn check(
        &self,
        origin: Option<&str>,
        current: &str,
        environment: Option<&WorkspaceEnvironment>,
        mode: SandboxMode,
    ) -> Result<(), SdkError> {
        if origin != Some(self.origin())
            || environment.is_none_or(|env| env.id != self.id || env.cwd != current)
            || !Path::new(current).starts_with(self.origin())
            || Path::new(current)
                .components()
                .any(|part| part == Component::ParentDir)
            || current.contains('\0')
        {
            return Err(SdkError::validation(
                "session belongs to a different working environment",
            ));
        }
        if mode != self.mode {
            return Err(SdkError::validation(
                "recorded sandbox mode differs from the SSH profile policy",
            ));
        }
        Ok(())
    }

    pub async fn validate_resume(&self, handle: &dyn SessionHandle) -> Result<(), SdkError> {
        let records = handle.read(0, None).await?;
        let cwd = self.validate_records(handle.header(), &records)?;
        self.directory(cwd, None)
            .await?
            .map(|_| ())
            .ok_or_else(|| SdkError::validation("recorded SSH working directory is unavailable"))
    }

    pub(crate) fn validate_records<'a>(
        &self,
        header: &SessionHeader,
        records: &'a [SessionRecord],
    ) -> Result<&'a str, SdkError> {
        let mut mode = SandboxMode::ReadOnly;
        let mut binding = None;
        for record in records {
            if let SessionRecord::Event(event) = record {
                match &event.kind {
                    SessionEventKind::SandboxMode(policy) => mode = policy.mode,
                    SessionEventKind::WorkspaceRootChange(workspace) => binding = Some(workspace),
                    _ => {}
                }
            }
        }
        let binding = binding
            .ok_or_else(|| SdkError::validation("session has no recorded SSH workspace binding"))?;
        self.check(
            header.cwd.as_deref(),
            &binding.cwd,
            binding.environment.as_ref(),
            mode,
        )?;
        Ok(&binding.cwd)
    }

    async fn require_directory(&self, cwd: &str) -> Result<(), SdkError> {
        match self.directory(cwd, None).await? {
            Some(physical) if physical == cwd => Ok(()),
            _ => Err(SdkError::validation(
                "recorded SSH working directory is unavailable",
            )),
        }
    }

    /// Give a delegated agent its own helper while retaining the approved workspace.
    pub(crate) async fn connect_child(&self, cwd: &str) -> Result<Self, SdkError> {
        let child = Self::connect(&self.profile).await?;
        if child.origin() != self.origin() {
            return Err(SdkError::validation(
                "SSH workspace changed while connecting a subagent",
            ));
        }
        child.require_directory(cwd).await?;
        Ok(child)
    }

    pub(crate) fn check_step(&self, workspace: &Workspace) -> Result<(), SdkError> {
        self.check(
            Some(&workspace.origin),
            &workspace.current,
            workspace.environment.as_ref(),
            workspace.sandbox_mode,
        )
    }

    pub(crate) async fn directory(
        &self,
        path: &str,
        cwd: Option<&str>,
    ) -> Result<Option<String>, SdkError> {
        match self.connection.resolve_directory(path, cwd).await {
            Ok(target) => Ok(Some(target.target_key)),
            Err(SshError::Remote(error)) if error.code.as_deref() == Some("FS_NOT_FOUND") => {
                Ok(None)
            }
            Err(error) => Err(ssh_error(error)),
        }
    }

    pub(crate) fn attach(&self, scope: ScopeId) {
        if let Some(bash) = &self.bash {
            bash.attach(scope);
        }
    }

    pub(crate) fn register(
        self: &Arc<Self>,
        registry: &ToolRegistry,
        scope: ScopeId,
        workspace: &Workspace,
    ) -> Result<Vec<Registration>, LoopError> {
        self.check_step(workspace)
            .map_err(|error| LoopError::composition(error.to_string()))?;
        let mut registrations = self
            .tools
            .iter()
            .map(|schema| {
                registry
                    .register(
                        Some(scope),
                        Arc::new(SshTool {
                            owner: self.clone(),
                            schema: schema.clone(),
                            cwd: workspace.current.clone(),
                        }),
                    )
                    .map_err(|error| LoopError::composition(error.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(bash) = &self.bash {
            registrations.push(
                bash.register(
                    registry,
                    scope,
                    std::path::Path::new(&workspace.current),
                    self.mode,
                )
                .map_err(|error| LoopError::composition(error.to_string()))?,
            );
        }
        Ok(registrations)
    }

    pub(crate) fn ptc_config(&self) -> Option<&PtcConfig> {
        self.profile.ptc.as_ref()
    }

    pub(crate) fn image_tool(
        &self,
        workspace: &Workspace,
        store: AttachmentStore,
        model: &str,
        accepts_images: bool,
    ) -> Arc<dyn Tool> {
        Arc::new(ReadImageTool::new(
            Arc::new(SshImageSource {
                connection: self.connection.clone(),
                cwd: workspace.current.clone(),
                store,
            }),
            model.to_owned(),
            accepts_images,
        ))
    }

    pub(crate) fn program(
        &self,
        workspace: &Workspace,
        session: &LoopSession,
        registry: &ToolRegistry,
    ) -> Option<ProgramTool> {
        self.ptc_config().map(|settings| {
            ProgramTool::new(
                ProgramWorld::Ssh(self.connection.clone()),
                settings.clone(),
                workspace.current.clone(),
                session.clone(),
                registry.clone(),
            )
        })
    }

    pub(crate) async fn close(&self) -> Result<(), SdkError> {
        self.connection.close().await.map_err(ssh_error)
    }
}

fn ssh_error(error: SshError) -> SdkError {
    SdkError::validation(error.to_string())
}

fn ssh_tool_error(error: SshError) -> ToolFailure {
    match error {
        SshError::Remote(error) => ToolFailure::with_info(
            error.message,
            dsh_protocol::events::ToolError {
                name: error.name,
                code: error.code.unwrap_or_else(|| "SSH_TOOL_FAILED".into()),
                reason: None,
            },
        ),
        error => ToolFailure::new(error.to_string()),
    }
}

struct SshImageSource {
    connection: Arc<HelperConnection>,
    store: AttachmentStore,
    cwd: String,
}

#[async_trait]
impl ReadImageSource for SshImageSource {
    async fn save(
        &self,
        path: &str,
        declared: Option<ImageMediaType>,
        cancel: &CancelToken,
    ) -> Result<(String, ImageAttachmentRef), ToolFailure> {
        let (path, reference, bytes) = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolFailure::aborted()),
            reply = self.connection.read_image(path, &self.cwd, declared) => {
                reply.map_err(ssh_tool_error)?
            }
        };
        let reference = self
            .store
            .save_prepared_image(reference, bytes)
            .await
            .map_err(|error| image_attachment_failure(&path, error))?;
        Ok((path, reference))
    }
}

struct SshTool {
    owner: Arc<SshWorkspace>,
    schema: ToolSchema,
    cwd: String,
}

#[async_trait]
impl Tool for SshTool {
    fn name(&self) -> &str {
        &self.schema.name
    }

    fn description(&self) -> &str {
        &self.schema.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.schema.parameters
    }

    fn defer_loading(&self) -> bool {
        self.schema.defer_loading == Some(true)
    }

    async fn execute(
        &self,
        arguments: &Value,
        ctx: &ToolRunContext<'_>,
    ) -> Result<Value, ToolFailure> {
        let connection = &self.owner.connection;
        let result = if self.name() == "lsp" {
            let call = LspCall {
                cwd: self.cwd.clone(),
                arguments: arguments.clone(),
            };
            tokio::select! {
                biased;
                () = ctx.cancel_token().cancelled() => return Err(ToolFailure::aborted()),
                result = connection.invoke_lsp(call) => result,
            }
        } else {
            connection
                .invoke_file_tool(FileToolCall {
                    cwd: self.cwd.clone(),
                    name: self.schema.name.clone(),
                    arguments: arguments.clone(),
                })
                .await
        }
        .map_err(ssh_tool_error)?;
        match result {
            ToolResult::Success {
                value,
                content,
                meta,
            } => {
                ctx.set_output_projection(&value, content, meta);
                Ok(value)
            }
            ToolResult::Failure { message, error } => Err(ToolFailure {
                message,
                info: error,
            }),
        }
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: value.to_string(),
        }]
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        matches!(self.name(), "read" | "glob" | "grep" | "lsp")
    }
}
