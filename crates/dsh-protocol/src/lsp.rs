//! Model-facing language-server queries and their normalized results.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Trusted provider settings. Only an operator may choose the subprocess.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct LspConfig {
    pub servers: BTreeMap<String, ServerConfig>,
    pub max_locations: usize,
    pub max_result_chars: usize,
    pub timeout_ms: u64,
    pub max_message_bytes: usize,
    pub max_document_bytes: usize,
    pub shutdown_timeout_ms: u64,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            servers: BTreeMap::new(),
            max_locations: 100,
            max_result_chars: 16_000,
            timeout_ms: 60_000,
            max_message_bytes: 16_000_000,
            max_document_bytes: 4_000_000,
            shutdown_timeout_ms: 5_000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerConfig {
    pub command: PathBuf,
    pub extension_to_language: BTreeMap<String, String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub initialization_options: Option<Value>,
    pub configuration: Option<Value>,
}

/// Read-only queries exposed by the LSP tool.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Operation {
    GoToDefinition,
    FindReferences,
    GoToImplementation,
    Hover,
}

/// Cursor coordinates in a model request are one-based UTF-16.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub operation: Operation,
    pub file_path: String,
    pub line: u32,
    pub character: u32,
}

/// Positions and ranges returned by the language server are zero-based UTF-16.
#[derive(Debug, Deserialize, Serialize)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Location {
    pub uri: String,
    pub range: Range,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Hover {
    pub contents: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<Range>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum QueryResult {
    Locations {
        locations: Vec<Location>,
        resolved_workspace_uri: String,
    },
    Hover {
        hover: Option<Hover>,
    },
}
