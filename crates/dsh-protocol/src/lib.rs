//! Rust models of the DeepSeek Harness wire contracts.
//!
//! This crate is the single source of types for the phase-1 rewrite. Every
//! type is a direct serde model of a JSON Schema under `contracts/`:
//!
//! - [`events`]: the `SessionEvent` discriminated union (65 types,
//!   `contracts/session-events/`), the physical session header and the open
//!   `plugin:*` record.
//! - [`session`]: line-level entry points ([`parse_session_record`],
//!   [`SessionRecord`]) including the typed unsupported-version error for
//!   pre-v4 logs.
//! - [`message`]: conversation message vocabulary (`contracts/common/message.json`).
//! - [`llm`]: LLM call/stream vocabulary (`contracts/common/llm.json`).
//! - [`deepseek_log`]: canonical journal contribution to DeepSeek model calls.
//! - [`ssh`]: private framed RPC for the native SSH helper.
//! - [`user_questions`]: AskUserQuestion vocabulary
//!   (`contracts/common/user-questions.json`).
//! - [`jsonrpc`]: JSON-RPC 2.0 envelopes and method params/results
//!   (`contracts/jsonrpc/`).
//!
//! Golden fixtures under `fixtures/` are normalized (see
//! `contracts/NORMALIZATION.md`): event rows carry no `seq`/`time`, unstable
//! strings are replaced by `{{...}}` placeholders and `request/header`
//! `data.header.tools` may be a placeholder string or a bare list of tool
//! names. Normalization is applied by readers/tests before deserialization;
//! these types model the physical (post-normalization) format.
//!
//! [`parse_session_record`]: session::parse_session_record

pub mod command;
mod const_str;
pub mod deepseek_log;
pub mod events;
pub mod fleet;
pub mod ids;
pub mod jsonrpc;
pub mod llm;
pub mod lsp;
pub mod message;
pub mod ptc;
pub mod session;
pub mod ssh;
pub mod terminal;
pub mod user_questions;

pub use events::{SessionEvent, SessionEventKind, SurfaceOp};
pub use session::{
    ExtensionRecord, SESSION_FORMAT_VERSION, SessionHeader, SessionRecord, SessionRecordError,
    parse_session_record,
};
