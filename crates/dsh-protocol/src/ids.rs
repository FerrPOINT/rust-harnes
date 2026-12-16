//! Branded identities and scalar vocabulary (`contracts/common/ids.json`).
//!
//! TS branded types are plain strings/numbers at runtime; these newtypes keep
//! the brands distinct at the Rust type level without imposing validation
//! (validation is the owning service's business, per contract).

use serde::{Deserialize, Serialize};

/// Session namespace reserved for durable Fleet runs.
pub const FLEET_RUN_PREFIX: &str = "fleet-run-";

/// Defines a string-branded id newtype with transparent serde representation.
macro_rules! branded_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Wraps a raw id string without validation.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Returns the underlying id string.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

branded_id!(/// Session id (`SessionId`).
SessionId);
branded_id!(/// Conversation message id (`MessageId`).
MessageId);
branded_id!(/// Tool call id (`ToolCallId`).
ToolCallId);
branded_id!(/// Provider request id (`ProviderRequestId`).
ProviderRequestId);
branded_id!(/// Reasoning effort id (`ReasoningEffortId`).
ReasoningEffortId);
branded_id!(/// Slash-command id (`CommandId`).
CommandId);
branded_id!(/// Compaction run id (`CompactionId`).
CompactionId);
branded_id!(/// Approval request id (`ApprovalRequestId`).
ApprovalRequestId);
branded_id!(/// Background job id (`JobId`).
JobId);
branded_id!(/// LLM retry sequence id (`RetryId`).
RetryId);
branded_id!(/// Workflow run id (`WorkflowRunId`).
WorkflowRunId);
branded_id!(/// Agent team id (`TeamId`).
TeamId);
branded_id!(/// Team task id (`TeamTaskId`).
TeamTaskId);
branded_id!(/// Team message id (`TeamMessageId`).
TeamMessageId);
branded_id!(/// Goal id (`GoalId`).
GoalId);
branded_id!(/// Schedule entry id (`ScheduleId`).
ScheduleId);
branded_id!(/// Action card id (`ActionCardId`).
ActionCardId);
branded_id!(
    /// Attachment id (`AttachmentId`); content-addressed (`sha256:...`) for stored bytes.
    AttachmentId
);
branded_id!(/// Session title provider id (`SessionTitleProviderId`).
SessionTitleProviderId);
branded_id!(/// Message feedback record version (`MessageFeedbackVersion`).
MessageFeedbackVersion);

/// Session event sequence number (`SessionSeq`): non-negative, dense from 0
/// after the header row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionSeq(pub u64);

impl SessionSeq {
    /// Wraps a raw sequence number.
    pub fn new(value: u64) -> Self {
        Self(value)
    }
}

impl std::fmt::Display for SessionSeq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Byte offset into a session log (`SessionLogOffset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionLogOffset(pub u64);

/// Unix epoch milliseconds (`timestampMs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TimestampMs(pub i64);

impl TimestampMs {
    /// Wraps a raw epoch-milliseconds value.
    pub fn new(value: i64) -> Self {
        Self(value)
    }
}
