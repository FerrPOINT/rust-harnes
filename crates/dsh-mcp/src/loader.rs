//! The per-server on-demand loader and its literal prompt catalog.

use std::sync::Weak;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value, json};

use crate::manager::McpServer;
use crate::protocol::ListedTool;
use crate::resource::McpPromptSection;
use crate::tool::public_tool_name;

pub(crate) const LOADER_RAW_NAME: &str = "load_tools";

pub(crate) struct LoadTools {
    server: Weak<McpServer>,
    server_name: String,
    name: String,
    description: String,
    parameters: Map<String, Value>,
    description_limit: usize,
}

impl LoadTools {
    pub(crate) fn new(
        server: Weak<McpServer>,
        server_name: &str,
        description_limit: usize,
    ) -> Self {
        Self {
            server,
            server_name: server_name.to_owned(),
            name: public_tool_name(server_name, LOADER_RAW_NAME),
            description: format!(
                "Add tools from MCP server {server_name} to your tool list. The system prompt lists them under \"On-demand tools from MCP server {server_name}\"."
            ),
            parameters: Map::from_iter([
                ("type".into(), json!("object")),
                (
                    "properties".into(),
                    json!({
                        "tools": {
                            "type": "array",
                            "description": "Tool names exactly as that list shows them.",
                            "items": {"type": "string"}
                        }
                    }),
                ),
                ("required".into(), json!(["tools"])),
            ]),
            description_limit,
        }
    }

    pub(crate) fn catalog<'a>(
        &self,
        listed: impl Iterator<Item = &'a ListedTool>,
    ) -> Option<McpPromptSection> {
        let mut listed = listed.collect::<Vec<_>>();
        if listed.is_empty() {
            return None;
        }
        listed.sort_unstable_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
        let mut text = format!(
            "### On-demand tools from MCP server {}\n\nThese tools are not in your tool list. Before calling one, load it with {}.\n",
            self.server_name, self.name,
        );
        text.push('\n');
        for tool in listed {
            text.push_str("- ");
            text.push_str(&tool.name);
            if let Some(description) = &tool.description {
                let summary = summary(description, self.description_limit);
                if !summary.is_empty() {
                    text.push_str(": ");
                    text.push_str(&summary);
                }
            }
            text.push('\n');
        }
        text.pop();
        let name = format!("mcp:{}:tools", self.server_name);
        Some(McpPromptSection {
            replacement: McpPromptSection::retirement(&name),
            name,
            text,
        })
    }
}

#[async_trait]
impl Tool for LoadTools {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let invalid = |message| ToolFailure::invalid_arguments(vec![message]);
        let scope = ctx.execution().agent().ok_or_else(|| {
            ToolFailure::context_unavailable(format!("{} requires an agent", self.name))
        })?;
        let names = args["tools"]
            .as_array()
            .filter(|names| !names.is_empty())
            .ok_or_else(|| invalid(format!("{} requires at least one tool name", self.name)))?
            .iter()
            .map(|name| {
                name.as_str()
                    .ok_or_else(|| invalid("tools must contain only tool names".into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let server = self.server.upgrade().ok_or_else(|| {
            ToolFailure::context_unavailable(format!(
                "MCP server {} was disconnected",
                self.server_name
            ))
        })?;
        server.load(self, scope, &names).map(Value::String)
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: value.as_str().unwrap_or_default().to_owned(),
        }]
    }
}

fn summary(description: &str, limit: usize) -> String {
    let first = description.trim().split('\n').next().unwrap_or_default();
    let mut line = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.encode_utf16().count() > limit {
        let mut units = 0;
        let mut bytes = 0;
        for ch in line.chars() {
            units += ch.len_utf16();
            if units > limit - 3 {
                break;
            }
            bytes += ch.len_utf8();
        }
        line.truncate(bytes);
        line.push_str("...");
    }
    line
}

#[cfg(test)]
mod tests {
    use super::summary;

    #[test]
    fn catalog_summary_counts_utf16_and_never_splits_a_non_bmp_character() {
        assert_eq!(summary("  AB \t 😃\nOnly the first line", 5), "AB 😃");
        assert_eq!(summary("  AB \t 😃 more\nOnly the first line", 7), "AB ...");
    }
}
