//! Tool bridge: MCP tools as ordinary `dsh-tools` entries.
//!
//! Port of `packages/mcp/mcp-client/src/tools.ts` (the eager path): every MCP
//! tool has the stable identity `(serverName, rawName)`; the model-facing
//! public name is `mcp__<serverName>__<rawName>`, normalized to the DeepSeek
//! function-name constraints (64 chars, `[A-Za-z0-9_-]`), with a 12-hex-char
//! SHA-256 suffix when normalization is lossy. The raw name is only ever sent
//! on the wire (`tools/call`); the public name is never parsed to recover it.
//!
//! Deliberately not ported: on-demand tool loading, structured-output
//! validation against the advertised `outputSchema`, image admission to
//! durable attachments, and the session-expiry retry — see the crate README.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::client::McpClient;
use crate::error::McpError;
use crate::protocol::CallToolResult;

/// DeepSeek function-name contract: at most 64 characters. Wire-protocol
/// constant, not configuration.
const MAX_PUBLIC_NAME_LENGTH: usize = 64;

/// Hex chars of the SHA-256 identity hash appended on lossy normalization.
const HASH_LENGTH: usize = 12;

/// Derive the model-facing public name for one MCP tool (`publicToolName`).
///
/// Deterministic pure function of `(serverName, rawName)`: the clean case is
/// `mcp__<serverName>__<rawName>` verbatim. When character replacement or
/// truncation to the DeepSeek function-name contract changes the name, a
/// 12-hex-char SHA-256 hash of the identity is appended so distinct MCP
/// identities never collapse into the same public name.
pub fn public_tool_name(server_name: &str, raw_name: &str) -> String {
    let joined = format!("mcp__{server_name}__{raw_name}");
    // The replacement alphabet is ASCII, so `normalized` is ASCII and byte
    // slicing below cannot split a codepoint.
    let normalized: String = joined
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if normalized == joined && normalized.len() <= MAX_PUBLIC_NAME_LENGTH {
        return normalized;
    }
    let digest = Sha256::digest(format!("{server_name}\0{raw_name}").as_bytes());
    let hash = format!("{digest:x}");
    let keep = (MAX_PUBLIC_NAME_LENGTH - HASH_LENGTH - 1).min(normalized.len());
    format!("{}_{}", &normalized[..keep], &hash[..HASH_LENGTH])
}

/// One upstream MCP tool registered in the harness registry
/// (`createMcpToolDefinition`).
pub struct McpTool {
    public_name: String,
    raw_name: String,
    description: String,
    parameters: Map<String, Value>,
    client: Arc<McpClient>,
}

impl McpTool {
    /// Adapt one listed tool. `input_schema` must be a JSON object (the MCP
    /// contract requires an object schema); anything else is a protocol
    /// violation of the server, reported by the caller's sync.
    pub(crate) fn new(
        server_name: &str,
        raw_name: &str,
        description: Option<&str>,
        input_schema: &Value,
        client: Arc<McpClient>,
    ) -> Result<Self, McpError> {
        let parameters = match input_schema {
            Value::Object(map) => map.clone(),
            _ => {
                return Err(McpError::Protocol {
                    server: server_name.to_string(),
                    operation: "tools/list".to_string(),
                    reason: format!("tool {raw_name:?} has a non-object inputSchema"),
                });
            }
        };
        Ok(Self {
            public_name: public_tool_name(server_name, raw_name),
            raw_name: raw_name.to_string(),
            description: description.unwrap_or("").to_string(),
            parameters,
            client,
        })
    }

    /// The upstream tool name sent in `tools/call`.
    pub fn raw_name(&self) -> &str {
        &self.raw_name
    }
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.public_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        // The pipeline hands over the parsed model arguments; a misbehaving
        // model may emit a bare string/number/null. Falling back to {} lets
        // the MCP server produce the specific missing-parameter error the
        // model can learn from (same rule as the TS bridge).
        let arguments = if args.is_object() {
            args.clone()
        } else {
            json!({})
        };
        let cancel = ctx.cancel_token().clone();
        let call = self.client.call_tool(&self.raw_name, arguments);
        let result = tokio::select! {
            () = cancel.cancelled() => return Err(ToolFailure::aborted()),
            result = call => result,
        };
        let result = result.map_err(|error| error.to_tool_failure())?;
        validate_result_frame(self.client.server_name(), &self.raw_name, &result)
            .map_err(|error| error.to_tool_failure())?;
        if result.is_error == Some(true) {
            return Err(McpError::ToolFailed {
                server: self.client.server_name().to_string(),
                tool: self.raw_name.clone(),
                message: extract_text(&result.content, &self.raw_name),
            }
            .to_tool_failure());
        }
        let mut value = json!({ "content": result.content });
        if let Some(structured) = result.structured_content {
            value["structuredContent"] = structured;
        }
        Ok(value)
    }

    /// The model-facing projection: MCP content blocks coalesced into one
    /// text (`output.render` of the TS bridge).
    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let content = value
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        vec![ContentBlock::Text {
            text: extract_text(&content, &self.raw_name),
        }]
    }
}

/// The wire-frame checks of the TS `CallToolResult` validation: every content
/// block is an object with a string `type`.
fn validate_result_frame(
    server: &str,
    raw_name: &str,
    result: &CallToolResult,
) -> Result<(), McpError> {
    let invalid = |reason: &str| McpError::InvalidResult {
        server: server.to_string(),
        tool: raw_name.to_string(),
        reason: reason.to_string(),
    };
    for block in &result.content {
        match block {
            Value::Object(map) if map.get("type").is_some_and(Value::is_string) => {}
            Value::Object(_) => {
                return Err(invalid("a content block is missing its string `type`"));
            }
            _ => return Err(invalid("a content block is not an object")),
        }
    }
    Ok(())
}

/// Extract text from an MCP content array into a single string
/// (`extractText`): text blocks join with `\n`; image/audio/resource blocks
/// become placeholders naming the unsupported projection; an empty projection
/// reports the no-content marker.
pub(crate) fn extract_text(content: &[Value], raw_name: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in content {
        let Value::Object(map) = block else {
            parts.push("[unsupported MCP content block: expected an object]".to_string());
            continue;
        };
        let mime = || {
            map.get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("unknown media type")
        };
        match map.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = map.get("text").and_then(Value::as_str) {
                    parts.push(text.to_string());
                }
            }
            Some("image") => parts.push(format!(
                "[image unavailable: {}; this result was not admitted to durable model context; \
                 raw image data remains available to programmatic callers]",
                mime()
            )),
            Some("resource_link") => {
                match (
                    map.get("name").and_then(Value::as_str),
                    map.get("uri").and_then(Value::as_str),
                ) {
                    (Some(name), Some(uri)) => {
                        parts.push(format!("Resource link: {name} ({uri})"));
                    }
                    _ => parts.push(
                        "[resource link unavailable: the MCP block is missing its name or URI]"
                            .to_string(),
                    ),
                }
            }
            Some("audio") => parts.push(format!(
                "[audio result unsupported: {}; raw audio data remains available to \
                 programmatic callers]",
                mime()
            )),
            Some("resource") => parts.push(
                "[embedded resource unsupported; raw resource data remains available to \
                 programmatic callers]"
                    .to_string(),
            ),
            other => parts.push(format!(
                "[unsupported MCP content type: {}]",
                other.unwrap_or("undefined")
            )),
        }
    }
    if parts.is_empty() {
        format!("({raw_name} returned no model-visible content)")
    } else {
        parts.join("\n")
    }
}
