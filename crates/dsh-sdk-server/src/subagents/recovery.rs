//! Reconcile a child journal with the receipt in its parent's durable inbox.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use dsh_loop::session::system_clock;
use dsh_loop::{LoopError, LoopSession};
use dsh_protocol::events::{
    SessionEventKind, SubagentCatalogMode, TurnEndCancelCause, TurnEndReason,
};
use dsh_protocol::ids::{MessageId, SessionId};
use dsh_protocol::jsonrpc::{SubagentFinishedParams, SubagentStatus, SubagentStopReason, method};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage};
use dsh_protocol::session::SessionRecord;
use dsh_session::{SessionAccess, SessionStore, valid_subagent_name};
use serde_json::json;

use super::{Group, SPAWN_PROVIDER, catalogs, relay, result_of};

pub(super) struct Outcome {
    pub(super) reason: Option<TurnEndReason>,
    pub(super) message: Option<Vec<ContentBlock>>,
}

impl Outcome {
    pub(super) fn failed() -> Self {
        Self {
            reason: None,
            message: None,
        }
    }

    fn stop_reason(&self) -> SubagentStopReason {
        match self.reason {
            Some(TurnEndReason::Completed) => SubagentStopReason::Completed,
            Some(TurnEndReason::Aborted { .. }) => SubagentStopReason::Aborted,
            Some(TurnEndReason::Blocked) => SubagentStopReason::Refusal,
            Some(TurnEndReason::MaxTokens) => SubagentStopReason::MaxTokens,
            _ => SubagentStopReason::Error,
        }
    }
}

enum TurnState {
    Queued,
    Open,
    Ended,
}

fn activation(records: &[SessionRecord]) -> Option<(&MessageId, TurnState)> {
    let mut latest = None;
    let mut admitted = HashSet::new();
    for record in records {
        let SessionRecord::Event(event) = record else {
            continue;
        };
        match &event.kind {
            SessionEventKind::AgentInboxSpliced(data) => {
                for message in data.inserted.iter().filter(|message| {
                    matches!(&message.source, MessageSource::Unknown(source)
                        if source["kind"] == "agent-message" && source["activation"] == true)
                }) {
                    if admitted.insert(&message.id) {
                        latest = Some((&message.id, TurnState::Queued));
                    }
                }
            }
            SessionEventKind::TurnStart(_) => {
                if let Some((_, state)) = &mut latest {
                    *state = TurnState::Open;
                }
            }
            SessionEventKind::TurnEnd(_) => {
                if let Some((_, state)) = &mut latest {
                    *state = TurnState::Ended;
                }
            }
            _ => {}
        }
    }
    latest
}

fn receipt_id(child: &SessionId, activation: &MessageId) -> MessageId {
    MessageId::new(format!(
        "subagent-result-{}:{child}:{activation}",
        child.as_str().len()
    ))
}

fn inbox_insertions(records: &[SessionRecord]) -> impl Iterator<Item = &UserMessage> {
    records.iter().flat_map(|record| {
        if let SessionRecord::Event(event) = record
            && let SessionEventKind::AgentInboxSpliced(data) = &event.kind
        {
            data.inserted.as_slice()
        } else {
            &[]
        }
    })
}

impl Group {
    pub(super) async fn recover(self: &Arc<Self>) -> Result<(), LoopError> {
        let parent = self.parent.session();
        let records = parent.committed_records().await?;
        let origin = self.parent_workspace().await?.origin;
        let delivered: HashSet<_> = inbox_insertions(&records)
            .map(|message| &message.id)
            .collect();
        let mut children = HashMap::new();
        let mut names = HashMap::new();
        for entry in catalogs(&records) {
            *children.entry(&entry.child_id).or_insert(0) += 1;
            *names.entry(entry.name.as_deref()).or_insert(0) += 1;
        }
        for entry in catalogs(&records) {
            let Some(name) = entry
                .name
                .as_deref()
                .filter(|name| valid_subagent_name(name))
            else {
                continue;
            };
            if entry.version != 3
                || entry.mode != SubagentCatalogMode::Continuable
                || entry.label.is_none()
                || children[&entry.child_id] != 1
                || names[&Some(name)] != 1
            {
                continue;
            }
            if let Err(error) = self.recover_child(entry, name, &origin, &delivered).await {
                tracing::warn!(%error, child = %entry.child_id, "could not reconcile the saved subagent");
            }
        }
        Ok(())
    }

    async fn recover_child(
        self: &Arc<Self>,
        entry: &super::SubagentCatalogData,
        name: &str,
        origin: &str,
        delivered: &HashSet<&MessageId>,
    ) -> Result<(), LoopError> {
        let handle = self
            .store
            .open(&entry.child_id, SessionAccess::Read)
            .await?;
        self.check_child(entry, handle.header(), origin)?;
        let records = handle.read(0, None).await?;
        self.validate_child_workspace(handle.header(), &records)?;
        handle.close().await?;
        let Some((activation, state)) = activation(&records) else {
            return Ok(());
        };
        if delivered.contains(&receipt_id(&entry.child_id, activation)) {
            return Ok(());
        }
        if matches!(state, TurnState::Ended) {
            return self
                .report(
                    &entry.child_id,
                    name,
                    activation,
                    result_of(&records, activation),
                    false,
                )
                .await;
        }

        let writer = self
            .store
            .open(&entry.child_id, SessionAccess::Write)
            .await?;
        self.check_child(entry, writer.header(), origin)?;
        let records = writer.read(0, None).await?;
        self.validate_child_workspace(writer.header(), &records)?;
        let Some((activation, state)) = self::activation(&records) else {
            return Err(LoopError::composition(
                "saved subagent activation changed during recovery",
            ));
        };
        if delivered.contains(&receipt_id(&entry.child_id, activation)) {
            writer.close().await?;
            return Ok(());
        }
        let activation = activation.clone();
        match state {
            TurnState::Open | TurnState::Ended => {
                super::continuation(origin, &records)?;
                let session = LoopSession::from_handle(writer, system_clock(), None).await?;
                let outcome = result_of(&session.committed_records().await?, &activation);
                session.close().await?;
                self.report(&entry.child_id, name, &activation, outcome, false)
                    .await
            }
            TurnState::Queued => {
                if self.fleet.is_some() {
                    writer.close().await?;
                    let outcome = Outcome {
                        reason: Some(TurnEndReason::Aborted {
                            reason: TurnEndCancelCause::Parent,
                        }),
                        message: None,
                    };
                    return self
                        .report(&entry.child_id, name, &activation, outcome, false)
                        .await;
                }
                let child = self.restore_child(writer, origin, &records).await?;
                if !child
                    .inbox()
                    .next_turn()
                    .await
                    .iter()
                    .any(|message| message.id == activation)
                {
                    child.shutdown().await?;
                    let outcome = Outcome {
                        reason: Some(TurnEndReason::Aborted {
                            reason: TurnEndCancelCause::Parent,
                        }),
                        message: None,
                    };
                    return self
                        .report(&entry.child_id, name, &activation, outcome, false)
                        .await;
                }
                let controls = self.register_controls(&child, entry.child_id.clone(), name)?;
                let first_event = child.session().len().await;
                self.start(
                    child,
                    entry.child_id.clone(),
                    name.to_owned(),
                    first_event,
                    controls,
                    activation,
                );
                Ok(())
            }
        }
    }

    pub(super) async fn report(
        &self,
        child: &SessionId,
        name: &str,
        activation: &MessageId,
        outcome: Outcome,
        wake: bool,
    ) -> Result<(), LoopError> {
        let stop = outcome.stop_reason();
        let interrupted = matches!(outcome.reason, Some(TurnEndReason::Interrupted));
        self.send(
            method::SUBAGENT_FINISHED,
            &SubagentFinishedParams {
                provider: SPAWN_PROVIDER.to_owned(),
                agent_id: child.as_str().to_owned(),
                parent_session_id: self.parent_id.clone(),
                child_session_id: child.clone(),
                status: if stop == SubagentStopReason::Completed {
                    SubagentStatus::Ok
                } else {
                    SubagentStatus::Error
                },
                stop_reason: stop,
                last_assistant_message: outcome.message.clone(),
            },
        );
        let closing = if interrupted {
            "was interrupted. Check the recorded tool outcomes before continuing its task."
        } else {
            match stop {
                SubagentStopReason::Completed => {
                    "finished and will do no further work unless you send it more."
                }
                SubagentStopReason::Aborted => "was stopped before it finished.",
                SubagentStopReason::Error => "failed before it finished.",
                SubagentStopReason::MaxTokens => "ran out of room before it finished.",
                SubagentStopReason::Refusal => "declined the task.",
            }
        };
        let summary = format!("Background subagent {name} {closing}");
        let text = outcome
            .message
            .unwrap_or_default()
            .into_iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let content = match (text.is_empty(), interrupted) {
            (true, _) => format!("{summary}\n\nIt left no closing message."),
            (false, true) => format!("{summary}\n\nIts last recorded message:\n{text}"),
            (false, false) => format!("{summary}\n\nIts closing message:\n{text}"),
        };
        let mut message = relay(
            content,
            json!({
                "kind":"subagent-settled","form":"notice","summary":summary,
                "stopReason":stop,"senderSessionId":child,
            }),
        );
        message.id = receipt_id(child, activation);
        if wake {
            self.parent.steer(message).await?;
        } else {
            self.parent.inject(message).await?;
        }
        self.parent.session().flush().await
    }
}
