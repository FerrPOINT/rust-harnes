//! Tool bridge: MCP tools as ordinary `dsh-tools` entries.
//!
//! Port of `packages/mcp/mcp-client/src/tools.ts`: every MCP
//! tool has the stable identity `(serverName, rawName)`; the model-facing
//! public name is `mcp__<serverName>__<rawName>`, normalized to the DeepSeek
//! function-name constraints (64 chars, `[A-Za-z0-9_-]`), with a 12-hex-char
//! SHA-256 suffix when normalization is lossy. The raw name is only ever sent
//! on the wire (`tools/call`); the public name is never parsed to recover it.
//!

use std::sync::Weak;

use async_trait::async_trait;
use dsh_attachment::AttachmentError;
use dsh_protocol::jsonrpc::{InlineImageBlock, InlineImageType};
use dsh_protocol::message::{ContentBlock, ImageAttachmentRef, ImageMediaType};
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::error::McpError;
use crate::manager::McpServer;
use crate::protocol::{CallToolResult, ListedTool};

const UNADMITTED_IMAGE: &str = "this result was not admitted to durable model context";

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
    server_name: String,
    server: Weak<McpServer>,
    task_required: bool,
    pub(crate) headers: Vec<crate::headers::ToolHeader>,
    output: Option<Result<jsonschema::Validator, &'static str>>,
}

impl McpTool {
    /// Adapt one listed tool. `input_schema` must be a JSON object (the MCP
    /// contract requires an object schema); anything else is a protocol
    /// violation of the server, reported by the caller's sync.
    pub(crate) fn new(
        server_name: &str,
        listed: &ListedTool,
        server: Weak<McpServer>,
    ) -> Result<Self, McpError> {
        let raw_name = &listed.name;
        let parameters = match &listed.input_schema {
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
            raw_name: raw_name.clone(),
            description: listed.description.clone().unwrap_or_default(),
            parameters,
            server_name: server_name.to_owned(),
            server,
            task_required: listed.requires_task(),
            headers: listed.headers.clone(),
            output: listed.output_schema.as_ref().map(compile_output_schema),
        })
    }

    pub(crate) fn call_validator(&self) -> Result<Option<&jsonschema::Validator>, McpError> {
        if self.task_required {
            return Err(McpError::UnsupportedTaskExecution {
                server: self.server_name.clone(),
                tool: self.raw_name.clone(),
            });
        }
        self.output
            .as_ref()
            .map(Result::as_ref)
            .transpose()
            .map_err(|reason| McpError::InvalidResult {
                server: self.server_name.clone(),
                tool: self.raw_name.clone(),
                reason: (*reason).into(),
            })
    }

    /// The upstream tool name sent in `tools/call`.
    pub fn raw_name(&self) -> &str {
        &self.raw_name
    }
}

fn compile_output_schema(value: &Value) -> Result<jsonschema::Validator, &'static str> {
    if !value.is_object() {
        return Err("its outputSchema must be a JSON object");
    }
    let options = jsonschema::options().offline();
    let options = if value.get("$schema").is_none() {
        options.with_draft(jsonschema::Draft::Draft202012)
    } else {
        options
    };
    // Schema compilation errors can include the server's full URI or schema.
    options
        .build(value)
        .map_err(|_| "its output schema cannot be compiled from the advertised document")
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
        let server = self.server.upgrade().ok_or_else(|| {
            McpError::Unavailable {
                server: self.server_name.clone(),
                operation: format!("tool {:?}", self.raw_name),
                reason: "server was disconnected".into(),
            }
            .to_tool_failure()
        })?;
        let call = server.invoke(self, arguments);
        let result = tokio::select! {
            () = cancel.cancelled() => return Err(ToolFailure::aborted()),
            result = call => result,
        };
        let result = result.map_err(|error| error.to_tool_failure())?;
        validate_result_frame(&self.server_name, &self.raw_name, &result)
            .map_err(|error| error.to_tool_failure())?;
        if result.is_error == Some(true) {
            return Err(McpError::ToolFailed {
                server: self.server_name.clone(),
                tool: self.raw_name.clone(),
                message: extract_text(&result.content, &self.raw_name),
            }
            .to_tool_failure());
        }
        let mut content = result.content;
        let projection = if content.iter().any(is_image) {
            let admitted = admit_images(ctx, &content).await;
            if cancel.is_cancelled() {
                return Err(ToolFailure::aborted());
            }
            Some(project_images(&mut content, admitted))
        } else {
            None
        };
        let mut fields = Map::from_iter([("content".into(), Value::Array(content))]);
        if let Some(structured) = result.structured_content {
            fields.insert("structuredContent".into(), structured);
        }
        let value = Value::Object(fields);
        if let Some(projection) = projection {
            ctx.set_output_projection(&value, projection, None);
        }
        Ok(value)
    }

    /// Project a value without execution-owned image references as text.
    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let content = value["content"].as_array().map_or(&[][..], Vec::as_slice);
        vec![ContentBlock::Text {
            text: extract_text(content, &self.raw_name),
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

fn is_image(block: &Value) -> bool {
    block["type"] == "image"
}

fn media_type(block: &Value) -> &str {
    block["mimeType"].as_str().unwrap_or("unknown media type")
}

fn image_diagnostic(block: &Value, reason: &str) -> String {
    format!(
        "[image unavailable: {}; {reason}; raw image data remains available to programmatic callers]",
        media_type(block)
    )
}

async fn admit_images(
    ctx: &ToolRunContext<'_>,
    content: &[Value],
) -> Result<Vec<ImageAttachmentRef>, String> {
    let store = ctx
        .execution()
        .tool_step()
        .ok_or("the current model route could not be resolved")?
        .image_attachments()
        .map_err(|error| error.to_string())?;
    if ctx.cancel_token().is_cancelled() {
        return Err("the tool call was canceled before image storage".into());
    }
    let images = content.iter().filter(|block| is_image(block)).map(|block| {
        let mime_type = match media_type(block) {
            "image/png" => ImageMediaType::Png,
            "image/jpeg" => ImageMediaType::Jpeg,
            "image/webp" => ImageMediaType::WebP,
            "image/gif" => ImageMediaType::Gif,
            _ => return Err("image admission rejected the result: the declared media type is not PNG, JPEG, WebP, or GIF"),
        };
        let data = block["data"].as_str().ok_or("image admission rejected the result: the image data is not a base64 string")?;
        Ok(InlineImageBlock { content_type: InlineImageType::Expected, mime_type, data: data.to_owned(), name: None })
    }).collect::<Result<Vec<_>, _>>()?;
    store.admit(images).await.map_err(|error| match error {
        AttachmentError::Base64
        | AttachmentError::Limit(_)
        | AttachmentError::Format
        | AttachmentError::Unrecognized
        | AttachmentError::Image(_) => format!("image admission rejected the result: {error}"),
        _ => "durable image storage rejected the result".into(),
    })
}

fn project_images(
    blocks: &mut [Value],
    admitted: Result<Vec<ImageAttachmentRef>, String>,
) -> Vec<ContentBlock> {
    let mut refs = admitted.map(Vec::into_iter);
    let mut text = Vec::new();
    let mut output = Vec::new();
    let flush = |parts: &mut Vec<String>, output: &mut Vec<ContentBlock>| {
        if !parts.is_empty() {
            output.push(ContentBlock::Text {
                text: parts.join("\n"),
            });
            parts.clear();
        }
    };
    for block in blocks {
        if !is_image(block) {
            text.extend(block_text(block));
            continue;
        }
        flush(&mut text, &mut output);
        if let Some(image) = block.as_object_mut() {
            // Only this execution may attach a reference to an MCP image.
            image.remove("attachment");
        }
        let reason = match &mut refs {
            Ok(refs) => {
                if let Some(attachment) = refs.next() {
                    block["attachment"] = json!(attachment);
                    output.push(ContentBlock::Image {
                        attachment,
                        offloaded: None,
                    });
                    continue;
                } else {
                    "durable image storage returned an incomplete result"
                }
            }
            Err(reason) => reason,
        };
        output.push(ContentBlock::Text {
            text: image_diagnostic(block, reason),
        });
    }
    flush(&mut text, &mut output);
    output
}

fn block_text(block: &Value) -> Option<String> {
    if !block.is_object() {
        return Some("[unsupported MCP content block: expected an object]".into());
    }
    match block["type"].as_str() {
        Some("text") => block["text"].as_str().map(str::to_owned),
        Some("image") => Some(image_diagnostic(block, UNADMITTED_IMAGE)),
        Some("resource_link") => Some(match (block["name"].as_str(), block["uri"].as_str()) {
            (Some(name), Some(uri)) => format!("Resource link: {name} ({uri})"),
            _ => "[resource link unavailable: the MCP block is missing its name or URI]".into(),
        }),
        Some("audio") => Some(format!("[audio result unsupported: {}; raw audio data remains available to programmatic callers]", media_type(block))),
        Some("resource") => Some("[embedded resource unsupported; raw resource data remains available to programmatic callers]".into()),
        other => Some(format!("[unsupported MCP content type: {}]", other.unwrap_or("undefined"))),
    }
}

/// Extract the text projection, including diagnostics for non-text blocks.
pub(crate) fn extract_text(content: &[Value], raw_name: &str) -> String {
    let parts: Vec<_> = content.iter().filter_map(block_text).collect();
    if parts.is_empty() {
        format!("({raw_name} returned no model-visible content)")
    } else {
        parts.join("\n")
    }
}
