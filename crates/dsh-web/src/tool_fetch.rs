//! The model-facing `web_fetch` tool (`tool-web/src/fetch.ts`). This module
//! owns the schema, argument validation, output bounding, and the replayable
//! presentation meta; retrieval belongs to the seam providers.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_protocol::message::ContentBlock;
use dsh_tools::{Tool, ToolFailure, ToolRunContext};
use serde_json::{Map, Value};

use crate::error::{WebError, args_error};
use crate::html::{exceeds_conversion_depth, html_to_text};
use crate::seam::{WebFetchBody, WebFetchRequest, WebFetchResult, WebProviders};
use crate::tool_search::EXTERNAL_WEB_CONTENT_NOTICE;

/// The truncation notice appended when the provider or the output cap cut
/// content (`TRUNCATION_FOOTER`).
const TRUNCATION_FOOTER: &str =
    "\n\n(Content truncated. Fetch a more specific URL or section for the full text.)";

/// The marker replacing HTML that cannot be converted safely (the TS
/// omission marker).
const UNSAFE_HTML_MARKER: &str = "[HTML content omitted: unable to convert safely.]";

/// The `web_fetch` tool: retrieve the content of a specific HTTP(S) URL.
pub struct WebFetchTool {
    providers: Arc<WebProviders>,
    max_output_chars: usize,
    parameters: Map<String, Value>,
    description: String,
}

impl WebFetchTool {
    /// The tool over one provider seam, with the deployment's output cap.
    pub fn new(providers: Arc<WebProviders>, max_output_chars: usize) -> Self {
        let mut properties = Map::new();
        let mut url_schema = Map::new();
        url_schema.insert("type".to_string(), Value::String("string".to_string()));
        url_schema.insert(
            "description".to_string(),
            Value::String("The HTTP(S) URL to fetch.".to_string()),
        );
        properties.insert("url".to_string(), Value::Object(url_schema));
        let mut parameters = Map::new();
        parameters.insert("type".to_string(), Value::String("object".to_string()));
        parameters.insert("additionalProperties".to_string(), Value::Bool(false));
        parameters.insert("properties".to_string(), Value::Object(properties));
        parameters.insert(
            "required".to_string(),
            Value::Array(vec![Value::String("url".to_string())]),
        );
        Self {
            providers,
            max_output_chars,
            parameters,
            description: "Fetch the content of a specific HTTP(S) URL and return it decoded to \
                          text."
                .to_string(),
        }
    }
}

/// Validate value constraints the schema cannot express (`parseFetchArgs`):
/// a non-blank `url`.
pub fn parse_fetch_args(args: &Value) -> Result<String, ToolFailure> {
    let url = args.get("url").and_then(Value::as_str).unwrap_or("");
    if url.trim().is_empty() {
        return Err(args_error(vec![
            "url must be a non-empty string".to_string(),
        ]));
    }
    Ok(url.to_string())
}

/// Converted text and whether the source was cut before conversion
/// (`RenderedBody`).
struct RenderedBody {
    text: String,
    source_truncated: bool,
}

/// Render a fetched body to model-facing text (`renderBody`): HTML is
/// converted, text passes through verbatim, and bodies nested beyond the
/// conversion-depth ceiling are replaced with the omission marker so raw
/// active markup never reaches the model-facing result.
fn render_body(body: &WebFetchBody, max_input_chars: usize) -> RenderedBody {
    let content: String = body.content().chars().take(max_input_chars).collect();
    let source_truncated = content.chars().count() < body.content().chars().count();
    match body {
        WebFetchBody::Html { .. } => {
            if exceeds_conversion_depth(&content) {
                return RenderedBody {
                    text: UNSAFE_HTML_MARKER.to_string(),
                    source_truncated,
                };
            }
            RenderedBody {
                text: html_to_text(&content),
                source_truncated,
            }
        }
        WebFetchBody::Text { .. } => RenderedBody {
            text: content,
            source_truncated,
        },
    }
}

/// A rendered fetch output: the complete bounded text and its effective
/// truncation (`RenderedFetch`).
struct RenderedFetch {
    text: String,
    truncated: bool,
}

/// Render a fetch result to its bounded model-facing text and effective
/// truncation (`computeFetchOutput`). The single source of both the `render`
/// text and the fetch meta's `truncated`, so the two never disagree.
fn compute_fetch_output(result: &WebFetchResult, max_output_chars: usize) -> RenderedFetch {
    let header = format!(
        "Fetched {} (HTTP {})\n\n{EXTERNAL_WEB_CONTENT_NOTICE}\n\n",
        result.url, result.status_code
    );
    let rendered = render_body(&result.body, max_output_chars);
    let prefix = format!("{header}{}", rendered.text);
    let truncated =
        result.truncated || rendered.source_truncated || prefix.chars().count() > max_output_chars;
    let full = if truncated {
        format!("{prefix}{TRUNCATION_FOOTER}")
    } else {
        prefix.clone()
    };
    if full.chars().count() <= max_output_chars {
        return RenderedFetch {
            text: full,
            truncated,
        };
    }
    let footer_len = TRUNCATION_FOOTER.chars().count();
    if max_output_chars < footer_len {
        return RenderedFetch {
            text: full.chars().take(max_output_chars).collect(),
            truncated,
        };
    }
    let keep = max_output_chars - footer_len;
    let head: String = prefix.chars().take(keep).collect();
    RenderedFetch {
        text: format!("{head}{TRUNCATION_FOOTER}"),
        truncated,
    }
}

/// Project the canonical value back to the seam result shape.
fn result_from_value(value: &Value) -> WebFetchResult {
    let kind = value
        .get("body")
        .and_then(|body| body.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("text");
    let content = value
        .get("body")
        .and_then(|body| body.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let body = match kind {
        "html" => WebFetchBody::Html { content },
        _ => WebFetchBody::Text { content },
    };
    WebFetchResult {
        url: value
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        status_code: value
            .get("statusCode")
            .and_then(Value::as_u64)
            .and_then(|code| u16::try_from(code).ok())
            .unwrap_or(0),
        body,
        truncated: value
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let url = parse_fetch_args(args)?;
        let request = WebFetchRequest { url };
        let cancel = ctx.cancel_token().clone();
        let call = self.providers.fetch(&request);
        let result = tokio::select! {
            () = cancel.cancelled() => Err(WebError::Aborted("web fetch aborted".to_string())),
            result = call => result,
        }
        .map_err(WebError::to_tool_failure)?;
        let (kind, content) = match result.body {
            WebFetchBody::Html { content } => ("html", content),
            WebFetchBody::Text { content } => ("text", content),
        };
        let mut body = Map::new();
        body.insert("kind".to_string(), Value::String(kind.to_string()));
        body.insert("content".to_string(), Value::String(content));
        let mut value = Map::new();
        value.insert("url".to_string(), Value::String(result.url));
        value.insert(
            "statusCode".to_string(),
            Value::Number(serde_json::Number::from(result.status_code)),
        );
        value.insert("body".to_string(), Value::Object(body));
        value.insert("truncated".to_string(), Value::Bool(result.truncated));
        Ok(Value::Object(value))
    }

    /// The model-facing projection (`output.render` / `formatFetchOutput`).
    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: compute_fetch_output(&result_from_value(value), self.max_output_chars).text,
        }]
    }

    /// The replayable presentation meta (`output.presentationMeta` /
    /// `fetchMetaFromValue`): the final URL, the status code, and the
    /// effective truncation the render text reflects.
    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        let result = result_from_value(value);
        let rendered = compute_fetch_output(&result, self.max_output_chars);
        let mut meta = Map::new();
        meta.insert("url".to_string(), Value::String(result.url));
        meta.insert(
            "statusCode".to_string(),
            Value::Number(serde_json::Number::from(result.status_code)),
        );
        meta.insert("truncated".to_string(), Value::Bool(rendered.truncated));
        Some(Value::Object(meta))
    }

    /// Provider reads do not mutate parent-agent state.
    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }
}
