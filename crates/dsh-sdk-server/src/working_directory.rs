//! Per-session working directories: the port of
//! `packages/session/working-directory` reduced to what the SDK server
//! composition needs (no `working-directory/access` waterfall, no tool
//! environment selection, no service disposal signal).
//!
//! Paths are lexically normalized absolute paths, as `path.resolve` produces
//! them in TS; symlinks are not resolved (TS `fs.processPath` does not
//! canonicalize either).

use std::path::{Component, Path, PathBuf};

use dsh_loop::LoopSession;
use dsh_loop::driver::Agent;
use dsh_protocol::events::{SessionEventKind, WorkspaceRootChangeData};
use dsh_protocol::ids::MessageId;
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};

use crate::error::SdkError;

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

fn is_directory(path: &str) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

/// The owner of one session's directory state: the live directory and the
/// immutable origin recorded in the session header.
pub struct WorkingDirectory {
    /// Effective directory (follows `workspace-root/change`).
    current: std::sync::Mutex<String>,
    /// The header's original project directory.
    origin: String,
}

impl WorkingDirectory {
    /// A directory state starting at the session's origin directory.
    pub fn new(origin: String) -> Self {
        Self {
            current: std::sync::Mutex::new(origin.clone()),
            origin,
        }
    }

    /// The live directory (`get`, without filesystem I/O).
    pub fn current(&self) -> String {
        self.current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn move_to(&self, directory: &str) -> Option<String> {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *current == directory {
            return None;
        }
        let previous = std::mem::replace(&mut *current, directory.to_string());
        Some(previous)
    }

    /// Read the effective directory, recovering a disappeared one to the
    /// original project (`ensure`). The committed session records the
    /// recovery.
    pub async fn ensure(&self, session: &LoopSession, agent: &Agent) -> Result<String, SdkError> {
        let current = self.current();
        if is_directory(&current) {
            return Ok(current);
        }
        let original = self.origin.clone();
        if !is_directory(&original) {
            return Err(SdkError::validation(format!(
                "working-directory: directory does not exist: {}; the current working directory \
                 {} is also unavailable",
                json_quote(&original),
                json_quote(&current)
            )));
        }
        self.commit(session, agent, &original, true).await?;
        Ok(original)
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
        let directory = resolve_path(&self.current(), path);
        if !is_directory(&directory) {
            return Err(SdkError::validation(format!(
                "working-directory: directory does not exist: {}",
                json_quote(path)
            )));
        }
        self.commit(session, agent, &directory, false).await?;
        Ok(directory)
    }

    /// Commit a directory move and queue its model-visible transition notice
    /// (`commit`): the durable change precedes the notice, and a notice
    /// failure is warned, never fatal.
    async fn commit(
        &self,
        session: &LoopSession,
        agent: &Agent,
        directory: &str,
        recovered: bool,
    ) -> Result<(), SdkError> {
        let Some(previous) = self.move_to(directory) else {
            return Ok(());
        };
        session
            .append(
                SessionEventKind::WorkspaceRootChange(WorkspaceRootChangeData {
                    cwd: directory.to_string(),
                    environment: None,
                }),
                None,
                None,
            )
            .await?;
        let text = if recovered {
            format!(
                "The working directory {} is unavailable. The working directory is now {}.",
                json_quote(&previous),
                json_quote(directory)
            )
        } else {
            format!(
                "The working directory changed from {} to {}.",
                json_quote(&previous),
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
