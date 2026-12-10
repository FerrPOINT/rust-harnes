//! The `approval/request` bridge: a global `tools/pre-execute` hook that
//! resolves `ask` decisions through the connected SDK client.
//!
//! TS routes the same decision through the `approval/request` Cordis event:
//! the SDK server answers it with a transport request when the client
//! enabled `approvalRequests` and the server owns the agent, and delegates
//! (`next()`) otherwise. The hook mirrors that split: an unanswered `ask`
//! falls through to the pipeline, which denies it with the
//! `APPROVAL_UNAVAILABLE` identity, exactly as a TS composition without an
//! approval answerer does.
//!
//! Correlation: the pipeline hands the hook a `ToolExecution` whose agent
//! scope is loop-internal, so the bridge maps `tool/call` events (committed
//! before the pipeline prepares the call — no race) to their session.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use dsh_loop::LoopSession;
use dsh_protocol::events::{
    ApprovalAskedData, ApprovalDecidedData, ApprovalOutcome, SessionEventKind,
    ToolError as ToolErrorInfo,
};
use dsh_protocol::ids::{ApprovalRequestId, SessionId};
use dsh_protocol::jsonrpc::{ApprovalRequestParams, method};
use dsh_tools::{
    APPROVAL_CANCELLED, APPROVAL_ERROR_NAME, APPROVAL_REJECTED, APPROVAL_UNAVAILABLE,
    PreExecuteNext, PreToolDecision, Registration, ToolExecution, ToolRegistry,
};
use serde_json::Value;

use crate::transport::JsonRpcPeer;

fn lock<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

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

/// Session lookup by id (the server's session map).
pub type SessionLookup = Arc<dyn Fn(&str) -> Option<LoopSession> + Send + Sync>;

/// Shared state of the approval bridge. Cheap to clone.
#[derive(Clone)]
pub struct ApprovalBridge {
    /// `approvalRequests` from `initialize`.
    pub enabled: Arc<AtomicBool>,
    /// The currently attached transport (server-owned slot).
    pub peer_slot: Arc<Mutex<Option<JsonRpcPeer>>>,
    /// `tool/call` correlation: call id → owning session id.
    pub calls: Arc<Mutex<HashMap<String, SessionId>>>,
    /// Session lookup by id.
    pub session_of: SessionLookup,
}

impl ApprovalBridge {
    /// Run the waterfall and resolve its `ask` through the SDK client.
    async fn decide<'a>(
        &self,
        exec: &'a ToolExecution,
        next: PreExecuteNext<'a>,
    ) -> PreToolDecision {
        let tool_name = exec.name().to_string();
        let decision = next.run(exec).await;
        let PreToolDecision::Ask { reason } = decision else {
            return decision;
        };
        if !self.enabled.load(Ordering::Acquire) {
            return PreToolDecision::Ask { reason };
        }
        let session_id = lock(&self.calls).get(exec.call_id().as_str()).cloned();
        let Some(session_id) = session_id else {
            return PreToolDecision::Ask { reason };
        };
        let Some(session) = (self.session_of)(session_id.as_str()) else {
            return PreToolDecision::Ask { reason };
        };
        let approval_id = ApprovalRequestId::new(uuid::Uuid::new_v4().to_string());
        if let Err(error) = session
            .append(
                SessionEventKind::ApprovalAsked(ApprovalAskedData {
                    id: approval_id.clone(),
                    tool_name: tool_name.clone(),
                    call_id: Some(exec.call_id().clone()),
                    reason: reason.clone(),
                }),
                None,
                None,
            )
            .await
        {
            tracing::warn!("approval/asked could not be recorded: {error}");
            return deny(
                format!(
                    "tool {tool_name:?} requires approval, but no approval channel is available"
                ),
                APPROVAL_UNAVAILABLE,
            );
        }
        let peer = lock(&self.peer_slot).clone();
        let Some(peer) = peer else {
            self.record(&session, &approval_id, ApprovalOutcome::Unavailable)
                .await;
            return deny(
                format!(
                    "tool {tool_name:?} requires approval, but no approval channel is available"
                ),
                APPROVAL_UNAVAILABLE,
            );
        };
        let params = ApprovalRequestParams {
            session_id,
            tool_name: tool_name.clone(),
            call_id: Some(exec.call_id().clone()),
            reason,
        };
        let params = match serde_json::to_value(params) {
            Ok(params) => params,
            Err(error) => {
                tracing::warn!("approval/request params could not be serialized: {error}");
                self.record(&session, &approval_id, ApprovalOutcome::Unavailable)
                    .await;
                return deny(
                    format!(
                        "tool {tool_name:?} requires approval, but no approval channel is available"
                    ),
                    APPROVAL_UNAVAILABLE,
                );
            }
        };
        match peer.request(method::APPROVAL_REQUEST, params).await {
            Ok(value) => {
                self.answer(&session, &approval_id, &tool_name, &value)
                    .await
            }
            Err(error) => {
                tracing::warn!("approval/request transport failure: {error}");
                self.record(&session, &approval_id, ApprovalOutcome::Unavailable)
                    .await;
                deny(
                    format!(
                        "tool {tool_name:?} requires approval, but no approval channel is available"
                    ),
                    APPROVAL_UNAVAILABLE,
                )
            }
        }
    }

    /// Map one validated client answer to the pipeline decision.
    async fn answer(
        &self,
        session: &LoopSession,
        approval_id: &ApprovalRequestId,
        tool_name: &str,
        value: &Value,
    ) -> PreToolDecision {
        let outcome = value.get("outcome").and_then(Value::as_str);
        match outcome {
            Some("allowed-once") => {
                self.record(session, approval_id, ApprovalOutcome::AllowedOnce)
                    .await;
                PreToolDecision::Allow
            }
            Some("rejected") => {
                self.record(session, approval_id, ApprovalOutcome::Rejected)
                    .await;
                deny(
                    format!("the user rejected tool {tool_name:?}"),
                    APPROVAL_REJECTED,
                )
            }
            Some("cancelled") => {
                self.record(session, approval_id, ApprovalOutcome::Cancelled)
                    .await;
                deny(
                    format!("approval for tool {tool_name:?} was cancelled"),
                    APPROVAL_CANCELLED,
                )
            }
            // TS throws a TypeError out of the callback, failing the turn; a
            // pre-execute hook has no error channel, so the port denies the
            // call with the TS text instead (recorded deviation).
            _ => PreToolDecision::Deny {
                reason: "approval/request response requires an allowed-once, rejected, or \
                         cancelled outcome"
                    .to_string(),
                info: None,
            },
        }
    }

    /// Append `approval/decided`; a recording failure is warned, never fatal
    /// to the pipeline decision it accompanies.
    async fn record(
        &self,
        session: &LoopSession,
        approval_id: &ApprovalRequestId,
        outcome: ApprovalOutcome,
    ) {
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
        }
    }
}

/// Install the bridge as a global `tools/pre-execute` hook; the returned
/// registration must be kept alive for the hook to stay attached.
pub fn install(registry: &ToolRegistry, bridge: ApprovalBridge) -> Registration {
    registry.on_pre_execute(
        None,
        Arc::new(move |exec, next| {
            let bridge = bridge.clone();
            Box::pin(async move { bridge.decide(exec, next).await })
        }),
    )
}
