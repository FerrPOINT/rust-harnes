//! Per-session working directories: the port of
//! `packages/session/working-directory` reduced to what the SDK server
//! composition needs (no `working-directory/access` waterfall, no tool
//! environment selection, no service disposal signal).
//!
//! Client-visible paths use lexical absolute spelling. Operations open
//! directories through the session's original workspace capability.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use dsh_fs::{FsError, FsTools};
use dsh_loop::driver::Agent;
use dsh_loop::{LoopSession, session::Workspace};
use dsh_protocol::events::{SessionEventKind, WorkspaceEnvironment, WorkspaceRootChangeData};
use dsh_protocol::ids::MessageId;
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_protocol::session::SessionRecord;
use dsh_session::SessionHandle;

use crate::error::SdkError;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod ssh;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use ssh::{SshProfile, SshWorkspace};

/// Fail before recovery opens a remote log through the local composition.
pub async fn validate_local_session(handle: &dyn SessionHandle) -> Result<(), SdkError> {
    validate_local_records(&handle.read(0, None).await?)
}

pub(crate) fn validate_local_records(records: &[SessionRecord]) -> Result<(), SdkError> {
    if records.iter().any(|record| {
        matches!(record,
            SessionRecord::Event(event) if matches!(&event.kind,
                SessionEventKind::WorkspaceRootChange(workspace) if workspace.environment.is_some()
            )
        )
    }) {
        return Err(SdkError::validation(
            "session requires a remote working environment",
        ));
    }
    Ok(())
}

/// `JSON.stringify` of one string (used verbatim in the TS message texts).
pub fn json_quote(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|error| {
        // Serializing a string never fails; keep the guard honest anyway.
        debug_assert!(false, "string serialization cannot fail: {error}");
        format!("\"{text}\"")
    })
}

/// Lexically normalize an absolute path: drop `.`, resolve `..` against
/// committed components (`..` at the root is dropped, as in Node).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve `path` against `base` the way `path.resolve(base, path)` does:
/// absolute input wins, relative input joins, then lexical normalization.
pub fn resolve_path(base: &str, path: &str) -> String {
    let candidate = Path::new(path);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        Path::new(base).join(candidate)
    };
    normalize(&joined).to_string_lossy().into_owned()
}

/// File access rooted at the directory originally granted to a session.
pub struct WorkspaceFiles {
    origin: PathBuf,
    tools: FsTools,
}

impl WorkspaceFiles {
    /// Original path granted to the session.
    pub(crate) fn origin(&self) -> &Path {
        &self.origin
    }

    pub(crate) fn file_tools(&self) -> &FsTools {
        &self.tools
    }

    /// Open the original workspace once for the lifetime of the agent.
    pub fn new(origin: &Path) -> Result<Self, FsError> {
        Ok(Self {
            origin: origin.to_owned(),
            tools: FsTools::new(origin)?,
        })
    }

    /// Physical workspace identity, independent of the client-visible spelling.
    pub fn canonical_root(&self) -> &Path {
        self.tools.workspace_policy().canonical_root()
    }

    /// Bind tools to a recorded working directory within the original workspace.
    pub fn at(&self, cwd: &str) -> Result<FsTools, FsError> {
        let relative =
            Path::new(cwd)
                .strip_prefix(&self.origin)
                .map_err(|_| FsError::OutsideRoot {
                    root: self.origin.display().to_string(),
                    path: cwd.to_string(),
                })?;
        self.tools.in_subdirectory(&relative.to_string_lossy())
    }
}

/// Serializes host directory operations for one session.
pub struct WorkingDirectory {
    changes: tokio::sync::Mutex<()>,
    owner: WorkspaceOwner,
}

enum WorkspaceOwner {
    Local(Arc<WorkspaceFiles>),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Ssh(Arc<SshWorkspace>),
}

impl WorkingDirectory {
    pub(crate) fn new(files: Arc<WorkspaceFiles>) -> Self {
        Self {
            changes: tokio::sync::Mutex::new(()),
            owner: WorkspaceOwner::Local(files),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn ssh(workspace: Arc<SshWorkspace>) -> Self {
        Self {
            changes: tokio::sync::Mutex::new(()),
            owner: WorkspaceOwner::Ssh(workspace),
        }
    }

    async fn resolve_directory(
        &self,
        workspace: &Workspace,
        path: &str,
        cwd: Option<&str>,
    ) -> Result<Option<String>, SdkError> {
        match &self.owner {
            WorkspaceOwner::Local(files) => {
                if workspace.environment.is_some() {
                    return Err(SdkError::validation(
                        "session requires a remote working environment",
                    ));
                }
                let directory =
                    cwd.map_or_else(|| path.to_owned(), |base| resolve_path(base, path));
                match files.at(&directory) {
                    Ok(_) => Ok(Some(directory)),
                    Err(FsError::NotFound { .. }) => Ok(None),
                    Err(error) => Err(SdkError::validation(error.to_string())),
                }
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            WorkspaceOwner::Ssh(ssh) => {
                ssh.check_step(workspace)?;
                ssh.directory(path, cwd).await
            }
        }
    }

    /// Read the effective directory, recovering a disappeared one to the
    /// original project (`ensure`). The committed session records the
    /// recovery.
    pub async fn ensure(&self, session: &LoopSession, agent: &Agent) -> Result<String, SdkError> {
        let _operation = self.changes.lock().await;
        let directory = session.workspace().await?;
        if self
            .resolve_directory(&directory, &directory.current, None)
            .await?
            .is_some()
        {
            return Ok(directory.current);
        }
        if self
            .resolve_directory(&directory, &directory.origin, None)
            .await?
            .is_none()
        {
            return Err(SdkError::validation(format!(
                "working-directory: directory does not exist: {}; the current working directory {} is also unavailable",
                json_quote(&directory.origin),
                json_quote(&directory.current)
            )));
        }
        Self::commit(
            session,
            agent,
            &directory.current,
            &directory.origin,
            directory.environment.as_ref(),
            true,
        )
        .await?;
        Ok(directory.origin)
    }

    /// Move the effective directory (`set`): `path` may be absolute or
    /// relative to the current directory; the target must be a directory.
    pub async fn set(
        &self,
        session: &LoopSession,
        agent: &Agent,
        path: &str,
    ) -> Result<String, SdkError> {
        if path.is_empty() {
            return Err(SdkError::validation(
                "working-directory: path must not be empty",
            ));
        }
        let _operation = self.changes.lock().await;
        let current = session.workspace().await?;
        let directory = self
            .resolve_directory(&current, path, Some(&current.current))
            .await?
            .ok_or_else(|| {
                SdkError::validation(format!(
                    "working-directory: directory does not exist: {}",
                    json_quote(path)
                ))
            })?;
        Self::commit(
            session,
            agent,
            &current.current,
            &directory,
            current.environment.as_ref(),
            false,
        )
        .await?;
        Ok(directory)
    }

    /// Commit a directory move and queue its model-visible transition notice
    /// (`commit`): the durable change precedes the notice, and a notice
    /// failure is warned, never fatal.
    async fn commit(
        session: &LoopSession,
        agent: &Agent,
        previous: &str,
        directory: &str,
        environment: Option<&WorkspaceEnvironment>,
        recovered: bool,
    ) -> Result<(), SdkError> {
        if previous == directory {
            return Ok(());
        }
        session
            .append(
                SessionEventKind::WorkspaceRootChange(WorkspaceRootChangeData {
                    cwd: directory.to_string(),
                    environment: environment.map(|env| WorkspaceEnvironment {
                        id: env.id.clone(),
                        cwd: directory.to_string(),
                    }),
                }),
                None,
                None,
            )
            .await?;
        let text = if recovered {
            format!(
                "The working directory {} is unavailable. The working directory is now {}.",
                json_quote(previous),
                json_quote(directory)
            )
        } else {
            format!(
                "The working directory changed from {} to {}.",
                json_quote(previous),
                json_quote(directory)
            )
        };
        let notice = UserMessage {
            role: UserRole::Expected,
            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
            content: vec![ContentBlock::Text { text }],
            source: MessageSource::Unknown(serde_json::json!({ "kind": "working-directory" })),
        };
        // Queued for the next step boundary without waking the driver.
        if let Err(error) = agent.inject(notice).await {
            tracing::warn!(
                "working-directory: committed {}, but could not queue its notice: {error}",
                json_quote(directory)
            );
        }
        Ok(())
    }
}
