//! dsh-remote: ssh/terminal/lsp remote capabilities.
//!
//! Port of packages/ssh, packages/terminal and packages/lsp from the
//! TypeScript DeepSeek Harness.

#[cfg(target_os = "linux")]
mod linux_process;
pub mod lsp;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod ssh;
pub mod terminal;
