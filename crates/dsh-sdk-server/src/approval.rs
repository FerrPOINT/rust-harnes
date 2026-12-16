//! The `approval/request` bridge: a global `tools/pre-execute` hook that
//! resolves `ask` decisions through the SDK client or the native Fleet run.
//!
//! TS routes the same decision through the `approval/request` Cordis event:
//! the SDK server answers it with a transport request when the client
//! enabled `approvalRequests` and the server owns the agent, and delegates
//! (`next()`) otherwise. The hook mirrors that split: an unanswered `ask`
//! falls through to the pipeline, which denies it with the
//! `APPROVAL_UNAVAILABLE` identity, exactly as a TS composition without an
//! approval answerer does.
//!
//! The execution's registry scope identifies the owning session. Tool-call
//! IDs are supplied by the model and can repeat across sessions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dsh_loop::LoopSession;
use dsh_protocol::events::{
    ApprovalAskedData, ApprovalDecidedData, ApprovalOutcome, ApprovalPolicy, SessionEventKind,
    ToolError as ToolErrorInfo,
};
use dsh_protocol::fleet::FleetInteraction;
use dsh_protocol::ids::{ApprovalRequestId, FLEET_RUN_PREFIX, ToolCallId};
use dsh_protocol::jsonrpc::{ApprovalRequestParams, method};
use dsh_sandbox::escalation::{EscalationApprover, EscalationAsk, EscalationOutcome};
use dsh_tools::{
    APPROVAL_CANCELLED, APPROVAL_ERROR_NAME, APPROVAL_REJECTED, APPROVAL_UNAVAILABLE,
    PreExecuteNext, PreToolDecision, Registration, ScopeId, ToolExecution, ToolRegistry,
};
use serde_json::Value;

use crate::fleet_interactions::{Answer, FleetInteractions};
use crate::server::lock;
use crate::transport::JsonRpcPeer;

fn approval_info(code: &str) -> Option<ToolErrorInfo> {
    Some(ToolErrorInfo {
        name: APPROVAL_ERROR_NAME.to_string(),
        code: code.to_string(),
        reason: None,
    })
}

fn deny(reason: String, code: &str) -> PreToolDecision {
    PreToolDecision::Deny {
        reason,
        info: approval_info(code),
    }
}

fn unavailable(tool_name: &str) -> PreToolDecision {
    deny(
        format!("tool {tool_name:?} requires approval, but no approval channel is available"),
        APPROVAL_UNAVAILABLE,
    )
}

/// Session lookup by the scope attached to the execution.
pub type SessionLookup = Arc<dyn Fn(ScopeId) -> Option<LoopSession> + Send + Sync>;

/// Shared state of the approval bridge.
pub struct ApprovalBridge {
    /// `approvalRequests` from `initialize`.
    pub enabled: Arc<AtomicBool>,
    /// The currently attached transport (server-owned slot).
    pub peer_slot: Arc<Mutex<Option<JsonRpcPeer>>>,
    pub(crate) fleet: Arc<FleetInteractions>,
    /// Session lookup by the owning agent's scope.
    pub session_of: SessionLookup,
}

enum ApprovalReply {
    NotRouted,
    Decided(ApprovalOutcome),
    Invalid,
}

impl ApprovalBridge {
    /// Run the waterfall and resolve its `ask` through the SDK client.
    async fn decide<'a>(
        &self,
        exec: &'a ToolExecution,
        next: PreExecuteNext<'a>,
    ) -> PreToolDecision {
        let decision = next.run(exec).await;
        let PreToolDecision::Ask { reason } = decision else {
            return decision;
        };
        let tool_name = exec.name();
        match self.request(exec, reason.clone()).await {
            ApprovalReply::NotRouted => PreToolDecision::Ask { reason },
            ApprovalReply::Decided(ApprovalOutcome::AllowedOnce) => PreToolDecision::Allow,
            ApprovalReply::Decided(ApprovalOutcome::Rejected) => deny(
                format!("the user rejected tool {tool_name:?}"),
                APPROVAL_REJECTED,
            ),
            ApprovalReply::Decided(ApprovalOutcome::Cancelled)
                if exec.cancel_token().is_cancelled() =>
            {
                PreToolDecision::Cancel
            }
            ApprovalReply::Decided(ApprovalOutcome::Cancelled) => deny(
                format!("approval for tool {tool_name:?} was cancelled"),
                APPROVAL_CANCELLED,
            ),
            ApprovalReply::Decided(ApprovalOutcome::Unavailable) => unavailable(tool_name),
            ApprovalReply::Invalid => PreToolDecision::Deny {
                reason: "approval/request response requires an allowed-once, rejected, or \
                         cancelled outcome"
                    .to_string(),
                info: None,
            },
        }
    }

    /// Ask through the current transport and commit the outcome before any
    /// caller may use it. The recorded policy also governs resumed sessions.
    async fn request(&self, exec: &ToolExecution, reason: Option<String>) -> ApprovalReply {
        if !self.enabled.load(Ordering::Acquire) {
            return ApprovalReply::NotRouted;
        }
        let Some(session) = exec.agent().and_then(|scope| (self.session_of)(scope)) else {
            return ApprovalReply::NotRouted;
        };
        if session.approval_policy().await != ApprovalPolicy::Ask {
            return ApprovalReply::NotRouted;
        }
        if exec.cancel_token().is_cancelled() {
            return ApprovalReply::Decided(ApprovalOutcome::Cancelled);
        }
        let approval_id = ApprovalRequestId::new(uuid::Uuid::new_v4().to_string());
        let params = ApprovalRequestParams {
            session_id: session.id().await,
            tool_name: exec.name().to_string(),
            call_id: Some(exec.call_id().clone()),
            reason,
        };
        if let Err(error) = session
            .append(
                SessionEventKind::ApprovalAsked(ApprovalAskedData {
                    id: approval_id.clone(),
                    tool_name: params.tool_name.clone(),
                    call_id: params.call_id.clone(),
                    reason: params.reason.clone(),
                }),
                None,
                None,
            )
            .await
        {
            tracing::warn!("approval/asked could not be recorded: {error}");
            return ApprovalReply::Decided(ApprovalOutcome::Unavailable);
        }
        if let Err(error) = session.flush().await {
            tracing::warn!("approval/asked could not be persisted: {error}");
            return ApprovalReply::Decided(ApprovalOutcome::Unavailable);
        }

        let mut reply = if params.session_id.as_str().starts_with(FLEET_RUN_PREFIX) {
            self.fleet_answer(&session, approval_id.as_str(), exec, &params)
                .await
        } else {
            self.transport_answer(exec, params).await
        };
        if matches!(reply, ApprovalReply::Decided(ApprovalOutcome::AllowedOnce)) {
            if exec.cancel_token().is_cancelled() {
                reply = ApprovalReply::Decided(ApprovalOutcome::Cancelled);
            } else if !self.enabled.load(Ordering::Acquire)
                || session.approval_policy().await != ApprovalPolicy::Ask
            {
                reply = ApprovalReply::Decided(ApprovalOutcome::Unavailable);
            }
        }
        let outcome = match reply {
            ApprovalReply::Decided(outcome) => outcome,
            ApprovalReply::Invalid | ApprovalReply::NotRouted => ApprovalOutcome::Unavailable,
        };
        if self.record(&session, &approval_id, outcome).await {
            reply
        } else {
            ApprovalReply::Decided(ApprovalOutcome::Unavailable)
        }
    }

    async fn fleet_answer(
        &self,
        session: &LoopSession,
        id: &str,
        exec: &ToolExecution,
        params: &ApprovalRequestParams,
    ) -> ApprovalReply {
        let prompt = params
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map_or_else(|| format!("Confirm {}", params.tool_name), str::to_owned);
        if prompt.len() > 16_384 {
            return ApprovalReply::Decided(ApprovalOutcome::Unavailable);
        }
        let request = FleetInteraction::Approval {
            request_id: id.to_owned(),
            prompt,
        };
        let answer = self.fleet.ask(session, request, exec.cancel_token()).await;
        let outcome = match answer {
            Ok(Answer::Approval(outcome)) => outcome,
            _ if exec.cancel_token().is_cancelled() => ApprovalOutcome::Cancelled,
            _ => ApprovalOutcome::Unavailable,
        };
        ApprovalReply::Decided(outcome)
    }

    async fn transport_answer(
        &self,
        exec: &ToolExecution,
        params: ApprovalRequestParams,
    ) -> ApprovalReply {
        let peer = lock(&self.peer_slot).clone();
        let Some(peer) = peer else {
            return ApprovalReply::Decided(ApprovalOutcome::Unavailable);
        };
        let params = match serde_json::to_value(params) {
            Ok(params) => params,
            Err(error) => {
                tracing::warn!("approval/request params could not be serialized: {error}");
                return ApprovalReply::Decided(ApprovalOutcome::Unavailable);
            }
        };
        let response = tokio::select! {
            biased;
            () = exec.cancel_token().cancelled() => {
                return ApprovalReply::Decided(ApprovalOutcome::Cancelled);
            }
            response = peer.request(method::APPROVAL_REQUEST, params) => response,
        };
        let response = match response {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("approval/request transport failure: {error}");
                return ApprovalReply::Decided(ApprovalOutcome::Unavailable);
            }
        };
        if !lock(&self.peer_slot)
            .as_ref()
            .is_some_and(|attached| attached.same(&peer))
        {
            return ApprovalReply::Decided(ApprovalOutcome::Unavailable);
        }
        match response.get("outcome").and_then(Value::as_str) {
            Some("allowed-once") => ApprovalReply::Decided(ApprovalOutcome::AllowedOnce),
            Some("rejected") => ApprovalReply::Decided(ApprovalOutcome::Rejected),
            Some("cancelled") => ApprovalReply::Decided(ApprovalOutcome::Cancelled),
            _ => ApprovalReply::Invalid,
        }
    }

    /// Commit the decision before it can authorize execution.
    async fn record(
        &self,
        session: &LoopSession,
        approval_id: &ApprovalRequestId,
        outcome: ApprovalOutcome,
    ) -> bool {
        if let Err(error) = session
            .append(
                SessionEventKind::ApprovalDecided(ApprovalDecidedData {
                    id: approval_id.clone(),
                    outcome,
                }),
                None,
                None,
            )
            .await
        {
            tracing::warn!("approval/decided could not be recorded: {error}");
            return false;
        }
        if let Err(error) = session.flush().await {
            tracing::warn!("approval/decided could not be persisted: {error}");
            return false;
        }
        true
    }
}

#[async_trait::async_trait]
impl EscalationApprover<ToolExecution, ToolCallId> for ApprovalBridge {
    async fn request(
        &self,
        ask: EscalationAsk<'_, ToolExecution, ToolCallId>,
    ) -> EscalationOutcome {
        match self.request(ask.agent, Some(ask.reason)).await {
            ApprovalReply::Decided(ApprovalOutcome::AllowedOnce) => EscalationOutcome::AllowedOnce,
            ApprovalReply::Decided(ApprovalOutcome::Rejected) => EscalationOutcome::Rejected,
            ApprovalReply::Decided(ApprovalOutcome::Cancelled) => EscalationOutcome::Cancelled,
            _ => EscalationOutcome::Unavailable,
        }
    }
}

/// Install the bridge as a global `tools/pre-execute` hook; the returned
/// registration must be kept alive for the hook to stay attached.
pub fn install(registry: &ToolRegistry, bridge: Arc<ApprovalBridge>) -> Registration {
    registry.on_pre_execute(
        None,
        Arc::new(move |exec, next| {
            let bridge = bridge.clone();
            Box::pin(async move { bridge.decide(exec, next).await })
        }),
    )
}
