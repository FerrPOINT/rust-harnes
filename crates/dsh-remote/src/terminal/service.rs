use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex};

use dsh_protocol::events::SandboxMode;
use dsh_protocol::terminal::{
    Page, SendResult, Signal, SignalResult, Snapshot, SpawnResult, Status,
};
use dsh_sandbox::diagnostics::classify_runner_failure;
use dsh_sandbox::local::{LocalSandboxConfig, LocalSandboxProvider};
use dsh_sandbox::{ConfinedSandboxMode, SandboxEnforcement, SandboxError, SandboxPolicy};
use dsh_tools::{CancelToken, ScopeId};
use rustix::fs::{Mode, OFlags};
use tokio::time::{Instant, timeout_at};

use super::pty::Pty;
use super::{TerminalError, TerminalFrame, TerminalOptions, lock};

/// Spawn inputs from the agent's committed workspace and permission policy.
pub struct OpenTerminal<'a> {
    pub backend: &'a str,
    pub name: Option<&'a str>,
    pub workspace: &'a Path,
    pub cwd: Option<&'a Path>,
    pub mode: SandboxMode,
}

#[derive(Default)]
struct Owner {
    closing: CancelToken,
    sessions: tokio::sync::Mutex<Vec<Session>>,
}

struct Session {
    id: String,
    name: Option<String>,
    mode: SandboxMode,
    pty: Arc<Pty>,
    published: bool,
}

impl Session {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            session_id: self.id.clone(),
            name: self.name.clone(),
            backend: "shell".into(),
            pid: self.pty.pid(),
            status: self.pty.status(),
        }
    }
}

/// One registry shared by a composition, fenced by exact agent scope.
pub struct TerminalService {
    owners: Mutex<HashMap<ScopeId, Arc<Owner>>>,
    options: TerminalOptions,
    sandbox: LocalSandboxProvider,
}

impl TerminalService {
    pub fn new(options: TerminalOptions) -> Result<Self, TerminalError> {
        if options.rows == 0
            || options.cols == 0
            || options.max_read_bytes == 0
            || options.scrollback_bytes == 0
            || options.timeout_ms == 0
            || options.idle_silence_ms == 0
            || options.dispose_grace_ms == 0
            || options.max_sessions == 0
        {
            return Err(TerminalError::Invalid("terminal bounds must be positive"));
        }
        let sandbox = LocalSandboxProvider::new(LocalSandboxConfig::default())
            .map_err(|error| TerminalError::Start(error.to_string()))?;
        Ok(Self {
            owners: Mutex::new(HashMap::new()),
            options,
            sandbox,
        })
    }

    pub fn attach(&self, agent: ScopeId) {
        lock(&self.owners).entry(agent).or_default();
    }

    pub async fn open(
        &self,
        agent: ScopeId,
        request: OpenTerminal<'_>,
        cancel: &CancelToken,
    ) -> Result<SpawnResult, TerminalError> {
        self.open_at(
            agent,
            request,
            Instant::now() + self.options.timeout(),
            cancel,
        )
        .await
    }

    pub async fn open_at(
        &self,
        agent: ScopeId,
        request: OpenTerminal<'_>,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<SpawnResult, TerminalError> {
        self.open_inner(agent, request, deadline, cancel, None)
            .await
    }

    /// The SSH helper supplies the working directory opened through its
    /// trusted workspace capability.
    pub(crate) async fn open_with_directory(
        &self,
        agent: ScopeId,
        request: OpenTerminal<'_>,
        directory: File,
        cancel: &CancelToken,
    ) -> Result<SpawnResult, TerminalError> {
        self.open_inner(
            agent,
            request,
            Instant::now() + self.options.timeout(),
            cancel,
            Some(directory),
        )
        .await
    }

    async fn open_inner(
        &self,
        agent: ScopeId,
        request: OpenTerminal<'_>,
        deadline: Instant,
        cancel: &CancelToken,
        directory: Option<File>,
    ) -> Result<SpawnResult, TerminalError> {
        if request.backend != "shell" {
            return Err(TerminalError::NoBackend(request.backend.to_owned()));
        }
        let owner = self.owner(agent)?;
        let mut sessions = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TerminalError::Cancelled),
            () = owner.closing.cancelled() => return Err(TerminalError::Cancelled),
            result = timeout_at(deadline, owner.sessions.lock()) => result.map_err(|_| TerminalError::Timeout)?,
        };
        if owner.closing.is_cancelled() || cancel.is_cancelled() {
            return Err(TerminalError::Cancelled);
        }
        if sessions.len() >= self.options.max_sessions {
            return Err(TerminalError::Capacity);
        }
        let name = request.name.map(str::trim).map(str::to_owned);
        if let Some(name) = &name {
            if name.is_empty() {
                return Err(TerminalError::Invalid("terminal name must not be blank"));
            }
            if sessions
                .iter()
                .any(|session| session.name.as_ref() == Some(name))
            {
                return Err(TerminalError::NameInUse(name.clone()));
            }
        }
        let workspace = request.workspace.canonicalize()?;
        let cwd = request
            .cwd
            .map_or_else(|| workspace.clone(), |path| workspace.join(path))
            .canonicalize()?;
        if !workspace.is_dir() || !cwd.is_dir() || !cwd.starts_with(&workspace) {
            return Err(TerminalError::OutsideWorkspace);
        }
        let directory = match directory {
            Some(directory) => directory,
            None => rustix::fs::open(
                &cwd,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )?
            .into(),
        };
        let shell = ["/usr/bin/bash", "--noprofile", "--norc", "-i"].map(str::to_owned);
        let confined = match request.mode {
            SandboxMode::DangerFullAccess => None,
            SandboxMode::ReadOnly => Some(ConfinedSandboxMode::ReadOnly),
            SandboxMode::WorkspaceWrite => Some(ConfinedSandboxMode::WorkspaceWrite),
        };
        let wrapped = if let Some(mode) = confined {
            // Bubblewrap applies the workspace grant and enters its root. This
            // fixed trampoline selects the requested subdirectory inside that grant.
            let argv = if cwd == workspace {
                shell.to_vec()
            } else {
                [
                    "/usr/bin/bash".to_owned(),
                    "--noprofile".to_owned(),
                    "--norc".to_owned(),
                    "-c".to_owned(),
                    "cd -- \"$1\" || exit; shift; exec \"$@\"".to_owned(),
                    "dsh-terminal".to_owned(),
                    cwd.to_string_lossy().into_owned(),
                ]
                .into_iter()
                .chain(shell.iter().cloned())
                .collect()
            };
            let policy = SandboxPolicy {
                mode,
                workspace_root: workspace.clone(),
                additional_writable_roots: None,
                session_id: None,
            };
            let run = tokio::select! {
                biased;
                () = owner.closing.cancelled() => return Err(TerminalError::Cancelled),
                () = cancel.cancelled() => return Err(TerminalError::Cancelled),
                result = timeout_at(deadline, self.sandbox.confine(&argv, &policy, Some(cancel))) =>
                    result.map_err(|_| TerminalError::Timeout)??,
            };
            if self.options.require_full_sandbox && run.enforcement != SandboxEnforcement::Full {
                return Err(SandboxError::unavailable(
                    mode,
                    Some("terminal requires full sandbox enforcement".into()),
                )
                .into());
            }
            Some(run)
        } else {
            None
        };
        if owner.closing.is_cancelled() || cancel.is_cancelled() {
            return Err(TerminalError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(TerminalError::Timeout);
        }
        let random = uuid::Uuid::new_v4().simple().to_string();
        let marker = format!("\x1eDSH-PROMPT-{random}\x1f");
        let pty = Arc::new(Pty::spawn(
            wrapped
                .as_ref()
                .map_or(shell.as_slice(), |run| run.argv.as_slice()),
            directory,
            &marker,
            &self.options,
        )?);
        // Keep ownership even when the caller drops the startup future.
        let index = sessions.len();
        sessions.push(Session {
            id: format!("terminal-{random}"),
            name,
            mode: request.mode,
            pty: pty.clone(),
            published: false,
        });
        let result = tokio::select! {
            biased;
            () = owner.closing.cancelled() => Err(TerminalError::Cancelled),
            result = pty.ready(&self.options, deadline, cancel) => result,
        };
        match result {
            Ok(motd) => {
                sessions[index].published = true;
                Ok(SpawnResult {
                    session: sessions[index].snapshot(),
                    motd,
                })
            }
            Err(error) => {
                let status = pty.status();
                pty.close(self.options.grace()).await?;
                sessions.remove(index);
                if let (
                    TerminalError::Start(detail),
                    Some(mode),
                    Some(run),
                    Status::Exited { exit_code, .. },
                ) = (&error, confined, wrapped, status)
                    && let Some(failure) =
                        classify_runner_failure(exit_code, detail, &run.runner_failure_rules)
                {
                    return Err(SandboxError::unavailable(mode, Some(failure.detail)).into());
                }
                Err(error)
            }
        }
    }

    pub async fn send(
        &self,
        agent: ScopeId,
        id: &str,
        text: &str,
        submit: bool,
        cancel: &CancelToken,
    ) -> Result<SendResult, TerminalError> {
        self.terminal(agent, id)
            .await?
            .send(text, submit, &self.options, cancel, None)
            .await
    }

    /// Wait for a complete command status record. Output silence is not completion.
    pub async fn send_frame(
        &self,
        agent: ScopeId,
        id: &str,
        frame: TerminalFrame<'_>,
        cancel: &CancelToken,
    ) -> Result<SendResult, TerminalError> {
        if frame.start_line.is_empty()
            || frame.start_line.contains('\n')
            || !frame.start_line.is_ascii()
        {
            return Err(TerminalError::Invalid(
                "start marker must be one nonempty ASCII line",
            ));
        }
        if !frame
            .status_prefix
            .strip_prefix('\n')
            .is_some_and(|suffix| !suffix.is_empty() && !suffix.contains('\n') && suffix.is_ascii())
        {
            return Err(TerminalError::Invalid(
                "status prefix must start on a fresh line",
            ));
        }
        self.terminal(agent, id)
            .await?
            .send(frame.text, true, &self.options, cancel, Some(frame))
            .await
    }

    pub async fn read(
        &self,
        agent: ScopeId,
        id: &str,
        offset: usize,
        count: usize,
    ) -> Result<Page, TerminalError> {
        Ok(self
            .terminal(agent, id)
            .await?
            .read(offset, count, self.options.max_read_bytes))
    }

    pub async fn resize(
        &self,
        agent: ScopeId,
        id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(), TerminalError> {
        self.terminal(agent, id).await?.resize(rows, cols)
    }

    pub async fn signal(
        &self,
        agent: ScopeId,
        id: &str,
        signal: Signal,
    ) -> Result<SignalResult, TerminalError> {
        self.terminal(agent, id).await?.signal(signal)
    }

    pub async fn list(&self, agent: ScopeId) -> Result<Vec<Snapshot>, TerminalError> {
        let owner = self.owner(agent)?;
        let sessions = owner.sessions.lock().await;
        Ok(sessions
            .iter()
            .filter(|session| session.published)
            .map(Session::snapshot)
            .collect())
    }

    pub async fn close(&self, agent: ScopeId, id: &str) -> Result<(), TerminalError> {
        let owner = self.owner(agent)?;
        let mut sessions = owner.sessions.lock().await;
        let Some(index) = sessions
            .iter()
            .position(|session| session.published && session.id == id)
        else {
            drop(sessions);
            return Err(self.missing(agent, id).await);
        };
        sessions[index].pty.close(self.options.grace()).await?;
        sessions.remove(index);
        Ok(())
    }

    /// Reject changes that would leave a terminal with a different policy.
    pub async fn check_mode(&self, agent: ScopeId, mode: SandboxMode) -> Result<(), TerminalError> {
        if self
            .owner(agent)?
            .sessions
            .lock()
            .await
            .iter()
            .any(|session| session.mode != mode)
        {
            return Err(TerminalError::Invalid(
                "close the owner's open terminals before changing sandbox mode",
            ));
        }
        Ok(())
    }

    pub async fn dispose(&self, agent: ScopeId) -> Result<(), TerminalError> {
        let Some(owner) = lock(&self.owners).get(&agent).cloned() else {
            return Ok(());
        };
        owner.closing.cancel();
        let mut sessions = owner.sessions.lock().await;
        let mut failure = None;
        let mut retained = Vec::new();
        for session in sessions.drain(..) {
            if let Err(error) = session.pty.close(self.options.grace()).await {
                failure.get_or_insert(error);
                retained.push(session);
            }
        }
        *sessions = retained;
        if let Some(error) = failure {
            return Err(error);
        }
        lock(&self.owners).remove(&agent);
        Ok(())
    }

    fn owner(&self, agent: ScopeId) -> Result<Arc<Owner>, TerminalError> {
        lock(&self.owners)
            .get(&agent)
            .filter(|owner| !owner.closing.is_cancelled())
            .cloned()
            .ok_or(TerminalError::OwnerClosed)
    }

    async fn terminal(&self, agent: ScopeId, id: &str) -> Result<Arc<Pty>, TerminalError> {
        let owner = self.owner(agent)?;
        let terminal = owner
            .sessions
            .lock()
            .await
            .iter()
            .find(|session| session.published && session.id == id)
            .map(|session| session.pty.clone());
        match terminal {
            Some(pty) => Ok(pty),
            None => Err(self.missing(agent, id).await),
        }
    }

    async fn missing(&self, agent: ScopeId, id: &str) -> TerminalError {
        let others: Vec<_> = lock(&self.owners)
            .iter()
            .filter(|(scope, _)| **scope != agent)
            .map(|(_, owner)| owner.clone())
            .collect();
        for owner in others {
            if owner
                .sessions
                .lock()
                .await
                .iter()
                .any(|session| session.published && session.id == id)
            {
                return TerminalError::ForeignSession(id.to_owned());
            }
        }
        TerminalError::NoSession(id.to_owned())
    }
}
