use std::path::Path;
use std::time::Duration;

use dsh_protocol::events::SandboxMode;
use dsh_protocol::lsp::{Hover, Location, Operation, Query, QueryResult, Range};
use dsh_sandbox::local::LocalSandboxProvider;
use dsh_tools::CancelToken;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::config::{Limits, Server};
use super::transport::Transport;
use super::{Document, LspError};

pub(super) struct Instance {
    transport: Transport,
    workspace: Url,
    capabilities: Value,
}

impl Instance {
    pub async fn start(
        server: &Server,
        path: &Path,
        mode: SandboxMode,
        sandbox: &LocalSandboxProvider,
        require_full_sandbox: bool,
        limits: &Limits,
        cancel: &CancelToken,
    ) -> Result<Self, LspError> {
        let workspace = Url::from_file_path(path).map_err(|_| LspError::Workspace)?;
        let mut transport = Transport::start(
            server,
            path,
            mode,
            sandbox,
            require_full_sandbox,
            limits,
            cancel,
        )
        .await?;
        let response = transport.request("initialize", json!({
            "processId":null,"rootUri":workspace.as_str(),
            "workspaceFolders":[{"uri":workspace.as_str(),"name":"workspace"}],
            "capabilities":{
                "general":{"positionEncodings":["utf-16"]},
                "workspace":{"workspaceFolders":true,"configuration":true,"applyEdit":false},
                "textDocument":{
                    "synchronization":{"dynamicRegistration":false},
                    "hover":{"contentFormat":["markdown","plaintext"],"dynamicRegistration":false},
                    "definition":{"linkSupport":true,"dynamicRegistration":false},
                    "implementation":{"linkSupport":true,"dynamicRegistration":false},
                    "references":{"dynamicRegistration":false}
                }
            },
            "initializationOptions":server.options,
        })).await?;
        let capabilities = response
            .get("capabilities")
            .filter(|caps| caps.is_object())
            .cloned()
            .ok_or(LspError::Malformed)?;
        if capabilities
            .get("positionEncoding")
            .is_some_and(|encoding| encoding != "utf-16")
        {
            return Err(LspError::Encoding);
        }
        let sync = &capabilities["textDocumentSync"];
        if !matches!(sync.as_u64(), Some(1 | 2)) && sync["openClose"] != true {
            return Err(LspError::Unsupported(
                "opening and closing source documents",
            ));
        }
        transport.notify("initialized", json!({})).await?;
        Ok(Self {
            transport,
            workspace,
            capabilities,
        })
    }

    pub async fn query(
        &mut self,
        input: &Query,
        document: &Document,
        language: &str,
    ) -> Result<QueryResult, LspError> {
        let (capability, method) = match input.operation {
            Operation::GoToDefinition => ("definitionProvider", "textDocument/definition"),
            Operation::FindReferences => ("referencesProvider", "textDocument/references"),
            Operation::GoToImplementation => {
                ("implementationProvider", "textDocument/implementation")
            }
            Operation::Hover => ("hoverProvider", "textDocument/hover"),
        };
        let supported = &self.capabilities[capability];
        if supported != true && !supported.is_object() {
            return Err(LspError::Unsupported(method));
        }
        let uri = document.uri.as_str();
        self.transport.notify("textDocument/didOpen", json!({
            "textDocument":{"uri":uri,"languageId":language,"version":1,"text":document.text}
        })).await?;
        let mut args = json!({
            "textDocument":{"uri":uri},
            "position":{"line":input.line-1,"character":input.character-1}
        });
        if matches!(input.operation, Operation::FindReferences) {
            args["context"] = json!({"includeDeclaration":true});
        }
        let response = self.transport.request(method, args).await;
        let closed = self
            .transport
            .notify(
                "textDocument/didClose",
                json!({
                    "textDocument":{"uri":uri}
                }),
            )
            .await;
        let payload = response?;
        closed?;
        if matches!(input.operation, Operation::Hover) {
            Ok(QueryResult::Hover {
                hover: normalize_hover(payload)?,
            })
        } else {
            Ok(QueryResult::Locations {
                locations: normalize_locations(payload)?,
                resolved_workspace_uri: self.workspace.to_string(),
            })
        }
    }

    pub async fn terminate(&mut self) {
        self.transport.terminate().await;
    }

    pub async fn shutdown(&mut self, deadline: Duration) {
        self.transport.shutdown(deadline).await;
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocationLink {
    target_uri: String,
    target_selection_range: Range,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Target {
    Link(LocationLink),
    Location(Location),
}

fn normalize_locations(value: Value) -> Result<Vec<Location>, LspError> {
    let rows = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Array(rows) => rows,
        row => vec![row],
    };
    rows.into_iter()
        .map(
            |value| match serde_json::from_value(value).map_err(|_| LspError::Malformed)? {
                Target::Link(link) => Ok(Location {
                    uri: link.target_uri,
                    range: link.target_selection_range,
                }),
                Target::Location(location) => Ok(location),
            },
        )
        .collect()
}

fn normalize_hover(value: Value) -> Result<Option<Hover>, LspError> {
    if value.is_null() {
        return Ok(None);
    }
    let contents = match &value["contents"] {
        Value::Array(parts) => parts
            .iter()
            .map(marked_string)
            .collect::<Result<Vec<_>, _>>()?
            .join("\n\n"),
        markup if matches!(markup["kind"].as_str(), Some("markdown" | "plaintext")) => {
            markup["value"]
                .as_str()
                .ok_or(LspError::Malformed)?
                .to_owned()
        }
        other => marked_string(other)?,
    };
    if contents.is_empty() {
        return Ok(None);
    }
    let range = value
        .get("range")
        .map(|range| Range::deserialize(range).map_err(|_| LspError::Malformed))
        .transpose()?;
    Ok(Some(Hover { contents, range }))
}

fn marked_string(value: &Value) -> Result<String, LspError> {
    if let Some(text) = value.as_str() {
        return Ok(text.to_owned());
    }
    let language = value["language"].as_str().ok_or(LspError::Malformed)?;
    let text = value["value"].as_str().ok_or(LspError::Malformed)?;
    Ok(format!("```{language}\n{text}\n```"))
}
