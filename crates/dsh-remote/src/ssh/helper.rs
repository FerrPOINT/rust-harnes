//! Native helper operations run against a verified workspace directory.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use dsh_fs::{FsError, FsTools, image_attachment_failure};
use dsh_protocol::events::SandboxMode;
use dsh_protocol::ssh::{
    Failure, FileToolCall, Frame, Hello, HelloRequest, MAX_FRAME_BYTES, MAX_LEASE_MS, MAX_PENDING,
    MIN_LEASE_MS, Platform, ReadImageRequest, ReadImageResult, ReadTextRequest, Request,
    ResolveRequest, SkillGet, SkillList, Target, ToolResult, VERSION,
};
#[cfg(target_os = "linux")]
use dsh_protocol::ssh::{MAX_TERMINAL_INPUT, MAX_TERMINAL_TIMEOUT_MS, TerminalOpen};
use dsh_protocol::{ids::ToolCallId, llm::ToolSchema, lsp::LspConfig};
use dsh_skill::{FileSystemSkillProvider, SkillError, SkillLookupOptions, SkillRegistry};
use dsh_tools::{
    CancelToken, ScopeId, Tool, ToolExecutionInput, ToolExecutionResult, ToolPipeline,
    ToolRegistry, project_tool_schema,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[cfg(target_os = "linux")]
use super::ControlSlot;
#[cfg(target_os = "linux")]
use super::process::Processes;
use super::{SSH_SKILL_PROVIDER, SshError, absolute, frame};
use crate::lsp::{LspTools, lsp_schema};

#[cfg(target_os = "linux")]
use crate::terminal::{
    OpenTerminal, TerminalError, TerminalFrame, TerminalOptions, TerminalService,
};

const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;

/// The launching process selects where the helper obtains its capability.
#[derive(Clone, Copy)]
pub enum WorkspaceRoot {
    Named,
    Inherited,
}

/// The launcher argument for the local entry point of the same helper.
pub const LOCAL_HELPER_ARG: &str = "--workspace-helper";

/// Run the dedicated stdio helper, before entering an async runtime.
///
/// # Safety
///
/// Invoke only in a freshly launched helper process that exclusively owns
/// its file descriptors and has not started any threads.
pub unsafe fn run_stdio(root: WorkspaceRoot) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    // SAFETY: the caller guarantees that the process exclusively owns fd 7.
    let control = unsafe { ControlSlot::reserve()? };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    #[cfg(target_os = "linux")]
    let executable = PathBuf::from("/proc/self/exe");
    #[cfg(target_os = "macos")]
    let executable = std::env::current_exe()?;
    let result = runtime.block_on(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut hangup = signal(SignalKind::hangup())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let signals = tokio::spawn(async move {
            tokio::select! {
                _ = hangup.recv() => {},
                _ = terminate.recv() => {},
                _ = interrupt.recv() => {},
            }
            cancel.cancel();
        });
        let result = serve(
            tokio::io::stdin(),
            tokio::io::stdout(),
            executable,
            root,
            stop,
            #[cfg(target_os = "linux")]
            control,
        )
        .await;
        signals.abort();
        result
    });
    // The blocking stdin reader may still be parked after lease expiry.
    runtime.shutdown_background();
    Ok(result?)
}

struct Workspace {
    fs: FsTools,
    image_reads: Arc<Semaphore>,
    skills: SkillRegistry,
    _skill_provider: dsh_skill::Registration,
    lease: Duration,
    hash: String,
    process_mode: Option<SandboxMode>,
    lsp: OnceLock<(Arc<LspTools>, ScopeId)>,
    #[cfg(target_os = "linux")]
    processes: Option<Arc<Processes>>,
    #[cfg(target_os = "linux")]
    terminal: Option<(TerminalService, ScopeId)>,
}

impl Workspace {
    fn open(
        request: HelloRequest,
        executable: &Path,
        root: WorkspaceRoot,
        #[cfg(target_os = "linux")] control: ControlSlot,
    ) -> Result<Self, SshError> {
        if request.protocol != VERSION {
            return Err(SshError::Protocol);
        }
        if !absolute(&request.workspace)
            || !(MIN_LEASE_MS..=MAX_LEASE_MS).contains(&request.lease_ms)
        {
            return Err(SshError::Config("invalid remote workspace or lease"));
        }
        let mut hasher = Sha256::new();
        std::io::copy(&mut File::open(executable)?, &mut hasher)?;
        let fs = match root {
            WorkspaceRoot::Named => FsTools::new(Path::new(&request.workspace)),
            WorkspaceRoot::Inherited => FsTools::from_current_dir(),
        }
        .map_err(|error| SshError::Remote(fs_error(error)))?;
        if matches!(root, WorkspaceRoot::Inherited)
            && fs.workspace_policy().canonical_root() != Path::new(&request.workspace)
        {
            return Err(SshError::Remote(refusal(
                "FS_OUTSIDE_ROOT",
                "inherited workspace changed",
            )));
        }
        #[cfg(not(target_os = "linux"))]
        if request.process_mode.is_some() {
            return Err(SshError::Remote(no_processes()));
        }
        #[cfg(target_os = "linux")]
        let processes = request
            .process_mode
            .map(|mode| {
                Processes::new(
                    mode,
                    fs.workspace_policy().canonical_root().to_path_buf(),
                    control,
                )
                .map(Arc::new)
            })
            .transpose()
            .map_err(SshError::Remote)?;
        #[cfg(target_os = "linux")]
        let terminal = request
            .process_mode
            .map(|_| {
                let service = TerminalService::new(TerminalOptions {
                    max_sessions: 8,
                    max_read_bytes: 128 * 1024,
                    scrollback_bytes: 512 * 1024,
                    require_full_sandbox: true,
                    ..TerminalOptions::default()
                })
                .map_err(terminal_failure)?;
                let scope = ToolRegistry::new()
                    .new_scope(None)
                    .map_err(|error| refusal("SSH_TERMINAL_SCOPE", &error.to_string()))?;
                service.attach(scope);
                Ok::<_, Failure>((service, scope))
            })
            .transpose()
            .map_err(SshError::Remote)?;
        let skills = SkillRegistry::new();
        let skill_provider = skills
            .register_provider(FileSystemSkillProvider::for_project(
                SSH_SKILL_PROVIDER,
                fs.shared_workspace_policy(),
                MAX_TEXT_BYTES,
            ))
            .map_err(|error| {
                SshError::Remote(refusal("SKILL_CONFIGURATION", &error.to_string()))
            })?;
        Ok(Self {
            fs,
            image_reads: Arc::new(Semaphore::new(2)),
            skills,
            _skill_provider: skill_provider,
            process_mode: request.process_mode,
            lsp: OnceLock::new(),
            #[cfg(target_os = "linux")]
            processes,
            #[cfg(target_os = "linux")]
            terminal,
            lease: Duration::from_millis(request.lease_ms),
            hash: format!("{:x}", hasher.finalize()),
        })
    }

    fn hello(&self) -> Result<Hello, SshError> {
        #[cfg(target_os = "linux")]
        let platform = Platform::Linux;
        #[cfg(target_os = "macos")]
        let platform = Platform::Darwin;
        Ok(Hello {
            protocol: VERSION,
            hash: self.hash.clone(),
            process_mode: self.process_mode,
            platform,
            workspace: self
                .fs
                .workspace_policy()
                .canonical_root()
                .to_str()
                .ok_or(SshError::Config("workspace path must be UTF-8"))?
                .to_owned(),
        })
    }

    fn relative(&self, path: &str, cwd: Option<&str>) -> Result<PathBuf, Failure> {
        if path.contains('\0') {
            return Err(refusal(
                "FS_INVALID_ARGUMENT",
                "a path must not contain NUL",
            ));
        }
        let root = self.fs.workspace_policy().canonical_root();
        let path = Path::new(path);
        let relative = if path.is_absolute() {
            path.strip_prefix(root)
                .map(Path::to_path_buf)
                .map_err(|_| outside())?
        } else if let Some(cwd) = cwd {
            if !absolute(cwd) {
                return Err(outside());
            }
            Path::new(cwd)
                .strip_prefix(root)
                .map_err(|_| outside())?
                .join(path)
        } else {
            path.to_path_buf()
        };
        let relative = if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &relative
        };
        // Do not collapse ".." before the remote filesystem interprets symlinks.
        self.fs
            .workspace_directory()
            .canonicalize(relative)
            .map_err(|error| {
                fs_error(FsError::from_io(
                    &error,
                    "resolve",
                    path.to_str().unwrap_or("."),
                ))
            })
    }

    fn workspace_path(&self, relative: &Path) -> PathBuf {
        let root = self.fs.workspace_policy().canonical_root();
        if relative == Path::new(".") {
            root.to_path_buf()
        } else {
            root.join(relative)
        }
    }

    fn resolve(&self, request: ResolveRequest) -> Result<Target, Failure> {
        let relative = self.relative(&request.path, request.cwd.as_deref())?;
        let path = self.workspace_path(&relative);
        let target_key = path
            .to_str()
            .ok_or_else(|| refusal("FS_INVALID_ARGUMENT", "path must be UTF-8"))?;
        Ok(Target {
            target_key: target_key.to_owned(),
            display_path: target_key.to_owned(),
        })
    }

    fn open_read(&self, path: &str, cwd: Option<&str>) -> Result<(File, String), Failure> {
        let relative = self.relative(path, cwd)?;
        let path = self.workspace_path(&relative);
        let absolute = path
            .to_str()
            .ok_or_else(|| refusal("FS_INVALID_ARGUMENT", "path must be UTF-8"))?;
        let target = self
            .fs
            .workspace_policy()
            .resolve(absolute)
            .map_err(fs_error)?;
        let file = self
            .fs
            .workspace_policy()
            .open_regular(&target)
            .map_err(fs_error)?;
        Ok((file, target.display))
    }

    fn read_text(&self, request: ReadTextRequest) -> Result<String, Failure> {
        if !absolute(&request.target.target_key) {
            return Err(outside());
        }
        let (file, display) = self.open_read(&request.target.target_key, None)?;
        let mut bytes = Vec::new();
        file.take(MAX_TEXT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| fs_error(FsError::from_io(&error, "read", &display)))?;
        if bytes.len() as u64 > MAX_TEXT_BYTES {
            return Err(refusal(
                "FS_TOO_LARGE",
                "whole-text transfer exceeds the helper limit",
            ));
        }
        String::from_utf8(bytes).map_err(|_| refusal("FS_NOT_TEXT", "file is not UTF-8 text"))
    }

    async fn read_image(
        self: Arc<Self>,
        request: ReadImageRequest,
        cancel: CancelToken,
    ) -> Result<Value, Failure> {
        if !absolute(&request.cwd) || !(1..=MAX_FRAME_BYTES).contains(&request.max_frame_bytes) {
            return Err(refusal(
                "FS_INVALID_ARGUMENT",
                "invalid image read scope or frame limit",
            ));
        }
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(refusal("ABORTED", "image read cancelled")),
            permit = self.image_reads.clone().acquire_owned() => {
                permit.map_err(|_| refusal("PROTOCOL", "image reader is unavailable"))?
            }
        };
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let (file, path) = self.open_read(&request.path, Some(&request.cwd))?;
            let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
            let (reference, bytes) = dsh_attachment::prepare_image(file, request.declared, name)
                .map_err(|error| {
                    let error = image_attachment_failure(&path, error);
                    let (name, code) = error.info.map_or_else(
                        || ("RemoteOperationError".to_owned(), None),
                        |info| (info.name, Some(info.code)),
                    );
                    Failure {
                        name,
                        code,
                        message: error.message,
                    }
                })?;
            let mut reply = ReadImageResult {
                path,
                reference,
                data: String::new(),
            };
            // Base64 introduces no escaped JSON characters. Measure the complete
            // frame with empty data, using an ID of the same serialized length.
            let header = Frame::Result {
                id: Uuid::nil(),
                value: encoded(&reply)?,
            };
            let header_bytes = serde_json::to_vec(&header)
                .map_err(|_| refusal("PROTOCOL", "image result is not JSON"))?
                .len();
            let data_bytes = base64::encoded_len(bytes.len(), true).unwrap_or(usize::MAX);
            if header_bytes.saturating_add(data_bytes) > request.max_frame_bytes {
                return Err(refusal(
                    "SSH_IMAGE_FRAME_LIMIT",
                    "normalized image exceeds the SSH frame limit",
                ));
            }
            reply.data = STANDARD.encode(bytes);
            encoded(reply)
        })
        .await
        .map_err(|_| refusal("PROTOCOL", "helper image read did not complete"))?
    }

    #[cfg(target_os = "linux")]
    fn working_directory(&self, path: &str) -> Result<(PathBuf, File), Failure> {
        if !absolute(path) {
            return Err(outside());
        }
        let relative = self.relative(path, None)?;
        let directory = self
            .fs
            .workspace_directory()
            .open_dir(&relative)
            .map_err(|error| fs_error(FsError::from_io(&error, "open cwd", path)))?;
        let physical = self.workspace_path(&relative);
        Ok((physical, directory.into_std_file()))
    }

    #[cfg(target_os = "linux")]
    async fn open_terminal(
        &self,
        request: TerminalOpen,
        cancel: &CancelToken,
    ) -> Result<Value, Failure> {
        let (terminal, scope) = self.terminal.as_ref().ok_or_else(no_terminals)?;
        let mode = self.process_mode.ok_or_else(no_terminals)?;
        if request
            .name
            .as_ref()
            .is_some_and(|name| name.len() > 128 || name.contains('\0'))
        {
            return Err(refusal("INVALID_ARGS", "invalid terminal name"));
        }
        let (cwd, directory) = self.working_directory(&request.cwd)?;
        let open = OpenTerminal {
            backend: "shell",
            name: request.name.as_deref(),
            workspace: self.fs.workspace_policy().canonical_root(),
            cwd: Some(&cwd),
            mode,
        };
        encoded(
            terminal
                .open_with_directory(*scope, open, directory, cancel)
                .await
                .map_err(terminal_failure)?,
        )
    }

    #[cfg(target_os = "linux")]
    async fn terminal_request(
        &self,
        request: Request,
        cancel: &CancelToken,
    ) -> Result<Value, Failure> {
        let (terminal, scope) = self.terminal.as_ref().ok_or_else(no_terminals)?;
        let scope = *scope;
        match request {
            Request::OpenTerminal(request) => self.open_terminal(request, cancel).await,
            Request::SendTerminal(request) => {
                terminal_input(&request.text)?;
                encoded(
                    terminal
                        .send(scope, &request.id, &request.text, request.submit, cancel)
                        .await
                        .map_err(terminal_failure)?,
                )
            }
            Request::SendTerminalFrame(request) => {
                terminal_input(&request.text)?;
                if !(1..=MAX_TERMINAL_TIMEOUT_MS).contains(&request.timeout_ms)
                    || request.start_line.len() > 128
                    || request.status_prefix.len() > 128
                {
                    return Err(refusal(
                        "INVALID_ARGS",
                        "invalid terminal frame deadline or markers",
                    ));
                }
                encoded(
                    terminal
                        .send_frame(
                            scope,
                            &request.id,
                            TerminalFrame {
                                text: &request.text,
                                start_line: &request.start_line,
                                status_prefix: &request.status_prefix,
                                deadline: Instant::now()
                                    + Duration::from_millis(u64::from(request.timeout_ms)),
                            },
                            cancel,
                        )
                        .await
                        .map_err(terminal_failure)?,
                )
            }
            Request::ReadTerminal(request) => encoded(
                terminal
                    .read(scope, &request.id, request.offset, request.count)
                    .await
                    .map_err(terminal_failure)?,
            ),
            Request::ResizeTerminal(request) => {
                terminal
                    .resize(scope, &request.id, request.rows, request.cols)
                    .await
                    .map_err(terminal_failure)?;
                Ok(Value::Null)
            }
            Request::SignalTerminal(request) => encoded(
                terminal
                    .signal(scope, &request.id, request.signal)
                    .await
                    .map_err(terminal_failure)?,
            ),
            Request::ListTerminals(_) => {
                encoded(terminal.list(scope).await.map_err(terminal_failure)?)
            }
            Request::CloseTerminal(request) => {
                terminal
                    .close(scope, &request.id)
                    .await
                    .map_err(terminal_failure)?;
                Ok(Value::Null)
            }
            _ => Err(refusal("PROTOCOL", "unexpected terminal operation")),
        }
    }

    fn resolve_directory(&self, request: ResolveRequest) -> Result<Target, Failure> {
        let target = self.resolve(request)?;
        self.files_at(&target.target_key)?;
        Ok(target)
    }

    fn files_at(&self, cwd: &str) -> Result<FsTools, Failure> {
        if !absolute(cwd) {
            return Err(outside());
        }
        let path = self.relative(cwd, None)?;
        let relative = path
            .to_str()
            .ok_or_else(|| refusal("FS_INVALID_ARGUMENT", "path must be UTF-8"))?;
        self.fs.in_subdirectory(relative).map_err(fs_error)
    }

    fn skill_lookup(&self, cwd: String) -> Result<SkillLookupOptions, Failure> {
        if !absolute(&cwd) {
            return Err(outside());
        }
        let target = self.resolve_directory(ResolveRequest {
            path: cwd,
            cwd: None,
        })?;
        Ok(SkillLookupOptions {
            cwd: Some(target.target_key.into()),
        })
    }

    fn writable_files(&self) -> bool {
        matches!(
            self.process_mode,
            Some(SandboxMode::WorkspaceWrite | SandboxMode::DangerFullAccess)
        )
    }

    fn configure_lsp(&self, config: LspConfig) -> Result<ToolSchema, Failure> {
        if self.process_mode.is_none() {
            return Err(no_processes());
        }
        let tools = LspTools::configured(config, true)
            .map_err(|error| refusal("LSP_CONFIGURATION", &error.to_string()))?;
        let scope = ToolRegistry::new()
            .new_scope(None)
            .map_err(|error| refusal("LSP_CONFIGURATION", &error.to_string()))?;
        self.lsp.set((Arc::new(tools), scope)).map_err(|_| {
            refusal(
                "LSP_CONFIGURATION",
                "language servers are already configured for this connection",
            )
        })?;
        Ok(lsp_schema())
    }

    async fn invoke_lsp(
        &self,
        request: dsh_protocol::ssh::LspCall,
        cancel: &CancelToken,
    ) -> Result<ToolResult, Failure> {
        let (tools, scope) = self.lsp.get().ok_or_else(|| {
            refusal(
                "LSP_UNAVAILABLE",
                "language servers are not configured for this connection",
            )
        })?;
        let mode = self.process_mode.ok_or_else(no_processes)?;
        let files = Arc::new(self.files_at(&request.cwd)?);
        let workspace = files.workspace_policy().canonical_root().to_owned();
        let tool = tools.bind(*scope, files, &workspace, mode).await;
        Ok(match tool.execute_query(&request.arguments, cancel).await {
            Ok(value) => ToolResult::Success {
                content: tool.render(&request.arguments, &value),
                value,
                meta: None,
            },
            Err(error) => ToolResult::Failure {
                message: error.message,
                error: error.info,
            },
        })
    }

    fn file_tools(&self) -> Result<Vec<ToolSchema>, Failure> {
        let registry = ToolRegistry::new();
        let _registrations = self
            .fs
            .register_with_access(&registry, None, self.writable_files())
            .map_err(|error| refusal("SSH_FILE_TOOLS", &error.to_string()))?;
        let tools = registry
            .get_all(None)
            .map_err(|error| refusal("SSH_FILE_TOOLS", &error.to_string()))?;
        Ok(tools
            .iter()
            .map(|tool| project_tool_schema(tool.as_ref()))
            .collect())
    }

    async fn invoke_file_tool(
        &self,
        request: FileToolCall,
        cancel: CancelToken,
    ) -> Result<ToolResult, Failure> {
        let files = self.files_at(&request.cwd)?;
        let registry = ToolRegistry::new();
        let _registrations = files
            .register_with_access(&registry, None, self.writable_files())
            .map_err(|error| refusal("SSH_FILE_TOOLS", &error.to_string()))?;
        let mut input = ToolExecutionInput::new(
            ToolCallId::new(Uuid::new_v4().to_string()),
            request.name,
            request.arguments,
        );
        input.cancel = cancel;
        Ok(match ToolPipeline::new(&registry).run(input).await {
            ToolExecutionResult::Success(result) => ToolResult::Success {
                value: result.value,
                content: result.content,
                meta: result.meta,
            },
            ToolExecutionResult::Failure(result) => ToolResult::Failure {
                message: result.error.message,
                error: result.error.info,
            },
        })
    }

    async fn dispatch(
        self: Arc<Self>,
        request: Request,
        cancel: CancelToken,
    ) -> Result<Value, Failure> {
        match request {
            Request::FileTools(_) => encoded(self.file_tools()?),
            Request::ConfigureLsp(config) => encoded(self.configure_lsp(config)?),
            Request::InvokeLsp(request) => encoded(self.invoke_lsp(request, &cancel).await?),
            Request::ListSkills(SkillList { cwd }) => {
                let lookup = self.skill_lookup(cwd)?;
                encoded(self.skills.snapshot(&lookup).await.map_err(skill_failure)?)
            }
            Request::GetSkill(SkillGet { cwd, name }) => {
                let lookup = self.skill_lookup(cwd)?;
                encoded(
                    self.skills
                        .get(&name, &lookup)
                        .await
                        .map_err(skill_failure)?,
                )
            }
            Request::InvokeFileTool(request) => {
                encoded(self.invoke_file_tool(request, cancel).await?)
            }
            Request::ReadImage(request) => self.read_image(request, cancel).await,
            Request::Resolve(_) | Request::ReadText(_) | Request::ResolveDirectory(_) => {
                tokio::task::spawn_blocking(move || match request {
                    Request::Resolve(request) => self.resolve(request).and_then(encoded),
                    Request::ReadText(request) => self.read_text(request).and_then(encoded),
                    Request::ResolveDirectory(request) => {
                        self.resolve_directory(request).and_then(encoded)
                    }
                    _ => unreachable!("only filesystem operations are dispatched here"),
                })
                .await
                .map_err(|_| refusal("PROTOCOL", "helper operation did not complete"))?
            }
            #[cfg(target_os = "linux")]
            Request::PrepareProcess(request) => {
                let processes = self.processes.as_ref().ok_or_else(no_processes)?;
                let (physical, directory) = self.working_directory(&request.cwd)?;
                encoded(processes.prepare(request, directory, physical)?)
            }
            #[cfg(target_os = "linux")]
            Request::StartProcess(request) => encoded(
                self.processes
                    .as_ref()
                    .ok_or_else(no_processes)?
                    .start(request.id)
                    .await?,
            ),
            #[cfg(target_os = "linux")]
            Request::WriteProcessInput(request) => encoded(
                self.processes
                    .as_ref()
                    .ok_or_else(no_processes)?
                    .write_input(request)
                    .await?,
            ),
            #[cfg(target_os = "linux")]
            Request::ReadProcessOutput(request) => encoded(
                self.processes
                    .as_ref()
                    .ok_or_else(no_processes)?
                    .read_output(request)
                    .await?,
            ),
            #[cfg(target_os = "linux")]
            Request::ProcessDone(request) => {
                let result = self
                    .processes
                    .as_ref()
                    .ok_or_else(no_processes)?
                    .result(request.id)
                    .await?;
                encoded(result.as_ref().as_ref().map_err(Clone::clone)?)
            }
            #[cfg(target_os = "linux")]
            Request::TerminateProcess(request) => {
                self.processes
                    .as_ref()
                    .ok_or_else(no_processes)?
                    .terminate(request.id)
                    .await?;
                Ok(Value::Null)
            }
            #[cfg(not(target_os = "linux"))]
            Request::PrepareProcess(_)
            | Request::StartProcess(_)
            | Request::WriteProcessInput(_)
            | Request::ReadProcessOutput(_)
            | Request::ProcessDone(_)
            | Request::TerminateProcess(_) => Err(no_processes()),
            request @ (Request::OpenTerminal(_)
            | Request::SendTerminal(_)
            | Request::SendTerminalFrame(_)
            | Request::ReadTerminal(_)
            | Request::ResizeTerminal(_)
            | Request::SignalTerminal(_)
            | Request::ListTerminals(_)
            | Request::CloseTerminal(_)) => {
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (request, cancel);
                    Err(no_terminals())
                }
                #[cfg(target_os = "linux")]
                {
                    self.terminal_request(request, &cancel).await
                }
            }
            _ => Err(refusal("PROTOCOL", "unexpected helper operation")),
        }
    }

    async fn shutdown(&self) -> Result<(), Failure> {
        let lsp = async {
            if let Some((lsp, scope)) = self.lsp.get() {
                lsp.close(*scope).await;
            }
        };
        #[cfg(target_os = "linux")]
        {
            let processes = async {
                if let Some(processes) = &self.processes {
                    processes.shutdown().await?;
                }
                Ok::<_, Failure>(())
            };
            let terminals = async {
                if let Some((terminal, scope)) = &self.terminal {
                    terminal.dispose(*scope).await.map_err(terminal_failure)?;
                }
                Ok::<_, Failure>(())
            };
            let (processes, terminals, ()) = tokio::join!(processes, terminals, lsp);
            processes?;
            terminals?;
        }
        #[cfg(not(target_os = "linux"))]
        lsp.await;
        Ok(())
    }
}

fn no_terminals() -> Failure {
    refusal(
        "SSH_TERMINALS_UNAVAILABLE",
        "terminal execution is unavailable on this connection",
    )
}

#[cfg(target_os = "linux")]
fn terminal_input(text: &str) -> Result<(), Failure> {
    if text.len() > MAX_TERMINAL_INPUT {
        return Err(refusal(
            "INVALID_ARGS",
            "terminal input exceeds the helper limit",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn terminal_failure(error: TerminalError) -> Failure {
    refusal(error.code(), &error.to_string())
}

fn no_processes() -> Failure {
    refusal(
        "SSH_PROCESSES_UNAVAILABLE",
        "process execution is unavailable on this connection",
    )
}

pub(super) fn refusal(code: &str, message: &str) -> Failure {
    Failure {
        name: "RemoteOperationError".into(),
        message: message.into(),
        code: Some(code.into()),
    }
}

fn outside() -> Failure {
    refusal(
        "FS_OUTSIDE_ROOT",
        "path is outside the configured remote workspace",
    )
}

fn skill_failure(error: SkillError) -> Failure {
    Failure {
        name: dsh_skill::SKILL_ERROR_NAME.into(),
        code: Some(error.code().as_str().into()),
        message: error.to_string(),
    }
}

fn fs_error(error: FsError) -> Failure {
    refusal(error.code(), &error.to_string())
}

fn encoded<T: Serialize>(value: T) -> Result<Value, Failure> {
    serde_json::to_value(value).map_err(|_| refusal("PROTOCOL", "helper result is not JSON"))
}

/// Serve authenticated stdio until close, cancellation, EOF, or lease expiry.
/// The executable digest is calculated from this process's installed image.
pub async fn serve<R, W>(
    mut input: R,
    mut output: W,
    executable: PathBuf,
    root: WorkspaceRoot,
    stop: CancellationToken,
    #[cfg(target_os = "linux")] control: ControlSlot,
) -> Result<(), SshError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (writer, mut inbox) = mpsc::channel(2);
    let read = tokio::spawn(async move {
        loop {
            let frame = frame::receive(&mut input, MAX_FRAME_BYTES).await;
            let terminal = !matches!(frame, Ok(Some(_)));
            if writer.send(frame).await.is_err() || terminal {
                break;
            }
        }
    });
    let outcome = serve_inbox(
        &mut inbox,
        &mut output,
        executable,
        root,
        stop,
        #[cfg(target_os = "linux")]
        control,
    )
    .await;
    read.abort();
    let _ = read.await;
    outcome
}

async fn serve_inbox<W: AsyncWrite + Unpin>(
    inbox: &mut mpsc::Receiver<Result<Option<Frame>, SshError>>,
    output: &mut W,
    executable: PathBuf,
    root: WorkspaceRoot,
    stop: CancellationToken,
    #[cfg(target_os = "linux")] control: ControlSlot,
) -> Result<(), SshError> {
    let first = tokio::select! {
        _ = stop.cancelled() => return Ok(()),
        result = tokio::time::timeout(Duration::from_secs(30), inbox.recv()) => {
            result.map_err(|_| SshError::Deadline)?.unwrap_or(Ok(None))?
        }
    };
    let Some(Frame::Request {
        id,
        request: Request::Hello(hello),
    }) = first
    else {
        return Err(SshError::Protocol);
    };
    let opened = tokio::task::spawn_blocking(move || {
        Workspace::open(
            hello,
            &executable,
            root,
            #[cfg(target_os = "linux")]
            control,
        )
    })
    .await
    .map_err(|_| SshError::Protocol)?;
    let workspace = match opened {
        Ok(workspace) => Arc::new(workspace),
        Err(SshError::Remote(error)) => {
            frame::send(output, &Frame::Error { id, error }, MAX_FRAME_BYTES).await?;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let mut lease = Instant::now() + workspace.lease;
    let frame = Frame::Result {
        id,
        value: serde_json::to_value(workspace.hello()?)?,
    };
    timeout_at(lease, frame::send(output, &frame, MAX_FRAME_BYTES))
        .await
        .map_err(|_| SshError::Deadline)??;
    let outcome = serve_requests(inbox, output, &workspace, &mut lease, stop).await;
    let cleanup = workspace.shutdown().await;
    match outcome? {
        Some(id) => {
            let frame = match cleanup {
                Ok(()) => Frame::Result {
                    id,
                    value: Value::Null,
                },
                Err(error) => Frame::Error { id, error },
            };
            tokio::time::timeout(
                workspace.lease,
                frame::send(output, &frame, MAX_FRAME_BYTES),
            )
            .await
            .map_err(|_| SshError::Deadline)??;
            Ok(())
        }
        None => cleanup.map_err(SshError::Remote),
    }
}

struct ActiveRequest {
    abort: AbortHandle,
    cancel: Option<CancelToken>,
}

async fn serve_requests<W: AsyncWrite + Unpin>(
    inbox: &mut mpsc::Receiver<Result<Option<Frame>, SshError>>,
    output: &mut W,
    workspace: &Arc<Workspace>,
    lease: &mut Instant,
    stop: CancellationToken,
) -> Result<Option<Uuid>, SshError> {
    let mut active = HashMap::<Uuid, ActiveRequest>::new();
    let mut tasks = JoinSet::new();
    loop {
        let reply = tokio::select! {
            _ = stop.cancelled() => break,
            _ = tokio::time::sleep_until(*lease) => break,
            next = inbox.recv() => {
                match next.unwrap_or(Ok(None))? {
                    None => break,
                    Some(Frame::Request { id, request: Request::Heartbeat(_) }) => {
                        *lease = Instant::now() + workspace.lease;
                        Some(Frame::Result { id, value: Value::Null })
                    }
                    Some(Frame::Request { id, request: Request::Close(_) }) => {
                        return Ok(Some(id));
                    }
                    Some(Frame::Request { id, request }) => {
                        let capacity = MAX_PENDING + usize::from(matches!(
                            request, Request::TerminateProcess(_) | Request::SignalTerminal(_) | Request::CloseTerminal(_)
                        ));
                        if active.contains_key(&id) || active.len() >= capacity {
                            return Err(SshError::Protocol);
                        }
                        let workspace = Arc::clone(workspace);
                        let cancellation = CancelToken::new();
                        let cancel = matches!(request,
                            Request::OpenTerminal(_) | Request::SendTerminal(_) | Request::SendTerminalFrame(_) | Request::InvokeFileTool(_) | Request::InvokeLsp(_) | Request::ReadImage(_)
                        ).then(|| cancellation.clone());
                        let abort = tasks.spawn(async move { (id, workspace.dispatch(request, cancellation).await) });
                        active.insert(id, ActiveRequest { abort, cancel });
                        None
                    }
                    Some(Frame::Cancel { id }) => {
                        if let Some(cancel) = active.get(&id).and_then(|task| task.cancel.as_ref()) {
                            cancel.cancel();
                        } else if let Some(task) = active.remove(&id) {
                            task.abort.abort();
                        }
                        None
                    }
                    Some(_) => return Err(SshError::Protocol),
                }
            }
            finished = tasks.join_next(), if !tasks.is_empty() => {
                match finished {
                    Some(Ok((id, outcome))) if active.remove(&id).is_some_and(|task| !task.cancel.is_some_and(|token| token.is_cancelled())) => {
                        Some(match outcome {
                            Ok(value) => Frame::Result { id, value },
                            Err(error) => Frame::Error { id, error },
                        })
                    }
                    _ => None,
                }
            }
        };
        if let Some(reply) = reply {
            timeout_at(*lease, frame::send(output, &reply, MAX_FRAME_BYTES))
                .await
                .map_err(|_| SshError::Deadline)??;
        }
    }
    Ok(None)
}
