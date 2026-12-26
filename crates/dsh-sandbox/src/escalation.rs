//! The escalation vocabulary and choreography shared by every
//! sandbox-enforcing tool family (port of
//! `packages/sandbox/sandbox/src/escalation.ts`): the widening ladder, the
//! argument-pairing validation, the model-facing denial/hint markers, and
//! [`approve_escalation`] — the ordered fail-closed sequence that resolves a
//! `sandbox_permissions` request through a user-approval channel BEFORE
//! anything executes.
//!
//! The channel is a minimal STRUCTURAL trait ([`EscalationApprover`]), not the
//! approval service type: the tool layer — which owns the agent, the call id,
//! and the tool name — closes over its approval request and hands the closure
//! down, so this crate never depends on the approval or agent packages.

use dsh_protocol::events::SandboxMode;
use dsh_tools::CancelToken;

use crate::error::{EscalationErrorCode, SandboxError};
use crate::locales::{LocalizedReason, escalation_display_reason};
use crate::policy::mode_str;

/// The failure of one escalation ask: either a coded
/// `SandboxEscalationError`, or the call's own cancellation rethrown when a
/// cancelled approval meets an aborted call (the TS `signal.throwIfAborted()`
/// path, surfaced as the pipeline's `AbortError`).
#[derive(Debug)]
pub enum EscalationFailure {
    /// A coded `SandboxEscalationError`; nothing executed.
    Escalation(SandboxError),
    /// The call itself was cancelled while its approval ended undecided.
    Cancelled,
}

impl std::fmt::Display for EscalationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Escalation(error) => error.fmt(f),
            Self::Cancelled => f.write_str("tool call aborted"),
        }
    }
}

impl std::error::Error for EscalationFailure {}

impl From<EscalationFailure> for dsh_tools::ToolFailure {
    fn from(failure: EscalationFailure) -> Self {
        match failure {
            EscalationFailure::Escalation(error) => error.into(),
            EscalationFailure::Cancelled => dsh_tools::ToolFailure::aborted(),
        }
    }
}

/// The strictly-wider table (TS `WIDER_MODES`): what a call whose effective
/// mode is the key may escalate TO. Checked at EXECUTION, never baked into a
/// tool schema — the schema's enum is [`ESCALATION_TARGETS`], because schemas
/// are registry-global while the effective mode is per-call truth.
pub fn wider_modes(mode: SandboxMode) -> &'static [SandboxMode] {
    match mode {
        SandboxMode::ReadOnly => &[SandboxMode::WorkspaceWrite, SandboxMode::DangerFullAccess],
        SandboxMode::WorkspaceWrite => &[SandboxMode::DangerFullAccess],
        SandboxMode::DangerFullAccess => &[],
    }
}

/// The closed escalation-target vocabulary (TS `ESCALATION_TARGETS`) — every
/// mode a call could ever escalate TO (`read-only` is the floor; nothing
/// escalates to it).
pub const ESCALATION_TARGETS: [SandboxMode; 2] =
    [SandboxMode::WorkspaceWrite, SandboxMode::DangerFullAccess];

/// Parse a raw mode string from an untrusted tool argument.
fn parse_mode(raw: &str) -> Option<SandboxMode> {
    match raw {
        "read-only" => Some(SandboxMode::ReadOnly),
        "workspace-write" => Some(SandboxMode::WorkspaceWrite),
        "danger-full-access" => Some(SandboxMode::DangerFullAccess),
        _ => None,
    }
}

/// Validate the escalation argument pairing a tool schema cannot express (TS
/// `validateEscalationArgs`): `sandbox_permissions` and `justification`
/// travel together, and the justification must be a non-empty sentence.
///
/// # Errors
///
/// `SandboxEscalationError` `SANDBOX_ESCALATION_INVALID_ARGUMENT` on any
/// violation.
pub fn validate_escalation_args(
    sandbox_permissions: Option<&str>,
    justification: Option<&str>,
) -> Result<(), SandboxError> {
    if sandbox_permissions.is_some() && justification.is_none() {
        return Err(SandboxError::escalation(
            EscalationErrorCode::InvalidArgument,
            "invalid escalation: sandbox_permissions requires a justification",
        ));
    }
    if justification.is_some() && sandbox_permissions.is_none() {
        return Err(SandboxError::escalation(
            EscalationErrorCode::InvalidArgument,
            "invalid escalation: justification is only valid together with sandbox_permissions",
        ));
    }
    if justification.is_some_and(|text| text.trim().is_empty()) {
        return Err(SandboxError::escalation(
            EscalationErrorCode::InvalidArgument,
            "invalid justification: expected a non-empty sentence",
        ));
    }
    Ok(())
}

/// The model-facing denial marker (TS `sandboxDenialMarker`) — the one
/// vocabulary both enforcing families teach and report, exactly as the model
/// sees it.
pub fn sandbox_denial_marker(mode: SandboxMode) -> String {
    format!(
        "[sandbox: file access denied under {} mode]",
        mode_str(mode)
    )
}

/// The same-turn escalation hint that rides a denial when the composition
/// advertises the escalation fields (TS `escalationHintMarker`).
pub fn escalation_hint_marker(subject: &str) -> String {
    format!(
        "[sandbox: escalation available — retry this exact {subject} once with sandbox_permissions \
         (the narrowest wider mode that suffices) + justification; the approval prompt asks the user]"
    )
}

/// The model-facing `sandbox_permissions` parameter description (TS
/// `sandboxPermissionsDescription`).
pub fn sandbox_permissions_description(subject: &str) -> String {
    format!(
        "The narrowest wider sandbox mode for a one-shot retry of the exact {subject} the sandbox \
         just denied; the retry asks the user for approval."
    )
}

/// The closed outcome vocabulary of one escalation ask (TS
/// `EscalationOutcome`) — structurally identical to the approval seam's
/// `ApprovalOutcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationOutcome {
    /// The human granted this one call.
    AllowedOnce,
    /// The human declined.
    Rejected,
    /// The request ended without a decision.
    Cancelled,
    /// No approval channel can answer.
    Unavailable,
}

/// The execution environment an escalated call runs in, as the approval
/// prompt names it (TS `EscalationEnvironment`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationEnvironment {
    /// The environment's display name.
    pub name: String,
    /// The absolute directory on that machine the call runs in.
    pub directory: String,
}

/// One approval request handed to an [`EscalationApprover`]
/// (TS the `request` argument of `EscalationApprover.request`).
pub struct EscalationAsk<'a, A, C> {
    /// The agent the approval routes through.
    pub agent: &'a A,
    /// The tool name recorded on the approval request.
    pub tool_name: &'a str,
    /// The tool-call id the approval prompt attaches to.
    pub call_id: &'a C,
    /// The audit reason (stored verbatim; the target mode is part of the
    /// grant's identity).
    pub reason: String,
    /// The localized prompt texts.
    pub display_reason: LocalizedReason,
}

/// The minimal approval-request shape [`approve_escalation`] needs (TS
/// `EscalationApprover`): structurally the approval seam, generic over the
/// agent type `A` and call-id type `C` so this crate resolves escalations
/// without importing the approval or agent packages.
#[async_trait::async_trait]
pub trait EscalationApprover<A, C>: Send + Sync {
    /// Ask the human to approve one action, resolving to a closed outcome.
    async fn request(&self, ask: EscalationAsk<'_, A, C>) -> EscalationOutcome;
}

/// The approval ingredients an escalating tool hands [`approve_escalation`]
/// (TS `EscalationApproval`): the approval requester (or `None` when none is
/// composed), the calling agent (or `None` for an agent-less execution), and
/// the call's identity.
pub struct EscalationApproval<'a, A, C> {
    /// The approval requester, or `None` when none is composed.
    pub approver: Option<&'a dyn EscalationApprover<A, C>>,
    /// The calling agent, or `None` for an agent-less execution (fails
    /// closed).
    pub agent: Option<&'a A>,
    /// The tool-call id the approval prompt attaches to.
    pub call_id: &'a C,
    /// The tool name recorded on the approval request.
    pub tool_name: &'a str,
    /// The tool-execution cancellation signal the approval request rides,
    /// when present.
    pub cancel: Option<&'a CancelToken>,
}

/// One escalation request, as [`approve_escalation`] judges it (TS
/// `EscalationRequest`).
#[derive(Debug, Clone)]
pub struct EscalationRequest {
    /// The requested target mode as a raw string (schema-pinned to
    /// [`ESCALATION_TARGETS`] when advertised).
    pub requested_mode: String,
    /// The model's one-sentence reason, shown verbatim to the user inside
    /// the audit reason.
    pub justification: String,
    /// The call's effective mode (session override ?? composition default);
    /// requesting it or a weaker mode needs no approval.
    pub effective_mode: SandboxMode,
    /// The family's noun for the escalated action in user-facing texts
    /// (`command` for bash, `operation` for fs).
    pub subject: String,
    /// The execution environment the call runs in; absent for a call on this
    /// host.
    pub environment: Option<EscalationEnvironment>,
}

/// Resolve a sandbox permission request before execution (TS
/// `approveEscalation`). The sandbox never narrows a call: a target that is
/// the call's effective mode or weaker is a no-op that returns the effective
/// mode without approval. A strictly wider mode requires approval and applies
/// only to this call. Unknown modes, missing approval services or agents for
/// widening, and non-grant outcomes fail before execution; a `cancelled`
/// outcome while the call's signal is cancelled rethrows the call's
/// cancellation.
pub async fn approve_escalation<A: Send + Sync, C: Send + Sync>(
    request: &EscalationRequest,
    approval: &EscalationApproval<'_, A, C>,
) -> Result<SandboxMode, EscalationFailure> {
    let mode = request.requested_mode.as_str();
    let effective = request.effective_mode;
    let requested = parse_mode(mode);
    if requested == Some(effective)
        || requested.is_some_and(|target| wider_modes(target).contains(&effective))
    {
        return Ok(effective);
    }
    // Widening is an EXECUTION check against the call's effective mode —
    // deliberately not a schema constraint (the enum is the closed target
    // vocabulary; the effective mode is per-call truth). An unknown target
    // mode reads the same as a known non-wider one.
    let granted = match requested {
        Some(target) if wider_modes(effective).contains(&target) => target,
        _ => {
            return Err(EscalationFailure::Escalation(SandboxError::escalation(
                EscalationErrorCode::InvalidArgument,
                format!(
                    "unsupported sandbox escalation from \"{}\" to \"{mode}\"",
                    mode_str(effective)
                ),
            )));
        }
    };
    let approver = approval.approver.ok_or_else(|| {
        EscalationFailure::Escalation(SandboxError::escalation(
            EscalationErrorCode::Unavailable,
            format!(
                "sandbox escalation to \"{mode}\" requires approval, but no approval service is composed"
            ),
        ))
    })?;
    let agent = approval.agent.ok_or_else(|| {
        EscalationFailure::Escalation(SandboxError::escalation(
            EscalationErrorCode::Unavailable,
            format!(
                "sandbox escalation to \"{mode}\" requires approval, but the call has no agent to route it through"
            ),
        ))
    })?;
    // Self-contained for the audit trail: the approval request stores this
    // reason, and the target mode is part of the grant's identity.
    let reason = match &request.environment {
        None => format!("escalate sandbox to {mode}: {}", request.justification),
        Some(environment) => format!(
            "escalate sandbox to {mode} on {} in {}: {}",
            environment.name, environment.directory, request.justification
        ),
    };
    let outcome = approver
        .request(EscalationAsk {
            agent,
            tool_name: approval.tool_name,
            call_id: approval.call_id,
            reason,
            display_reason: escalation_display_reason(
                mode,
                &request.justification,
                request.environment.as_ref(),
            ),
        })
        .await;
    match outcome {
        // The schema enum already pinned `mode` to the closed target
        // vocabulary; the check above proved it is strictly wider.
        EscalationOutcome::AllowedOnce => Ok(granted),
        EscalationOutcome::Rejected => {
            Err(EscalationFailure::Escalation(SandboxError::escalation(
                EscalationErrorCode::Rejected,
                format!(
                    "the user rejected escalating this {} to \"{mode}\"; it stays denied, so stop and \
                 explain instead of working around it",
                    request.subject
                ),
            )))
        }
        EscalationOutcome::Cancelled => {
            // A cancelled call keeps its own cancellation so the registry
            // records it as aborted.
            if approval.cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(EscalationFailure::Cancelled);
            }
            Err(EscalationFailure::Escalation(SandboxError::escalation(
                EscalationErrorCode::Cancelled,
                format!("approval for escalating to \"{mode}\" was cancelled"),
            )))
        }
        EscalationOutcome::Unavailable => {
            Err(EscalationFailure::Escalation(SandboxError::escalation(
                EscalationErrorCode::Unavailable,
                format!(
                    "sandbox escalation to \"{mode}\" requires approval, but no approval channel is available"
                ),
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::error::{
        SANDBOX_ESCALATION_CANCELLED, SANDBOX_ESCALATION_INVALID_ARGUMENT,
        SANDBOX_ESCALATION_REJECTED, SANDBOX_ESCALATION_UNAVAILABLE,
    };

    /// An approver that records the ask and returns a fixed outcome.
    struct FakeApprover {
        outcome: EscalationOutcome,
        seen: Mutex<Vec<(String, LocalizedReason)>>,
    }

    impl FakeApprover {
        fn new(outcome: EscalationOutcome) -> Self {
            Self {
                outcome,
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl EscalationApprover<(), String> for FakeApprover {
        async fn request(&self, ask: EscalationAsk<'_, (), String>) -> EscalationOutcome {
            self.seen
                .lock()
                .expect("seen lock")
                .push((ask.reason, ask.display_reason));
            self.outcome
        }
    }

    fn req() -> EscalationRequest {
        EscalationRequest {
            requested_mode: "workspace-write".to_string(),
            justification: "the user asked to write in the workspace".to_string(),
            effective_mode: SandboxMode::ReadOnly,
            subject: "command".to_string(),
            environment: None,
        }
    }

    fn call_id() -> String {
        "call-1".to_string()
    }

    fn ingredients<'a>(
        approver: &'a FakeApprover,
        call_id: &'a String,
    ) -> EscalationApproval<'a, (), String> {
        EscalationApproval {
            approver: Some(approver),
            agent: Some(&()),
            call_id,
            tool_name: "bash",
            cancel: None,
        }
    }

    /// The coded identity of a failed escalation.
    fn escalation_code(failure: &EscalationFailure) -> &str {
        match failure {
            EscalationFailure::Escalation(error) => {
                assert_eq!(error.name(), "SandboxEscalationError");
                error.code()
            }
            EscalationFailure::Cancelled => panic!("expected a coded escalation failure"),
        }
    }

    #[test]
    fn the_strictly_wider_ladder() {
        assert_eq!(
            wider_modes(SandboxMode::ReadOnly),
            [SandboxMode::WorkspaceWrite, SandboxMode::DangerFullAccess]
        );
        assert_eq!(
            wider_modes(SandboxMode::WorkspaceWrite),
            [SandboxMode::DangerFullAccess]
        );
        assert_eq!(wider_modes(SandboxMode::DangerFullAccess), []);
        assert_eq!(
            ESCALATION_TARGETS,
            [SandboxMode::WorkspaceWrite, SandboxMode::DangerFullAccess]
        );
    }

    #[test]
    fn validate_args_accepts_neither_or_a_paired_non_empty_justification() {
        assert!(validate_escalation_args(None, None).is_ok());
        assert!(
            validate_escalation_args(
                Some("workspace-write"),
                Some("because the workspace needs it")
            )
            .is_ok()
        );
    }

    #[test]
    fn validate_args_rejects_unpaired_fields_and_blank_justification() {
        let cases: [(Option<&str>, Option<&str>, &str); 3] = [
            (Some("workspace-write"), None, "requires a justification"),
            (
                None,
                Some("orphan reason"),
                "only valid together with sandbox_permissions",
            ),
            (Some("workspace-write"), Some("   "), "non-empty sentence"),
        ];
        for (mode, justification, text) in cases {
            let error = validate_escalation_args(mode, justification).expect_err("rejected");
            assert_eq!(error.name(), "SandboxEscalationError");
            assert_eq!(error.code(), SANDBOX_ESCALATION_INVALID_ARGUMENT);
            assert!(error.to_string().contains(text), "{error}");
        }
    }

    #[test]
    fn model_facing_markers_are_verbatim() {
        assert_eq!(
            sandbox_denial_marker(SandboxMode::ReadOnly),
            "[sandbox: file access denied under read-only mode]"
        );
        assert_eq!(
            sandbox_denial_marker(SandboxMode::WorkspaceWrite),
            "[sandbox: file access denied under workspace-write mode]"
        );
        assert_eq!(
            sandbox_permissions_description("command"),
            "The narrowest wider sandbox mode for a one-shot retry of the exact command the \
             sandbox just denied; the retry asks the user for approval."
        );
        assert!(
            escalation_hint_marker("operation")
                .contains("retry this exact operation once with sandbox_permissions")
        );
    }

    #[tokio::test]
    async fn grants_ask_through_the_approver_with_the_audit_reason() {
        let approver = FakeApprover::new(EscalationOutcome::AllowedOnce);
        let call_id = call_id();
        let granted = approve_escalation(&req(), &ingredients(&approver, &call_id))
            .await
            .expect("granted");
        assert_eq!(granted, SandboxMode::WorkspaceWrite);
        let seen = approver.seen.lock().expect("seen lock");
        let (reason, display) = &seen[0];
        assert_eq!(
            reason,
            "escalate sandbox to workspace-write: the user asked to write in the workspace"
        );
        assert_eq!(
            display.en,
            "Allow this operation with workspace-write permissions: the user asked to write in the workspace"
        );
        assert_eq!(
            display.zh,
            "允许本次操作使用 workspace-write 权限：the user asked to write in the workspace"
        );
    }

    #[tokio::test]
    async fn names_the_execution_environment_in_reason_and_prompt() {
        let approver = FakeApprover::new(EscalationOutcome::AllowedOnce);
        let call_id = call_id();
        let mut request = req();
        request.requested_mode = "danger-full-access".to_string();
        request.environment = Some(EscalationEnvironment {
            name: "Build host".to_string(),
            directory: "/srv/build".to_string(),
        });
        let granted = approve_escalation(&request, &ingredients(&approver, &call_id))
            .await
            .expect("granted");
        assert_eq!(granted, SandboxMode::DangerFullAccess);
        let seen = approver.seen.lock().expect("seen lock");
        let (reason, display) = &seen[0];
        assert_eq!(
            reason,
            "escalate sandbox to danger-full-access on Build host in /srv/build: the user asked to write in the workspace"
        );
        assert_eq!(
            display.en,
            "Allow this operation on Build host in /srv/build with danger-full-access permissions: the user asked to write in the workspace"
        );
    }

    #[tokio::test]
    async fn same_or_weaker_targets_resolve_without_asking() {
        for (requested_mode, effective_mode) in [
            ("workspace-write", SandboxMode::WorkspaceWrite),
            ("danger-full-access", SandboxMode::DangerFullAccess),
            ("read-only", SandboxMode::WorkspaceWrite),
            ("read-only", SandboxMode::DangerFullAccess),
            ("workspace-write", SandboxMode::DangerFullAccess),
        ] {
            let approver = FakeApprover::new(EscalationOutcome::Rejected);
            let call_id = call_id();
            let mut request = req();
            request.requested_mode = requested_mode.to_string();
            request.effective_mode = effective_mode;
            let granted = approve_escalation(&request, &ingredients(&approver, &call_id))
                .await
                .expect("no-op grant");
            assert_eq!(granted, effective_mode);
            assert!(approver.seen.lock().expect("seen lock").is_empty());
            // Even with no approver and no agent, a non-widening ask resolves.
            let bare = EscalationApproval::<(), String> {
                approver: None,
                agent: None,
                call_id: &call_id,
                tool_name: "bash",
                cancel: None,
            };
            let granted = approve_escalation(&request, &bare)
                .await
                .expect("no-op grant");
            assert_eq!(granted, effective_mode);
        }
    }

    #[tokio::test]
    async fn an_unknown_target_fails_closed_without_asking() {
        let approver = FakeApprover::new(EscalationOutcome::AllowedOnce);
        let call_id = call_id();
        let mut request = req();
        request.requested_mode = "unknown-mode".to_string();
        let failure = approve_escalation(&request, &ingredients(&approver, &call_id))
            .await
            .expect_err("rejected");
        assert_eq!(
            escalation_code(&failure),
            SANDBOX_ESCALATION_INVALID_ARGUMENT
        );
        assert_eq!(
            failure.to_string(),
            "unsupported sandbox escalation from \"read-only\" to \"unknown-mode\""
        );
        assert!(approver.seen.lock().expect("seen lock").is_empty());
    }

    #[tokio::test]
    async fn missing_approval_service_and_agent_fail_closed_with_distinct_texts() {
        let approver = FakeApprover::new(EscalationOutcome::AllowedOnce);
        let call_id = call_id();
        let no_service = EscalationApproval::<(), String> {
            approver: None,
            agent: Some(&()),
            call_id: &call_id,
            tool_name: "bash",
            cancel: None,
        };
        let failure = approve_escalation(&req(), &no_service)
            .await
            .expect_err("rejected");
        assert_eq!(escalation_code(&failure), SANDBOX_ESCALATION_UNAVAILABLE);
        assert!(
            failure
                .to_string()
                .contains("no approval service is composed")
        );

        let no_agent = EscalationApproval::<(), String> {
            approver: Some(&approver),
            agent: None,
            call_id: &call_id,
            tool_name: "bash",
            cancel: None,
        };
        let failure = approve_escalation(&req(), &no_agent)
            .await
            .expect_err("rejected");
        assert_eq!(escalation_code(&failure), SANDBOX_ESCALATION_UNAVAILABLE);
        assert!(failure.to_string().contains("no agent to route it through"));
    }

    #[tokio::test]
    async fn each_non_grant_outcome_maps_to_its_verbatim_text_and_code() {
        let call_id = call_id();
        let rejected = FakeApprover::new(EscalationOutcome::Rejected);
        let mut request = req();
        request.subject = "operation".to_string();
        let failure = approve_escalation(&request, &ingredients(&rejected, &call_id))
            .await
            .expect_err("rejected");
        assert_eq!(escalation_code(&failure), SANDBOX_ESCALATION_REJECTED);
        assert_eq!(
            failure.to_string(),
            "the user rejected escalating this operation to \"workspace-write\"; it stays denied, \
             so stop and explain instead of working around it"
        );

        let cancelled = FakeApprover::new(EscalationOutcome::Cancelled);
        let failure = approve_escalation(&req(), &ingredients(&cancelled, &call_id))
            .await
            .expect_err("cancelled");
        assert_eq!(escalation_code(&failure), SANDBOX_ESCALATION_CANCELLED);
        assert_eq!(
            failure.to_string(),
            "approval for escalating to \"workspace-write\" was cancelled"
        );

        let unavailable = FakeApprover::new(EscalationOutcome::Unavailable);
        let failure = approve_escalation(&req(), &ingredients(&unavailable, &call_id))
            .await
            .expect_err("unavailable");
        assert_eq!(escalation_code(&failure), SANDBOX_ESCALATION_UNAVAILABLE);
        assert!(
            failure
                .to_string()
                .contains("no approval channel is available")
        );
    }

    #[tokio::test]
    async fn a_cancelled_approval_for_a_cancelled_call_rethrows_the_cancellation() {
        let approver = FakeApprover::new(EscalationOutcome::Cancelled);
        let call_id = call_id();
        let token = CancelToken::new();
        token.cancel();
        let mut approval = ingredients(&approver, &call_id);
        approval.cancel = Some(&token);
        let failure = approve_escalation(&req(), &approval)
            .await
            .expect_err("cancelled");
        assert!(matches!(failure, EscalationFailure::Cancelled));
        let failure: dsh_tools::ToolFailure = failure.into();
        assert_eq!(failure, dsh_tools::ToolFailure::aborted());
    }
}
