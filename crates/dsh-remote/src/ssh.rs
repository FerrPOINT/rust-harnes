//! A pinned native helper connection over deployment-owned OpenSSH.

mod client;
#[cfg(target_os = "linux")]
mod control;
mod frame;
pub mod helper;
#[cfg(target_os = "linux")]
mod process;
pub mod ptc;
mod skills;

pub use client::{HelperConnection, ReadProcessChunk, SshConfig};
#[cfg(target_os = "linux")]
pub use control::ControlSlot;
pub use skills::SshSkillProvider;

use dsh_protocol::ssh::Failure;

/// Filesystem skill provider hosted by the authenticated helper.
pub(crate) const SSH_SKILL_PROVIDER: &str = "ssh-project";

/// Transport and remote operation errors are kept distinct. A lost
/// connection never causes the client to retry a possibly executed request.
#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("invalid SSH configuration: {0}")]
    Config(&'static str),
    #[error("could not start the workspace helper transport: {0}")]
    Spawn(std::io::Error),
    #[error("SSH I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid SSH helper frame")]
    Frame(#[from] serde_json::Error),
    #[error("invalid SSH helper frame length")]
    FrameLength,
    #[error("unexpected SSH helper message")]
    Protocol,
    #[error("SSH helper executable digest does not match the deployment pin")]
    Digest,
    #[error("SSH helper disconnected; an in-flight outcome is unknown")]
    Disconnected,
    #[error("SSH request deadline elapsed; an in-flight outcome is unknown")]
    Deadline,
    #[error("SSH helper request capacity reached")]
    Busy,
    #[error("SSH helper refused the operation: {}", .0.message)]
    Remote(Failure),
}

pub(crate) fn absolute(path: &str) -> bool {
    path.starts_with('/') && !path.contains('\0')
}

pub(crate) fn is_digest(hex: &str) -> bool {
    hex.len() == 64
        && hex
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}
