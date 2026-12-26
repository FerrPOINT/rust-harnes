//! Typed failures of the sandbox seam, carrying the TS error vocabulary.
//!
//! Ports the `HarnessError` family of `packages/sandbox/sandbox`: each variant
//! keeps the TS error `name` and closed `code` set, because durable
//! `tool/result` events and consumers key on exactly these pairs.

use dsh_protocol::events::ToolError as ToolErrorInfo;
use dsh_tools::ToolFailure;

use crate::policy::{ConfinedSandboxMode, mode_str};

/// Code of `SandboxUnavailableError`: a confined mode was requested but no
/// backend is usable; the provider fails closed.
pub const SANDBOX_UNAVAILABLE: &str = "SANDBOX_UNAVAILABLE";
/// Code of `SandboxInvalidRootError`: a granted root cannot be enforced
/// without changing the caller's selected path.
pub const SANDBOX_INVALID_ROOT: &str = "SANDBOX_INVALID_ROOT";
/// Code of `SandboxPreparationError`: host state setup for a confined
/// process failed.
pub const SANDBOX_PREPARATION_FAILED: &str = "SANDBOX_PREPARATION_FAILED";
/// Code of `SandboxPreparationError`: the host temp root lies inside the
/// workspace, so a private temp directory would inherit the workspace grant.
pub const SANDBOX_INVALID_TEMP_ROOT: &str = "SANDBOX_INVALID_TEMP_ROOT";
/// Every `SandboxPreparationError` code (TS `SANDBOX_PREPARATION_ERROR_CODES`).
pub const SANDBOX_PREPARATION_ERROR_CODES: [&str; 2] =
    [SANDBOX_PREPARATION_FAILED, SANDBOX_INVALID_TEMP_ROOT];

/// Code of `SandboxEscalationError`: the escalation fields are unpaired, the
/// justification is blank, or the target is not a wider sandbox mode.
pub const SANDBOX_ESCALATION_INVALID_ARGUMENT: &str = "SANDBOX_ESCALATION_INVALID_ARGUMENT";
/// Code of `SandboxEscalationError`: the composition cannot ask for approval.
pub const SANDBOX_ESCALATION_UNAVAILABLE: &str = "SANDBOX_ESCALATION_UNAVAILABLE";
/// Code of `SandboxEscalationError`: the user declined the escalation.
pub const SANDBOX_ESCALATION_REJECTED: &str = "SANDBOX_ESCALATION_REJECTED";
/// Code of `SandboxEscalationError`: the approval request ended without a
/// decision while the call itself was not cancelled.
pub const SANDBOX_ESCALATION_CANCELLED: &str = "SANDBOX_ESCALATION_CANCELLED";
/// Every `SandboxEscalationError` code (TS `SANDBOX_ESCALATION_ERROR_CODES`).
pub const SANDBOX_ESCALATION_ERROR_CODES: [&str; 4] = [
    SANDBOX_ESCALATION_INVALID_ARGUMENT,
    SANDBOX_ESCALATION_UNAVAILABLE,
    SANDBOX_ESCALATION_REJECTED,
    SANDBOX_ESCALATION_CANCELLED,
];

/// One code from [`SANDBOX_PREPARATION_ERROR_CODES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparationErrorCode {
    /// Host preparation for an enforceable mode failed.
    PreparationFailed,
    /// The temp root lies inside the workspace.
    InvalidTempRoot,
}

impl PreparationErrorCode {
    /// The stable machine-routable code.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreparationFailed => SANDBOX_PREPARATION_FAILED,
            Self::InvalidTempRoot => SANDBOX_INVALID_TEMP_ROOT,
        }
    }
}

/// One code from [`SANDBOX_ESCALATION_ERROR_CODES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationErrorCode {
    /// Malformed escalation request; the model corrects it.
    InvalidArgument,
    /// No approval service, agent, or channel can answer.
    Unavailable,
    /// The user declined; the operation stays denied.
    Rejected,
    /// The approval request ended without a decision.
    Cancelled,
}

impl EscalationErrorCode {
    /// The stable machine-routable code.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => SANDBOX_ESCALATION_INVALID_ARGUMENT,
            Self::Unavailable => SANDBOX_ESCALATION_UNAVAILABLE,
            Self::Rejected => SANDBOX_ESCALATION_REJECTED,
            Self::Cancelled => SANDBOX_ESCALATION_CANCELLED,
        }
    }
}

/// A sandbox configuration failure (the TS plugin-load `Error`s of
/// `sandbox-policy` and `sandbox-local`, as a typed value). Raised at
/// construction — misconfiguration fails loud before any command runs.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SandboxConfigError(pub String);

/// A sandbox seam failure with its TS name and code.
#[derive(Debug)]
pub enum SandboxError {
    /// `SandboxUnavailableError`: the requested confined mode has no usable
    /// backend on this host; the command must not run unconfined.
    Unavailable {
        /// The refused confined mode.
        mode: ConfinedSandboxMode,
        /// The runner's own diagnostic when the failure surfaced at
        /// execution time.
        detail: Option<String>,
    },
    /// `SandboxPreparationError`: host preparation for an enforceable mode
    /// failed; the provider rolled back what it prepared and the command
    /// never ran.
    Preparation {
        /// The failure class consumers route on.
        code: PreparationErrorCode,
        /// Names the preparation step and the safe next step.
        message: String,
    },
    /// `SandboxInvalidRootError`: a workspace root or explicit directory
    /// grant cannot be enforced as spelled.
    InvalidRoot {
        /// The rejected path, as the caller spelled it.
        path: String,
        /// Why the path cannot be enforced.
        detail: String,
        /// The role of the path in the policy, as the message names it.
        subject: &'static str,
    },
    /// `SandboxEscalationError`: a `sandbox_permissions` request that did not
    /// produce a grant; nothing executed.
    Escalation {
        /// The failure class consumers route on.
        code: EscalationErrorCode,
        /// The model-facing explanation and the safe next step.
        message: String,
    },
    /// The call was cancelled before or during policy resolution (the TS
    /// `AbortSignal` reason, surfaced as the pipeline's `AbortError`).
    Aborted,
}

/// The `JSON.stringify` spelling of one path in an error message. Serializing
/// a string value cannot fail, so this has no error path.
pub(crate) fn json_string(text: &str) -> String {
    serde_json::Value::String(text.to_string()).to_string()
}

impl SandboxError {
    /// `SandboxUnavailableError` with the verbatim TS message.
    pub fn unavailable(mode: ConfinedSandboxMode, detail: Option<String>) -> Self {
        Self::Unavailable { mode, detail }
    }

    /// `SandboxInvalidRootError`; `subject` defaults to
    /// "additional writable directory" in TS — callers pass it explicitly.
    pub fn invalid_root(
        path: impl Into<String>,
        detail: impl Into<String>,
        subject: &'static str,
    ) -> Self {
        Self::InvalidRoot {
            path: path.into(),
            detail: detail.into(),
            subject,
        }
    }

    /// `SandboxEscalationError` with the given code and model-facing text.
    pub fn escalation(code: EscalationErrorCode, message: impl Into<String>) -> Self {
        Self::Escalation {
            code,
            message: message.into(),
        }
    }

    /// The TS error class name recorded on durable results.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Unavailable { .. } => "SandboxUnavailableError",
            Self::Preparation { .. } => "SandboxPreparationError",
            Self::InvalidRoot { .. } => "SandboxInvalidRootError",
            Self::Escalation { .. } => "SandboxEscalationError",
            Self::Aborted => "AbortError",
        }
    }

    /// The stable machine-routable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable { .. } => SANDBOX_UNAVAILABLE,
            Self::Preparation { code, .. } => code.as_str(),
            Self::InvalidRoot { .. } => SANDBOX_INVALID_ROOT,
            Self::Escalation { code, .. } => code.as_str(),
            Self::Aborted => dsh_tools::TOOL_ABORTED,
        }
    }
}

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable { mode, detail } => {
                write!(
                    f,
                    "sandbox mode \"{}\" is requested but no sandbox backend is usable on this host; \
                     refusing to run the command unconfined. Install bubblewrap or run a \
                     Landlock-enforcing kernel (Linux), ensure sandbox-exec is usable (macOS), or \
                     ensure the ACL restricted-token runner can start (Windows) — otherwise switch \
                     the consumer to danger-full-access.",
                    mode_str((*mode).into())
                )?;
                if let Some(detail) = detail {
                    write!(f, " Runner failure: {detail}")?;
                }
                Ok(())
            }
            Self::Preparation { message, .. } | Self::Escalation { message, .. } => {
                f.write_str(message)
            }
            Self::InvalidRoot {
                path,
                detail,
                subject,
            } => write!(f, "Invalid {subject} {}: {detail}", json_string(path)),
            Self::Aborted => f.write_str("tool call aborted"),
        }
    }
}

impl std::error::Error for SandboxError {}

impl From<SandboxError> for ToolFailure {
    fn from(error: SandboxError) -> Self {
        if matches!(error, SandboxError::Aborted) {
            return ToolFailure::aborted();
        }
        ToolFailure::with_info(
            error.to_string(),
            ToolErrorInfo {
                name: error.name().to_string(),
                code: error.code().to_string(),
                reason: None,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_carries_the_structured_identity() {
        let error = SandboxError::unavailable(ConfinedSandboxMode::ReadOnly, None);
        assert_eq!(error.name(), "SandboxUnavailableError");
        assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
        let message = error.to_string();
        assert!(message.contains("\"read-only\""));
        assert!(message.contains("danger-full-access"));
        assert!(!message.contains("Runner failure"));
    }

    #[test]
    fn unavailable_carries_the_runner_detail_when_discovered_at_execution() {
        let error = SandboxError::unavailable(
            ConfinedSandboxMode::ReadOnly,
            Some("landlock-run: landlock is not enforced by this kernel".to_string()),
        );
        assert_eq!(error.code(), SANDBOX_UNAVAILABLE);
        assert!(
            error
                .to_string()
                .contains("Runner failure: landlock-run: landlock is not enforced by this kernel")
        );
    }

    #[test]
    fn preparation_codes_match_the_ts_closed_set() {
        assert_eq!(
            SANDBOX_PREPARATION_ERROR_CODES,
            ["SANDBOX_PREPARATION_FAILED", "SANDBOX_INVALID_TEMP_ROOT"]
        );
        let error = SandboxError::Preparation {
            code: PreparationErrorCode::InvalidTempRoot,
            message: "temp inside workspace".to_string(),
        };
        assert_eq!(error.name(), "SandboxPreparationError");
        assert_eq!(error.code(), "SANDBOX_INVALID_TEMP_ROOT");
        assert_eq!(error.to_string(), "temp inside workspace");
    }

    #[test]
    fn invalid_root_message_matches_the_ts_template() {
        let error = SandboxError::invalid_root(
            "/invalid\0session",
            "the Session working directory must be an absolute execution-world path without NUL bytes",
            "sandbox workspace root",
        );
        assert_eq!(error.name(), "SandboxInvalidRootError");
        assert_eq!(error.code(), SANDBOX_INVALID_ROOT);
        assert_eq!(
            error.to_string(),
            "Invalid sandbox workspace root \"/invalid\\u0000session\": the Session working directory \
             must be an absolute execution-world path without NUL bytes"
        );
    }

    #[test]
    fn tool_failure_conversion_keeps_the_identity() {
        let failure: ToolFailure =
            SandboxError::unavailable(ConfinedSandboxMode::WorkspaceWrite, None).into();
        let info = failure.info.expect("classified");
        assert_eq!(info.name, "SandboxUnavailableError");
        assert_eq!(info.code, SANDBOX_UNAVAILABLE);
        let aborted: ToolFailure = SandboxError::Aborted.into();
        assert_eq!(aborted, ToolFailure::aborted());
    }
}
