//! Authenticated HTTP and SSE surface consumed by Fleet.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use dsh_protocol::events::ApprovalOutcome;
use dsh_protocol::fleet::{
    FleetRunIdentity, FleetTaskScope, FleetTrackerTask, FleetWorkspaceCommand,
};
use dsh_protocol::jsonrpc::UserQuestionResult;
use futures_util::{TryStreamExt, stream};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

use super::journal::CursorEvent;
use super::workspace::{WORKSPACE_REQUEST_LIMIT, WORKSPACE_ROUTE};
use super::{FleetServer, digest, identifier, valid_run_id};
use crate::error::SdkError;
use crate::fleet_interactions::Answer;

const BODY_LIMIT: usize = 2 * 1024 * 1024;
const INPUT_LIMIT: usize = 1024 * 1024;
const DEPLOYMENT_REVISION: &str = "x-dsh-deployment-revision";
const MAX_CURSOR: u64 = 9_007_199_254_740_991;

#[derive(Clone)]
struct Transport {
    server: Arc<FleetServer>,
    shutdown: CancellationToken,
}

#[derive(Debug)]
pub(super) struct FleetError(StatusCode, &'static str);

impl FleetError {
    pub fn missing() -> Self {
        Self(StatusCode::NOT_FOUND, "Run not found")
    }

    pub fn conflict(message: &'static str) -> Self {
        Self(StatusCode::CONFLICT, message)
    }

    pub fn scope(message: &'static str) -> Self {
        Self(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    pub(super) fn bad(message: &'static str) -> Self {
        Self(StatusCode::BAD_REQUEST, message)
    }

    pub(super) fn unavailable() -> Self {
        Self(
            StatusCode::SERVICE_UNAVAILABLE,
            "DSH run transport unavailable",
        )
    }
}

impl From<SdkError> for FleetError {
    fn from(error: SdkError) -> Self {
        tracing::debug!(error_kind = ?std::mem::discriminant(&error), "Fleet run operation failed");
        Self::unavailable()
    }
}

impl IntoResponse for FleetError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}

pub(super) fn router(server: Arc<FleetServer>, shutdown: CancellationToken) -> Router {
    let transport = Transport { server, shutdown };
    let router = Router::new()
        .route("/health", get(health))
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/runs", post(submit))
        .route("/v1/runs/lookup", post(lookup))
        .route("/v1/runs/{run_id}", get(status))
        .route("/v1/runs/{run_id}/events", get(events))
        .route("/v1/runs/{run_id}/stop", post(stop))
        .route("/v1/runs/{run_id}/steer", post(steer))
        .route("/v1/runs/{run_id}/approval", post(approval))
        .route("/v1/runs/{run_id}/question", post(question));
    let router = if transport.server.workspace.is_some() {
        router.route(WORKSPACE_ROUTE, post(workspace_command))
    } else {
        router
    };
    router
        .fallback(|| async { FleetError(StatusCode::NOT_FOUND, "Unknown endpoint") })
        .method_not_allowed_fallback(|| async {
            FleetError(StatusCode::METHOD_NOT_ALLOWED, "Unsupported method")
        })
        .layer(middleware::from_fn_with_state(transport.clone(), authorize))
        .with_state(transport)
}

async fn authorize(State(state): State<Transport>, request: Request, next: Next) -> Response {
    let supplied = header_text(request.headers(), "authorization")
        .unwrap_or_default()
        .as_bytes();
    let expected = state.server.bearer.as_bytes();
    let mut response = if !bool::from(supplied.ct_eq(expected)) {
        FleetError(StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
    } else if state.shutdown.is_cancelled() || state.server.sdk.is_shutting_down() {
        FleetError(StatusCode::SERVICE_UNAVAILABLE, "DSH is not ready").into_response()
    } else if request.uri().query().is_some() || request.uri().path().contains('%') {
        FleetError(StatusCode::NOT_FOUND, "Unknown endpoint").into_response()
    } else {
        next.run(request).await
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn health() -> Json<Value> {
    Json(json!({"status":"healthy"}))
}

async fn capabilities(State(state): State<Transport>) -> Json<Value> {
    let mut capabilities = json!({
        "object":"dsh.api_server.capabilities",
        "platform":"dsh",
        "deployment_id":state.server.deployment,
        "deployment_revision":state.server.revision,
        "auth":{"type":"bearer","required":true},
        "runtime":{"mode":"server_agent","tool_execution":"server","split_runtime":false},
        "features":{
            "runs_idempotency":{"supported":true,"durable":true,"retention_seconds":null},
            "run_submission":true,
            "run_acceptance_lookup":true,
            "run_status":true,
            "run_events_sse":true,
            "run_stop":true,
            "run_steer":true,
            "run_approval":true,
            "run_approval_response":true,
            "approval_events":true,
            "run_question_response":true,
            "question_events":true
        },
        "endpoints":{
            "runs":{"method":"POST","path":"/v1/runs"},
            "run_acceptance_lookup":{"method":"POST","path":"/v1/runs/lookup"},
            "run_status":{"method":"GET","path":"/v1/runs/{run_id}"},
            "run_events":{"method":"GET","path":"/v1/runs/{run_id}/events"},
            "run_stop":{"method":"POST","path":"/v1/runs/{run_id}/stop"},
            "run_steer":{"method":"POST","path":"/v1/runs/{run_id}/steer"},
            "run_approval":{"method":"POST","path":"/v1/runs/{run_id}/approval"},
            "run_question":{"method":"POST","path":"/v1/runs/{run_id}/question"}
        }
    });
    if let Some(workflow) = &state.server.workflow {
        capabilities["features"]["workflow_task_binding"] = json!(true);
        capabilities["workflow_environment_sha256"] = json!(workflow.proof());
    }
    if let Some(workspace) = &state.server.workspace {
        capabilities["features"]["workspace_command"] = json!(true);
        capabilities["workspace_command_sha256"] = json!(workspace.sha256());
        capabilities["endpoints"]["workspace_command"] =
            json!({"method":"POST","path":WORKSPACE_ROUTE});
    }
    if let Some(research) = &state.server.research {
        capabilities["features"]["background_run_binding"] = json!(true);
        capabilities["research_policy_sha256"] = json!(research.sha256());
        capabilities["workflow_environment_sha256"] = json!(research.proof());
    }
    if state.server.sdk.inner.hub.is_some() {
        capabilities["features"]["signed_hub_callback"] = json!(true);
    }
    Json(capabilities)
}

async fn workspace_command(
    State(state): State<Transport>,
    request: Request,
) -> Result<Json<Value>, FleetError> {
    let Some(workspace) = state.server.workspace.clone() else {
        return Err(FleetError(StatusCode::NOT_FOUND, "Unknown endpoint"));
    };
    if header_text(request.headers(), DEPLOYMENT_REVISION) != Some(state.server.revision.as_str()) {
        return Err(FleetError::conflict(
            "Original DSH configuration is required",
        ));
    }
    let (parts, body) = request.into_parts();
    let (value, _) = read_json(&parts.headers, body, WORKSPACE_REQUEST_LIMIT).await?;
    let command = serde_json::from_value::<FleetWorkspaceCommand>(Value::Object(value))
        .map_err(|_| FleetError::bad("Invalid workspace request"))?;
    let stdout = tokio::spawn(async move {
        let workflow = state
            .server
            .workflow
            .as_ref()
            .ok_or_else(FleetError::unavailable)?;
        workspace
            .execute(command, workflow.environment(), state.shutdown)
            .await
            .map_err(|status| FleetError(status, "Workspace command rejected"))
    })
    .await
    .map_err(|_| FleetError::unavailable())??;
    Ok(Json(json!({"stdout":stdout})))
}

async fn submit(State(state): State<Transport>, request: Request) -> Result<Response, FleetError> {
    admit(state, request, false).await
}

async fn lookup(State(state): State<Transport>, request: Request) -> Result<Response, FleetError> {
    admit(state, request, true).await
}

async fn admit(state: Transport, request: Request, lookup: bool) -> Result<Response, FleetError> {
    let (parts, body) = request.into_parts();
    let key = header_text(&parts.headers, "idempotency-key")
        .filter(|key| identifier(key))
        .ok_or_else(|| FleetError::bad("Invalid operation key"))?;
    let revision = header_text(&parts.headers, DEPLOYMENT_REVISION)
        .filter(|revision| digest(revision))
        .ok_or_else(|| FleetError::bad("Invalid deployment revision"))?;
    let (request, request_hash) = read_json(&parts.headers, body, BODY_LIMIT).await?;
    let submission = Submit::parse(
        key,
        revision,
        request,
        request_hash,
        &state.server.deployment,
    )?;
    // Dropping an HTTP request must not cancel an in-flight journal commit.
    let receipt = tokio::spawn(async move { state.server.accept(submission, lookup).await })
        .await
        .map_err(|_| FleetError::unavailable())??;
    let session_id =
        HeaderValue::from_str(&receipt.session_id).map_err(|_| FleetError::unavailable())?;
    let mut response = (
        if lookup {
            StatusCode::OK
        } else {
            StatusCode::ACCEPTED
        },
        Json(receipt),
    )
        .into_response();
    response
        .headers_mut()
        .insert("x-hermes-session-id", session_id);
    Ok(response)
}

pub(super) struct Submit {
    pub key: String,
    pub input: String,
    pub identity: FleetRunIdentity,
    model: Option<Value>,
    provider: Option<Value>,
    background: bool,
    unknown_fields: bool,
}

impl Submit {
    fn parse(
        key: &str,
        revision: &str,
        request: Map<String, Value>,
        request_hash: String,
        deployment: &str,
    ) -> Result<Self, FleetError> {
        let session_id = request
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| identifier(id));
        let input = run_input(request.get("input"));
        let (Some(session_id), Some(input)) = (session_id, input) else {
            return Err(FleetError::bad("Invalid Fleet input or session"));
        };
        let task_scope = task_scope(&request, deployment)?;
        let background = super::background_run(session_id, deployment)
            .map_err(|_| FleetError::scope("Invalid Fleet run scope"))?
            .is_some();
        if background && task_scope.is_some() {
            return Err(FleetError::scope("Conflicting Fleet run scopes"));
        }
        let unknown_fields = request.keys().any(|key| {
            !matches!(
                key.as_str(),
                "session_id" | "input" | "model" | "provider" | "workflow_task" | "tracker_task"
            )
        });
        Ok(Self {
            key: key.to_owned(),
            input: input.to_owned(),
            identity: FleetRunIdentity {
                session_id: session_id.to_owned(),
                deployment_id: deployment.to_owned(),
                revision: revision.to_owned(),
                request_hash,
                task_scope,
            },
            model: request.get("model").cloned(),
            provider: request.get("provider").cloned(),
            background,
            unknown_fields,
        })
    }

    pub fn supports(
        &self,
        provider: &str,
        model: &str,
        workflow: bool,
        workspace: bool,
        research: bool,
    ) -> bool {
        !self.unknown_fields
            && (!self.background || research)
            && self.identity.task_scope.as_ref().is_none_or(|scope| {
                workflow && (scope.tracker.forge_session_id.is_none() || workspace)
            })
            && self
                .model
                .as_ref()
                .is_none_or(|value| value.as_str() == Some(model))
            && self
                .provider
                .as_ref()
                .is_none_or(|value| value.as_str() == Some(provider))
    }
}

fn task_scope(
    request: &Map<String, Value>,
    deployment: &str,
) -> Result<Option<FleetTaskScope>, FleetError> {
    let invalid = || FleetError::scope("Invalid Fleet run scope");
    let (workflow, tracker) = match (request.get("workflow_task"), request.get("tracker_task")) {
        (None, None) => return Ok(None),
        (Some(Value::String(workflow)), Some(tracker)) if reference(workflow) => {
            (workflow, tracker)
        }
        _ => return Err(invalid()),
    };
    let tracker: FleetTrackerTask =
        serde_json::from_value(tracker.clone()).map_err(|_| invalid())?;
    let ids = [
        &tracker.task_id,
        &tracker.project_id,
        &tracker.agent_id,
        &tracker.assignment_id,
        &tracker.execution_id,
        &tracker.machine_subject,
    ];
    if !ids.into_iter().all(|id| uuid(id))
        || tracker.agent_id != deployment
        || !reference(&tracker.tracker_instance_id)
        || !(1..=MAX_CURSOR).contains(&tracker.assignment_version)
        || tracker
            .forge_session_id
            .as_deref()
            .is_some_and(|id| !uuid(id))
    {
        return Err(invalid());
    }
    Ok(Some(FleetTaskScope {
        workflow: workflow.clone(),
        tracker,
    }))
}

fn uuid(text: &str) -> bool {
    uuid::Uuid::parse_str(text).is_ok_and(|id| !id.is_nil() && id.to_string() == text)
}

fn reference(text: &str) -> bool {
    (1..=128).contains(&text.len()) && !text.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

fn run_input(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|input| !input.trim().is_empty() && input.len() <= INPUT_LIMIT)
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

async fn read_json(
    headers: &HeaderMap,
    body: Body,
    limit: usize,
) -> Result<(Map<String, Value>, String), FleetError> {
    if header_text(headers, "content-type") != Some("application/json") {
        return Err(FleetError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected JSON content",
        ));
    }
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream
        .try_next()
        .await
        .map_err(|_| FleetError::bad("Malformed run request"))?
    {
        if bytes.len() + chunk.len() > limit {
            return Err(FleetError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Run request is too large",
            ));
        }
        bytes.extend(chunk);
    }
    let value = serde_json::from_slice::<Value>(&bytes)
        .map_err(|_| FleetError::bad("Malformed run request"))?;
    let Value::Object(object) = value else {
        return Err(FleetError::bad("Expected a run object"));
    };
    Ok((object, format!("{:x}", Sha256::digest(&bytes))))
}

fn check_id(id: &str) -> Result<(), FleetError> {
    if valid_run_id(id) {
        return Ok(());
    }
    Err(FleetError(StatusCode::NOT_FOUND, "Unknown endpoint"))
}

async fn status(
    State(state): State<Transport>,
    Path(id): Path<String>,
) -> Result<Json<Value>, FleetError> {
    check_id(&id)?;
    Ok(Json(state.server.control(&id, false).await?.view()))
}

async fn stop(
    State(state): State<Transport>,
    Path(id): Path<String>,
) -> Result<Json<Value>, FleetError> {
    check_id(&id)?;
    let run = tokio::spawn(async move { state.server.control(&id, true).await })
        .await
        .map_err(|_| FleetError::unavailable())??;
    Ok(Json(run.view()))
}

async fn steer(
    State(state): State<Transport>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Json<Value>, FleetError> {
    check_id(&id)?;
    let (parts, body) = request.into_parts();
    let (value, _) = read_json(&parts.headers, body, BODY_LIMIT).await?;
    let input = run_input(value.get("input"))
        .filter(|_| value.len() == 1)
        .ok_or_else(|| FleetError::bad("Invalid guidance input"))?
        .to_owned();
    let run_id = id.clone();
    tokio::spawn(async move { state.server.steer(&run_id, &input).await })
        .await
        .map_err(|_| FleetError::unavailable())??;
    Ok(Json(
        json!({"object":"hermes.run.steer","run_id":id,"accepted":true}),
    ))
}

async fn approval(
    State(state): State<Transport>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Json<Value>, FleetError> {
    let (request_id, value) = decision_input(&id, request).await?;
    let choice = value.get("choice").and_then(Value::as_str);
    let resolve_all = value.get("resolve_all").and_then(Value::as_bool);
    let outcome = match (value.len(), resolve_all, choice) {
        (3, Some(false), Some("once")) => ApprovalOutcome::AllowedOnce,
        (3, Some(false), Some("deny")) => ApprovalOutcome::Rejected,
        _ => return Err(FleetError::bad("Expected a decision for one action")),
    };
    let response = json!({
        "object":"hermes.run.approval_response", "run_id":id,
        "request_id":request_id, "resolved":1, "choice":choice,
    });
    record_answer(state, id, request_id, Answer::Approval(outcome)).await?;
    Ok(Json(response))
}

async fn question(
    State(state): State<Transport>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Json<Value>, FleetError> {
    let (request_id, mut value) = decision_input(&id, request).await?;
    let answer = match value.len() {
        2 => value
            .remove("response")
            .and_then(|value| serde_json::from_value::<UserQuestionResult>(value).ok()),
        _ => None,
    }
    .ok_or_else(|| FleetError::bad("Expected a structured question response"))?;
    let response = json!({
        "object":"hermes.run.question_response", "run_id":id,
        "request_id":request_id, "resolved":1,
    });
    record_answer(state, id, request_id, Answer::Question(answer)).await?;
    Ok(Json(response))
}

async fn decision_input(
    id: &str,
    request: Request,
) -> Result<(String, Map<String, Value>), FleetError> {
    check_id(id)?;
    let (parts, body) = request.into_parts();
    let (value, _) = read_json(&parts.headers, body, BODY_LIMIT).await?;
    let request_id = value
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|id| uuid(id))
        .ok_or_else(|| FleetError::bad("Invalid decision request identity"))?
        .to_owned();
    Ok((request_id, value))
}

async fn record_answer(
    state: Transport,
    id: String,
    request_id: String,
    answer: Answer,
) -> Result<(), FleetError> {
    // Keep an accepted reply alive across HTTP disconnect until it is committed.
    tokio::spawn(async move { state.server.respond(&id, &request_id, answer).await })
        .await
        .map_err(|_| FleetError::unavailable())?
}

struct EventStream {
    id: String,
    transport: Transport,
    cursor: Option<u64>,
    queue: VecDeque<CursorEvent>,
    active: bool,
}

impl EventStream {
    async fn next(mut self) -> Option<(Result<Event, Infallible>, Self)> {
        loop {
            if self.transport.shutdown.is_cancelled() {
                return None;
            }
            if let Some(event) = self.queue.pop_front() {
                self.cursor = Some(event.seq);
                let frame = Event::default()
                    .id(event.seq.to_string())
                    .event(event.event)
                    .data(event.payload.to_string());
                return Some((Ok(frame), self));
            }
            if !self.active {
                return None;
            }
            tokio::select! {
                _ = self.transport.shutdown.cancelled() => return None,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
            let run = self
                .transport
                .server
                .get(&self.id, self.cursor)
                .await
                .ok()?;
            self.active = run.status.active();
            self.queue = run.events.into();
        }
    }
}

async fn events(
    State(transport): State<Transport>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, FleetError> {
    check_id(&id)?;
    let cursor = if headers.contains_key("last-event-id") {
        let value = header_text(&headers, "last-event-id")
            .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value <= MAX_CURSOR)
            .ok_or_else(|| FleetError::bad("Invalid event cursor"))?;
        Some(value)
    } else {
        None
    };
    let run = transport.server.control(&id, false).await?;
    let stream = stream::unfold(
        EventStream {
            id,
            transport,
            cursor,
            queue: run
                .events
                .into_iter()
                .filter(|event| cursor.is_none_or(|cursor| event.seq > cursor))
                .collect(),
            active: run.status.active(),
        },
        EventStream::next,
    );
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("heartbeat"),
        )
        .into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}
