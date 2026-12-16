//! dsh-sdk-server — the JSON-RPC SDK server: a Rust port of the DeepSeek
//! Harness `packages/sdk/server` (`@deepseek-ai/dsh-sdk-jsonrpc-server`)
//! plus the line transport of `packages/sdk/protocol`
//! (`JsonRpcLineTransport`).
//!
//! The server speaks newline-delimited JSON-RPC 2.0 over stdio (and, as a
//! port extension, WebSocket text frames): eight client-to-server methods
//! (`initialize`, `session/prompt`, `session/query`, `session/resume`,
//! `session/wait`, `session/working-directory/get`,
//! `session/working-directory/set`, `shutdown`), the server-to-client
//! `approval/request` callback, and the `session.event` / `session.status`
//! notifications.
//!
//! Sessions are driven by `dsh-loop` agents over a `dsh-session` JSONL
//! store; model calls go through the composed `dsh-llm` providers. The
//! session journal references images stored in `dsh-attachment`.

pub mod approval;
pub mod commands;
pub mod composition;
pub mod error;
mod fleet_interactions;
mod fleet_process;
mod fleet_workflow;
mod goal;
mod plan;
pub mod prompt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod ptc;
mod questions;
pub mod replay;
pub mod server;
mod skills;
pub mod subagents;
pub mod transport;
pub mod websocket;
pub mod working_directory;

pub use composition::SdkComposition;
pub use error::SdkError;
pub use server::SdkServer;
pub use transport::{JsonRpcPeer, PeerError};
