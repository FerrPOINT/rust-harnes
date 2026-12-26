//! Fleet run identity and journaled interactions.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};

use crate::user_questions::QuestionOption;

/// Deployment files and role configuration published by Fleet Control.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FleetDeploymentDescriptor {
    pub deployment_id: String,
    pub revision: String,
    pub provider: String,
    pub model: String,
    pub cwd: PathBuf,
    pub patches: Vec<PathBuf>,
    pub port: u16,
    pub token_file: PathBuf,
    pub hub_callback_origin: Option<String>,
    pub workflow_env_keys: Option<Vec<String>>,
    pub workspace_command_sha256: Option<String>,
    pub workspace_git_env: Option<BTreeMap<String, String>>,
    pub research_policy_sha256: Option<String>,
}

/// Request to the installed generation's signed AI Hub callback.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetHubCall {
    pub request_id: String,
    pub native_run_id: String,
    pub invocation: serde_json::Value,
}

/// Input to the installed Fleet workspace policy, from the generation owner.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetWorkspaceCommand {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: String,
}

/// Deployment assignment recorded for a workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetTrackerTask {
    pub task_id: String,
    pub project_id: String,
    pub tracker_instance_id: String,
    pub agent_id: String,
    pub assignment_id: String,
    pub execution_id: String,
    pub machine_subject: String,
    pub assignment_version: u64,
    #[serde(
        default,
        deserialize_with = "forge_session",
        skip_serializing_if = "Option::is_none"
    )]
    pub forge_session_id: Option<String>,
}

fn forge_session<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// Task scope bound by the authenticated submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetTaskScope {
    pub workflow: String,
    pub tracker: FleetTrackerTask,
}

/// The immutable identity associated with a Fleet idempotency key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FleetRunIdentity {
    /// External session id supplied by Fleet.
    pub session_id: String,
    pub deployment_id: String,
    pub revision: String,
    /// SHA-256 of the entire request body, including exact JSON bytes.
    pub request_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_scope: Option<FleetTaskScope>,
}

/// Interaction lifecycle type shared by the two public Fleet transports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FleetInteractionKind {
    Approval,
    Question,
}

/// Question presented to Fleet after applying the original question intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FleetQuestion {
    pub id: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<QuestionOption>>,
    pub multi_select: bool,
    pub allow_custom: bool,
}

/// The request recorded before the corresponding wait becomes observable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum FleetInteraction {
    Approval {
        request_id: String,
        prompt: String,
    },
    Question {
        request_id: String,
        questions: Vec<FleetQuestion>,
    },
}

impl FleetInteraction {
    pub fn request_id(&self) -> &str {
        match self {
            Self::Approval { request_id, .. } | Self::Question { request_id, .. } => request_id,
        }
    }

    pub fn kind(&self) -> FleetInteractionKind {
        match self {
            Self::Approval { .. } => FleetInteractionKind::Approval,
            Self::Question { .. } => FleetInteractionKind::Question,
        }
    }
}

/// Settlement audit. This row can never authorize a tool during recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FleetInteractionClosed {
    pub kind: FleetInteractionKind,
    pub request_id: String,
    pub answered: bool,
}
