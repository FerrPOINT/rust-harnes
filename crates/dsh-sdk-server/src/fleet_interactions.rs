//! Live request ownership for the native Fleet HTTP/SSE transport.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use dsh_loop::LoopSession;
use dsh_protocol::events::{ApprovalOutcome, SessionEventKind};
use dsh_protocol::fleet::{
    FleetInteraction, FleetInteractionClosed, FleetInteractionKind, FleetQuestion,
};
use dsh_protocol::jsonrpc::UserQuestionResult;
use dsh_tools::CancelToken;
use tokio::sync::oneshot;

use crate::server::lock;

#[derive(Debug)]
pub(crate) enum DecisionError {
    Invalid,
    NotPending,
    Unavailable,
}

pub(crate) enum Answer {
    Approval(ApprovalOutcome),
    Question(UserQuestionResult),
}

impl Answer {
    fn kind(&self) -> FleetInteractionKind {
        match self {
            Self::Approval(_) => FleetInteractionKind::Approval,
            Self::Question(_) => FleetInteractionKind::Question,
        }
    }

    fn matches(&self, request: &FleetInteraction) -> bool {
        match (self, request) {
            (
                Self::Approval(ApprovalOutcome::AllowedOnce | ApprovalOutcome::Rejected),
                FleetInteraction::Approval { .. },
            ) => true,
            (
                Self::Question(UserQuestionResult::Cancelled(value)),
                FleetInteraction::Question { .. },
            ) => value.cancelled,
            (
                Self::Question(UserQuestionResult::Answer(value)),
                FleetInteraction::Question { questions, .. },
            ) => {
                let mut ids = HashSet::new();
                value.answers.len() == questions.len()
                    && value.answers.iter().all(|answer| {
                        ids.insert(answer.id.as_str())
                            && questions
                                .iter()
                                .find(|q| q.id == answer.id)
                                .is_some_and(|question| matches_question(question, answer))
                    })
            }
            _ => false,
        }
    }
}

fn matches_question(
    question: &FleetQuestion,
    answer: &dsh_protocol::user_questions::AnswerItem,
) -> bool {
    let has_custom = answer
        .custom
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty());
    let count = answer.selected.len() + usize::from(has_custom);
    let mut chosen = HashSet::new();
    (question.multi_select || count == 1)
        && count > 0
        && (question.allow_custom || (answer.custom.is_none() && answer.selected.len() == 1))
        && answer.selected.iter().all(|label| {
            chosen.insert(label)
                && question
                    .options
                    .iter()
                    .flatten()
                    .any(|option| &option.label == label)
        })
}

struct Pending {
    run_id: String,
    request: FleetInteraction,
    sender: oneshot::Sender<Decision>,
}

struct Decision {
    answer: Answer,
    persisted: oneshot::Sender<Result<(), DecisionError>>,
}

/// A reopened journal can render the audit but cannot recreate these waiters.
#[derive(Default)]
pub(crate) struct FleetInteractions {
    pending: Mutex<HashMap<String, Pending>>,
}

impl FleetInteractions {
    pub(crate) async fn ask(
        &self,
        session: &LoopSession,
        request: FleetInteraction,
        cancel: &CancelToken,
    ) -> Result<Answer, DecisionError> {
        if cancel.is_cancelled() {
            return Err(DecisionError::NotPending);
        }
        let run_id = session.id().await.to_string();
        let request_id = request.request_id().to_owned();
        let kind = request.kind();
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = lock(&self.pending);
            if pending.contains_key(&request_id) {
                return Err(DecisionError::Unavailable);
            }
            pending.insert(
                request_id.clone(),
                Pending {
                    run_id,
                    request: request.clone(),
                    sender,
                },
            );
        }
        if let Err(error) = record(
            session,
            SessionEventKind::FleetInteractionRequested(request),
        )
        .await
        {
            lock(&self.pending).remove(&request_id);
            return Err(error);
        }

        let decision = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            decision = receiver => decision.ok(),
        };
        lock(&self.pending).remove(&request_id);
        let result = record(
            session,
            SessionEventKind::FleetInteractionClosed(FleetInteractionClosed {
                kind,
                request_id,
                answered: decision.is_some(),
            }),
        )
        .await;
        if let Some(decision) = decision {
            let committed = result.is_ok();
            let _ = decision.persisted.send(result);
            committed
                .then_some(decision.answer)
                .ok_or(DecisionError::Unavailable)
        } else {
            result?;
            Err(DecisionError::NotPending)
        }
    }

    pub(crate) async fn answer(
        &self,
        run_id: &str,
        request_id: &str,
        answer: Answer,
    ) -> Result<(), DecisionError> {
        let sender = {
            let mut pending = lock(&self.pending);
            let entry = pending
                .get(request_id)
                .filter(|entry| entry.run_id == run_id && entry.request.kind() == answer.kind())
                .ok_or(DecisionError::NotPending)?;
            if !answer.matches(&entry.request) {
                return Err(DecisionError::Invalid);
            }
            pending
                .remove(request_id)
                .ok_or(DecisionError::NotPending)?
                .sender
        };
        let (persisted, ack) = oneshot::channel();
        sender
            .send(Decision { answer, persisted })
            .map_err(|_| DecisionError::NotPending)?;
        ack.await.map_err(|_| DecisionError::NotPending)?
    }
}

async fn record(session: &LoopSession, kind: SessionEventKind) -> Result<(), DecisionError> {
    let write = async {
        session.append(kind, None, None).await?;
        session.flush().await
    };
    write.await.map_err(|error| {
        tracing::warn!(%error, "Fleet interaction could not be persisted");
        DecisionError::Unavailable
    })
}
