//! Read-only code navigation through configured stdio language servers.

mod config;
mod instance;
mod render;
mod transport;

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dsh_fs::{FsError, FsTools};
use dsh_protocol::events::{SandboxMode, ToolError};
use dsh_protocol::llm::ToolSchema;
use dsh_protocol::lsp::{Query, QueryResult};
use dsh_protocol::message::ContentBlock;
use dsh_sandbox::SandboxError;
use dsh_sandbox::local::{LocalSandboxConfig, LocalSandboxProvider};
use dsh_tools::{
    CancelToken, Registration, RegistryError, ScopeId, Tool, ToolFailure, ToolRegistry,
    ToolRunContext,
};
use serde_json::{Map, Value, json};
use url::Url;

use config::{Limits, Routes};
pub use dsh_protocol::lsp::{LspConfig, ServerConfig};
use instance::Instance;

pub const GUIDANCE: &str = "Use grep/read for ordinary navigation. Use lsp for precise definitions, \
    implementations or references. Positions are one-based UTF-16 at the cursor. \
    findReferences includes the declaration.";

#[derive(Debug, thiserror::Error)]
pub enum LspError {
    #[error("lsp configuration: {0}")]
    Config(String),
    #[error("no configured language server handles {0}")]
    Unavailable(String),
    #[error("language server query requires the session workspace")]
    Workspace,
    #[error("source is outside the session workspace: {0}")]
    Outside(String),
    #[error("source exceeds the {0}-byte document limit")]
    DocumentTooLarge(usize),
    #[error("language server could not start: {0}")]
    Spawn(String),
    #[error("language server exited before answering")]
    Exited,
    #[error("language server I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("language server protocol: {0}")]
    Protocol(String),
    #[error("language server message exceeds the configured byte limit")]
    MessageTooLarge,
    #[error("language server response is malformed")]
    Malformed,
    #[error("language server requires an unsupported position encoding")]
    Encoding,
    #[error("language server does not support {0}")]
    Unsupported(&'static str),
    #[error("language server rejected the query: {0}")]
    Server(String),
    #[error("language server query timed out")]
    Timeout,
    #[error("language server query was cancelled")]
    Cancelled,
    #[error(transparent)]
    Fs(#[from] FsError),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
}

impl From<LspError> for ToolFailure {
    fn from(error: LspError) -> Self {
        let code = match error {
            LspError::Unavailable(_) => "LSP_UNAVAILABLE",
            LspError::Workspace => "LSP_WORKSPACE_REQUIRED",
            LspError::Outside(_) => "LSP_FILE_OUTSIDE_WORKSPACE",
            LspError::DocumentTooLarge(_) => "FS_TOO_LARGE",
            LspError::Spawn(_) | LspError::Config(_) => "LSP_SPAWN_FAILED",
            LspError::Exited | LspError::Io(_) => "LSP_SERVER_EXITED",
            LspError::Protocol(_) => "LSP_PROTOCOL_ERROR",
            LspError::MessageTooLarge => "LSP_MESSAGE_TOO_LARGE",
            LspError::Malformed => "LSP_MALFORMED_RESPONSE",
            LspError::Encoding => "LSP_UNSUPPORTED_ENCODING",
            LspError::Unsupported(_) => "LSP_UNSUPPORTED_OPERATION",
            LspError::Server(_) => "LSP_SERVER_ERROR",
            LspError::Timeout => "TOOL_TIMEOUT",
            LspError::Cancelled => return Self::aborted(),
            LspError::Fs(error) => return error.into(),
            LspError::Sandbox(error) => return error.into(),
        };
        let name = if matches!(error, LspError::DocumentTooLarge(_)) {
            "FsError"
        } else {
            "LspError"
        };
        Self::with_info(
            error.to_string(),
            ToolError {
                name: name.into(),
                code: code.into(),
                reason: None,
            },
        )
    }
}

#[derive(Eq, Hash, PartialEq)]
struct Key {
    agent: ScopeId,
    workspace: PathBuf,
    mode: SandboxMode,
    server: String,
}

type InstanceSlot = Arc<tokio::sync::Mutex<Option<Instance>>>;

/// Configured servers and session-owned connections shared by the composed profile.
pub struct LspTools {
    routes: Routes,
    limits: Limits,
    sandbox: LocalSandboxProvider,
    require_full_sandbox: bool,
    instances: Mutex<HashMap<Key, InstanceSlot>>,
}

impl std::fmt::Debug for LspTools {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("LspTools")
            .field("routes", &self.routes.len())
            .finish_non_exhaustive()
    }
}

impl LspTools {
    pub fn new(config: LspConfig) -> Result<Self, LspError> {
        Self::configured(config, false)
    }

    pub(crate) fn configured(
        config: LspConfig,
        require_full_sandbox: bool,
    ) -> Result<Self, LspError> {
        let (routes, limits) = config::resolve(config)?;
        let sandbox = LocalSandboxProvider::new(LocalSandboxConfig::default())
            .map_err(|error| LspError::Config(error.to_string()))?;
        Ok(Self {
            routes,
            limits,
            sandbox,
            require_full_sandbox,
            instances: Mutex::new(HashMap::new()),
        })
    }

    pub async fn register(
        self: &Arc<Self>,
        registry: &ToolRegistry,
        agent: ScopeId,
        files: Arc<FsTools>,
        workspace: &Path,
        mode: SandboxMode,
    ) -> Result<Registration, RegistryError> {
        let tool = self.bind(agent, files, workspace, mode).await;
        registry.register(Some(agent), Arc::new(tool))
    }

    pub(crate) async fn bind(
        self: &Arc<Self>,
        agent: ScopeId,
        files: Arc<FsTools>,
        workspace: &Path,
        mode: SandboxMode,
    ) -> LspTool {
        let physical = Path::new(files.workspace_policy().root_display());
        self.dispose(|key| key.agent == agent && (key.workspace != physical || key.mode != mode))
            .await;
        LspTool {
            tools: self.clone(),
            agent,
            files,
            workspace: workspace.to_owned(),
            mode,
            schema: lsp_schema(),
        }
    }

    /// Dispose connections before their owning session closes.
    pub async fn close(&self, agent: ScopeId) {
        self.dispose(|key| key.agent == agent).await;
    }

    async fn dispose(&self, select: impl Fn(&Key) -> bool) {
        let mut owned = Vec::new();
        lock(&self.instances).retain(|key, slot| {
            if select(key) {
                owned.push(slot.clone());
                false
            } else {
                true
            }
        });
        let mut stopping = tokio::task::JoinSet::new();
        for slot in owned {
            let Some(mut instance) = slot.lock().await.take() else {
                continue;
            };
            let deadline = self.limits.shutdown;
            stopping.spawn(async move {
                instance.shutdown(deadline).await;
            });
        }
        while stopping.join_next().await.is_some() {}
    }
}

pub(crate) fn lsp_schema() -> ToolSchema {
    let schema = json!({
        "type":"object","additionalProperties":false,
        "required":["operation","file_path","line","character"],
        "properties":{
            "operation":{"type":"string","enum":["goToDefinition","findReferences","goToImplementation","hover"]},
            "file_path":{"type":"string","description":"The workspace source file to query."},
            "line":{"type":"number","description":"One-based line of the cursor."},
            "character":{"type":"number","description":"One-based UTF-16 column of the cursor."}
        }
    });
    ToolSchema {
        name: "lsp".into(),
        description: "Query a language server for precise code navigation using one-based UTF-16 coordinates. findReferences includes the declaration.".into(),
        parameters: schema.as_object().cloned().unwrap_or_default(),
        defer_loading: None,
    }
}

pub(crate) struct LspTool {
    tools: Arc<LspTools>,
    agent: ScopeId,
    files: Arc<FsTools>,
    workspace: PathBuf,
    mode: SandboxMode,
    schema: ToolSchema,
}

#[async_trait]
impl Tool for LspTool {
    fn name(&self) -> &str {
        &self.schema.name
    }

    fn description(&self) -> &str {
        &self.schema.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.schema.parameters
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        if ctx.execution().agent() != Some(self.agent) {
            return Err(LspError::Workspace.into());
        }
        self.execute_query(args, ctx.cancel_token()).await
    }

    fn render(&self, _args: &Value, result: &Value) -> Vec<ContentBlock> {
        let text = render::format(result, &self.tools.limits);
        vec![ContentBlock::Text { text }]
    }
}

impl LspTool {
    pub(crate) async fn execute_query(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, ToolFailure> {
        let input: Query = serde_json::from_value(args.clone())
            .map_err(|error| dsh_fs::args_error(vec![error.to_string()]))?;
        if input.file_path.trim().is_empty() || input.line == 0 || input.character == 0 {
            return Err(dsh_fs::args_error(vec![
                "file_path must be non-blank and line and character must be positive integers"
                    .into(),
            ]));
        }
        let result = self.query(&input, cancel).await?;
        serde_json::to_value(result).map_err(|error| LspError::Protocol(error.to_string()).into())
    }

    async fn query(&self, input: &Query, cancel: &CancelToken) -> Result<QueryResult, LspError> {
        let limits = &self.tools.limits;
        let deadline = tokio::time::Instant::now() + limits.query;
        let extension = Path::new(&input.file_path)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| format!(".{}", ext.to_ascii_lowercase()));
        let (server, language) = extension
            .as_ref()
            .and_then(|ext| self.tools.routes.get(ext))
            .ok_or_else(|| {
                LspError::Unavailable(
                    extension.unwrap_or_else(|| "files without an extension".into()),
                )
            })?;
        let workspace = PathBuf::from(self.files.workspace_policy().root_display());
        let key = Key {
            agent: self.agent,
            mode: self.mode,
            workspace: workspace.clone(),
            server: server.id.clone(),
        };
        let slot = lock(&self.tools.instances).entry(key).or_default().clone();
        let mut slot = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LspError::Cancelled),
            acquired = tokio::time::timeout_at(deadline, slot.lock()) => acquired.map_err(|_| LspError::Timeout)?,
        };
        let answer = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(LspError::Cancelled),
            result = tokio::time::timeout_at(deadline, async {
                // Open the file at the head of the queue, before spawning a server.
                let document = read_document(self.files.clone(), self.workspace.clone(), input.file_path.clone(), limits.document).await?;
                let mut retries = 1;
                loop {
                    if slot.is_none() {
                        *slot = Some(Instance::start(
                            server, &document.workspace, self.mode,
                            &self.tools.sandbox, self.tools.require_full_sandbox, limits, cancel,
                        ).await?);
                    }
                    let instance = slot.as_mut().ok_or(LspError::Exited)?;
                    let result = instance.query(input, &document, language).await;
                    if matches!(result, Err(LspError::Exited | LspError::Io(_))) && retries > 0 {
                        retries -= 1;
                        if let Some(mut instance) = slot.take() {
                            instance.terminate().await;
                        }
                    } else {
                        return result;
                    }
                }
            }) => result.unwrap_or(Err(LspError::Timeout)),
        };
        if matches!(
            &answer,
            Err(LspError::Exited
                | LspError::Io(_)
                | LspError::Protocol(_)
                | LspError::MessageTooLarge
                | LspError::Cancelled
                | LspError::Timeout)
        ) && let Some(mut instance) = slot.take()
        {
            instance.terminate().await;
        }
        answer
    }
}

struct Document {
    workspace: PathBuf,
    uri: Url,
    text: String,
}

async fn read_document(
    files: Arc<FsTools>,
    cwd: PathBuf,
    request: String,
    cap: usize,
) -> Result<Document, LspError> {
    tokio::task::spawn_blocking(move || {
        let policy = files.workspace_policy();
        let target = policy.resolve(&request).map_err(|error| match error {
            FsError::OutsideRoot { .. } => LspError::Outside(request.clone()),
            other => other.into(),
        })?;
        // Ambient path resolution supplies the URI only. All bytes come from the directory capability.
        let workspace = cwd
            .canonicalize()
            .map_err(|source| FsError::from_io(&source, "read", policy.root_display()))?;
        if workspace != Path::new(policy.root_display()) {
            return Err(LspError::Workspace);
        }
        let physical = Path::new(&target.display)
            .canonicalize()
            .map_err(|source| FsError::from_io(&source, "read", &request))?;
        if !physical.starts_with(&workspace) {
            return Err(LspError::Outside(request));
        }
        let uri = Url::from_file_path(physical).map_err(|_| LspError::Malformed)?;
        let file = policy.open_regular(&target)?;
        let mut bytes = Vec::new();
        file.take(cap as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| FsError::from_io(&source, "read", &request))?;
        if bytes.len() > cap {
            return Err(LspError::DocumentTooLarge(cap));
        }
        let text = String::from_utf8(bytes).map_err(|_| FsError::NotText {
            verb: "read",
            path: request,
            reason: "invalid UTF-8 text",
        })?;
        Ok(Document {
            workspace,
            uri,
            text,
        })
    })
    .await
    .map_err(|error| LspError::Protocol(error.to_string()))?
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
