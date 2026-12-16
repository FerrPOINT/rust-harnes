//! One-shot operator probe through the normal MCP client and credential store.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dsh_config::Credentials;
use dsh_tools::CancelToken;
use serde::Serialize;

use crate::credentials::CredentialRedactor;
use crate::transport::TransportClose;
use crate::{McpClient, McpError, ServerConfig, ServerInfo};

/// A budget for negotiation and listing. Cleanup uses the server's own close budget.
#[derive(Debug, Clone, Copy)]
pub struct ProbeOptions {
    pub timeout: Duration,
    pub max_pages: usize,
    pub max_tool_names: usize,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            max_pages: 16,
            max_tool_names: 512,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeStage {
    Connect,
    List,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeCatalog {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_info: Option<ServerInfo>,
    pub tool_names: Vec<String>,
    pub truncated: bool,
}

/// Connection and listing outcome with the independent cleanup outcome.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<ProbeStage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<ProbeCatalog>,
    pub duration_ms: u128,
    pub close_confirmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_error: Option<String>,
}

impl ProbeResult {
    fn outcome(started: Instant, stage: ProbeStage, value: Result<ProbeCatalog, String>) -> Self {
        let (catalog, failure) = match value {
            Ok(catalog) => (Some(catalog), None),
            Err(message) => (None, Some(message)),
        };
        Self {
            ok: catalog.is_some(),
            stage: failure.as_ref().map(|_| stage),
            message: failure,
            catalog,
            duration_ms: started.elapsed().as_millis(),
            close_confirmed: true,
            cleanup_error: None,
        }
    }
}

/// Test one configured connection. It has no manager registration or tool
/// invocation path. A committed OAuth grant may refresh as on a normal mount.
pub async fn probe(
    config: &ServerConfig,
    credentials: Arc<Credentials>,
    options: ProbeOptions,
    cancel: &CancelToken,
) -> Result<ProbeResult, McpError> {
    config.validate()?;
    for (field, invalid) in [
        ("timeoutMs", options.timeout.is_zero()),
        ("maxPages", options.max_pages == 0),
        ("maxToolNames", options.max_tool_names == 0),
    ] {
        if invalid {
            return Err(McpError::InvalidConfig {
                server: config.server_name().to_owned(),
                field: field.into(),
                reason: "probe requires a positive value".into(),
            });
        }
    }

    let started = Instant::now();
    let mut stage = ProbeStage::Connect;
    if cancel.is_cancelled() {
        return Ok(ProbeResult::outcome(
            started,
            stage,
            Err("probe aborted".into()),
        ));
    }
    let redactor = Arc::new(CredentialRedactor::new(credentials));
    let binding = redactor.binding(config);
    let client = match McpClient::start_bound(config, redactor, &binding) {
        Ok(client) => client,
        Err(error) => return Ok(ProbeResult::outcome(started, stage, Err(error.to_string()))),
    };

    let budget = options.timeout.saturating_sub(started.elapsed());
    let operation = async {
        client.establish(config, budget).await?;
        stage = ProbeStage::List;
        list(&client, options).await
    };
    let outcome = tokio::select! {
        biased;
        () = cancel.cancelled() => Err("probe aborted".into()),
        result = tokio::time::timeout(budget, operation) => match result {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(_) => Err(format!("MCP probe timed out after {} ms", options.timeout.as_millis())),
        }
    };

    let mut result = ProbeResult::outcome(started, stage, outcome);
    let close_budget = config.close_timeout();
    match tokio::time::timeout(close_budget, client.close_transport(close_budget)).await {
        Ok(Ok(TransportClose::Confirmed)) => {}
        Ok(Ok(TransportClose::SessionCleanupFailed(error))) => result.cleanup_error = Some(error),
        Ok(Err(error)) => {
            result.close_confirmed = false;
            result.cleanup_error = Some(error.to_string());
        }
        Err(_) => {
            result.close_confirmed = false;
            result.cleanup_error = Some(format!(
                "MCP probe cleanup timed out after {} ms",
                close_budget.as_millis()
            ));
        }
    }
    Ok(result)
}

async fn list(client: &McpClient, options: ProbeOptions) -> Result<ProbeCatalog, McpError> {
    let mut catalog = ProbeCatalog {
        server_info: client
            .handshake()
            .as_ref()
            .and_then(|handshake| handshake.server_info.clone()),
        tool_names: Vec::new(),
        truncated: false,
    };
    if !client.supports_tools() {
        return Ok(catalog);
    }

    let mut cursor = None;
    for page_index in 0..options.max_pages {
        let page = client
            .list_tools_page(cursor.as_deref(), options.timeout)
            .await?;
        let available = options.max_tool_names - catalog.tool_names.len();
        let remaining_pages = page.next_cursor.is_some();
        catalog.truncated = page.tools.len() > available
            || (remaining_pages && page_index + 1 == options.max_pages);
        catalog
            .tool_names
            .extend(page.tools.into_iter().take(available).map(|tool| tool.name));
        if catalog.truncated || !remaining_pages {
            break;
        }
        cursor = page.next_cursor;
    }
    Ok(catalog)
}
