//! Child execution and discovery over a profile's durable subagent tree.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use dsh_attachment::AttachmentStore;
use dsh_loop::driver::{Agent, AgentLoop, AgentOptions};
use dsh_loop::events::{AgentStatusEvent, TurnStoppingEvent};
use dsh_loop::session::{Workspace, system_clock};
use dsh_loop::{AgentStatus, LoopError, LoopSession};
use dsh_protocol::events::{
    ApprovalPolicy, ApprovalPolicyData, DelegationSource, InboxTarget, SandboxModeData,
    SessionEventKind, SubagentCatalogData, SubagentCatalogMode, SubagentDescriptorData,
    TurnEndCancelCause, WorkspaceRootChangeData,
};
use dsh_protocol::ids::{MessageId, SessionId, TimestampMs};
use dsh_protocol::jsonrpc::{SessionStatus, SessionStatusParams, SubagentStartedParams, method};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_protocol::session::{SessionHeader, SessionHeaderType, SessionOrigin, SessionRecord};
use dsh_session::{
    CreateOptions, JsonlStore, SessionAccess, SessionHandle, SessionStore, valid_subagent_name,
};
use dsh_tools::{CancelToken, Registration, Tool, ToolFailure, ToolRunContext};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify as InboxNotify, watch};
use tokio_util::sync::CancellationToken;

use crate::prompt::SdkSystemPrompt;
use crate::server::fleet::{FleetPromptConfig, hub::HubRoute};
use crate::server::lock;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::working_directory::SshWorkspace;
use crate::working_directory::{WorkspaceFiles, resolve_path, validate_local_records};

mod controls;
mod recovery;

const SPAWN_PROVIDER: &str = "spawn";
const ROOT_NAME: &str = "lead";

type Notify = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// Optional integration with the owning transport and Fleet deployment.
#[derive(Default)]
pub struct SubagentHooks {
    pub(crate) lsp: Option<Arc<dsh_remote::lsp::LspTools>>,
    pub(crate) mcp: Option<Arc<dsh_mcp::McpManager>>,
    pub(crate) persistent_shell: Option<Arc<dsh_shell::persistent::PersistentShell>>,
    #[cfg(target_os = "linux")]
    pub(crate) local_ptc: Option<crate::ptc::PtcConfig>,
    pub(crate) notify: Option<Notify>,
    pub(crate) fleet: Option<FleetChildRun>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) ssh: Option<Arc<SshWorkspace>>,
}

impl SubagentHooks {
    pub fn with_mcp(mut self, mcp: Option<Arc<dsh_mcp::McpManager>>) -> Self {
        self.mcp = mcp;
        self
    }

    pub fn with_lsp(mut self, lsp: Option<Arc<dsh_remote::lsp::LspTools>>) -> Self {
        self.lsp = lsp;
        self
    }

    pub fn with_persistent_shell(
        mut self,
        bash: Option<Arc<dsh_shell::persistent::PersistentShell>>,
    ) -> Self {
        self.persistent_shell = bash;
        self
    }

    #[cfg(target_os = "linux")]
    pub fn with_local_ptc(mut self, ptc: Option<crate::ptc::PtcConfig>) -> Self {
        self.local_ptc = ptc;
        self
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn with_ssh(mut self, ssh: Arc<SshWorkspace>) -> Self {
        self.ssh = Some(ssh);
        self
    }
}

pub(crate) struct FleetChildRun {
    pub prompt: Option<FleetPromptConfig>,
    pub hub: Option<Arc<HubRoute>>,
}

/// Owns the root's delegated work and the tool registrations that admit it.
pub struct Subagents {
    group: Arc<Group>,
    _tools: Mutex<Vec<Registration>>,
    _turn_hooks: Vec<Box<dyn std::any::Any + Send + Sync>>,
}

struct Group {
    parent: Agent,
    parent_id: SessionId,
    factory: AgentLoop,
    store: JsonlStore,
    attachments: AttachmentStore,
    max_tokens: Option<i64>,
    notify: Option<Notify>,
    fleet: Option<FleetChildRun>,
    lsp: Option<Arc<dsh_remote::lsp::LspTools>>,
    mcp: Option<Arc<dsh_mcp::McpManager>>,
    persistent_shell: Option<Arc<dsh_shell::persistent::PersistentShell>>,
    #[cfg(target_os = "linux")]
    local_ptc: Option<crate::ptc::PtcConfig>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ssh: Option<Arc<SshWorkspace>>,
    /// Serializes catalog admission against other launches and teardown.
    closed: tokio::sync::Mutex<bool>,
    running: watch::Sender<HashMap<SessionId, Agent>>,
}

impl Subagents {
    /// Mount delegation on a root session with its verified workspace.
    pub async fn attach(
        parent: &Agent,
        factory: AgentLoop,
        store: JsonlStore,
        attachments: AttachmentStore,
        max_tokens: Option<i64>,
        hooks: SubagentHooks,
    ) -> Result<Self, LoopError> {
        let registry = factory.registry().clone();
        let group = Arc::new(Group {
            parent: parent.clone(),
            parent_id: parent.session().id().await,
            factory,
            store,
            attachments,
            max_tokens,
            notify: hooks.notify,
            fleet: hooks.fleet,
            lsp: hooks.lsp,
            mcp: hooks.mcp,
            persistent_shell: hooks.persistent_shell,
            #[cfg(target_os = "linux")]
            local_ptc: hooks.local_ptc,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ssh: hooks.ssh,
            closed: tokio::sync::Mutex::new(false),
            running: watch::channel(HashMap::new()).0,
        });
        let spawn = SpawnTool {
            group: Arc::downgrade(&group),
            parameters: object_schema(
                json!({
                    "name":{"type":"string"},
                    "description":{"type":"string"},
                    "prompt":{"type":"string"},
                    "cwd":{"type":"string"},
                    "agent_preset":{"type":"string"},
                }),
                &["description", "prompt"],
            ),
        };
        let scope = parent.scope();
        let launch = registry
            .register(Some(scope), Arc::new(spawn))
            .map_err(|error| LoopError::composition(error.to_string()))?;
        let mut registrations = vec![launch];
        registrations.extend(group.register_controls(
            parent,
            group.parent_id.clone(),
            ROOT_NAME,
        )?);
        registrations.push(
            registry
                .register(Some(scope), controls::interrupt(&group))
                .map_err(|error| LoopError::composition(error.to_string()))?,
        );
        let turn_hooks = if group.fleet.is_some() {
            group.fleet_turn_hooks()
        } else {
            Vec::new()
        };
        Ok(Self {
            group,
            _tools: Mutex::new(registrations),
            _turn_hooks: turn_hooks,
        })
    }

    /// Wait for both the root and its descendants, including result delivery.
    pub async fn wait(&self) {
        let parent = &self.group.parent;
        let mut running = self.group.running.subscribe();
        loop {
            parent.when_idle().await;
            while !running.borrow_and_update().is_empty() {
                if running.changed().await.is_err() {
                    return;
                }
            }
            if parent.status() == AgentStatus::Idle {
                return;
            }
        }
    }

    /// Reconcile the children of a restored root before accepting new input.
    pub async fn recover(&self) -> Result<(), LoopError> {
        let _admission = self.group.closed.lock().await;
        self.group.recover().await
    }

    /// Close admission and drain child turns before the caller closes the parent.
    pub async fn shutdown(&self) {
        self.group.shutdown().await;
    }
}

impl Group {
    async fn shutdown(&self) {
        let children: Vec<_> = {
            let mut closed = self.closed.lock().await;
            *closed = true;
            self.running.borrow().values().cloned().collect()
        };
        for child in children {
            if let Err(error) = child.cancel(TurnEndCancelCause::Parent, false).await {
                tracing::warn!(%error, "could not clear the cancelled subagent inbox");
            }
        }
        let mut running = self.running.subscribe();
        let _ = running.wait_for(HashMap::is_empty).await;
    }

    fn fleet_turn_hooks(self: &Arc<Self>) -> Vec<Box<dyn std::any::Any + Send + Sync>> {
        let waiting = self.parent.channels().turn_stopping.on_fn({
            let group = Arc::downgrade(self);
            move |event: &TurnStoppingEvent| {
                let group = group.clone();
                let signal = event.signal.clone();
                Box::pin(async move {
                    if let Some(group) = group.upgrade() {
                        group.wait_for_child_input(signal).await;
                    }
                    Ok(None)
                })
            }
        });
        let closing = self.parent.channels().turn_ending.on_fn({
            let group = Arc::downgrade(self);
            move |_| {
                let group = group.clone();
                Box::pin(async move {
                    if let Some(group) = group.upgrade() {
                        group.shutdown().await;
                    }
                    Ok(None)
                })
            }
        });
        vec![Box::new(Mutex::new(waiting)), Box::new(Mutex::new(closing))]
    }

    /// A Fleet run owns one root turn. Keep it open for descendants while
    /// allowing queued guidance or child replies to reach another step.
    async fn wait_for_child_input(&self, signal: CancellationToken) {
        let queued = Arc::new(InboxNotify::new());
        let _inbox = self.parent.session().bus().on_fn({
            let queued = Arc::clone(&queued);
            move |event| {
                if matches!(&event.kind, SessionEventKind::AgentInboxSpliced(data)
                    if data.target == InboxTarget::NextStep && !data.inserted.is_empty())
                {
                    queued.notify_one();
                }
                Box::pin(async { Ok(()) })
            }
        });
        let mut running = self.running.subscribe();
        loop {
            let children_finished = running.borrow_and_update().is_empty();
            if children_finished || !self.parent.inbox().next_step().await.is_empty() {
                return;
            }
            tokio::select! {
                biased;
                _ = signal.cancelled() => return,
                _ = queued.notified() => {}
                result = running.changed() => if result.is_err() { return; }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnArgs {
    name: Option<String>,
    description: String,
    prompt: String,
    cwd: Option<String>,
    agent_preset: Option<String>,
}

struct SpawnTool {
    group: Weak<Group>,
    parameters: Map<String, Value>,
}

#[async_trait]
impl Tool for SpawnTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn description(&self) -> &str {
        concat!(
            "Start a background subagent with a self-contained task. Its result arrives automatically. ",
            "Use send_message to steer it or continue the same conversation later."
        )
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let args: SpawnArgs = serde_json::from_value(args.clone())
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        if args.prompt.trim().is_empty() || args.description.trim().is_empty() {
            return Err(ToolFailure::new("description and prompt must be nonempty"));
        }
        if args.agent_preset.is_some() {
            return Err(ToolFailure::new(
                "this profile has no delegated agent presets",
            ));
        }
        let group = self.group.upgrade().ok_or_else(ToolFailure::aborted)?;
        let closed = group.closed.lock().await;
        if *closed || ctx.cancel_token().is_cancelled() {
            return Err(ToolFailure::aborted());
        }
        let name = group
            .activate(args, ctx.cancel_token())
            .await
            .map_err(tool_failure)?;
        Ok(json!({"kind":"activation","name":name}))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: format!(
                "started subagent {}",
                value["name"].as_str().unwrap_or_default()
            ),
        }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        Some(value.clone())
    }
}

impl Group {
    fn register_controls(
        self: &Arc<Self>,
        agent: &Agent,
        sender_id: SessionId,
        sender_name: &str,
    ) -> Result<Vec<Registration>, LoopError> {
        controls::tools(self, agent, sender_id, sender_name)
            .into_iter()
            .map(|tool| self.factory.registry().register(Some(agent.scope()), tool))
            .collect::<Result<_, _>>()
            .map_err(|error| LoopError::composition(error.to_string()))
    }

    async fn parent_workspace(&self) -> Result<Workspace, LoopError> {
        let session = self.parent.session();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(ssh) = &self.ssh {
            let workspace = session.workspace().await?;
            ssh.check_step(&workspace)
                .map_err(|error| LoopError::composition(error.to_string()))?;
            return Ok(workspace);
        }
        session.local_workspace().await
    }

    async fn child_directory(
        &self,
        workspace: &Workspace,
        requested: Option<&str>,
    ) -> Result<String, LoopError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(ssh) = &self.ssh {
            return ssh
                .directory(
                    requested.unwrap_or(&workspace.current),
                    Some(&workspace.current),
                )
                .await
                .map_err(|error| LoopError::composition(error.to_string()))?
                .ok_or_else(|| {
                    LoopError::composition("subagent working directory does not exist")
                });
        }
        Ok(requested.map_or_else(
            || workspace.current.clone(),
            |path| resolve_path(&workspace.current, path),
        ))
    }

    async fn child_prompt(&self, origin: &str, cwd: &str) -> Result<SdkSystemPrompt, LoopError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(ssh) = &self.ssh {
            let child = ssh
                .connect_child(cwd)
                .await
                .map_err(|error| LoopError::composition(error.to_string()))?;
            return Ok(
                SdkSystemPrompt::for_ssh(Arc::new(child), self.attachments.clone())?
                    .with_mcp(self.mcp.clone()),
            );
        }

        let files = Arc::new(
            WorkspaceFiles::new(Path::new(origin))
                .map_err(|error| LoopError::composition(error.to_string()))?,
        );
        files
            .at(cwd)
            .map_err(|error| LoopError::composition(error.to_string()))?;
        self.store.check_workspace(Path::new(cwd))?;
        JsonlStore::for_workspace(self.attachments.root(), Path::new(cwd))?;
        let prompt = SdkSystemPrompt::new_with_profile(
            files,
            None,
            self.attachments.clone(),
            self.fleet.as_ref().and_then(|fleet| fleet.prompt.as_ref()),
        )?
        .with_mcp(self.mcp.clone())
        .with_lsp(self.lsp.clone())
        .with_persistent_shell(self.persistent_shell.clone());
        #[cfg(target_os = "linux")]
        let prompt = prompt.with_local_ptc(self.local_ptc.clone());
        Ok(prompt)
    }

    async fn activate(
        self: &Arc<Self>,
        args: SpawnArgs,
        cancel: &CancelToken,
    ) -> Result<String, LoopError> {
        let parent = self.parent.session();
        let workspace = self.parent_workspace().await?;
        let cwd = self
            .child_directory(&workspace, args.cwd.as_deref())
            .await?;
        let prompt = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LoopError::Aborted),
            prompt = self.child_prompt(&workspace.origin, &cwd) => prompt?,
        };
        let records = parent.committed_records().await?;
        let name = choose_name(args.name, &records)?;
        let model = self
            .parent
            .model()
            .current()
            .await
            .ok_or_else(|| LoopError::composition("parent has no model selected"))?;
        let max_tokens = parent
            .state()
            .await
            .request_header
            .and_then(|header| header.config.max_tokens)
            .or(self.max_tokens);
        let header = SessionHeader {
            record_type: SessionHeaderType::Expected,
            version: dsh_session::CURRENT_FORMAT_VERSION,
            id: SessionId::new(format!("session-{}", uuid::Uuid::new_v4())),
            created_at: TimestampMs((system_clock())()),
            cwd: Some(workspace.origin.clone()),
            parent_session: Some(self.parent_id.clone()),
            is_seeded: false,
            origin: Some(SessionOrigin::Subagent),
            delegation_depth: 1,
            agent_preset: None,
        };
        if cancel.is_cancelled() {
            return Err(LoopError::Aborted);
        }
        let sandbox = SandboxModeData {
            mode: workspace.sandbox_mode,
            source: Some(DelegationSource::Expected),
        };
        let handle = if let Some(binding) = self.remote_binding(&workspace.origin) {
            self.store
                .create_remote(&header, binding, sandbox.clone())
                .await?
        } else {
            self.store.create(&header, CreateOptions::default()).await?
        };
        let session = LoopSession::from_handle(handle, system_clock(), None).await?;
        let mut setup = vec![SessionEventKind::SubagentDescriptor(
            SubagentDescriptorData::Continuable {
                version: 3,
                provider: SPAWN_PROVIDER.to_owned(),
                label: args.description.clone(),
                agent_provider: Some(model.provider.clone()),
                agent_model: Some(model.model.clone()),
                agent_reasoning_effort: model.reasoning_effort.clone(),
                persona: None,
                tool_filter: None,
            },
        )];
        if workspace.environment.is_none() {
            setup.push(SessionEventKind::SandboxMode(sandbox));
        }
        setup.push(SessionEventKind::ApprovalPolicy(ApprovalPolicyData {
            policy: ApprovalPolicy::Never,
            source: Some(DelegationSource::Expected),
        }));
        if cwd != workspace.origin {
            setup.push(SessionEventKind::WorkspaceRootChange(
                self.remote_binding(&cwd)
                    .unwrap_or(WorkspaceRootChangeData {
                        cwd,
                        environment: None,
                    }),
            ));
        }
        for event in setup {
            session.append(event, None, None).await?;
        }
        let child = self
            .create_child(
                session.clone(),
                AgentOptions {
                    provider: Some(model.provider),
                    model: Some(model.model),
                    reasoning_effort: model.reasoning_effort,
                    max_tokens,
                },
                prompt,
            )
            .await?;
        let controls = self.register_controls(&child, header.id.clone(), &name)?;
        let initial = activation_message(
            &self.parent_id,
            ROOT_NAME,
            &format!(
                "{}\n\nYour final answer is delivered automatically. \
                     Include the result and relevant evidence in that answer.",
                args.prompt
            ),
        );
        let activation_id = initial.id.clone();
        child.send(initial, InboxTarget::NextTurn, false).await?;
        session.flush().await?;
        let first_event = session.len().await;
        if cancel.is_cancelled() {
            child.shutdown().await?;
            return Err(LoopError::Aborted);
        }
        parent
            .append(
                SessionEventKind::SubagentCatalog(SubagentCatalogData {
                    version: 3,
                    child_id: header.id.clone(),
                    child_created_at: header.created_at,
                    mode: SubagentCatalogMode::Continuable,
                    label: Some(args.description),
                    name: Some(name.clone()),
                }),
                None,
                None,
            )
            .await?;
        self.start(
            child,
            header.id,
            name.clone(),
            first_event,
            controls,
            activation_id,
        );
        Ok(name)
    }

    async fn deliver(
        self: &Arc<Self>,
        sender: &SessionId,
        name: &str,
        message: UserMessage,
        cancel: &CancelToken,
    ) -> Result<(), LoopError> {
        if name == ROOT_NAME {
            return self
                .send_waking(sender, &self.parent_id, &self.parent, message, cancel)
                .await;
        }
        let entry = self.resolve_child(name).await?;
        let id = &entry.child_id;
        let resident = self.running.borrow().get(id).cloned();
        if let Some(child) = resident {
            return self.send_waking(sender, id, &child, message, cancel).await;
        }
        if sender == id {
            return Err(LoopError::composition(
                "send_message requires another agent",
            ));
        }
        let origin = self.parent_workspace().await?.origin;
        let handle = self.store.open(id, SessionAccess::Write).await?;
        self.check_child(&entry, handle.header(), &origin)?;
        let records = handle.read(0, None).await?;
        self.validate_child_workspace(handle.header(), &records)?;
        if cancel.is_cancelled() {
            return Err(LoopError::Aborted);
        }
        let child = self.restore_child(handle, &origin, &records).await?;
        let session = child.session();
        let controls = self.register_controls(&child, id.clone(), name)?;
        if cancel.is_cancelled() {
            child.shutdown().await?;
            return Err(LoopError::Aborted);
        }
        let message = mark_activation(message);
        let activation_id = message.id.clone();
        child.send(message, InboxTarget::NextTurn, false).await?;
        session.flush().await?;
        let first_event = session.len().await;
        self.start(
            child,
            id.clone(),
            name.to_owned(),
            first_event,
            controls,
            activation_id,
        );
        Ok(())
    }

    fn remote_binding(&self, cwd: &str) -> Option<WorkspaceRootChangeData> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(ssh) = &self.ssh {
            return Some(ssh.binding(cwd));
        }
        let _ = cwd;
        None
    }

    fn validate_child_workspace(
        &self,
        header: &SessionHeader,
        records: &[SessionRecord],
    ) -> Result<(), LoopError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(ssh) = &self.ssh {
            return ssh
                .validate_records(header, records)
                .map(|_| ())
                .map_err(|error| LoopError::composition(error.to_string()));
        }
        let _ = header;
        validate_local_records(records).map_err(|error| LoopError::composition(error.to_string()))
    }

    fn check_child(
        &self,
        entry: &SubagentCatalogData,
        header: &SessionHeader,
        origin: &str,
    ) -> Result<(), LoopError> {
        if header.id != entry.child_id
            || header.parent_session.as_ref() != Some(&self.parent_id)
            || header.created_at != entry.child_created_at
            || header.origin != Some(SessionOrigin::Subagent)
            || header.cwd.as_deref() != Some(origin)
            || header.is_seeded
            || header.delegation_depth != 1
            || header.agent_preset.is_some()
        {
            return Err(LoopError::composition(format!(
                "agent {:?} has an unsupported session identity",
                entry.name
            )));
        }
        Ok(())
    }

    async fn restore_child(
        &self,
        handle: Box<dyn SessionHandle>,
        origin: &str,
        records: &[SessionRecord],
    ) -> Result<Agent, LoopError> {
        let (cwd, options) = continuation(origin, records)?;
        let prompt = self.child_prompt(origin, cwd).await?;
        let session = LoopSession::from_handle(handle, system_clock(), None).await?;
        self.create_child(session, options, prompt).await
    }

    async fn create_child(
        &self,
        session: LoopSession,
        options: AgentOptions,
        prompt: SdkSystemPrompt,
    ) -> Result<Agent, LoopError> {
        let prompt = Arc::new(prompt);
        if let Some(hub) = self.fleet.as_ref().and_then(|fleet| fleet.hub.as_ref()) {
            return self
                .factory
                .clone()
                .with_provider(hub.bind_session(self.parent.session(), session.clone()))
                .create_with_prompt(session, options, prompt)
                .await;
        }
        self.factory
            .create_with_prompt(session, options, prompt)
            .await
    }

    async fn resolve_child(&self, name: &str) -> Result<SubagentCatalogData, LoopError> {
        if !valid_subagent_name(name) {
            return Err(LoopError::composition(format!(
                "invalid agent name {name:?}"
            )));
        }
        let records = self.parent.session().committed_records().await?;
        let mut entries = catalogs(&records).filter(|child| child.name.as_deref() == Some(name));
        let entry = entries
            .next()
            .ok_or_else(|| LoopError::composition(format!("unknown agent {name:?}")))?;
        if entries.next().is_some()
            || catalogs(&records)
                .filter(|child| child.child_id == entry.child_id)
                .count()
                != 1
            || entry.mode != SubagentCatalogMode::Continuable
            || entry.version != 3
            || entry.label.is_none()
        {
            return Err(LoopError::composition(format!(
                "agent {name:?} is not a continuable child"
            )));
        }
        Ok(entry.clone())
    }

    async fn send_waking(
        &self,
        sender: &SessionId,
        recipient: &SessionId,
        agent: &Agent,
        message: UserMessage,
        cancel: &CancelToken,
    ) -> Result<(), LoopError> {
        if sender == recipient {
            return Err(LoopError::composition(
                "send_message requires another agent",
            ));
        }
        if cancel.is_cancelled() {
            return Err(LoopError::Aborted);
        }
        if agent.status() == AgentStatus::Idle {
            agent.followup(message).await
        } else {
            agent.steer(message).await
        }
    }

    fn start(
        self: &Arc<Self>,
        child: Agent,
        id: SessionId,
        name: String,
        first_event: u64,
        controls: Vec<Registration>,
        activation_id: MessageId,
    ) {
        self.running.send_modify(|active| {
            active.insert(id.clone(), child.clone());
        });
        let running = RunningChild {
            group: Arc::clone(self),
            id,
            activation_id,
        };
        running.start(child, name, first_event, controls);
    }

    fn send(&self, method: &str, payload: &impl serde::Serialize) {
        if let Some(notify) = &self.notify {
            match serde_json::to_value(payload) {
                Ok(params) => notify(method, params),
                Err(error) => tracing::warn!(%error, %method, "subagent notification failed"),
            }
        }
    }
}

struct RunningChild {
    group: Arc<Group>,
    id: SessionId,
    activation_id: MessageId,
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        self.group.running.send_modify(|active| {
            active.remove(&self.id);
        });
    }
}

impl RunningChild {
    fn start(self, child: Agent, name: String, first_event: u64, controls: Vec<Registration>) {
        let session = child.session();
        let orderer = Arc::new(Mutex::new(crate::server::EventOrderer::new(first_event)));
        let events = session.bus().on_fn({
            let group = Arc::clone(&self.group);
            let id = self.id.clone();
            move |event| {
                let group = Arc::clone(&group);
                let id = id.clone();
                let orderer = Arc::clone(&orderer);
                let event = event.clone();
                Box::pin(async move {
                    if let Ok(value) = serde_json::to_value(&event) {
                        let mut orderer = lock(&orderer);
                        for value in orderer.push(event.seq.0, value) {
                            group.send(
                                method::SESSION_EVENT,
                                &json!({"sessionId":id,"event":value}),
                            );
                        }
                    }
                    Ok(())
                })
            }
        });
        let statuses = child.channels().status.on_fn({
            let group = Arc::clone(&self.group);
            let session_id = self.id.clone();
            move |event: &AgentStatusEvent| {
                let group = Arc::clone(&group);
                let status = match event.status {
                    AgentStatus::Idle => SessionStatus::Idle,
                    AgentStatus::Running => SessionStatus::Running,
                };
                let session_id = session_id.clone();
                Box::pin(async move {
                    group.send(
                        method::SESSION_STATUS,
                        &SessionStatusParams { session_id, status },
                    );
                    Ok(())
                })
            }
        });
        self.group.send(
            method::SUBAGENT_STARTED,
            &SubagentStartedParams {
                parent_session_id: self.group.parent_id.clone(),
                child_session_id: self.id.clone(),
            },
        );
        child.wake_pending();
        tokio::spawn(async move {
            self.settle(child, name).await;
            drop((events, statuses, controls));
        });
    }

    async fn settle(self, child: Agent, name: String) {
        let group = Arc::clone(&self.group);
        let closed = loop {
            child.when_idle().await;
            let admission = group.closed.lock().await;
            if child.status() == AgentStatus::Idle {
                break admission;
            }
        };
        let outcome = match child.session().committed_records().await {
            Ok(records) => result_of(&records, &self.activation_id),
            Err(error) => {
                tracing::warn!(%error, "could not read the subagent result");
                recovery::Outcome::failed()
            }
        };
        if let Err(error) = child.shutdown().await {
            tracing::warn!(%error, "could not close the subagent");
            return;
        }
        if let Err(error) = group
            .report(&self.id, &name, &self.activation_id, outcome, !*closed)
            .await
        {
            tracing::warn!(%error, child = %self.id, "could not deliver the subagent result");
        }
        // Remove the closed driver before another delivery can acquire admission.
        drop(self);
    }
}

fn catalogs(records: &[SessionRecord]) -> impl Iterator<Item = &SubagentCatalogData> {
    records.iter().filter_map(|record| {
        let SessionRecord::Event(event) = record else {
            return None;
        };
        match &event.kind {
            SessionEventKind::SubagentCatalog(child) => Some(child),
            _ => None,
        }
    })
}

/// Validate the saved composition before recovery can append to the journal.
fn continuation<'a>(
    origin: &'a str,
    records: &'a [SessionRecord],
) -> Result<(&'a str, AgentOptions), LoopError> {
    let mut descriptor = None;
    let mut directory = None;
    let mut approval = ApprovalPolicy::Never;
    let mut max_tokens = None;
    for record in records {
        let SessionRecord::Event(event) = record else {
            continue;
        };
        match &event.kind {
            SessionEventKind::SubagentDescriptor(data) => descriptor = Some(data),
            SessionEventKind::WorkspaceRootChange(data) => directory = Some(data),
            SessionEventKind::ApprovalPolicy(data) => approval = data.policy,
            SessionEventKind::RequestHeader(data) => max_tokens = data.header.config.max_tokens,
            SessionEventKind::AgentPresetSelected(_) => {
                return Err(LoopError::composition(
                    "saved subagent uses an agent preset",
                ));
            }
            _ => {}
        }
    }
    let Some(SubagentDescriptorData::Continuable {
        version: 3,
        provider,
        agent_provider,
        agent_model,
        agent_reasoning_effort,
        persona: None,
        tool_filter: None,
        ..
    }) = descriptor
    else {
        return Err(LoopError::composition(
            "saved subagent has an unsupported continuation descriptor",
        ));
    };
    if provider != SPAWN_PROVIDER || approval != ApprovalPolicy::Never {
        return Err(LoopError::composition(
            "saved subagent requires an unsupported provider or approval policy",
        ));
    }
    let cwd = directory.map_or(origin, |data| data.cwd.as_str());
    Ok((
        cwd,
        AgentOptions {
            provider: agent_provider.clone(),
            model: agent_model.clone(),
            reasoning_effort: agent_reasoning_effort.clone(),
            max_tokens,
        },
    ))
}

fn result_of(records: &[SessionRecord], activation: &MessageId) -> recovery::Outcome {
    let Some(start) = records.iter().position(|record| {
        matches!(record, SessionRecord::Event(event)
            if matches!(&event.kind, SessionEventKind::AgentInboxSpliced(data)
                if data.inserted.iter().any(|message| &message.id == activation)))
    }) else {
        return recovery::Outcome::failed();
    };
    let mut reason = None;
    let mut message = None;
    for record in records[start + 1..].iter().rev() {
        let SessionRecord::Event(event) = record else {
            continue;
        };
        match &event.kind {
            SessionEventKind::TurnEnd(data) => {
                reason = Some(data.reason.clone());
            }
            SessionEventKind::AssistantMessage(data) if message.is_none() => {
                message = Some(data.message.content.clone());
            }
            SessionEventKind::TurnStart(_) => break,
            _ => {}
        }
    }
    recovery::Outcome { reason, message }
}

fn choose_name(requested: Option<String>, records: &[SessionRecord]) -> Result<String, LoopError> {
    let names: HashSet<_> = catalogs(records)
        .filter_map(|child| child.name.as_deref())
        .collect();
    if let Some(name) = requested {
        if !valid_subagent_name(&name) {
            return Err(LoopError::composition(format!(
                "invalid subagent name {name:?}"
            )));
        }
        if names.contains(name.as_str()) {
            return Err(LoopError::composition(format!(
                "subagent {name:?} already exists"
            )));
        }
        return Ok(name);
    }
    (1..=names.len() + 1)
        .map(|number| format!("agent-{number}"))
        .find(|name| !names.contains(name.as_str()))
        .ok_or_else(|| LoopError::composition("no available subagent name"))
}

fn relay(text: String, source: Value) -> UserMessage {
    UserMessage {
        role: UserRole::Expected,
        id: MessageId::new(uuid::Uuid::new_v4().to_string()),
        content: vec![ContentBlock::Text { text }],
        source: MessageSource::Unknown(source),
    }
}

fn agent_message(sender: &SessionId, name: &str, message: &str) -> UserMessage {
    relay(
        format!("Agent {name} sent a message: {message}"),
        json!({"kind":"agent-message","form":"relay","senderSessionId":sender}),
    )
}

fn activation_message(sender: &SessionId, name: &str, message: &str) -> UserMessage {
    mark_activation(agent_message(sender, name, message))
}

fn mark_activation(mut message: UserMessage) -> UserMessage {
    if let MessageSource::Unknown(source) = &mut message.source {
        source["activation"] = json!(true);
    }
    message
}

fn tool_failure(error: LoopError) -> ToolFailure {
    match error {
        LoopError::Aborted => ToolFailure::aborted(),
        error => ToolFailure::new(error.to_string()),
    }
}

fn object_schema(properties: Value, required: &[&str]) -> Map<String, Value> {
    Map::from_iter([
        ("type".to_owned(), json!("object")),
        ("properties".to_owned(), properties),
        ("required".to_owned(), json!(required)),
        ("additionalProperties".to_owned(), json!(false)),
    ])
}
