//! Typed skill failures shared by the registry, providers, and the `skill`
//! tool (`packages/skill/skill/src/error.ts`).
//!
//! The string constants are the durable contract: failed `tool/result` events
//! carry exactly the `{name: "SkillError", code}` identity, and golden
//! fixtures compare them verbatim. Registry-operation failures that are plain
//! `Error`s in TS (duplicate provider, reserved name, invalid config) use
//! [`SkillRegistryError`].

use dsh_protocol::events::ToolError as ToolErrorInfo;
use dsh_tools::ToolFailure;

/// Error name recorded for skill failures (`SkillError`).
pub const SKILL_ERROR_NAME: &str = "SkillError";
/// No visible skill has the name, or it disappeared (`SKILL_NOT_FOUND`).
pub const SKILL_NOT_FOUND: &str = "SKILL_NOT_FOUND";
/// The skill exists but excludes model calls (`SKILL_NOT_MODEL_INVOCABLE`).
pub const SKILL_NOT_MODEL_INVOCABLE: &str = "SKILL_NOT_MODEL_INVOCABLE";
/// A provider candidate, definition, or observation violates the registry
/// contract (`SKILL_INVALID_DEFINITION`).
pub const SKILL_INVALID_DEFINITION: &str = "SKILL_INVALID_DEFINITION";
/// Reading a skill file failed for a reason other than its absence
/// (`SKILL_READ_FAILED`).
pub const SKILL_READ_FAILED: &str = "SKILL_READ_FAILED";
/// Error name recorded for invalid model arguments (`ToolArgsError`).
pub const ARGS_ERROR_NAME: &str = "ToolArgsError";
/// Code of `ToolArgsError` (`INVALID_ARGS`).
pub const INVALID_ARGS: &str = "INVALID_ARGS";

/// Every [`SkillError`] code (`SkillErrorCode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillErrorCode {
    /// `SKILL_NOT_FOUND`.
    NotFound,
    /// `SKILL_NOT_MODEL_INVOCABLE`.
    NotModelInvocable,
    /// `SKILL_INVALID_DEFINITION`.
    InvalidDefinition,
    /// `SKILL_READ_FAILED`.
    ReadFailed,
}

impl SkillErrorCode {
    /// The persisted code string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => SKILL_NOT_FOUND,
            Self::NotModelInvocable => SKILL_NOT_MODEL_INVOCABLE,
            Self::InvalidDefinition => SKILL_INVALID_DEFINITION,
            Self::ReadFailed => SKILL_READ_FAILED,
        }
    }
}

impl std::fmt::Display for SkillErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed skill failure (`SkillError extends HarnessError`).
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct SkillError {
    message: String,
    code: SkillErrorCode,
}

impl SkillError {
    /// A failure with an explicit code and the TS message text.
    pub fn new(message: impl Into<String>, code: SkillErrorCode) -> Self {
        Self {
            message: message.into(),
            code,
        }
    }

    /// `SKILL_NOT_FOUND` for a name no visible skill carries.
    pub fn not_found(name: &str) -> Self {
        Self::new(
            format!("skill \"{name}\" is unknown or no longer available"),
            SkillErrorCode::NotFound,
        )
    }

    /// `SKILL_NOT_MODEL_INVOCABLE` for a model-disabled skill.
    pub fn not_model_invocable(name: &str) -> Self {
        Self::new(
            format!("skill \"{name}\" is not available for model invocation"),
            SkillErrorCode::NotModelInvocable,
        )
    }

    /// `SKILL_INVALID_DEFINITION` for a contract violation.
    pub fn invalid_definition(message: impl Into<String>) -> Self {
        Self::new(message, SkillErrorCode::InvalidDefinition)
    }

    /// `SKILL_READ_FAILED` for a filesystem failure on an existing path.
    pub fn read_failed(message: impl Into<String>) -> Self {
        Self::new(message, SkillErrorCode::ReadFailed)
    }

    /// The failure code.
    pub fn code(&self) -> SkillErrorCode {
        self.code
    }

    /// The human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The pipeline failure with the durable `{name, code}` identity.
    pub fn to_tool_failure(&self) -> ToolFailure {
        ToolFailure::with_info(
            self.message.clone(),
            ToolErrorInfo {
                name: SKILL_ERROR_NAME.to_string(),
                code: self.code.as_str().to_string(),
                reason: None,
            },
        )
    }
}

/// `ToolArgsError` failure of invalid model arguments (`INVALID_ARGS`), shared
/// with the other tool crates.
pub fn args_error(violations: Vec<String>) -> ToolFailure {
    ToolFailure::with_info(
        format!("invalid arguments: {}", violations.join("; ")),
        ToolErrorInfo {
            name: ARGS_ERROR_NAME.to_string(),
            code: INVALID_ARGS.to_string(),
            reason: None,
        },
    )
}

/// Registry-operation failure: registration-time rejections that are plain
/// `Error`s in TS, raised at the operation site rather than carried by a tool
/// result.
#[derive(Debug, thiserror::Error)]
pub enum SkillRegistryError {
    /// A provider name is taken within the registry (`NamedEntries` error).
    #[error("a skill provider named \"{name}\" is already registered")]
    DuplicateProviderName {
        /// The duplicated provider name.
        name: String,
    },
    /// A provider registration claims the reserved runtime provider name.
    #[error("\"{name}\" is reserved for runtime skill registrations")]
    ReservedProviderName {
        /// The reserved name (`runtime`).
        name: String,
    },
    /// Invalid configuration, failing loud at construction (TS `assert*`).
    #[error("{0}")]
    InvalidConfig(String),
}
