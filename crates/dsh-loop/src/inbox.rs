//! Driver-owned durable agent inbox command facade
//! (`agent-loop/inbox.ts` `ReactLoopInbox`). The durable fold itself lives in
//! `dsh-session`'s inbox projection; this facade normalizes splices, commits
//! them, and publishes the live inbox events.

use std::sync::Mutex;

use dsh_protocol::events::{AgentInboxSplicedData, InboxSpliceOutcome, InboxTarget};
use dsh_protocol::ids::MessageId;
use dsh_protocol::message::UserMessage;

use crate::error::LoopError;
use crate::events::{AgentChannels, InboxClaimedEvent, InboxDiscardedEvent, InboxInsertedEvent};
use crate::session::LoopSession;

/// Stand-in for the TS `Infinity` splice start (normalized to the queue end).
pub const SPLICE_END: i64 = i64::MAX;

/// Durable inbox command facade over one session.
pub struct ReactLoopInbox {
    session: LoopSession,
    channels: AgentChannels,
    /// Whether `clear` discarded the batch taken by the latest `claim`.
    claim_discarded: Mutex<bool>,
}

impl ReactLoopInbox {
    /// The facade over one session and its channels.
    pub fn new(session: LoopSession, channels: AgentChannels) -> Self {
        Self {
            session,
            channels,
            claim_discarded: Mutex::new(false),
        }
    }

    /// Prompts awaiting individual turns.
    pub async fn next_turn(&self) -> Vec<UserMessage> {
        self.session.state().await.inbox.queues.next_turn
    }

    /// Input awaiting the next step boundary.
    pub async fn next_step(&self) -> Vec<UserMessage> {
        self.session.state().await.inbox.queues.next_step
    }

    /// Whether either pending-message list contains work.
    pub async fn has_pending(&self) -> bool {
        let state = self.session.state().await;
        !state.inbox.queues.next_turn.is_empty() || !state.inbox.queues.next_step.is_empty()
    }

    /// Return the batch claimed for an unopened step to the next-turn head
    /// when the turn ends before `step/start`, unless `clear` discarded it.
    pub async fn return_claims(&self) -> Result<(), LoopError> {
        let discarded = *self
            .claim_discarded
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !discarded {
            self.return_claim(true).await?;
        }
        Ok(())
    }

    /// Return the claim an interrupted turn left for an unopened step.
    pub async fn restore_interrupted(&self) -> Result<(), LoopError> {
        self.return_claim(false).await
    }

    /// Prepend one claim list in order, skipping anything already queued.
    async fn return_claim(&self, pending: bool) -> Result<(), LoopError> {
        let state = self.session.state().await;
        let claims = if pending {
            &state.inbox.claim.pending
        } else {
            &state.inbox.claim.interrupted
        };
        if claims.is_empty() {
            return Ok(());
        }
        let queued: std::collections::HashSet<&MessageId> = state
            .inbox
            .queues
            .next_turn
            .iter()
            .chain(state.inbox.queues.next_step.iter())
            .map(|message| &message.id)
            .collect();
        let restored: Vec<UserMessage> = claims
            .iter()
            .filter(|message| !queued.contains(&message.id))
            .cloned()
            .collect();
        self.splice(InboxTarget::NextTurn, 0, 0, restored).await?;
        Ok(())
    }

    /// Durably cancel all pending input, clearing next-step before next-turn.
    pub async fn clear(&self) -> Result<(), LoopError> {
        *self
            .claim_discarded
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = true;
        let next_step = self.next_step().await;
        self.splice(InboxTarget::NextStep, 0, next_step.len() as i64, Vec::new())
            .await?;
        let next_turn = self.next_turn().await;
        self.splice(InboxTarget::NextTurn, 0, next_turn.len() as i64, Vec::new())
            .await?;
        Ok(())
    }

    /// Remove and return the complete batch proposed for one step.
    pub async fn claim(
        &self,
        target: InboxTarget,
        turn: i64,
    ) -> Result<Vec<UserMessage>, LoopError> {
        *self
            .claim_discarded
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = false;
        let next_step = self.next_step().await;
        let mut claimed = self
            .mutate(
                InboxTarget::NextStep,
                0,
                next_step.len() as i64,
                Vec::new(),
                false,
            )
            .await?;
        if target == InboxTarget::NextTurn {
            claimed.extend(
                self.mutate(InboxTarget::NextTurn, 0, 1, Vec::new(), false)
                    .await?,
            );
        }
        for message in &claimed {
            self.emit_claimed(message.clone(), turn).await;
        }
        Ok(claimed)
    }

    /// Append one message to a pending list.
    pub async fn append(&self, target: InboxTarget, message: UserMessage) -> Result<(), LoopError> {
        let length = match target {
            InboxTarget::NextTurn => self.next_turn().await.len(),
            InboxTarget::NextStep => self.next_step().await.len(),
        };
        self.splice(target, length as i64, 0, vec![message]).await?;
        Ok(())
    }

    /// Prepend one message to a pending list.
    pub async fn prepend(
        &self,
        target: InboxTarget,
        message: UserMessage,
    ) -> Result<(), LoopError> {
        self.splice(target, 0, 0, vec![message]).await?;
        Ok(())
    }

    /// Replace one pending message in place; false when it is not pending.
    pub async fn replace(
        &self,
        message_id: &MessageId,
        new_message: UserMessage,
    ) -> Result<bool, LoopError> {
        let Some((target, index)) = self.locate(message_id).await else {
            return Ok(false);
        };
        self.splice(target, index, 1, vec![new_message]).await?;
        Ok(true)
    }

    /// Remove one pending message; false when it is not pending.
    pub async fn remove(&self, message_id: &MessageId) -> Result<bool, LoopError> {
        let Some((target, index)) = self.locate(message_id).await else {
            return Ok(false);
        };
        self.splice(target, index, 1, Vec::new()).await?;
        Ok(true)
    }

    /// Apply standard splice semantics and durably record the normalized
    /// result (discard semantics: removed messages are canceled).
    pub async fn splice(
        &self,
        target: InboxTarget,
        start: i64,
        delete_count: i64,
        inserted: Vec<UserMessage>,
    ) -> Result<Vec<UserMessage>, LoopError> {
        self.mutate(target, start, delete_count, inserted, true)
            .await
    }

    /// Locate one pending identity across both lists.
    async fn locate(&self, message_id: &MessageId) -> Option<(InboxTarget, i64)> {
        let state = self.session.state().await;
        for (target, queue) in [
            (InboxTarget::NextTurn, &state.inbox.queues.next_turn),
            (InboxTarget::NextStep, &state.inbox.queues.next_step),
        ] {
            if let Some(index) = queue.iter().position(|message| message.id == *message_id) {
                return Some((target, index as i64));
            }
        }
        None
    }

    /// Commit one normalized mutation and publish its live events.
    async fn mutate(
        &self,
        target: InboxTarget,
        start: i64,
        delete_count: i64,
        inserted: Vec<UserMessage>,
        discard_removed: bool,
    ) -> Result<Vec<UserMessage>, LoopError> {
        let state = self.session.state().await;
        let queue = match target {
            InboxTarget::NextTurn => &state.inbox.queues.next_turn,
            InboxTarget::NextStep => &state.inbox.queues.next_step,
        };
        let length = queue.len() as i64;
        let actual_start = if start < 0 {
            (length + start).max(0)
        } else {
            start.min(length)
        };
        let actual_delete = delete_count.max(0).min(length - actual_start);
        if actual_delete == 0 && inserted.is_empty() {
            return Ok(Vec::new());
        }
        let outcome =
            (discard_removed && actual_delete > 0).then_some(InboxSpliceOutcome::Expected);
        let removed: Vec<UserMessage> = queue
            .iter()
            .skip(actual_start as usize)
            .take(actual_delete as usize)
            .cloned()
            .collect();
        let inserted_for_emit = inserted.clone();
        self.session
            .append(
                dsh_protocol::events::SessionEventKind::AgentInboxSpliced(AgentInboxSplicedData {
                    target,
                    start: actual_start,
                    removed_count: (actual_delete != 0).then_some(actual_delete),
                    inserted,
                    outcome,
                }),
                None,
                None,
            )
            .await?;
        if discard_removed {
            for message in removed.clone() {
                self.emit_discarded(message).await;
            }
        }
        for message in inserted_for_emit {
            self.emit_inserted(message).await;
        }
        Ok(removed)
    }

    async fn emit_claimed(&self, message: UserMessage, turn: i64) {
        let event = InboxClaimedEvent { message, turn };
        if let Err(failures) = self.channels.inbox_claimed.dispatch(&event).await {
            for failure in failures.failures() {
                tracing::warn!("inbox/claimed observer failed: {failure}");
            }
        }
    }

    async fn emit_discarded(&self, message: UserMessage) {
        let event = InboxDiscardedEvent { message };
        if let Err(failures) = self.channels.inbox_discarded.dispatch(&event).await {
            for failure in failures.failures() {
                tracing::warn!("inbox/discarded observer failed: {failure}");
            }
        }
    }

    /// Publish `agent/inbox/inserted` for newly queued messages; the facade
    /// calls this after each committed splice.
    pub(crate) async fn emit_inserted(&self, message: UserMessage) {
        let event = InboxInsertedEvent { message };
        if let Err(failures) = self.channels.inbox_inserted.dispatch(&event).await {
            for failure in failures.failures() {
                tracing::warn!("inbox/inserted observer failed: {failure}");
            }
        }
    }
}
