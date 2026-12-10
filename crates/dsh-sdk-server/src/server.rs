//! The SDK server: JSON-RPC method handlers, session lifecycle, and the
//! notification wiring — the port of `HarnessSdkJsonRpcServer`
//! (`packages/sdk/server/src/server.ts`).
//!
//! Not ported (see the crate README): the Cordis service environment
//! (permission presets, commands, subagents, goals, attachments, user
//! questions), agent-registry liveness assertions, and schedule-triggered
//! session restoration. Sessions are created lazily on first use and live
//! until `shutdown`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use dsh_loop::driver::{Agent, AgentLoop, AgentOptions};
use dsh_loop::events::{AgentErrorEvent, AgentStatusEvent};
use dsh_loop::session::system_clock;
use dsh_loop::title::{FallbackTitleConfig, install_fallback_title};
use dsh_loop::{AgentStatus, LoopSession};
use dsh_protocol::events::{
    ApprovalPolicy, ApprovalPolicyData, PermissionPresetData, SandboxMode, SandboxModeData,
    SessionEventKind,
};
use dsh_protocol::ids::{MessageId, ReasoningEffortId, SessionId, TimestampMs};
use dsh_protocol::jsonrpc::{
    InitializeResult, ServerInfo, SessionPromptResult, SessionQueryResult, SessionStatus,
    SessionStatusParams, WorkingDirectoryResult, method,
};
use dsh_protocol::llm::LlmCallConfig;
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_protocol::session::{SessionHeader, SessionHeaderType, SessionOrigin};
use dsh_session::{CreateOptions, SessionError, SessionStore};
use dsh_tools::Registration;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::approval::{self, ApprovalBridge};
use crate::composition::SdkComposition;
use crate::error::SdkError;
use crate::prompt::{CwdRegistry, SdkSystemPrompt};
use crate::transport::{JsonRpcPeer, RequestHandler, spawn_line_writer};
use crate::working_directory::{WorkingDirectory, json_quote, resolve_path};

/// The wire-stable server name (`initialize` result).
pub const SERVER_NAME: &str = "deepseek-harness-sdk-runtime";
/// The wire-stable server version (`initialize` result).
pub const SERVER_VERSION: &str = "0.0.1";
/// `Number.MAX_SAFE_INTEGER`: the upper bound of a valid `maxTokens`.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
/// The permission preset every created session starts with.
const DEFAULT_PRESET: &str = "danger-full-access";

fn lock<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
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
#[derive(Default)]
struct EventOrderer {
    /// The first observed seq seeds the expectation (setup events precede
    /// the observer).
    next: Option<u64>,
    pending: std::collections::BTreeMap<u64, Value>,
}

impl EventOrderer {
    /// Buffer `event_json` (committed at `seq`) and return the events now
    /// ready to notify, in commit order.
    fn push(&mut self, seq: u64, event_json: Value) -> Vec<Value> {
        let mut next = *self.next.get_or_insert(seq);
        self.pending.insert(seq, event_json);
        let mut ready = Vec::new();
        while let Some((&first, _)) = self.pending.first_key_value() {
            if first != next {
                break;
            }
            let (_, event_json) = self.pending.pop_first().expect("first key exists");
            ready.push(event_json);
            next = first + 1;
        }
        self.next = Some(next);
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

/// The latest live failure not superseded by a committed terminal
/// (`SessionRecord.failure`; the live channel carries the flattened chain).
#[derive(Debug, Clone)]
struct RecordedFailure {
    error: String,
    at_seq: u64,
}

/// One owned session: the driving agent, its durable session, the live
/// failure record, the working directory, and the subscription guards.
struct SessionEntry {
    agent: Agent,
    session: LoopSession,
    failure: Arc<Mutex<Option<RecordedFailure>>>,
    working_directory: Arc<WorkingDirectory>,
    /// Keeps the bus/channel observers and the fallback title installer
    /// subscribed (dropping unsubscribes).
    _guards: Vec<Box<dyn std::any::Any + Send + Sync>>,
}

struct ServerInner {
    composition: SdkComposition,
    prompt: Arc<SdkSystemPrompt>,
    peer_slot: Arc<Mutex<Option<JsonRpcPeer>>>,
    config: Mutex<Option<InitializedConfig>>,
    approval_requests: Arc<AtomicBool>,
    #[allow(dead_code)] // Accepted at initialize; no producer exists in this port.
    user_questions: AtomicBool,
    shutting_down: AtomicBool,
    shutdown_lock: tokio::sync::Mutex<bool>,
    sessions: Arc<Mutex<HashMap<String, Arc<SessionEntry>>>>,
    create_lock: tokio::sync::Mutex<()>,
    approval_calls: Arc<Mutex<HashMap<String, SessionId>>>,
    cwd_registry: CwdRegistry,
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
        let peer_slot: Arc<Mutex<Option<JsonRpcPeer>>> = Arc::new(Mutex::new(None));
        let approval_calls: Arc<Mutex<HashMap<String, SessionId>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let approval_requests = Arc::new(AtomicBool::new(false));
        let sessions: Arc<Mutex<HashMap<String, Arc<SessionEntry>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let bridge = ApprovalBridge {
            enabled: Arc::clone(&approval_requests),
            peer_slot: Arc::clone(&peer_slot),
            calls: Arc::clone(&approval_calls),
            session_of: {
                let sessions = Arc::clone(&sessions);
                Arc::new(move |id: &str| lock(&sessions).get(id).map(|entry| entry.session.clone()))
            },
        };
        let approval_hook = approval::install(&composition.registry, bridge);
        let cwd_registry = CwdRegistry::default();
        let prompt = Arc::new(SdkSystemPrompt::new(Arc::clone(&cwd_registry)));
        Self {
            inner: Arc::new(ServerInner {
                composition,
                prompt,
                peer_slot,
                config: Mutex::new(None),
                approval_requests,
                user_questions: AtomicBool::new(false),
                shutting_down: AtomicBool::new(false),
                shutdown_lock: tokio::sync::Mutex::new(false),
                sessions,
                create_lock: tokio::sync::Mutex::new(()),
                approval_calls,
                cwd_registry,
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
        let cwd = absolutize(cwd);
        let Some(route) = self.inner.composition.providers.get(provider) else {
            return Err(SdkError::validation(format!(
                "no adapter registered for provider \"{provider}\""
            )));
        };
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
        route.prepare_call(&call, CancellationToken::new()).await?;
        let user_questions = params
            .get("capabilities")
            .and_then(Value::as_object)
            .and_then(|capabilities| capabilities.get("userQuestions"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        *lock(&self.inner.config) = Some(InitializedConfig {
            cwd,
            provider: provider.to_string(),
            model: model.to_string(),
            reasoning_effort: call.reasoning_effort.clone(),
            max_tokens: call.max_tokens,
        });
        self.inner.approval_requests.store(
            params
                .get("approvalRequests")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            Ordering::Release,
        );
        self.inner
            .user_questions
            .store(user_questions, Ordering::Release);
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
        // Inline base64 images need an attachment store; this composition has
        // none (durable attachment references pass through).
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("image")
                && block.get("data").is_some()
            {
                return Err(SdkError::validation(
                    "SDK image prompt requires an attachment store",
                ));
            }
        }
        let content: Vec<ContentBlock> = serde_json::from_value(Value::Array(blocks.clone()))
            .map_err(|error| {
                SdkError::validation(format!("SDK content blocks could not be read: {error}"))
            })?;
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

    /// Dispatch one query (`query`): a slash-command line would route to the
    /// commands service; this composition has none, so every query falls back
    /// to a prompt, as the TS server does without `commands`.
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
        query_content(params.get("contentBlocks"))?;
        let receipt = self.prompt(params).await?;
        json_result(&SessionQueryResult::Prompt {
            message_id: receipt.message_id,
        })
    }

    /// Restore a persisted session (`resume`). Session restoration is not
    /// ported (`dsh-loop` cannot refold a persisted log), so an existing
    /// session fails loudly after the full TS validation chain; the method
    /// never creates a replacement.
    async fn resume(
        &self,
        session_id: &str,
        permission_mode: Option<&str>,
    ) -> Result<Value, SdkError> {
        if !self.initialized() {
            return Err(SdkError::NotInitialized);
        }
        if self.is_shutting_down() {
            return Err(SdkError::ShuttingDown);
        }
        {
            let _creating = self.inner.create_lock.lock().await;
            if lock(&self.inner.sessions).contains_key(session_id) {
                return Err(SdkError::validation(format!(
                    "SDK session is already open or opening: {session_id}"
                )));
            }
        }
        if permission_mode.is_some() {
            return Err(SdkError::validation(
                "session/resume permissionMode requires the permission-presets service",
            ));
        }
        let snapshot = self
            .inner
            .composition
            .store
            .stat(&SessionId::new(session_id))
            .await?;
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
        Err(SdkError::validation(format!(
            "session/resume is not available in this port: dsh-loop does not restore persisted \
             sessions (session \"{session_id}\")"
        )))
    }

    /// Wait for an owned agent to settle (`wait`); a recorded live failure
    /// without a subsequent durable terminal rejects.
    async fn wait(&self, session_id: &str) -> Result<Value, SdkError> {
        if !self.initialized() {
            return Err(SdkError::NotInitialized);
        }
        let entry = lock(&self.inner.sessions).get(session_id).cloned();
        let Some(entry) = entry else {
            return Err(SdkError::validation(format!(
                "unknown SDK session: {session_id}"
            )));
        };
        loop {
            entry.agent.when_idle().await;
            let idle_len = entry.session.len().await;
            if entry.agent.status() == AgentStatus::Idle && entry.session.len().await == idle_len {
                break;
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
        let entries: Vec<Arc<SessionEntry>> = lock(&self.inner.sessions)
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        lock(&self.inner.approval_calls).clear();
        for entry in entries {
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
        if self.is_shutting_down() {
            return Err(SdkError::ShuttingDown);
        }
        if let Some(entry) = lock(&self.inner.sessions).get(session_id).cloned() {
            return Ok(entry);
        }
        let _creating = self.inner.create_lock.lock().await;
        if let Some(entry) = lock(&self.inner.sessions).get(session_id).cloned() {
            return Ok(entry);
        }
        let entry = self.create_session(session_id).await?;
        lock(&self.inner.sessions).insert(session_id.to_string(), Arc::clone(&entry));
        Ok(entry)
    }

    /// Create the session+agent pair (`agents.create`): durable header, the
    /// three setup events, the fallback title installer, the loop driver,
    /// and the notification observers.
    async fn create_session(&self, session_id: &str) -> Result<Arc<SessionEntry>, SdkError> {
        let config = lock(&self.inner.config)
            .clone()
            .ok_or(SdkError::NotInitialized)?;
        let id = SessionId::new(session_id);
        let header = SessionHeader {
            record_type: SessionHeaderType::Expected,
            version: dsh_session::CURRENT_FORMAT_VERSION,
            id: id.clone(),
            created_at: TimestampMs((system_clock())()),
            cwd: Some(config.cwd.clone()),
            parent_session: None,
            is_seeded: false,
            origin: None,
            delegation_depth: 0,
            agent_preset: None,
        };
        let handle = self
            .inner
            .composition
            .store
            .create(&header, CreateOptions::default())
            .await?;
        let session = LoopSession::from_handle(handle, system_clock());
        // Setup events precede the observers: the client reads them in the
        // durable log, not as notifications (golden parity).
        session
            .append(
                SessionEventKind::PermissionPreset(PermissionPresetData {
                    preset: DEFAULT_PRESET.to_string(),
                }),
                None,
                None,
            )
            .await?;
        session
            .append(
                SessionEventKind::SandboxMode(SandboxModeData {
                    mode: SandboxMode::DangerFullAccess,
                    source: None,
                }),
                None,
                None,
            )
            .await?;
        session
            .append(
                SessionEventKind::ApprovalPolicy(ApprovalPolicyData {
                    policy: ApprovalPolicy::Never,
                    source: None,
                }),
                None,
                None,
            )
            .await?;
        let title_guard = install_fallback_title(&session, FallbackTitleConfig::default());
        let mut agent_loop = AgentLoop::new(
            self.inner.composition.registry.clone(),
            self.inner.prompt.clone(),
        );
        for provider in self.inner.composition.providers.values() {
            agent_loop = agent_loop.with_provider(Arc::clone(provider));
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

        let failure: Arc<Mutex<Option<RecordedFailure>>> = Arc::new(Mutex::new(None));
        let working_directory = Arc::new(WorkingDirectory::new(config.cwd.clone()));

        let orderer = Arc::new(Mutex::new(EventOrderer::default()));
        let event_guard = session.bus().on_fn({
            let peer_slot = Arc::clone(&self.inner.peer_slot);
            let failure = Arc::clone(&failure);
            let calls = Arc::clone(&self.inner.approval_calls);
            let orderer = Arc::clone(&orderer);
            let session_id = id.clone();
            move |event| {
                let peer_slot = Arc::clone(&peer_slot);
                let failure = Arc::clone(&failure);
                let calls = Arc::clone(&calls);
                let orderer = Arc::clone(&orderer);
                let session_id = session_id.clone();
                Box::pin(async move {
                    match &event.kind {
                        SessionEventKind::TurnEnd(_) => {
                            let mut failure = lock(&failure);
                            if let Some(record) = &*failure
                                && event.seq.0 >= record.at_seq
                            {
                                *failure = None;
                            }
                        }
                        SessionEventKind::ToolCall(data) => {
                            lock(&calls)
                                .insert(data.call_id.as_str().to_string(), session_id.clone());
                        }
                        _ => {}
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

        lock(&self.inner.cwd_registry)
            .insert(session_id.to_string(), Arc::clone(&working_directory));
        // The subscriptions are Send but not Sync (their unsubscribe closure
        // is FnOnce); a Mutex restores Sync. They are never accessed — only
        // kept alive until the entry drops.
        let guards: Vec<Box<dyn std::any::Any + Send + Sync>> = vec![
            Box::new(Mutex::new(title_guard)),
            Box::new(Mutex::new(event_guard)),
            Box::new(Mutex::new(status_guard)),
            Box::new(Mutex::new(error_guard)),
        ];
        Ok(Arc::new(SessionEntry {
            agent,
            session,
            failure,
            working_directory,
            _guards: guards,
        }))
    }
}

fn session_id_ok(session_id: Option<&str>) -> bool {
    session_id.is_some_and(|id| !id.is_empty())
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
fn query_content(value: Option<&Value>) -> Result<(), SdkError> {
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
                .is_some_and(|text| text.trim().is_empty())
    });
    if all_blank {
        return Err(SdkError::validation(
            "session/query requires non-blank text or non-text content",
        ));
    }
    Ok(())
}
