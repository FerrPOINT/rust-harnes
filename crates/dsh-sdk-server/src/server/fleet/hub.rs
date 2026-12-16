//! Fleet-owned model invocation on the exact native session and generation.

#[cfg(test)]
mod tests;
mod wire;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dsh_llm::error::{LlmError, codes};
use dsh_llm::provider::{ChunkStream, LlmProvider, LlmProviderInfo, LlmRequest, PreparedLlmCall};
use dsh_llm::retry::{ResolvedBackoff, ResolvedRetryPolicy};
use dsh_loop::LoopSession;
use dsh_protocol::events::SessionEventKind;
use dsh_protocol::fleet::FleetHubCall;
use dsh_protocol::ids::FLEET_RUN_PREFIX;
use dsh_protocol::llm::{LlmCallConfig, LlmCallConfigAdapterDefaults, StreamChunk};
use dsh_protocol::session::SessionRecord;
use reqwest::{Client, Response, StatusCode, header::HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use super::{SdkError, background_run, digest, journal};

pub const PROVIDER: &str = "fleet-hub";
const CALLBACK_HEADER: &str = "x-fleet-hub-callback";
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

/// Callback origin and file provisioned by Fleet for this generation.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubCallbackConfig {
    pub origin: String,
    pub credential_file: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    generation: String,
    token: String,
}

pub(crate) struct HubRoute {
    owner: u64,
    deployment: String,
    generation: String,
    revision: String,
    endpoint: Url,
    proof: HeaderValue,
    model: String,
    research: bool,
    client: Client,
    retry: ResolvedRetryPolicy,
}

impl HubRoute {
    pub(super) async fn load(
        config: HubCallbackConfig,
        deployment: &str,
        revision: &str,
        model: &str,
        research: bool,
    ) -> Result<Self, SdkError> {
        let invalid = || SdkError::validation("Invalid Fleet signed model configuration");
        let origin = Url::parse(&config.origin).map_err(|_| invalid())?;
        let canonical = origin.origin().ascii_serialization();
        if !matches!(origin.scheme(), "http" | "https")
            || (config.origin != canonical && config.origin != format!("{canonical}/"))
            || !uuid(deployment)
            || !digest(revision)
            || !(2..=63).contains(&model.len())
            || !model.as_bytes()[0].is_ascii_lowercase()
            || !model
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(invalid());
        }
        let content = tokio::fs::read(&config.credential_file)
            .await
            .map_err(|_| SdkError::validation("Fleet model callback credential is unavailable"))?;
        let credential: Credential = serde_json::from_slice(&content).map_err(|_| invalid())?;
        if !uuid(&credential.generation)
            || !credential.token.strip_prefix("fc_").is_some_and(digest)
        {
            return Err(invalid());
        }
        let path = format!(
            "/internal/v1/agents/{deployment}/generations/{}/hub-calls",
            credential.generation
        );
        let endpoint = origin.join(&path).map_err(|_| invalid())?;
        let mut proof = HeaderValue::from_str(&credential.token).map_err(|_| invalid())?;
        proof.set_sensitive(true);
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| invalid())?;
        Ok(Self {
            owner: dsh_llm::provider::provider_instance_id(),
            deployment: deployment.to_owned(),
            generation: credential.generation,
            revision: revision.to_owned(),
            endpoint,
            proof,
            model: model.to_owned(),
            research,
            client,
            retry: ResolvedRetryPolicy::Normal {
                max_retries: 0,
                retryable_codes: Vec::new(),
                backoff: ResolvedBackoff {
                    initial_delay_ms: 500.0,
                    max_delay_ms: 10_000.0,
                    jitter_ratio: 0.0,
                },
            },
        })
    }

    pub(crate) fn prepare(&self, config: &LlmCallConfig) -> Result<PreparedLlmCall, LlmError> {
        if config.provider != PROVIDER || config.model != self.model || config.stop.is_some() {
            return Err(LlmError::new(
                "Invalid Fleet signed model route or unsupported stop sequences",
                codes::INVALID_REQUEST,
            ));
        }
        Ok(PreparedLlmCall::new(
            self.owner,
            config.clone(),
            self.retry.clone(),
            LlmCallConfigAdapterDefaults {
                reasoning_effort: None,
                max_tokens: None,
            },
            None,
        ))
    }

    pub(crate) fn bind(self: &Arc<Self>, session: LoopSession) -> Arc<dyn LlmProvider> {
        self.bind_session(session.clone(), session)
    }

    /// Use the accepted Fleet run as billing and authorization owner of a local child.
    pub(crate) fn bind_session(
        self: &Arc<Self>,
        run: LoopSession,
        session: LoopSession,
    ) -> Arc<dyn LlmProvider> {
        Arc::new(HubProvider {
            route: self.clone(),
            run,
            session,
        })
    }

    fn allows_research_chat(&self, id: &str) -> bool {
        if matches!(background_run(id, &self.deployment), Ok(Some(_))) {
            return true;
        }
        id.strip_prefix("fleet:")
            .and_then(|id| id.split_once(':'))
            .is_some_and(|(session, agent)| uuid(session) && agent == self.deployment)
    }

    async fn call(&self, packet: &FleetHubCall) -> Result<Vec<StreamChunk>, LlmError> {
        let first = self
            .client
            .post(self.endpoint.clone())
            .header(CALLBACK_HEADER, self.proof.clone())
            .json(packet)
            .send()
            .await;
        if let Some(result) = response(first, false).await? {
            return wire::completion(&result);
        }
        // After an uncertain response, only query the original request.
        let mut lookup = self.endpoint.clone();
        lookup.set_path(&format!("{}/{}", self.endpoint.path(), packet.request_id));
        lookup
            .query_pairs_mut()
            .append_pair("native_run_id", &packet.native_run_id);
        for delay in [0, 250, 500, 1000, 2000, 4000] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let original = self
                .client
                .get(lookup.clone())
                .header(CALLBACK_HEADER, self.proof.clone())
                .timeout(Duration::from_secs(10))
                .send()
                .await;
            if let Some(result) = response(original, true).await? {
                return wire::completion(&result);
            }
        }
        Err(LlmError::new(
            "Original signed AI Hub result remains unavailable",
            codes::TRANSPORT,
        )
        .with_request_id(packet.request_id.clone()))
    }
}

struct HubProvider {
    route: Arc<HubRoute>,
    run: LoopSession,
    session: LoopSession,
}

#[async_trait]
impl LlmProvider for HubProvider {
    fn provider_info(&self) -> LlmProviderInfo {
        LlmProviderInfo {
            id: PROVIDER.to_owned(),
            name: "Fleet AI Hub".to_owned(),
        }
    }

    fn retry_policy(&self) -> &ResolvedRetryPolicy {
        &self.route.retry
    }

    async fn prepare_call(
        &self,
        config: &LlmCallConfig,
        cancel: CancellationToken,
    ) -> Result<PreparedLlmCall, LlmError> {
        if cancel.is_cancelled() {
            return Err(aborted());
        }
        self.route.prepare(config)
    }

    fn stream(
        &self,
        prepared: PreparedLlmCall,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> ChunkStream {
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        let route = self.route.clone();
        let run = self.run.clone();
        let session = self.session.clone();
        let producer = tokio::spawn(async move {
            let call = async {
                if !prepared.belongs_to(route.owner) {
                    return Err(LlmError::new(
                        "Wrong Fleet model callback for the prepared request",
                        codes::INVALID_PREPARED_CALL,
                    ));
                }
                let packet = packet(&route, &run, &session, prepared.config(), &request).await?;
                route.call(&packet).await
            };
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(aborted()),
                result = call => result,
            };
            match result {
                Ok(chunks) => {
                    for chunk in chunks {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => {
                                let _ = sender.send(Err(aborted())).await;
                                return;
                            }
                            sent = sender.send(Ok(chunk)) => if sent.is_err() { return },
                        }
                    }
                }
                Err(error) => {
                    let _ = sender.send(Err(error)).await;
                }
            }
        });
        ChunkStream::new(receiver, producer)
    }
}

async fn packet(
    route: &HubRoute,
    run: &LoopSession,
    session: &LoopSession,
    config: &LlmCallConfig,
    request: &LlmRequest,
) -> Result<FleetHubCall, LlmError> {
    let unavailable = || {
        LlmError::new(
            "No accepted Fleet model session at this turn boundary",
            codes::INVALID_REQUEST,
        )
    };
    let id = session.id().await;
    let run_id = run.id().await;
    if request.session_id.as_ref() != Some(&id)
        || !run_id
            .as_str()
            .strip_prefix(FLEET_RUN_PREFIX)
            .is_some_and(digest)
    {
        return Err(unavailable());
    }
    let records = run.committed_records().await.map_err(|_| unavailable())?;
    let accepted = journal::admission(&records).ok_or_else(unavailable)?;
    if accepted.identity.deployment_id != route.deployment
        || accepted.identity.revision != route.revision
        || (route.research
            && (accepted.identity.task_scope.is_some()
                || !route.allows_research_chat(&accepted.identity.session_id)))
    {
        return Err(unavailable());
    }
    let (root_turn, root_step) = boundary(&records).ok_or_else(unavailable)?;
    if root_turn <= accepted.seq {
        return Err(unavailable());
    }
    let identity = if run_id == id {
        json!([
            route.deployment,
            route.generation,
            id,
            root_turn,
            root_step,
            request.purpose
        ])
    } else {
        let admitted_child = records.iter().any(|record| {
            matches!(record, SessionRecord::Event(event)
                if event.seq.0 > accepted.seq
                    && matches!(&event.kind, SessionEventKind::SubagentCatalog(child)
                        if child.child_id == id
                            && child.mode == dsh_protocol::events::SubagentCatalogMode::Continuable))
        });
        if !admitted_child {
            return Err(unavailable());
        }
        let child_records = session
            .committed_records()
            .await
            .map_err(|_| unavailable())?;
        let (turn, step) = boundary(&child_records).ok_or_else(unavailable)?;
        json!([
            route.deployment,
            route.generation,
            run_id,
            id,
            turn,
            step,
            request.purpose
        ])
    };
    let invocation = dsh_llm::chat_completions::invocation(
        config,
        request,
        dsh_llm::chat_completions::ChatTransport::SignedHub,
    )?;
    let request_id = request_id(identity, &invocation);
    Ok(FleetHubCall {
        request_id,
        native_run_id: run_id.as_str().to_owned(),
        invocation,
    })
}

fn boundary(records: &[SessionRecord]) -> Option<(u64, Option<u64>)> {
    let mut step = None;
    for record in records.iter().rev() {
        let SessionRecord::Event(event) = record else {
            continue;
        };
        match event.kind {
            SessionEventKind::TurnEnd(_) => return None,
            SessionEventKind::TurnStart(_) => return Some((event.seq.0, step)),
            SessionEventKind::StepStart(_) if step.is_none() => step = Some(event.seq.0),
            _ => {}
        }
    }
    None
}

fn request_id(identity: Value, invocation: &Value) -> String {
    let hash = Sha256::digest(json!(["pdlc-dsh-hub-call/v1", identity, invocation]).to_string());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    bytes[6] = (bytes[6] & 15) | 128;
    bytes[8] = (bytes[8] & 63) | 128;
    Uuid::from_bytes(bytes).to_string()
}

async fn response(
    result: Result<Response, reqwest::Error>,
    lookup: bool,
) -> Result<Option<Value>, LlmError> {
    let Ok(mut response) = result else {
        return Ok(None);
    };
    let status = response.status();
    if status.is_server_error() || (lookup && status == StatusCode::NOT_FOUND) {
        return Ok(None);
    }
    if status.is_redirection() {
        return Err(LlmError::new(
            "Fleet model callback attempted a redirect",
            codes::INVALID_RESPONSE,
        ));
    }
    if lookup
        && status.is_success()
        && response
            .headers()
            .get("x-aihub-result")
            .is_none_or(|value| value != "original")
    {
        return Err(LlmError::new(
            "Fleet lookup did not return the original result",
            codes::INVALID_RESPONSE,
        ));
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= MAX_REPLY_BYTES => {
                bytes.extend_from_slice(&chunk)
            }
            Ok(Some(_)) => {
                return Err(LlmError::new(
                    "Fleet model callback response is too large",
                    codes::INVALID_RESPONSE,
                ));
            }
            Ok(None) => break,
            Err(_) => return Ok(None),
        }
    }
    let value = serde_json::from_slice::<Value>(&bytes).ok();
    if status.is_success() {
        return value.map(Some).ok_or_else(|| {
            LlmError::new("Fleet returned invalid model JSON", codes::INVALID_RESPONSE)
        });
    }
    let code = value
        .as_ref()
        .and_then(|value| value["error"]["code"].as_str());
    if status == StatusCode::CONFLICT
        && matches!(code, Some("request_in_progress" | "request_unknown"))
    {
        return Ok(None);
    }
    let failure = match (status, code) {
        (_, Some("context_length_exceeded")) => codes::CONTEXT_WINDOW_EXCEEDED,
        (_, Some("budget_exceeded" | "request_limit_exceeded")) => codes::ACCOUNT_QUOTA,
        (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) => codes::AUTH,
        (StatusCode::TOO_MANY_REQUESTS, _) => codes::RATE_LIMIT,
        _ => codes::INVALID_REQUEST,
    };
    Err(LlmError::new("Fleet model callback was denied", failure)
        .with_status(i64::from(status.as_u16())))
}

fn aborted() -> LlmError {
    LlmError::new("Fleet model call was cancelled", codes::ABORTED)
}

fn uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| !id.is_nil() && id.to_string() == text)
}
