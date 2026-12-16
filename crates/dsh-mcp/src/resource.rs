//! Shared resource tools for the servers mounted in one tool scope.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{
    Registration, RegistryError, ScopeId, Tool, ToolFailure, ToolRegistry, ToolRunContext,
};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::manager::MountedServers;
use crate::protocol::ResourceRequest;

/// A literal system-prompt section projected from the live server registrations.
pub struct McpPromptSection {
    /// Stable system-prompt section identity.
    pub name: String,
    /// Text provided to the model.
    pub text: String,
    /// Notice to retire earlier instructions when this section changes.
    pub replacement: Option<String>,
}

pub(crate) const RESOURCE_SECTION: &str = "mcp-resource-servers";

impl McpPromptSection {
    /// Retire a section that this integration previously supplied.
    pub fn retirement(name: &str) -> Option<String> {
        if name == RESOURCE_SECTION {
            return Some("The instructions for mcp-resource-servers no longer apply.".to_owned());
        }
        let server = name.strip_prefix("mcp:")?;
        if let Some(server) = server.strip_suffix(":tools") {
            return Some(format!(
                "The earlier on-demand tool list from MCP server {server:?} no longer applies."
            ));
        }
        Some(format!(
            "The earlier instructions supplied by MCP server {server:?} no longer apply."
        ))
    }
}
#[derive(Clone, Copy)]
enum Operation {
    List,
    Templates,
    Read,
}

const OPERATIONS: [Operation; 3] = [Operation::List, Operation::Templates, Operation::Read];

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::List => "list_mcp_resources",
            Self::Templates => "list_mcp_resource_templates",
            Self::Read => "read_mcp_resource",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::List => "List resources available from an MCP server.",
            Self::Templates => "List parameterized resource URI templates from an MCP server.",
            Self::Read => {
                "Read an MCP resource by URI from the named server. Use a listed URI or an expanded resource template."
            }
        }
    }

    fn parameters(self) -> Map<String, Value> {
        let mut properties = Map::from_iter([(
            "server".to_owned(),
            json!({"type":"string","description":"Configured MCP server name."}),
        )]);
        let mut required = vec!["server"];
        match self {
            Self::List | Self::Templates => {
                properties.insert(
                    "cursor".to_owned(),
                    json!({
                        "type":"string","description":"Continuation cursor returned by this server."
                    }),
                );
            }
            Self::Read => {
                required.push("uri");
                properties.insert(
                    "uri".to_owned(),
                    json!({
                        "type":"string","description":"Resource URI to read."
                    }),
                );
            }
        }
        Map::from_iter([
            ("type".to_owned(), json!("object")),
            ("properties".to_owned(), Value::Object(properties)),
            ("required".to_owned(), json!(required)),
        ])
    }
}

pub(crate) struct ResourceTool {
    operation: Operation,
    parameters: Map<String, Value>,
    mounted: Weak<Mutex<MountedServers>>,
}

impl ResourceTool {
    pub(crate) fn names() -> impl Iterator<Item = &'static str> {
        OPERATIONS.into_iter().map(Operation::name)
    }

    pub(crate) fn register(
        registry: &ToolRegistry,
        scope: Option<ScopeId>,
        mounted: &Arc<Mutex<MountedServers>>,
    ) -> Result<Vec<Registration>, RegistryError> {
        OPERATIONS
            .into_iter()
            .map(|operation| {
                registry.register(
                    scope,
                    Arc::new(Self {
                        operation,
                        parameters: operation.parameters(),
                        mounted: Arc::downgrade(mounted),
                    }),
                )
            })
            .collect()
    }
}

fn invalid(message: impl Into<String>) -> ToolFailure {
    ToolFailure::invalid_arguments(vec![message.into()])
}

fn string_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolFailure> {
    match args.get(key) {
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(invalid(format!("{key:?} must be a string"))),
        None => Err(invalid(format!("missing required property {key:?}"))),
    }
}

fn cursor_arg(args: &Value) -> Result<Option<&str>, ToolFailure> {
    args.get("cursor")
        .map(|_| string_arg(args, "cursor"))
        .transpose()
}

#[async_trait]
impl Tool for ResourceTool {
    fn name(&self) -> &str {
        self.operation.name()
    }

    fn description(&self) -> &str {
        self.operation.description()
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        if !args.is_object() {
            return Err(invalid("\"arguments\" must be an object"));
        }
        let server = string_arg(args, "server")?;
        let request = match self.operation {
            Operation::List => ResourceRequest::List {
                cursor: cursor_arg(args)?,
            },
            Operation::Templates => ResourceRequest::Templates {
                cursor: cursor_arg(args)?,
            },
            Operation::Read => ResourceRequest::Read {
                uri: string_arg(args, "uri")?,
            },
        };
        let unavailable = || {
            invalid(format!(
                "server: MCP resource server {server:?} is unavailable in this agent's scope"
            ))
        };
        let mounted = self.mounted.upgrade().ok_or_else(unavailable)?;
        tokio::select! {
            biased;
            () = ctx.cancel_token().cancelled() => Err(ToolFailure::aborted()),
            result = async {
                let client = mounted.lock().await.client(server).ok_or_else(unavailable)?;
                client.resource(request).await.map_err(|error| error.to_tool_failure())
            } => result,
        }
    }

    fn render(&self, args: &Value, value: &Value) -> Vec<ContentBlock> {
        let server = args["server"].as_str().unwrap_or_default();
        let mut projected = value.clone();
        redact_blobs(&mut projected);
        vec![ContentBlock::Text {
            text: format!("MCP server: {server}\n{projected}"),
        }]
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }
}

fn redact_blobs(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                if key == "blob"
                    && let Value::String(blob) = entry
                {
                    let length = blob.encode_utf16().count();
                    *blob = format!(
                        "[binary resource: {length} base64 characters; available to programmatic callers]"
                    );
                } else {
                    redact_blobs(entry);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_blobs),
        _ => {}
    }
}
