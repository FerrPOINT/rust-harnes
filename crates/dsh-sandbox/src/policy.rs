//! The process-confinement capability vocabulary (port of
//! `packages/sandbox/sandbox/src/index.ts`).
//!
//! The policy is carried PER CALL, not fixed on the provider: two consumers
//! may confine under different policies at the same instant, and an approved
//! escalated retry is a new call with a wider policy. Defaulting/resolution
//! is an explicit step at the consumer boundary
//! ([`crate::service::SandboxPolicyService`]); the provider treats the policy
//! as fully specified.

use std::path::PathBuf;

use dsh_protocol::events::SandboxMode;
use dsh_protocol::ids::SessionId;
use dsh_tools::CancelToken;
use serde::{Deserialize, Serialize};

use crate::error::SandboxError;

/// The wire spelling of one mode (the serde rename of
/// [`dsh_protocol::events::SandboxMode`]).
pub fn mode_str(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::ReadOnly => "read-only",
        SandboxMode::WorkspaceWrite => "workspace-write",
        SandboxMode::DangerFullAccess => "danger-full-access",
    }
}

/// A confining (non-`danger-full-access`) mode — the modes a
/// [`SandboxPolicy`] can carry (TS `ConfinedSandboxMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConfinedSandboxMode {
    /// Only required sinks such as `/dev/null` may be written.
    #[serde(rename = "read-only")]
    ReadOnly,
    /// The workspace, explicit extra roots, and backend-defined temp areas
    /// may also be written.
    #[serde(rename = "workspace-write")]
    WorkspaceWrite,
}

impl From<ConfinedSandboxMode> for SandboxMode {
    fn from(mode: ConfinedSandboxMode) -> Self {
        match mode {
            ConfinedSandboxMode::ReadOnly => SandboxMode::ReadOnly,
            ConfinedSandboxMode::WorkspaceWrite => SandboxMode::WorkspaceWrite,
        }
    }
}

/// Enforcement completeness for this host (TS `SandboxEnforcement`).
/// `Partial` means an active backend or older kernel ABI cannot govern every
/// promised file effect; callers requiring an absolute boundary must not
/// treat it as `Full`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SandboxEnforcement {
    /// Every promised file effect is governed.
    #[serde(rename = "full")]
    Full,
    /// Only a subset is governed (older kernel ABI, backend limits).
    #[serde(rename = "partial")]
    Partial,
}

/// The complete file-effect policy resolved for one capability call
/// (TS `SandboxExecutionPolicy`). The root is carried even under modes that
/// do not consume it so callers can resolve policy once before choosing the
/// enforcement path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxExecutionPolicy {
    /// The file-effect mode this execution runs under.
    pub mode: SandboxMode,
    /// Absolute root directory `workspace-write` may write under.
    pub workspace_root: PathBuf,
    /// Extra physical absolute directories `workspace-write` may also write
    /// under. Absence means none. The enforcing host rejects missing,
    /// non-directory, and symlinked entries on each call. These grant nothing
    /// under `read-only` or `danger-full-access`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_writable_roots: Option<Vec<PathBuf>>,
    /// Opaque identity of the calling session; backends key per-session state
    /// off it. Absent for agentless calls, which fall back to per-call
    /// backend state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
}

/// What one confined execution is allowed to touch (TS `SandboxPolicy`):
/// a [`SandboxExecutionPolicy`] whose mode is always confining.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxPolicy {
    /// The file-effect mode this execution runs under.
    pub mode: ConfinedSandboxMode,
    /// Absolute root directory `workspace-write` may write under.
    pub workspace_root: PathBuf,
    /// Extra physical absolute directories `workspace-write` may also write
    /// under; see [`SandboxExecutionPolicy::additional_writable_roots`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_writable_roots: Option<Vec<PathBuf>>,
    /// Opaque identity of the calling session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
}

impl SandboxPolicy {
    /// The same policy as an execution policy (the TS supertype relation
    /// `SandboxPolicy extends SandboxExecutionPolicy`).
    pub fn execution_policy(&self) -> SandboxExecutionPolicy {
        SandboxExecutionPolicy {
            mode: self.mode.into(),
            workspace_root: self.workspace_root.clone(),
            additional_writable_roots: self.additional_writable_roots.clone(),
            session_id: self.session_id.clone(),
        }
    }
}

/// Evidence that identifies a sandbox runner failing before it executes the
/// wrapped command (TS `RunnerFailureRule`). A consumer first applies
/// `allowed_exit_codes` when present, removes `informational_lines` by
/// case-insensitive exact line equality, then matches `fatal_signatures`
/// case-insensitively within each remaining stderr line. Exit status alone
/// never proves runner failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerFailureRule {
    /// Nonzero process exit codes on which this rule may match; `None`
    /// permits any nonzero exit.
    pub allowed_exit_codes: Option<Vec<i32>>,
    /// Non-empty substrings identifying a fatal runner diagnostic on one
    /// stderr line.
    pub fatal_signatures: Vec<String>,
    /// Benign stderr lines excluded by exact full-line equality before fatal
    /// matching.
    pub informational_lines: Option<Vec<String>>,
}

/// Fatal runner evidence retained for infrastructure-error detail
/// (TS `RunnerFailureMatch`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerFailureMatch {
    /// The original stderr line that matched a fatal signature.
    pub detail: String,
}

/// A [`SandboxProvider::confine`] result: the argv to spawn in place of the
/// caller's own, plus the enforcement completeness the selected backend
/// achieves for it (TS `ConfinedArgv`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinedArgv {
    /// The wrapped argv (runner, profile, separator, then the caller's argv).
    pub argv: Vec<String>,
    /// How completely the selected backend enforces the policy's file
    /// effects.
    pub enforcement: SandboxEnforcement,
    /// The selected backend's denial DIALECT: the case-insensitive stderr
    /// substrings a file effect denied by THIS backend produces. A consumer
    /// that infers denials from a failed run's stderr matches against exactly
    /// these rather than a cross-backend union.
    pub denial_signatures: Vec<String>,
    /// Structured runner-failure evidence rules. Consumers require a matching
    /// fatal stderr line (after informational exclusions) and any
    /// rule-specific exit-code gate before checking denial signatures: runner
    /// failure means the command never ran, while denial means confinement
    /// worked and blocked it.
    pub runner_failure_rules: Vec<RunnerFailureRule>,
}

/// Abstract process-sandbox service (TS `SandboxProvider`).
///
/// [`confine`](SandboxProvider::confine) must return enforcing argv or fail
/// closed at wrap or runner-execution time; silent unconfined passthrough is
/// forbidden. Functional probes arbitrate multi-runner chains and may be
/// skipped for a sole candidate, whose own refusal remains the fail-closed
/// end.
#[async_trait::async_trait]
pub trait SandboxProvider: Send + Sync {
    /// Wrap `argv` so it executes confined under `policy` on this host; the
    /// caller spawns the returned argv in place of its own.
    ///
    /// `argv` is the exact argv the caller is about to spawn (program plus
    /// arguments), NOT a shell string — a shell-shaped consumer passes
    /// `["bash", "-c", command]`. `cancel` is the caller's cancellation
    /// signal, observed while the provider resolves the policy and runner
    /// (the TS `AbortSignal` parameter).
    async fn confine(
        &self,
        argv: &[String],
        policy: &SandboxPolicy,
        cancel: Option<&CancelToken>,
    ) -> Result<ConfinedArgv, SandboxError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_str_matches_the_serde_wire_names() {
        for mode in [
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite,
            SandboxMode::DangerFullAccess,
        ] {
            let wire = serde_json::to_value(mode).expect("mode serializes");
            assert_eq!(wire, serde_json::Value::String(mode_str(mode).to_string()));
        }
    }

    #[test]
    fn confined_modes_are_exactly_the_confining_pair() {
        assert_eq!(
            SandboxMode::from(ConfinedSandboxMode::ReadOnly),
            SandboxMode::ReadOnly
        );
        assert_eq!(
            SandboxMode::from(ConfinedSandboxMode::WorkspaceWrite),
            SandboxMode::WorkspaceWrite
        );
        let wire = serde_json::to_value(ConfinedSandboxMode::WorkspaceWrite).expect("serializes");
        assert_eq!(wire, serde_json::json!("workspace-write"));
    }

    #[test]
    fn execution_policy_omits_absent_optional_fields() {
        let policy = SandboxExecutionPolicy {
            mode: SandboxMode::ReadOnly,
            workspace_root: PathBuf::from("/ws"),
            additional_writable_roots: None,
            session_id: None,
        };
        let wire = serde_json::to_value(&policy).expect("serializes");
        assert_eq!(
            wire,
            serde_json::json!({"mode": "read-only", "workspaceRoot": "/ws"})
        );
        let back: SandboxExecutionPolicy = serde_json::from_value(wire).expect("round-trips");
        assert_eq!(back, policy);
    }
}
