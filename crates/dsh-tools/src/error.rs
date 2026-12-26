//! Registry error type and the canonical failure identities the pipeline
//! records on failed tool results.
//!
//! The string constants are the persisted contract of
//! `packages/core/tools/src/error-codes.ts` and `contracts.ts`: durable
//! `tool/result` events carry exactly these `name`/`code` pairs, and golden
//! fixtures compare them verbatim.

use dsh_protocol::events::ToolError as ToolErrorInfo;

use crate::scope::ScopeId;

/// Reserved model-facing PTC program entry name (`RUN_CODE_NAME`).
///
/// Reserved unconditionally: any agent may select a PTC root for itself, so a
/// name free under the deployment default would collide once a preset mounted
/// one.
pub const RUN_CODE_NAME: &str = "run_code";

/// Error name the registry records when approval does not grant a call.
pub const APPROVAL_ERROR_NAME: &str = "ApprovalError";
/// Approval code for a call the user rejected.
pub const APPROVAL_REJECTED: &str = "APPROVAL_REJECTED";
/// Approval code for an approval request cancelled without a caller cancellation.
pub const APPROVAL_CANCELLED: &str = "APPROVAL_CANCELLED";
/// Approval code when no approval service, agent, or channel can answer.
pub const APPROVAL_UNAVAILABLE: &str = "APPROVAL_UNAVAILABLE";
/// Code of `ToolNotFoundError` (`UNKNOWN_TOOL`).
pub const UNKNOWN_TOOL: &str = "UNKNOWN_TOOL";
/// Code of `ToolCompositionError` (`INVALID_TOOL_COMPOSITION`).
pub const INVALID_TOOL_COMPOSITION: &str = "INVALID_TOOL_COMPOSITION";
/// Code of `ToolContextUnavailableError` (`TOOL_CONTEXT_UNAVAILABLE`).
pub const TOOL_CONTEXT_UNAVAILABLE: &str = "TOOL_CONTEXT_UNAVAILABLE";
/// Error name recorded for caller cancellation (`AbortError`).
pub const ABORT_ERROR_NAME: &str = "AbortError";
/// Code for cancellation after a tool body was invoked (`ABORTED`).
pub const TOOL_ABORTED: &str = "ABORTED";
/// Code for cancellation before a tool body was invoked (`ABORTED_BEFORE_DISPATCH`).
pub const TOOL_ABORTED_BEFORE_DISPATCH: &str = "ABORTED_BEFORE_DISPATCH";

/// Registry operation failure (`RegistryError`).
///
/// These are raised by registration, inclusion, restriction, and lookup
/// operations — they fail loudly at the operation site instead of producing a
/// tool result. Failures of individual calls are modelled as
/// [`crate::ToolFailure`] values carried by an error
/// [`crate::ToolExecutionResult`], not as thrown `RegistryError`s.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// Duplicate tool name within one scope's own registrations.
    #[error("tool {name:?} is already registered{}", match scope {
        Some(scope) => format!(" in {scope}"),
        None => " (for a per-agent variant, register through that agent's scope instead)".to_string(),
    })]
    DuplicateName {
        /// The duplicated tool name.
        name: String,
        /// The scope whose own registrations already hold the name.
        scope: Option<ScopeId>,
    },
    /// A registration or restriction names the reserved PTC program entry.
    #[error(
        "tool name {name:?} is reserved for the PTC program entry and cannot be registered or shadowed"
    )]
    ReservedName {
        /// The reserved name.
        name: String,
    },
    /// A definition failed registration-time validation.
    #[error("invalid tool definition for {name:?}: {reason}")]
    InvalidDefinition {
        /// Tool name as declared.
        name: String,
        /// What is wrong with the definition.
        reason: String,
    },
    /// A tool name resolves to more than one candidate in the scope that
    /// decides it, or an inclusion cycles.
    #[error("{0}")]
    InvalidToolComposition(String),
    /// `restrict()` was called with an empty filter.
    #[error(
        "restrict() with an empty filter is a no-op: pass `allow` and/or `deny` (an empty filter is almost always a materialized-empty-config bug)"
    )]
    EmptyRestriction,
    /// `restrict()` `allow` names a tool the scope does not inherit.
    #[error("restriction names unknown inherited tools {names:?}; known inherited tools: {}",
        if known.is_empty() { "(none)".to_string() } else { known.join(", ") })]
    UnknownRestrictionNames {
        /// The unknown `allow` names.
        names: Vec<String>,
        /// The inherited names that may be restricted.
        known: Vec<String>,
    },
}

impl RegistryError {
    /// The `INVALID_TOOL_COMPOSITION` composition failure (`ToolCompositionError`).
    pub fn composition(message: impl Into<String>) -> Self {
        Self::InvalidToolComposition(message.into())
    }

    /// The inclusion-cycle composition failure.
    pub fn inclusion_cycle(source: &str) -> Self {
        Self::InvalidToolComposition(format!("tool registry inclusion cycle reaches {source}"))
    }
}

/// Canonical failure detail of one tool call (`ToolFailure`).
///
/// `message` is the human-readable failure without the `Error: ` envelope
/// prefix; `info` is the structured identity persisted on the durable
/// `tool/result` event beside the model-facing content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolFailure {
    /// Human-readable failure message.
    pub message: String,
    /// Structured error identity (`{name, code, reason?}`), when classified.
    pub info: Option<ToolErrorInfo>,
}

impl ToolFailure {
    /// An unclassified failure with a message only.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            info: None,
        }
    }

    /// A classified failure with a structured identity.
    pub fn with_info(message: impl Into<String>, info: ToolErrorInfo) -> Self {
        Self {
            message: message.into(),
            info: Some(info),
        }
    }

    /// Schema or argument constraints rejected the supplied values.
    pub fn invalid_arguments(violations: Vec<String>) -> Self {
        Self::with_info(
            format!("invalid arguments: {}", violations.join("; ")),
            ToolErrorInfo {
                name: "ToolArgsError".to_owned(),
                code: "INVALID_ARGS".to_owned(),
                reason: None,
            },
        )
    }

    /// `ToolNotFoundError`: the call names no definition its caller may execute.
    ///
    /// `callable` lists the entries the caller can call directly; it is given
    /// when the name is reachable only another way (such as a program binding)
    /// and omitted otherwise. An empty list adds nothing to the message.
    pub fn unknown_tool(name: &str, callable: &[String]) -> Self {
        let message = if callable.is_empty() {
            format!("unknown tool {name:?}")
        } else {
            format!(
                "unknown tool {name:?}; tools you can call directly: {}",
                callable.join(", ")
            )
        };
        Self::with_info(
            message,
            ToolErrorInfo {
                name: "ToolNotFoundError".to_string(),
                code: UNKNOWN_TOOL.to_string(),
                reason: None,
            },
        )
    }

    /// `ToolCompositionError` as the model-facing call failure: the model
    /// cannot repair the environment, so the raw message (which names the
    /// conflicting definitions) goes to the deployment log via `tracing`
    /// while the result carries the actionable text.
    pub fn misconfigured(name: &str) -> Self {
        Self::with_info(
            format!(
                "tool {name:?} cannot run because it is misconfigured in this environment; \
                 do not retry it; use another tool or tell the user"
            ),
            ToolErrorInfo {
                name: "ToolCompositionError".to_string(),
                code: INVALID_TOOL_COMPOSITION.to_string(),
                reason: None,
            },
        )
    }

    /// `ToolContextUnavailableError`: a tool body lacked a context it
    /// requires (calling agent, injected service, open turn).
    pub fn context_unavailable(message: impl Into<String>) -> Self {
        Self::with_info(
            message,
            ToolErrorInfo {
                name: "ToolContextUnavailableError".to_string(),
                code: TOOL_CONTEXT_UNAVAILABLE.to_string(),
                reason: None,
            },
        )
    }

    /// `ApprovalError` denial identity for a non-granting approval outcome.
    pub fn approval_denied(message: impl Into<String>, code: &str) -> Self {
        Self::with_info(
            message,
            ToolErrorInfo {
                name: APPROVAL_ERROR_NAME.to_string(),
                code: code.to_string(),
                reason: None,
            },
        )
    }

    /// Cancellation after the tool body was invoked (`AbortError`/`ABORTED`).
    pub fn aborted() -> Self {
        Self::with_info(
            "tool call aborted",
            ToolErrorInfo {
                name: ABORT_ERROR_NAME.to_string(),
                code: TOOL_ABORTED.to_string(),
                reason: None,
            },
        )
    }

    /// Cancellation before the tool body was invoked
    /// (`AbortError`/`ABORTED_BEFORE_DISPATCH`).
    pub fn aborted_before_dispatch() -> Self {
        Self::with_info(
            "tool call aborted before dispatch",
            ToolErrorInfo {
                name: ABORT_ERROR_NAME.to_string(),
                code: TOOL_ABORTED_BEFORE_DISPATCH.to_string(),
                reason: None,
            },
        )
    }
}
