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
//! store; model calls go through the composed `dsh-llm` providers. Slash
//! commands, subagents, compaction, user questions, and the attachment store
//! are not part of the ported composition (see the crate README for the
//! deviations).

pub mod approval;
pub mod composition;
pub mod error;
pub mod prompt;
pub mod replay;
pub mod server;
pub mod transport;
pub mod websocket;
pub mod working_directory;

pub use composition::SdkComposition;
pub use error::SdkError;
pub use server::SdkServer;
pub use transport::{JsonRpcPeer, PeerError};
