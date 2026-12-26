//! Native permission command and resume override for ordinary local SDK sessions.

use std::sync::Arc;

use dsh_loop::LoopError;
use dsh_loop::session::command_whitespace;
use dsh_protocol::command::NativeCommand;
use dsh_protocol::events::{
    ApprovalPolicy, CommandDoneData, CommandDoneKind, SandboxMode, SessionEventKind,
};
use dsh_protocol::ids::{CommandId, MessageId};
use dsh_protocol::jsonrpc::{CommandExecution, CommandResult};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use serde_json::json;

use super::SessionEntry;

pub(super) fn preset(name: &str) -> Result<(SandboxMode, ApprovalPolicy), String> {
    match name {
        "read-only" => Ok((SandboxMode::ReadOnly, ApprovalPolicy::Ask)),
        "workspace-write" => Ok((SandboxMode::WorkspaceWrite, ApprovalPolicy::Ask)),
        "danger-full-access" => Ok((SandboxMode::DangerFullAccess, ApprovalPolicy::Never)),
        _ => Err(format!(
            "unknown preset {name:?} (available: read-only, workspace-write, danger-full-access)"
        )),
    }
}

fn describe_policy(policy: ApprovalPolicy) -> &'static str {
    match policy {
        ApprovalPolicy::Ask => "ask the user for approval",
        ApprovalPolicy::Never => "never ask the user for approval",
    }
}

pub(super) async fn command(
    entry: &Arc<SessionEntry>,
    name: &str,
    args: &str,
    has_attachments: bool,
) -> Result<CommandExecution, LoopError> {
    let command_id = CommandId::new(uuid::Uuid::new_v4().to_string());
    let session = &entry.session;
    session
        .append(
            SessionEventKind::CommandRun(NativeCommand::Permission.invocation(
                command_id.clone(),
                name,
                args,
            )),
            None,
            None,
        )
        .await?;

    let selection = if has_attachments {
        Err(format!("/{name} does not accept attachments"))
    } else {
        preset(args.trim_matches(command_whitespace))
    };
    let result = match selection {
        Ok((mode, policy)) => change(entry, mode, policy).await?,
        Err(text) => CommandResult::Error { text },
    };
    let (kind, text) = match &result {
        CommandResult::Success { text, .. } => (CommandDoneKind::Success, text.clone()),
        CommandResult::Error { text } => (CommandDoneKind::Error, Some(text.clone())),
    };
    session
        .append(
            SessionEventKind::CommandDone(CommandDoneData {
                command_id: command_id.clone(),
                kind,
                text,
                source_event_seq: None,
            }),
            None,
            None,
        )
        .await?;
    session.flush().await?;
    Ok(CommandExecution { command_id, result })
}

async fn change(
    entry: &Arc<SessionEntry>,
    mode: SandboxMode,
    policy: ApprovalPolicy,
) -> Result<CommandResult, LoopError> {
    let owned = entry.clone();
    let result = entry
        .agent
        .run_maintenance(move |cancel| {
            Box::pin(async move {
                let workspace = owned.session.local_workspace().await?;
                if workspace.sandbox_mode != mode {
                    owned
                        .prompt
                        .retire_tools_for_policy_change(owned.agent.scope())
                        .await?;
                }
                if cancel.is_cancelled() {
                    return Err(LoopError::Aborted);
                }
                if let Some(previous) = owned.session.apply_permission_preset(mode, policy).await? {
                    owned
                        .agent
                        .inject(UserMessage {
                            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
                            role: UserRole::Expected,
                            source: MessageSource::Unknown(json!({"kind":"user-approval"})),
                            content: vec![ContentBlock::Text {
                                text: format!(
                                    "The user changed the approval policy from \"{}\" to \"{}\".",
                                    describe_policy(previous),
                                    describe_policy(policy),
                                ),
                            }],
                        })
                        .await?;
                }
                Ok(())
            })
        })
        .await;
    match result {
        Ok(()) => Ok(CommandResult::Success {
            text: Some(format!("preset {}", mode.as_str())),
            source_event_seq: None,
        }),
        Err(LoopError::Composition(text)) => Ok(CommandResult::Error { text }),
        Err(error @ (LoopError::MaintenanceBusy(_) | LoopError::Aborted)) => {
            Ok(CommandResult::Error {
                text: error.to_string(),
            })
        }
        Err(error) => Err(error),
    }
}
