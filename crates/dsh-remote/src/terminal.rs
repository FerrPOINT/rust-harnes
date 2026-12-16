//! Owner-scoped terminals. The Linux backend uses a private kernel PTY.

#[cfg(target_os = "linux")]
mod input;
#[cfg(target_os = "linux")]
mod pty;
#[cfg(target_os = "linux")]
mod screen;
#[cfg(target_os = "linux")]
mod service;

use dsh_sandbox::SandboxError;

#[cfg(target_os = "linux")]
pub use service::{OpenTerminal, TerminalService};

/// One submitted shell line with a private status record at the end.
pub struct TerminalFrame<'a> {
    pub text: &'a str,
    pub start_line: &'a str,
    pub status_prefix: &'a str,
    pub deadline: tokio::time::Instant,
}

/// Backend and registry failures with stable machine-routable identities.
#[derive(Debug, thiserror::Error)]
pub enum TerminalError {
    #[error("no PTY backend registered for {0:?}")]
    NoBackend(String),
    #[error("terminal owner is no longer live")]
    OwnerClosed,
    #[error("terminal {0:?} does not exist")]
    NoSession(String),
    #[error("terminal {0:?} belongs to another agent")]
    ForeignSession(String),
    #[error("terminal name {0:?} is already in use for this owner")]
    NameInUse(String),
    #[error("terminal capacity reached for this owner")]
    Capacity,
    #[error("terminal already has an active send")]
    SendActive,
    #[error("terminal is closed or has exited")]
    Exited,
    #[error("terminal spawn or send was cancelled")]
    Cancelled,
    #[error("terminal operation timed out")]
    Timeout,
    #[error("could not identify the terminal's foreground process group")]
    Foreground,
    #[error("cannot send SIGKILL to the terminal shell; close the terminal instead")]
    ShellKill,
    #[error("terminal did not release its processes before the cleanup deadline")]
    Cleanup,
    #[error("terminal working directory is outside the owner workspace")]
    OutsideWorkspace,
    #[error("terminal could not start: {0}")]
    Start(String),
    #[error("invalid terminal request: {0}")]
    Invalid(&'static str),
    #[error("terminal I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
}

impl TerminalError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoBackend(_) => "NO_BACKEND",
            Self::OwnerClosed => "OWNER_NOT_LIVE",
            Self::NoSession(_) => "NO_SESSION",
            Self::ForeignSession(_) => "FOREIGN_SESSION",
            Self::NameInUse(_) => "NAME_IN_USE",
            Self::Capacity => "TERMINAL_BUSY",
            Self::SendActive => "SEND_ACTIVE",
            Self::Exited => "SESSION_EXITED",
            Self::Cancelled => "ABORTED",
            Self::Timeout => "TERMINAL_TIMEOUT",
            Self::Foreground | Self::ShellKill => "SIGNAL_UNAVAILABLE",
            Self::Cleanup => "CLEANUP_FAILED",
            Self::OutsideWorkspace => "FS_OUTSIDE_ROOT",
            Self::Start(_) => "SPAWN_FAILED",
            Self::Invalid(_) => "INVALID_ARGS",
            Self::Io(_) => "TERMINAL_IO",
            Self::Sandbox(error) => error.code(),
        }
    }
}

#[cfg(target_os = "linux")]
impl From<rustix::io::Errno> for TerminalError {
    fn from(error: rustix::io::Errno) -> Self {
        Self::Io(error.into())
    }
}

/// Resource bounds of the line-oriented Bash backend.
#[derive(Clone, Debug)]
pub struct TerminalOptions {
    pub rows: u16,
    pub cols: u16,
    pub max_read_bytes: usize,
    pub scrollback_bytes: usize,
    pub timeout_ms: u32,
    pub idle_silence_ms: u32,
    pub dispose_grace_ms: u32,
    pub max_sessions: usize,
    pub require_full_sandbox: bool,
}

impl Default for TerminalOptions {
    fn default() -> Self {
        Self {
            rows: 24,
            cols: 120,
            max_read_bytes: 262_144,
            scrollback_bytes: 2_097_152,
            timeout_ms: 30_000,
            idle_silence_ms: 600,
            dispose_grace_ms: 3000,
            max_sessions: usize::MAX,
            require_full_sandbox: false,
        }
    }
}

#[cfg(target_os = "linux")]
impl TerminalOptions {
    fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(u64::from(self.timeout_ms))
    }

    fn idle(&self) -> std::time::Duration {
        std::time::Duration::from_millis(u64::from(self.idle_silence_ms))
    }

    fn grace(&self) -> std::time::Duration {
        std::time::Duration::from_millis(u64::from(self.dispose_grace_ms))
    }
}

#[cfg(target_os = "linux")]
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
