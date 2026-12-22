//! The SDK server: JSON-RPC method handlers, session lifecycle, and the
//! notification wiring — the port of `HarnessSdkJsonRpcServer`
//! (`packages/sdk/server/src/server.ts`).
//!
//! Not ported (see the crate README): the Cordis service environment
//! (including goals and scheduling), agent-registry liveness assertions, and schedule-triggered
//! session restoration. Sessions are created lazily on first use and live
//! until `shutdown`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use dsh_loop::driver::{Agent, AgentLoop, AgentOptions};
use dsh_loop::events::{AgentErrorEvent, AgentStatusEvent};
use dsh_loop::session::{command_whitespace, system_clock};
use dsh_loop::title::{FallbackTitleConfig, install_fallback_title};
use dsh_loop::{AgentStatus, LoopSession};
use dsh_protocol::command::NativeCommand;
use dsh_protocol::events::{
    ApprovalPolicy, ApprovalPolicyData, GoalChangeData, GoalPhase, ModelSelectionData,
    PermissionPresetData, SandboxModeData, SessionEventKind, TurnEndCancelCause,
};
use dsh_protocol::ids::{
    FLEET_RUN_PREFIX, GoalId, MessageId, ReasoningEffortId, SessionId, TimestampMs,
};

pub mod fleet;
mod permissions;
use dsh_protocol::jsonrpc::{
    CommandResult, InitializeResult, InlineImageBlock, ServerInfo, SessionPromptResult,
    SessionQueryCompletedParams, SessionQueryResult, SessionStatus, SessionStatusParams,
    WorkingDirectoryResult, method,
};
use dsh_protocol::llm::LlmCallConfig;
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_protocol::session::{SessionHeader, SessionHeaderType, SessionOrigin};
use dsh_session::{CreateOptions, SessionAccess, SessionError, SessionStore};
use dsh_tools::Registration;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::approval::{self, ApprovalBridge};
use crate::composition::SdkComposition;
use crate::error::SdkError;
use crate::fleet_interactions::FleetInteractions;
use crate::prompt::{SdkSystemPrompt, SessionTools};
use crate::questions::{QuestionTool, QuestionTransport};
use crate::subagents::{FleetChildRun, SubagentHooks, Subagents};
use crate::transport::{JsonRpcPeer, RequestHandler, spawn_line_writer};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::working_directory::SshWorkspace;
use crate::working_directory::{
    WorkingDirectory, WorkspaceFiles, json_quote, resolve_path, validate_local_session,
};

/// The wire-stable server name (`initialize` result).
pub const SERVER_NAME: &str = "deepseek-harness-sdk-runtime";
/// The wire-stable server version (`initialize` result).
pub const SERVER_VERSION: &str = "0.0.1";
/// `Number.MAX_SAFE_INTEGER`: the upper bound of a valid `maxTokens`.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

pub(crate) fn lock<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn json_result<T: serde::Serialize>(value: &T) -> Result<Value, SdkError> {
    serde_json::to_value(value)
        .map_err(|error| SdkError::Internal(format!("result could not be serialized: {error}")))
}

/// Seq-ordered notification buffer: the loop broadcasts from concurrent
/// producers (e.g. the fallback-title installer races the driver), but the
/// TS runtime is single-threaded, so `session.event` notifications arrive in
/// commit order. Every committed event is broadcast exactly once, so the
/// buffer always drains.
pub(crate) struct EventOrderer {
    next: u64,
    pending: std::collections::BTreeMap<u64, Value>,
}

impl EventOrderer {
    pub(crate) fn new(next: u64) -> Self {
        Self {
            next,
            pending: std::collections::BTreeMap::new(),
        }
    }

    /// Buffer `event_json` (committed at `seq`) and return the events now
    /// ready to notify, in commit order.
    pub(crate) fn push(&mut self, seq: u64, event_json: Value) -> Vec<Value> {
        self.pending.insert(seq, event_json);
        let mut ready = Vec::new();
        while let Some((&first, _)) = self.pending.first_key_value() {
            if first != self.next {
                break;
            }
            let (_, event_json) = self.pending.pop_first().expect("first key exists");
            ready.push(event_json);
            self.next = first + 1;
        }
        ready
    }
}

/// The route and output controls fixed by `initialize`.
#[derive(Debug, Clone)]
struct InitializedConfig {
    cwd: String,
    provider: String,
    model: String,
    reasoning_effort: Option<ReasoningEffortId>,
    max_tokens: Option<i64>,
}

enum SessionEnvironment {
    Local,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Ssh(Arc<SshWorkspace>),
}

impl SessionEnvironment {
    async fn validate_resume(
        &self,
        handle: &dyn dsh_session::SessionHandle,
    ) -> Result<(), SdkError> {
        match self {
            Self::Local => validate_local_session(handle).await,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Ssh(workspace) => workspace.validate_resume(handle).await,
        }
    }
}

/// The latest live failure not superseded by a committed terminal
/// (`SessionRecord.failure`; the live channel carries the flattened chain).
#[derive(Debug, Clone)]
struct RecordedFailure {
    error: String,
    at_seq: u64,
}

#[derive(Default)]
struct CommandOutput {
    admitted: bool,
    text: String,
    finish_reason: Option<String>,
    goal_outcome: Option<&'static str>,
}

enum CommandActivity {
    Prompt(UserMessage),
    Goal {
        id: GoalId,
        references: Option<UserMessage>,
    },
}

/// One owned session: the driving agent, its durable session, the live
/// failure record, the working directory, and the subscription guards.
struct SessionEntry {
    agent: Agent,
    session: LoopSession,
    goal_commands: tokio::sync::Mutex<()>,
    prompt: Arc<SdkSystemPrompt>,
    subagents: Option<Subagents>,
    failure: Arc<Mutex<Option<RecordedFailure>>>,
    working_directory: WorkingDirectory,
    /// Keeps the bus/channel observers and the fallback title installer
    /// subscribed (dropping unsubscribes).
    _guards: Vec<Box<dyn std::any::Any + Send + Sync>>,
}

struct ServerInner {
    composition: SdkComposition,
    hub: Option<Arc<fleet::hub::HubRoute>>,
    fleet_prompt: Option<fleet::FleetPromptConfig>,
    peer_slot: Arc<Mutex<Option<JsonRpcPeer>>>,
    config: Mutex<Option<InitializedConfig>>,
    approval: Arc<ApprovalBridge>,
    user_questions: AtomicBool,
    shutting_down: AtomicBool,
    shutdown_lock: tokio::sync::Mutex<bool>,
    sessions: Arc<Mutex<HashMap<String, Arc<SessionEntry>>>>,
    create_lock: tokio::sync::Mutex<()>,
    _approval_hook: Registration,
}

/// The SDK JSON-RPC server. Cheap to clone; clones share the state.
pub struct SdkServer {
    inner: Arc<ServerInner>,
}

impl Clone for SdkServer {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl SdkServer {
    /// A server over one composition: installs the approval bridge hook and
    /// the prompt seam.
    pub fn new(composition: SdkComposition) -> Self {
        Self::new_with_fleet(composition, None, None)
    }

    fn new_with_fleet(
        composition: SdkComposition,
        hub: Option<Arc<fleet::hub::HubRoute>>,
        fleet_prompt: Option<fleet::FleetPromptConfig>,
    ) -> Self {
        let peer_slot: Arc<Mutex<Option<JsonRpcPeer>>> = Arc::new(Mutex::new(None));
        let sessions: Arc<Mutex<HashMap<String, Arc<SessionEntry>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let approval = Arc::new(ApprovalBridge {
            enabled: Arc::new(AtomicBool::new(false)),
            peer_slot: Arc::clone(&peer_slot),
            fleet: Arc::new(FleetInteractions::default()),
            session_of: {
                let sessions = Arc::downgrade(&sessions);
                Arc::new(move |scope| {
                    let sessions = sessions.upgrade()?;
                    lock(&sessions)
                        .values()
                        .find(|entry| entry.agent.scope() == scope)
                        .map(|entry| entry.session.clone())
                })
            },
        });
        let approval_hook = approval::install(&composition.registry, Arc::clone(&approval));
        Self {
            inner: Arc::new(ServerInner {
                composition,
                hub,
                fleet_prompt,
                peer_slot,
                config: Mutex::new(None),
                approval,
                user_questions: AtomicBool::new(false),
                shutting_down: AtomicBool::new(false),
                shutdown_lock: tokio::sync::Mutex::new(false),
                sessions,
                create_lock: tokio::sync::Mutex::new(()),
                _approval_hook: approval_hook,
            }),
        }
    }

    /// The request handler a transport installs on its peer.
    pub fn request_handler(&self) -> RequestHandler {
        let server = self.clone();
        Arc::new(move |method: String, params: Map<String, Value>| {
            let server = server.clone();
            Box::pin(async move { server.handle_request(&method, &params).await })
        })
    }

    /// Attach the transport that receives notifications and approval
    /// requests (stdio: once; WebSocket: per connection).
    pub fn attach_peer(&self, peer: JsonRpcPeer) {
        *lock(&self.inner.peer_slot) = Some(peer);
    }

    /// Detach `peer` when it is the attached one.
    pub fn detach_peer(&self, peer: &JsonRpcPeer) {
        let mut slot = lock(&self.inner.peer_slot);
        if slot.as_ref().is_some_and(|attached| attached.same(peer)) {
            *slot = None;
        }
    }

    fn initialized(&self) -> bool {
        lock(&self.inner.config).is_some()
    }

    /// Whether the server is shutting down.
    pub fn is_shutting_down(&self) -> bool {
        self.inner.shutting_down.load(Ordering::Acquire)
    }

    /// Serve newline-delimited JSON-RPC over the given streams until input
    /// ends or a `shutdown` request closes the transport.
    pub async fn serve_stdio<R, W>(&self, input: R, output: W)
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (peer, frames) = JsonRpcPeer::new(self.request_handler());
        self.attach_peer(peer.clone());
        let writer = spawn_line_writer(output, frames);
        let mut lines = input.lines();
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    match line {
                        Ok(Some(line)) => peer.process_incoming(&line),
                        Ok(None) => break,
                        Err(error) => {
                            tracing::warn!("JSON-RPC input error: {error}");
                            break;
                        }
                    }
                }
                () = peer.closed() => break,
            }
        }
        peer.input_closed();
        if let Err(error) = self.shutdown().await {
            tracing::warn!("shutdown after transport end failed: {error}");
        }
        self.detach_peer(&peer);
        peer.close();
        drop(peer);
        let _ = writer.await;
    }

    /// Dispatch one incoming request (`handleRequest`).
    pub async fn handle_request(
        &self,
        method: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, SdkError> {
        match method {
            method::INITIALIZE => self.initialize(params).await,
            method::SESSION_PROMPT => {
                if let Some(time_zone) = params.get("timeZone")
                    && !time_zone.is_string()
                {
                    return Err(SdkError::validation(
                        "session/prompt timeZone must be a string",
                    ));
                }
                let receipt = self.prompt(params).await?;
                json_result(&receipt)
            }
            method::SESSION_QUERY => {
                let session_id_ok = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty());
                let unknown_key = params
                    .keys()
                    .any(|key| key != "sessionId" && key != "contentBlocks" && key != "timeZone");
                if !session_id_ok || unknown_key {
                    return Err(SdkError::validation(
                        "session/query requires a non-empty sessionId and contentBlocks, with an \
                         optional timeZone",
                    ));
                }
                if let Some(time_zone) = params.get("timeZone")
                    && !time_zone.is_string()
                {
                    return Err(SdkError::validation(
                        "session/query timeZone must be a string",
                    ));
                }
                self.query(params).await
            }
            method::SESSION_RESUME => {
                let session_id = params.get("sessionId").and_then(Value::as_str);
                if !session_id_ok(session_id) {
                    return Err(SdkError::validation(
                        "session/resume requires a non-empty sessionId string",
                    ));
                }
                let unknown_key = params
                    .keys()
                    .find(|key| key.as_str() != "sessionId" && key.as_str() != "permissionMode");
                if let Some(key) = unknown_key {
                    return Err(SdkError::validation(format!(
                        "unknown session/resume parameter {}; expected sessionId and optional \
                         permissionMode",
                        json_quote(key)
                    )));
                }
                if let Some(mode) = params.get("permissionMode")
                    && mode.as_str().is_none_or(|value| value.is_empty())
                {
                    return Err(SdkError::validation(
                        "session/resume permissionMode must be a non-empty string",
                    ));
                }
                self.resume(
                    session_id.unwrap_or_default(),
                    params.get("permissionMode").and_then(Value::as_str),
                )
                .await
            }
            method::SESSION_WAIT => {
                let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
                    return Err(SdkError::validation(
                        "session/wait requires a sessionId string",
                    ));
                };
                self.wait(session_id).await
            }
            method::SESSION_WORKING_DIRECTORY_GET | method::SESSION_WORKING_DIRECTORY_SET => {
                let session_id = params.get("sessionId").and_then(Value::as_str);
                if !session_id_ok(session_id) {
                    return Err(SdkError::validation(
                        "working-directory requests require a non-empty sessionId",
                    ));
                }
                if method == method::SESSION_WORKING_DIRECTORY_GET {
                    return self
                        .working_directory_get(session_id.unwrap_or_default())
                        .await;
                }
                let Some(path) = params.get("path").and_then(Value::as_str) else {
                    return Err(SdkError::validation(
                        "working-directory set requires a path string",
                    ));
                };
                self.working_directory_set(session_id.unwrap_or_default(), path)
                    .await
            }
            method::SHUTDOWN => self.shutdown().await,
            unknown => Err(SdkError::UnknownMethod(unknown.to_string())),
        }
    }

    /// Validate and configure the SDK route (`initialize`). Reinitialization
    /// replaces the configuration, as in TS.
    async fn initialize(&self, params: &Map<String, Value>) -> Result<Value, SdkError> {
        if let Some(value) = params.get("approvalRequests")
            && !value.is_boolean()
        {
            return Err(SdkError::validation(
                "initialize approvalRequests must be a boolean",
            ));
        }
        if let Some(value) = params.get("reasoningEffort")
            && value.as_str().is_none_or(|effort| effort.is_empty())
        {
            return Err(SdkError::validation(
                "initialize reasoningEffort must be a non-empty string",
            ));
        }
        if let Some(value) = params.get("maxTokens")
            && !value
                .as_i64()
                .is_some_and(|max| max > 0 && max <= MAX_SAFE_INTEGER)
        {
            return Err(SdkError::validation(
                "initialize maxTokens must be a positive safe integer",
            ));
        }
        let Some(cwd) = params.get("cwd").and_then(Value::as_str) else {
            return Err(SdkError::validation("initialize cwd must be a string"));
        };
        let Some(provider) = params.get("provider").and_then(Value::as_str) else {
            return Err(SdkError::validation("initialize provider must be a string"));
        };
        let Some(model) = params.get("model").and_then(Value::as_str) else {
            return Err(SdkError::validation("initialize model must be a string"));
        };
        let cwd = self.initialize_directory(cwd)?;
        // Route validation (`llm.resolveCallConfig`): the adapter validates
        // the exact model/effort/capability combination before any traffic.
        let call = LlmCallConfig {
            provider: provider.to_string(),
            model: model.to_string(),
            reasoning_effort: params
                .get("reasoningEffort")
                .and_then(Value::as_str)
                .map(ReasoningEffortId::new),
            temperature: None,
            max_tokens: params.get("maxTokens").and_then(Value::as_i64),
            stop: None,
        };
        if provider == fleet::FLEET_HUB_PROVIDER
            && let Some(hub) = &self.inner.hub
        {
            hub.prepare(&call)?;
        } else {
            let route = self
                .inner
                .composition
                .providers
                .get(provider)
                .ok_or_else(|| {
                    SdkError::validation(format!(
                        "no adapter registered for provider \"{provider}\""
                    ))
                })?;
            route.prepare_call(&call, CancellationToken::new()).await?;
        }
        let user_questions = params
            .get("capabilities")
            .and_then(Value::as_object)
            .and_then(|capabilities| capabilities.get("userQuestions"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.inner.approval.enabled.store(
            params
                .get("approvalRequests")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            Ordering::Release,
        );
        self.inner
            .user_questions
            .store(user_questions, Ordering::Release);
        *lock(&self.inner.config) = Some(InitializedConfig {
            cwd,
            provider: provider.to_string(),
            model: model.to_string(),
            reasoning_effort: call.reasoning_effort.clone(),
            max_tokens: call.max_tokens,
        });
        json_result(&InitializeResult {
            server_info: ServerInfo {
                name: SERVER_NAME.to_string(),
                version: SERVER_VERSION.to_string(),
            },
        })
    }

    /// Queue one prompt (`prompt`): the message records the explicit client
    /// time zone (omission records none — this port does not sample the
    /// process zone).
    async fn prompt(&self, params: &Map<String, Value>) -> Result<SessionPromptResult, SdkError> {
        if !self.initialized() {
            return Err(SdkError::NotInitialized);
        }
        let time_zone = match params.get("timeZone") {
            None => None,
            Some(value) => Some(prompt_time_zone(value)?),
        };
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return Err(SdkError::validation(
                "session/prompt requires a sessionId string",
            ));
        };
        let entry = self.get_or_create_session(session_id).await?;
        let Some(blocks) = params.get("contentBlocks").and_then(Value::as_array) else {
            return Err(SdkError::validation(
                "session/prompt requires a contentBlocks array",
            ));
        };
        let content = self.durable_prompt_content(blocks).await?;
        if self.is_shutting_down() {
            return Err(SdkError::ShuttingDown);
        }
        let message = UserMessage {
            role: UserRole::Expected,
            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
            content,
            source: MessageSource::User {
                client_time_zone: time_zone,
                rpc_id: None,
            },
        };
        let message_id = message.id.clone();
        entry.agent.followup(message).await?;
        Ok(SessionPromptResult { message_id })
    }

    async fn durable_prompt_content(
        &self,
        blocks: &[Value],
    ) -> Result<Vec<ContentBlock>, SdkError> {
        let mut content = Vec::with_capacity(blocks.len());
        let mut images = Vec::new();
        let mut image_positions = Vec::new();
        let invalid =
            |error| SdkError::validation(format!("SDK content blocks could not be read: {error}"));
        for (index, block) in blocks.iter().enumerate() {
            if block.get("type").and_then(Value::as_str) == Some("image")
                && block.get("data").is_some()
            {
                images.push(InlineImageBlock::deserialize(block).map_err(invalid)?);
                image_positions.push(index);
            } else {
                let block = ContentBlock::deserialize(block).map_err(invalid)?;
                if let ContentBlock::File { attachment } = &block {
                    self.inner
                        .composition
                        .attachments
                        .available_file_path(attachment)
                        .map_err(|error| {
                            SdkError::validation(format!(
                                "SDK file attachment is unavailable: {error}"
                            ))
                        })?;
                }
                content.push((index, block));
            }
        }
        if !images.is_empty() {
            let attachments = self
                .inner
                .composition
                .attachments
                .admit(images)
                .await
                .map_err(|error| SdkError::validation(error.to_string()))?;
            content.extend(
                image_positions
                    .into_iter()
                    .zip(
                        attachments
                            .into_iter()
                            .map(|attachment| ContentBlock::Image {
                                attachment,
                                offloaded: None,
                            }),
                    ),
            );
            content.sort_unstable_by_key(|(index, _)| *index);
        }
        Ok(content.into_iter().map(|(_, block)| block).collect())
    }

    /// Dispatch native command queries and ordinary queued prompts.
    async fn query(&self, params: &Map<String, Value>) -> Result<Value, SdkError> {
        if !self.initialized() {
            return Err(SdkError::NotInitialized);
        }
        if self.is_shutting_down() {
            return Err(SdkError::ShuttingDown);
        }
        if let Some(time_zone) = params.get("timeZone") {
            prompt_time_zone(time_zone)?;
        }
        let blocks = query_content(params.get("contentBlocks"))?;
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| SdkError::validation("session/query requires a sessionId string"))?;
        let native = blocks
            .iter()
            .enumerate()
            .find(|(_, block)| block["type"] == "text")
            .and_then(|(index, block)| {
                let text = block["text"].as_str()?;
                self.inner
                    .composition
                    .command_scopes
                    .resolve(session_id, text)
                    .map(|command| (index, command))
            });
        if let Some((index, command)) = native {
            if blocks.iter().enumerate().any(|(other, block)| {
                other != index && !(block["type"] == "image" && block.get("data").is_some())
            }) {
                return Err(SdkError::validation(
                    "Native SDK commands require one text block and optional encoded image blocks",
                ));
            }
            let entry = self.get_or_create_session(session_id).await?;
            let _goal_command = if command.kind == NativeCommand::Goal {
                Some(entry.goal_commands.lock().await)
            } else {
                None
            };
            let has_attachments = blocks.len() > 1;
            let args = command.args.as_ref();
            let attachment_content = if has_attachments && command.accepts_images() {
                let images: Vec<_> = blocks
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != index)
                    .map(|(_, block)| block.clone())
                    .collect();
                self.durable_prompt_content(&images).await
            } else {
                Ok(Vec::new())
            };
            let mut activity = None;
            let execution = match (command.kind, attachment_content) {
                (kind, Err(error)) => {
                    entry
                        .session
                        .reject_command(kind, command.name, args, error.to_string())
                        .await?
                }
                (NativeCommand::Compact, Ok(_)) => {
                    entry
                        .agent
                        .compact_command(command.name, has_attachments)
                        .await?
                }
                (NativeCommand::Permission, Ok(_)) => {
                    permissions::command(&entry, command.name, args, has_attachments).await?
                }
                (NativeCommand::Plan, Ok(mut content)) => {
                    let text = args.trim_matches(command_whitespace);
                    let (execution, notice) = entry
                        .session
                        .plan_command(command.name, args, has_attachments)
                        .await?;
                    if let Some(notice) = notice {
                        entry.agent.inject(notice).await?;
                    }
                    if text != "off" && !text.is_empty() {
                        content.push(ContentBlock::Text {
                            text: text.to_owned(),
                        });
                    }
                    if !content.is_empty() {
                        activity = Some(CommandActivity::Prompt(UserMessage {
                            role: UserRole::Expected,
                            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
                            content,
                            source: MessageSource::User {
                                client_time_zone: None,
                                rpc_id: None,
                            },
                        }));
                    }
                    execution
                }
                (NativeCommand::Goal, Ok(mut references)) => {
                    let outcome = entry
                        .session
                        .goal_command(command.name, args, has_attachments)
                        .await?;
                    if outcome.stop_round {
                        entry.agent.cancel(TurnEndCancelCause::User, true).await?;
                        entry.agent.when_idle().await;
                    }
                    let references = if !references.is_empty()
                        && matches!(outcome.execution.result, CommandResult::Success { .. })
                    {
                        references.push(ContentBlock::Text {
                            text: "Reference attachments for the goal objective.".into(),
                        });
                        Some(UserMessage {
                            role: UserRole::Expected,
                            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
                            content: references,
                            source: MessageSource::User {
                                client_time_zone: None,
                                rpc_id: None,
                            },
                        })
                    } else {
                        None
                    };
                    activity = match (outcome.started, references) {
                        (Some(id), references) => Some(CommandActivity::Goal { id, references }),
                        (None, Some(input)) => Some(CommandActivity::Prompt(input)),
                        (None, None) => None,
                    };
                    outcome.execution
                }
            };
            let (finish_reason, final_response) = match &execution.result {
                CommandResult::Success { text, .. } => {
                    ("completed", text.clone().unwrap_or_default())
                }
                CommandResult::Error { text } => ("error", text.clone()),
            };
            let completed = SessionQueryCompletedParams {
                session_id: SessionId::new(session_id),
                command_id: execution.command_id.clone(),
                final_response,
                finish_reason: finish_reason.to_owned(),
            };
            let peer = lock(&self.inner.peer_slot).clone();
            if let Some(activity) = activity {
                Self::submit_command_activity(Arc::clone(&entry), activity, completed, peer)
                    .await?;
            } else if let Some(peer) = peer {
                peer.notify(
                    method::SESSION_QUERY_COMPLETED,
                    Some(json_result(&completed)?),
                );
            }
            return json_result(&SessionQueryResult::Command { execution });
        }
        let receipt = self.prompt(params).await?;
        json_result(&SessionQueryResult::Prompt {
            message_id: receipt.message_id,
        })
    }

    async fn submit_command_activity(
        entry: Arc<SessionEntry>,
        activity: CommandActivity,
        mut completed: SessionQueryCompletedParams,
        peer: Option<JsonRpcPeer>,
    ) -> Result<(), SdkError> {
        let (goal, input) = match activity {
            CommandActivity::Prompt(input) => (None, Some(input)),
            CommandActivity::Goal { id, references } => (Some(id), references),
        };
        let output = Arc::new(Mutex::new(CommandOutput::default()));
        let guard = entry.session.bus().on_fn({
            let output = output.clone();
            let input_id = input.as_ref().map(|message| message.id.clone());
            let goal = goal.clone();
            move |event| {
                let mut output = lock(&output);
                if goal.is_some() || output.finish_reason.is_none() {
                    match &event.kind {
                        SessionEventKind::UserMessage(message)
                            if input_id.as_ref() == Some(&message.id)
                                || (output.goal_outcome.is_none()
                                    && goal.as_ref().is_some_and(|id| {
                                        matches!(&message.source, MessageSource::Unknown(source)
                                    if source["kind"] == "goal" && source["goalId"] == id.as_str())
                                    })) =>
                        {
                            output.text.clear();
                            output.admitted = true;
                        }
                        SessionEventKind::AssistantMessage(data) if output.admitted => {
                            output.text = data
                                .message
                                .content
                                .iter()
                                .filter_map(|block| {
                                    if let ContentBlock::Text { text } = block {
                                        Some(text.as_str())
                                    } else {
                                        None
                                    }
                                })
                                .collect();
                        }
                        SessionEventKind::TurnEnd(data) if output.admitted => {
                            output.admitted = false;
                            output.finish_reason = Some(
                                serde_json::to_value(&data.reason)
                                    .ok()
                                    .and_then(|reason| reason["kind"].as_str().map(str::to_owned))
                                    .unwrap_or_else(|| "error".to_owned()),
                            );
                        }
                        SessionEventKind::GoalChange(change) if output.goal_outcome.is_none() => {
                            let terminal = match change {
                                GoalChangeData::Complete(data) => {
                                    Some((&data.goal.id, "completed"))
                                }
                                GoalChangeData::Pause(data) => Some((&data.goal.id, "aborted")),
                                GoalChangeData::Block(data) => Some((&data.goal.id, "error")),
                                GoalChangeData::Clear(data) => Some((&data.cleared.id, "aborted")),
                                _ => None,
                            };
                            if let Some((id, reason)) = terminal
                                && goal.as_ref() == Some(id)
                            {
                                output.goal_outcome = Some(reason);
                            }
                        }
                        _ => {}
                    }
                }
                Box::pin(async { Ok(()) })
            }
        });
        if let Some(input) = input {
            if goal.is_some() {
                entry.agent.followup(input).await?;
            } else {
                entry.agent.steer(input).await?;
            }
        } else {
            entry.agent.wake_goal();
        }
        tokio::spawn(async move {
            let _guard = guard;
            entry.agent.when_idle().await;
            let goal_stopped = if let Some(id) = goal {
                entry.session.goal().await.is_some_and(|view| {
                    view.goal.id == id && view.goal.phase == GoalPhase::Active && !view.armed()
                })
            } else {
                false
            };
            let mut output = lock(&output);
            completed.final_response = std::mem::take(&mut output.text);
            let goal_failed = goal_stopped && output.goal_outcome.is_none();
            if goal_failed && completed.final_response.is_empty() {
                completed.final_response =
                    "Goal execution stopped before reaching a terminal state.".into();
            }
            completed.finish_reason = output
                .goal_outcome
                .filter(|reason| *reason != "completed")
                .map(str::to_owned)
                .or_else(|| goal_failed.then(|| "error".to_owned()))
                .or_else(|| output.finish_reason.take())
                .unwrap_or_else(|| {
                    if lock(&entry.failure).is_some() {
                        "error"
                    } else {
                        "aborted"
                    }
                    .to_owned()
                });
            if let Some(peer) = peer
                && let Ok(params) = json_result(&completed)
            {
                peer.notify(method::SESSION_QUERY_COMPLETED, Some(params));
            }
        });
        Ok(())
    }

    /// Open a persisted session under its original identity.
    async fn resume(
        &self,
        session_id: &str,
        permission_mode: Option<&str>,
    ) -> Result<Value, SdkError> {
        require_ordinary_session(session_id)?;
        if !self.initialized() {
            return Err(SdkError::NotInitialized);
        }
        let _creating = self.inner.create_lock.lock().await;
        if self.is_shutting_down() {
            return Err(SdkError::ShuttingDown);
        }
        if lock(&self.inner.sessions).contains_key(session_id) {
            return Err(SdkError::validation(format!(
                "SDK session is already open or opening: {session_id}"
            )));
        }
        let permission = permission_mode
            .map(permissions::preset)
            .transpose()
            .map_err(SdkError::validation)?;
        let id = SessionId::new(session_id);
        let store = &self.inner.composition.store;
        let snapshot = store.stat(&id).await?;
        let Some(snapshot) = snapshot else {
            return Err(SessionError::NotFound {
                session_id: session_id.to_string(),
            }
            .into());
        };
        if snapshot.header.origin == Some(SessionOrigin::Subagent) {
            return Err(SdkError::validation(format!(
                "subagent session \"{session_id}\" cannot be resumed directly; resume its root \
                 session instead"
            )));
        }
        let config = self.session_config()?;
        let environment = self.connect_environment().await?;
        if permission.is_some() && !matches!(environment, SessionEnvironment::Local) {
            return Err(SdkError::validation(
                "an SSH workspace has a fixed process policy",
            ));
        }
        let preview = store.open(&id, SessionAccess::Read).await?;
        environment.validate_resume(preview.as_ref()).await?;
        if matches!(environment, SessionEnvironment::Local) {
            let origin = preview.header().cwd.as_deref().unwrap_or(&config.cwd);
            self.inner.composition.check_workspace(Path::new(origin))?;
        }
        preview.close().await?;
        let handle = store.open(&id, SessionAccess::Write).await?;
        environment.validate_resume(handle.as_ref()).await?;
        let session = LoopSession::from_handle(handle, system_clock(), Some(&config.cwd)).await?;
        if let Some((mode, approval)) = permission {
            session.apply_permission_preset(mode, approval).await?;
            session.flush().await?;
        }
        let entry = self
            .attach_session(id, session, config, SessionTools::Ordinary, environment)
            .await?;
        lock(&self.inner.sessions).insert(session_id.to_string(), entry);
        Ok(Value::Object(Map::new()))
    }

    /// Wait for an owned agent to settle (`wait`); a recorded live failure
    /// without a subsequent durable terminal rejects.
    async fn wait(&self, session_id: &str) -> Result<Value, SdkError> {
        require_ordinary_session(session_id)?;
        if !self.initialized() {
            return Err(SdkError::NotInitialized);
        }
        let entry = lock(&self.inner.sessions).get(session_id).cloned();
        let Some(entry) = entry else {
            return Err(SdkError::validation(format!(
                "unknown SDK session: {session_id}"
            )));
        };
        if let Some(subagents) = &entry.subagents {
            subagents.wait().await;
        } else {
            loop {
                entry.agent.when_idle().await;
                let idle_len = entry.session.len().await;
                if entry.agent.status() == AgentStatus::Idle
                    && entry.session.len().await == idle_len
                {
                    break;
                }
            }
        }
        let failure = lock(&entry.failure).clone();
        if let Some(failure) = failure {
            return Err(SdkError::AgentFailure(failure.error));
        }
        Ok(Value::Object(Map::new()))
    }

    /// Read a session's effective directory, recovering a missing one
    /// (`getWorkingDirectory` + `workingDirectory.ensure`).
    async fn working_directory_get(&self, session_id: &str) -> Result<Value, SdkError> {
        let entry = self.working_directory_entry(session_id).await?;
        let cwd = entry
            .working_directory
            .ensure(&entry.session, &entry.agent)
            .await?;
        json_result(&WorkingDirectoryResult { cwd })
    }

    /// Move a session's directory (`setWorkingDirectory` + `workingDirectory.set`).
    async fn working_directory_set(&self, session_id: &str, path: &str) -> Result<Value, SdkError> {
        let entry = self.working_directory_entry(session_id).await?;
        let cwd = entry
            .working_directory
            .set(&entry.session, &entry.agent, path)
            .await?;
        json_result(&WorkingDirectoryResult { cwd })
    }

    /// `workingDirectoryAgent`: an unknown id lazily creates the session.
    async fn working_directory_entry(
        &self,
        session_id: &str,
    ) -> Result<Arc<SessionEntry>, SdkError> {
        if !self.initialized() {
            return Err(SdkError::NotInitialized);
        }
        self.get_or_create_session(session_id).await
    }

    /// Dispose server-owned agents to quiescence (`shutdown`). Idempotent;
    /// the first failure rejects (TS rethrows the first teardown failure).
    pub async fn shutdown(&self) -> Result<Value, SdkError> {
        let mut done = self.inner.shutdown_lock.lock().await;
        if *done {
            return Ok(Value::Object(Map::new()));
        }
        self.inner.shutting_down.store(true, Ordering::Release);
        let entries: Vec<Arc<SessionEntry>> = {
            let _creating = self.inner.create_lock.lock().await;
            lock(&self.inner.sessions)
                .drain()
                .map(|(_, entry)| entry)
                .collect()
        };
        for entry in entries {
            if let Some(subagents) = &entry.subagents {
                subagents.shutdown().await;
            }
            entry.agent.shutdown().await.map_err(|error| {
                SdkError::Internal(format!("SDK server teardown failed: {error}"))
            })?;
        }
        *done = true;
        Ok(Value::Object(Map::new()))
    }

    /// `getOrCreateSession`: an existing record wins; creations serialize so
    /// one session is created per id even under concurrent prompts.
    async fn get_or_create_session(&self, session_id: &str) -> Result<Arc<SessionEntry>, SdkError> {
        require_ordinary_session(session_id)?;
        if self.is_shutting_down() {
            return Err(SdkError::ShuttingDown);
        }
        if let Some(entry) = lock(&self.inner.sessions).get(session_id).cloned() {
            return Ok(entry);
        }
        let _creating = self.inner.create_lock.lock().await;
        if self.is_shutting_down() {
            return Err(SdkError::ShuttingDown);
        }
        if let Some(entry) = lock(&self.inner.sessions).get(session_id).cloned() {
            return Ok(entry);
        }
        let entry = self
            .create_session(session_id, SessionTools::Ordinary)
            .await?;
        lock(&self.inner.sessions).insert(session_id.to_string(), Arc::clone(&entry));
        Ok(entry)
    }

    fn session_config(&self) -> Result<InitializedConfig, SdkError> {
        lock(&self.inner.config)
            .clone()
            .ok_or(SdkError::NotInitialized)
    }

    fn initialize_directory(&self, cwd: &str) -> Result<String, SdkError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(ssh) = &self.inner.composition.ssh {
            if cwd != ssh.connection.workspace {
                return Err(SdkError::validation(
                    "initialize cwd must match the configured SSH workspace",
                ));
            }
            return Ok(cwd.to_owned());
        }
        let cwd = absolutize(cwd);
        self.inner.composition.check_workspace(Path::new(&cwd))?;
        Ok(cwd)
    }

    async fn connect_environment(&self) -> Result<SessionEnvironment, SdkError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(ssh) = &self.inner.composition.ssh {
            let expected = ssh
                .connection
                .process_mode
                .unwrap_or(dsh_protocol::events::SandboxMode::ReadOnly);
            if self.inner.composition.sandbox_mode != expected {
                return Err(SdkError::validation(
                    "session sandbox policy differs from the SSH profile policy",
                ));
            }
            if self.inner.hub.is_some() || self.inner.fleet_prompt.is_some() {
                return Err(SdkError::validation(
                    "this Fleet composition does not own an SSH workspace",
                ));
            }
            return Ok(SessionEnvironment::Ssh(Arc::new(
                SshWorkspace::connect(ssh).await?,
            )));
        }
        Ok(SessionEnvironment::Local)
    }

    /// Create the session+agent pair (`agents.create`): durable header, the
    /// three setup events, the fallback title installer, the loop driver,
    /// and the notification observers.
    async fn create_session(
        &self,
        session_id: &str,
        tools: SessionTools,
    ) -> Result<Arc<SessionEntry>, SdkError> {
        let config = self.session_config()?;
        let environment = self.connect_environment().await?;
        let origin = match &environment {
            SessionEnvironment::Local => {
                self.inner
                    .composition
                    .check_workspace(Path::new(&config.cwd))?;
                &config.cwd
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            SessionEnvironment::Ssh(ssh) => ssh.origin(),
        };
        let id = SessionId::new(session_id);
        let header = SessionHeader {
            record_type: SessionHeaderType::Expected,
            version: dsh_session::CURRENT_FORMAT_VERSION,
            id: id.clone(),
            created_at: TimestampMs((system_clock())()),
            cwd: Some(origin.to_owned()),
            parent_session: None,
            is_seeded: false,
            origin: None,
            delegation_depth: 0,
            agent_preset: None,
        };
        let sandbox_mode = self.inner.composition.sandbox_mode;
        let store = &self.inner.composition.store;
        let handle = match &environment {
            SessionEnvironment::Local => store.create(&header, CreateOptions::default()).await?,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            SessionEnvironment::Ssh(ssh) => {
                store
                    .create_remote(
                        &header,
                        ssh.binding(origin),
                        dsh_protocol::events::SandboxModeData {
                            mode: sandbox_mode,
                            source: None,
                        },
                    )
                    .await?
            }
        };
        let session = LoopSession::from_handle(handle, system_clock(), None).await?;
        // Setup events precede the observers: the client reads them in the
        // durable log, not as notifications (golden parity).
        session
            .append(
                SessionEventKind::PermissionPreset(PermissionPresetData {
                    preset: sandbox_mode.as_str().to_string(),
                }),
                None,
                None,
            )
            .await?;
        if matches!(environment, SessionEnvironment::Local) {
            session
                .append(
                    SessionEventKind::SandboxMode(SandboxModeData {
                        mode: sandbox_mode,
                        source: None,
                    }),
                    None,
                    None,
                )
                .await?;
        }
        session
            .append(
                SessionEventKind::ApprovalPolicy(ApprovalPolicyData {
                    policy: if self.inner.approval.enabled.load(Ordering::Acquire) {
                        ApprovalPolicy::Ask
                    } else {
                        ApprovalPolicy::Never
                    },
                    source: None,
                }),
                None,
                None,
            )
            .await?;
        self.attach_session(id, session, config, tools, environment)
            .await
    }

    async fn attach_session(
        &self,
        id: SessionId,
        session: LoopSession,
        config: InitializedConfig,
        tools: SessionTools,
        environment: SessionEnvironment,
    ) -> Result<Arc<SessionEntry>, SdkError> {
        let title_guard = install_fallback_title(&session, FallbackTitleConfig::default());
        let approver = self
            .inner
            .approval
            .enabled
            .load(Ordering::Acquire)
            .then(|| self.inner.approval.clone() as Arc<dsh_shell::ShellApprover>);
        let questions = if id.as_str().starts_with(FLEET_RUN_PREFIX) {
            QuestionTransport::Fleet(Arc::clone(&self.inner.approval.fleet))
        } else if self.inner.user_questions.load(Ordering::Acquire) {
            QuestionTransport::Sdk(Arc::clone(&self.inner.peer_slot))
        } else {
            QuestionTransport::Unavailable
        };
        let native_children = !matches!(&tools, SessionTools::Research(_));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let ssh_for_children = match &environment {
            SessionEnvironment::Ssh(ssh) => Some(Arc::clone(ssh)),
            SessionEnvironment::Local => None,
        };
        let (prompt, working_directory) = match environment {
            SessionEnvironment::Local => {
                let origin = session.local_workspace().await?.origin;
                let workspace = Arc::new(
                    WorkspaceFiles::new(Path::new(&origin))
                        .map_err(|error| SdkError::validation(error.to_string()))?,
                );
                let prompt = SdkSystemPrompt::new_with_profile(
                    Arc::clone(&workspace),
                    approver,
                    self.inner.composition.attachments.clone(),
                    self.inner.fleet_prompt.as_ref(),
                )?
                .with_lsp(self.inner.composition.lsp.clone())
                .with_persistent_shell(self.inner.composition.persistent_shell.clone());
                #[cfg(target_os = "linux")]
                let prompt = prompt.with_local_ptc(self.inner.composition.local_ptc.clone());
                (prompt, WorkingDirectory::new(workspace))
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            SessionEnvironment::Ssh(ssh) => {
                ssh.check_step(&session.workspace().await?)?;
                (
                    SdkSystemPrompt::for_ssh(
                        Arc::clone(&ssh),
                        self.inner.composition.attachments.clone(),
                    )?,
                    WorkingDirectory::ssh(ssh),
                )
            }
        };
        let prompt = prompt
            .with_mcp(self.inner.composition.mcp.clone())
            .with_questions(QuestionTool::new(session.clone(), questions))
            .with_goals(!id.as_str().starts_with(FLEET_RUN_PREFIX))
            .with_session_tools(tools);
        let prompt = Arc::new(prompt);
        let mut agent_loop =
            AgentLoop::new(self.inner.composition.registry.clone(), prompt.clone())
                .with_attachments(self.inner.composition.attachments.clone())
                .with_compaction(self.inner.composition.compaction.clone());
        for provider in self.inner.composition.providers.values() {
            agent_loop = agent_loop.with_provider(Arc::clone(provider));
        }
        if let Some(hub) = &self.inner.hub {
            agent_loop = agent_loop.with_provider(hub.bind(session.clone()));
        }
        let agent = agent_loop
            .create(
                session.clone(),
                AgentOptions {
                    provider: Some(config.provider.clone()),
                    model: Some(config.model.clone()),
                    reasoning_effort: config.reasoning_effort.clone(),
                    max_tokens: config.max_tokens,
                },
            )
            .await?;
        agent
            .model()
            .select_route(ModelSelectionData {
                provider: config.provider,
                model: config.model,
                reasoning_effort: config.reasoning_effort,
            })
            .await?;
        let subagents = if native_children {
            let peers = Arc::clone(&self.inner.peer_slot);
            Some(
                Subagents::attach(
                    &agent,
                    agent_loop,
                    self.inner.composition.store.clone(),
                    self.inner.composition.attachments.clone(),
                    config.max_tokens,
                    SubagentHooks {
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        ssh: ssh_for_children,
                        lsp: self.inner.composition.lsp.clone(),
                        mcp: self.inner.composition.mcp.clone(),
                        persistent_shell: self.inner.composition.persistent_shell.clone(),
                        #[cfg(target_os = "linux")]
                        local_ptc: self.inner.composition.local_ptc.clone(),
                        notify: Some(Arc::new(move |method, params| {
                            if let Some(peer) = lock(&peers).as_ref() {
                                peer.notify(method, Some(params));
                            }
                        })),
                        fleet: id
                            .as_str()
                            .starts_with(FLEET_RUN_PREFIX)
                            .then(|| FleetChildRun {
                                prompt: self.inner.fleet_prompt.clone(),
                                hub: self.inner.hub.clone(),
                            }),
                    },
                )
                .await?,
            )
        } else {
            None
        };

        let failure: Arc<Mutex<Option<RecordedFailure>>> = Arc::new(Mutex::new(None));

        let orderer = Arc::new(Mutex::new(EventOrderer::new(session.len().await)));
        let event_guard = session.bus().on_fn({
            let peer_slot = Arc::clone(&self.inner.peer_slot);
            let failure = Arc::clone(&failure);
            let orderer = Arc::clone(&orderer);
            let session_id = id.clone();
            move |event| {
                let peer_slot = Arc::clone(&peer_slot);
                let failure = Arc::clone(&failure);
                let orderer = Arc::clone(&orderer);
                let session_id = session_id.clone();
                Box::pin(async move {
                    if matches!(event.kind, SessionEventKind::TurnEnd(_)) {
                        let mut failure = lock(&failure);
                        if let Some(record) = &*failure
                            && event.seq.0 >= record.at_seq
                        {
                            *failure = None;
                        }
                    }
                    let peer = lock(&peer_slot).clone();
                    if let Some(peer) = peer {
                        match serde_json::to_value(event) {
                            Ok(event_json) => {
                                let ready = lock(&orderer).push(event.seq.0, event_json);
                                for event_json in ready {
                                    peer.notify(
                                        method::SESSION_EVENT,
                                        Some(serde_json::json!({
                                            "sessionId": session_id.as_str(),
                                            "event": event_json,
                                        })),
                                    );
                                }
                            }
                            Err(error) => {
                                tracing::warn!("session event could not be serialized: {error}");
                            }
                        }
                    }
                    Ok(())
                })
            }
        });
        let status_guard = agent.channels().status.on_fn({
            let peer_slot = Arc::clone(&self.inner.peer_slot);
            let session_id = id.clone();
            move |event: &AgentStatusEvent| {
                let peer_slot = Arc::clone(&peer_slot);
                let session_id = session_id.clone();
                let status = match event.status {
                    AgentStatus::Idle => SessionStatus::Idle,
                    AgentStatus::Running => SessionStatus::Running,
                };
                Box::pin(async move {
                    let peer = lock(&peer_slot).clone();
                    if let Some(peer) = peer {
                        match serde_json::to_value(SessionStatusParams { session_id, status }) {
                            Ok(params) => peer.notify(method::SESSION_STATUS, Some(params)),
                            Err(error) => {
                                tracing::warn!("session.status could not be serialized: {error}");
                            }
                        }
                    }
                    Ok(())
                })
            }
        });
        let error_guard = agent.channels().error.on_fn({
            let failure = Arc::clone(&failure);
            let session = session.clone();
            move |event: &AgentErrorEvent| {
                let failure = Arc::clone(&failure);
                let session = session.clone();
                let error = event.error.clone();
                Box::pin(async move {
                    *lock(&failure) = Some(RecordedFailure {
                        error,
                        at_seq: session.len().await,
                    });
                    Ok(())
                })
            }
        });

        // The subscriptions are Send but not Sync (their unsubscribe closure
        // is FnOnce); a Mutex restores Sync. They are never accessed — only
        // kept alive until the entry drops.
        let guards: Vec<Box<dyn std::any::Any + Send + Sync>> = vec![
            Box::new(Mutex::new(title_guard)),
            Box::new(Mutex::new(event_guard)),
            Box::new(Mutex::new(status_guard)),
            Box::new(Mutex::new(error_guard)),
        ];
        if let Some(subagents) = &subagents {
            subagents.recover().await?;
        }
        Ok(Arc::new(SessionEntry {
            agent,
            session,
            goal_commands: tokio::sync::Mutex::new(()),
            prompt,
            subagents,
            failure,
            working_directory,
            _guards: guards,
        }))
    }
}

fn session_id_ok(session_id: Option<&str>) -> bool {
    session_id.is_some_and(|id| !id.is_empty())
}

fn require_ordinary_session(session_id: &str) -> Result<(), SdkError> {
    if session_id.starts_with(FLEET_RUN_PREFIX) {
        return Err(SdkError::validation(
            "Fleet run sessions require the Fleet run API",
        ));
    }
    Ok(())
}

/// Resolve the configured directory to an absolute lexical path
/// (`path.resolve`); relative input joins the process directory.
fn absolutize(cwd: &str) -> String {
    if Path::new(cwd).is_absolute() {
        resolve_path("/", cwd)
    } else {
        let base = std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".to_string());
        resolve_path(&base, cwd)
    }
}

/// Validate an explicit client time zone (`promptTimeZone` without process
/// sampling): `UTC` or a syntactic IANA `Area/Location` name. The port does
/// not canonicalize aliases (no ICU).
fn prompt_time_zone(value: &Value) -> Result<String, SdkError> {
    let zone = value.as_str().unwrap_or_default();
    if zone == "UTC" || is_iana_area_location(zone) {
        return Ok(zone.to_string());
    }
    Err(SdkError::validation(format!(
        "timeZone must be UTC or a valid IANA Area/Location name: {}",
        json_quote(zone)
    )))
}

fn is_iana_area_location(zone: &str) -> bool {
    let mut segments = zone.split('/');
    let area = segments.next().unwrap_or_default();
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+' | '.'))
    };
    area.chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic())
        && valid_segment(area)
        && segments.all(valid_segment)
        && zone.contains('/')
}

/// Validate the routing-relevant content block fields (`queryContent`).
fn query_content(value: Option<&Value>) -> Result<&[Value], SdkError> {
    let Some(values) = value.and_then(Value::as_array) else {
        return Err(SdkError::validation(
            "session/query requires a non-empty contentBlocks array",
        ));
    };
    if values.is_empty() {
        return Err(SdkError::validation(
            "session/query requires a non-empty contentBlocks array",
        ));
    }
    for value in values {
        let Some(object) = value.as_object() else {
            return Err(SdkError::validation(
                "SDK content blocks require a string type",
            ));
        };
        let Some(kind) = object.get("type").and_then(Value::as_str) else {
            return Err(SdkError::validation(
                "SDK content blocks require a string type",
            ));
        };
        if kind == "text" {
            let valid = object.get("text").is_some_and(Value::is_string)
                && object.keys().all(|key| key == "type" || key == "text");
            if !valid {
                return Err(SdkError::validation(
                    "SDK text blocks require only type and string text",
                ));
            }
            continue;
        }
        if kind == "image" && object.contains_key("data") {
            let data_ok = object.get("data").is_some_and(Value::is_string);
            let mime_ok = matches!(
                object.get("mimeType").and_then(Value::as_str),
                Some("image/png" | "image/jpeg" | "image/webp" | "image/gif")
            );
            let name_ok = object.get("name").is_none_or(Value::is_string);
            let keys_ok = object
                .keys()
                .all(|key| matches!(key.as_str(), "type" | "data" | "mimeType" | "name"));
            if !(data_ok && mime_ok && name_ok && keys_ok) {
                return Err(SdkError::validation(
                    "SDK encoded images require string data, a supported mimeType and an \
                     optional string name",
                ));
            }
            continue;
        }
        if kind == "image" && !object.get("attachment").is_some_and(Value::is_object) {
            return Err(SdkError::validation(
                "SDK image blocks require encoded data or a durable attachment reference",
            ));
        }
        // Other merge-extensible content keeps the prompt admission path.
    }
    let all_blank = values.iter().all(|block| {
        block.get("type").and_then(Value::as_str) == Some("text")
            && block
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.trim_matches(command_whitespace).is_empty())
    });
    if all_blank {
        return Err(SdkError::validation(
            "session/query requires non-blank text or non-text content",
        ));
    }
    Ok(values)
}
