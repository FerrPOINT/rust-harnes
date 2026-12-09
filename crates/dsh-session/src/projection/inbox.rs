//! The durable agent inbox projection, ported from TS
//! `dsh-agent-loop/inbox.ts` (`inboxProjectionDefinition`, `stateVersion` 3).
//!
//! Reconstructs the pending queues and the claim settlement from the same
//! validated splices: `agent/inbox/spliced` mutates the queues, `step/start`
//! settles the pending claim, `turn/end` settles both claim lists, and an
//! inherited `session/end-seed` marker drops the claim a parent turn left
//! unopened.

use std::collections::HashSet;

use dsh_protocol::events::{
    AgentInboxSplicedData, InboxTarget, SessionEvent, SessionEventKind, TurnEndReason,
};
use dsh_protocol::message::UserMessage;
use serde::{Deserialize, Serialize};

use super::ProjectionError;

/// The TS unit's persisted-state version.
pub const STATE_VERSION: u32 = 3;

/// Pending input queues (TS `InboxState`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct InboxQueues {
    /// Prompts awaiting individual turns.
    #[serde(rename = "next-turn")]
    pub next_turn: Vec<UserMessage>,
    /// Input awaiting the next step boundary.
    #[serde(rename = "next-step")]
    pub next_step: Vec<UserMessage>,
}

/// Claims for an unopened step: the current batch, and the batch an
/// interrupted turn left behind (TS `InboxProjectionState.claim`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct InboxClaim {
    /// Batch claimed by the running step.
    pub pending: Vec<UserMessage>,
    /// Batch an interrupted turn left for an unopened step.
    pub interrupted: Vec<UserMessage>,
}

/// Fold state: pending queues plus the claim settlement.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct InboxState {
    /// The pending queues.
    pub queues: InboxQueues,
    /// Claim state.
    pub claim: InboxClaim,
}

/// The initial state before any event (TS `init`).
pub fn init() -> InboxState {
    InboxState::default()
}

/// Fold one typed v4 event (TS `apply`).
pub fn apply(state: InboxState, event: &SessionEvent) -> Result<InboxState, ProjectionError> {
    match &event.kind {
        SessionEventKind::AgentInboxSpliced(data) => fold_splice(state, event.seq.0, data),
        SessionEventKind::StepStart(_) => {
            let mut state = state;
            state.claim.pending = Vec::new();
            Ok(state)
        }
        SessionEventKind::TurnEnd(data) => {
            let interrupted = matches!(data.reason, TurnEndReason::Interrupted);
            let claim = InboxClaim {
                pending: Vec::new(),
                interrupted: if interrupted {
                    state.claim.pending
                } else {
                    Vec::new()
                },
            };
            Ok(InboxState {
                queues: state.queues,
                claim,
            })
        }
        SessionEventKind::SessionEndSeed(data) => {
            // A fork inherits its parent's queue, never a claim the parent's
            // turn left unopened.
            if data.inherited == Some(true) {
                Ok(InboxState {
                    queues: state.queues,
                    claim: InboxClaim::default(),
                })
            } else {
                Ok(state)
            }
        }
        _ => Ok(state),
    }
}

/// Wrap a fold refusal with the session position (TS error text).
fn invalid(seq: u64, reason: impl Into<String>) -> ProjectionError {
    ProjectionError(format!(
        "invalid persisted inbox splice at session seq {seq}: {}",
        reason.into()
    ))
}

/// Apply a normalized splice and check message identities across both queues
/// (TS `foldInboxSplice`).
fn fold_splice(
    state: InboxState,
    seq: u64,
    splice: &AgentInboxSplicedData,
) -> Result<InboxState, ProjectionError> {
    let removed_count = splice.removed_count.unwrap_or(0);
    let queue = queue_of(&state.queues, splice.target);
    let length = queue.len() as i64;
    if splice.start < 0
        || splice.start > length
        || removed_count < 0
        || splice.start + removed_count > length
    {
        return Err(invalid(seq, "invalid inbox splice"));
    }
    let mut queues = state.queues;
    let start = splice.start as usize;
    let removed_count = removed_count as usize;
    let removed: Vec<UserMessage> = queue_mut(&mut queues, splice.target)
        .splice(start..start + removed_count, splice.inserted.clone())
        .collect();
    // Message identities must be unique across both queues.
    let mut ids = HashSet::new();
    for pending in queues.next_turn.iter().chain(queues.next_step.iter()) {
        if !ids.insert(pending.id.as_str()) {
            return Err(invalid(
                seq,
                format!("message \"{}\" is already pending", pending.id),
            ));
        }
    }
    if removed.is_empty() {
        return Ok(InboxState {
            queues,
            claim: state.claim,
        });
    }
    let mut claim = state.claim;
    // A removal without an outcome records a claim.
    if splice.outcome.is_none() {
        claim.pending.extend(removed);
        return Ok(InboxState { queues, claim });
    }
    // A canceled splice discards the removed messages from both claim lists.
    let mut discarded: HashSet<&str> = removed.iter().map(|message| message.id.as_str()).collect();
    for inserted in &splice.inserted {
        discarded.remove(inserted.id.as_str());
    }
    claim
        .pending
        .retain(|message| !discarded.contains(message.id.as_str()));
    claim
        .interrupted
        .retain(|message| !discarded.contains(message.id.as_str()));
    Ok(InboxState { queues, claim })
}

fn queue_of(queues: &InboxQueues, target: InboxTarget) -> &Vec<UserMessage> {
    match target {
        InboxTarget::NextTurn => &queues.next_turn,
        InboxTarget::NextStep => &queues.next_step,
    }
}

fn queue_mut(queues: &mut InboxQueues, target: InboxTarget) -> &mut Vec<UserMessage> {
    match target {
        InboxTarget::NextTurn => &mut queues.next_turn,
        InboxTarget::NextStep => &mut queues.next_step,
    }
}
