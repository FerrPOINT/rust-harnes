//! Project Fleet receipts, state and cursor events from a native Session log.

use dsh_protocol::events::{InboxSpliceOutcome, InboxTarget, SessionEventKind, TurnEndReason};
use dsh_protocol::fleet::{
    FleetInteraction, FleetInteractionKind, FleetRunIdentity, FleetTaskScope,
};
use dsh_protocol::message::{ContentBlock, MessageSource};
use dsh_protocol::session::SessionRecord;
use serde_json::{Value, json};

pub(super) struct Admission<'a> {
    pub(super) seq: u64,
    pub identity: &'a FleetRunIdentity,
    content: &'a [ContentBlock],
}

impl Admission<'_> {
    pub fn matches(&self, identity: &FleetRunIdentity, input: &str) -> bool {
        self.identity == identity
            && matches!(self.content, [ContentBlock::Text { text }] if text == input)
    }
}

pub(super) fn admission(log: &[SessionRecord]) -> Option<Admission<'_>> {
    for record in log {
        let SessionRecord::Event(event) = record else {
            continue;
        };
        let SessionEventKind::AgentInboxSpliced(data) = &event.kind else {
            continue;
        };
        if data.target == InboxTarget::NextTurn {
            for message in &data.inserted {
                if let MessageSource::FleetUser(identity) = &message.source {
                    return Some(Admission {
                        seq: event.seq.0,
                        identity,
                        content: &message.content,
                    });
                }
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Status {
    Queued,
    Running,
    Completed,
    Cancelled,
    Failed,
    Interrupted,
}

impl Status {
    pub fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

pub(super) struct Run {
    pub run_id: String,
    pub session_id: String,
    pub revision: String,
    pub status: Status,
    pub task_scope: Option<FleetTaskScope>,
    output: String,
    error: Option<Value>,
    pending: Vec<FleetInteraction>,
    pub events: Vec<CursorEvent>,
}

pub(super) struct CursorEvent {
    pub seq: u64,
    pub event: &'static str,
    pub payload: Value,
}

impl Run {
    pub fn project(
        run_id: &str,
        accepted: Admission<'_>,
        log: &[SessionRecord],
        after: Option<u64>,
    ) -> Self {
        let mut run = Self {
            run_id: run_id.to_owned(),
            session_id: accepted.identity.session_id.clone(),
            revision: accepted.identity.revision.clone(),
            status: Status::Queued,
            task_scope: accepted.identity.task_scope.clone(),
            output: String::new(),
            error: None,
            pending: Vec::new(),
            events: Vec::new(),
        };
        let mut recorded = Vec::new();
        let record = |events: &mut Vec<CursorEvent>, seq, event, payload| {
            if after.is_none_or(|cursor| seq > cursor) {
                events.push(CursorEvent {
                    seq,
                    event,
                    payload,
                });
            }
        };
        record(
            &mut recorded,
            accepted.seq,
            "run.created",
            run.event("run.created"),
        );
        let mut current = None;
        let mut owning = None;
        for item in log {
            let SessionRecord::Event(event) = item else {
                continue;
            };
            let seq = event.seq.0;
            if seq <= accepted.seq {
                continue;
            }
            match &event.kind {
                SessionEventKind::TurnStart(data) => current = Some(data.turn),
                SessionEventKind::AgentInboxSpliced(data)
                    if owning.is_none()
                        && data.target == InboxTarget::NextTurn
                        && data.removed_count.is_some_and(|count| count > 0) =>
                {
                    if data.outcome == Some(InboxSpliceOutcome::Expected) {
                        run.status = Status::Cancelled;
                        record(
                            &mut recorded,
                            seq,
                            "run.cancelled",
                            run.ended("run.cancelled"),
                        );
                        break;
                    }
                    if current.is_some() {
                        owning = current;
                        run.status = Status::Running;
                        record(&mut recorded, seq, "run.started", run.event("run.started"));
                    }
                }
                SessionEventKind::AssistantMessage(data) if owning == Some(data.turn) => {
                    let text = data
                        .message
                        .content
                        .iter()
                        .filter_map(|block| {
                            if let ContentBlock::Text { text } = block {
                                Some(text.as_str())
                            } else {
                                None
                            }
                        })
                        .collect::<String>();
                    if !text.is_empty() {
                        run.output = text;
                        let mut payload = run.event("message.completed");
                        payload["text"] = run.output.clone().into();
                        record(&mut recorded, seq, "message.completed", payload);
                    }
                }
                SessionEventKind::FleetInteractionRequested(request) if owning.is_some() => {
                    let (name, payload) = run.interaction(request);
                    run.pending.push(request.clone());
                    record(&mut recorded, seq, name, payload);
                }
                SessionEventKind::FleetInteractionClosed(closed) if owning.is_some() => {
                    if let Some(position) = run.pending.iter().position(|request| {
                        request.request_id() == closed.request_id && request.kind() == closed.kind
                    }) {
                        run.pending.remove(position);
                        let name = match closed.kind {
                            FleetInteractionKind::Approval => "approval.closed",
                            FleetInteractionKind::Question => "question.closed",
                        };
                        let mut payload = run.event(name);
                        payload["request_id"] = closed.request_id.clone().into();
                        payload["answered"] = closed.answered.into();
                        record(&mut recorded, seq, name, payload);
                    }
                }
                SessionEventKind::TurnEnd(data) => {
                    current = None;
                    if owning == Some(data.turn) {
                        let (status, event) = match &data.reason {
                            TurnEndReason::Completed => (Status::Completed, "run.completed"),
                            TurnEndReason::Aborted { .. } => (Status::Cancelled, "run.cancelled"),
                            TurnEndReason::Interrupted => (Status::Interrupted, "run.interrupted"),
                            TurnEndReason::Error { error } => {
                                run.error = Some(failure(Some(&error.code)));
                                (Status::Failed, "run.failed")
                            }
                            _ => (Status::Failed, "run.failed"),
                        };
                        run.status = status;
                        run.pending.clear();
                        if status == Status::Failed && run.error.is_none() {
                            run.error = Some(failure(None));
                        }
                        record(&mut recorded, seq, event, run.ended(event));
                        break;
                    }
                }
                _ => {}
            }
        }
        run.events = recorded;
        run
    }

    pub fn status_label(&self) -> &'static str {
        if self
            .pending
            .iter()
            .any(|request| request.kind() == FleetInteractionKind::Approval)
        {
            "waiting_for_approval"
        } else {
            self.status.as_str()
        }
    }

    pub fn view(&self) -> Value {
        let mut view = json!({
            "object":"hermes.run",
            "run_id":self.run_id,
            "session_id":self.session_id,
            "deployment_revision":self.revision,
            "status":self.status_label(),
            "output":self.output,
            "completed":self.status == Status::Completed,
            "partial":self.status != Status::Completed && !self.output.is_empty(),
            "interrupted":self.status == Status::Interrupted,
        });
        if let Some(error) = &self.error {
            view["error"] = error.clone();
        }
        let mut approvals = Vec::new();
        let mut questions = Vec::new();
        for request in &self.pending {
            let (_, payload) = self.interaction(request);
            match request.kind() {
                FleetInteractionKind::Approval => approvals.push(payload),
                FleetInteractionKind::Question => questions.push(payload),
            }
        }
        if let Some(first) = approvals.first() {
            view["approval"] = first.clone();
            view["approvals"] = approvals.into();
        }
        if !questions.is_empty() {
            view["questions"] = questions.into();
        }
        view
    }

    fn interaction(&self, request: &FleetInteraction) -> (&'static str, Value) {
        let name = match request.kind() {
            FleetInteractionKind::Approval => "approval.request",
            FleetInteractionKind::Question => "question.request",
        };
        let mut payload = self.event(name);
        payload["request_id"] = request.request_id().into();
        match request {
            FleetInteraction::Approval { prompt, .. } => {
                payload["prompt"] = prompt.clone().into();
                payload["choices"] = json!(["once", "deny"]);
            }
            FleetInteraction::Question { questions, .. } => payload["questions"] = json!(questions),
        }
        (name, payload)
    }

    fn event(&self, name: &str) -> Value {
        json!({ "run_id":self.run_id, "session_id":self.session_id, "event":name })
    }

    fn ended(&self, name: &str) -> Value {
        let mut view = self.view();
        view["event"] = name.into();
        view
    }
}

fn failure(code: Option<&str>) -> Value {
    if let Some(code) = code
        && (matches!(
            code,
            "ABORTED"
                | "ACCOUNT_QUOTA"
                | "AUTH"
                | "CONTENT_REFUSED"
                | "CONTEXT_WINDOW_EXCEEDED"
                | "EMPTY_RESPONSE"
                | "INVALID_CONFIG"
                | "INVALID_CREDENTIAL"
                | "INVALID_REQUEST"
                | "INVALID_TOOL_ARGUMENTS"
                | "MALFORMED_RESPONSE"
                | "MISSING_CREDENTIAL"
                | "NO_ADAPTER"
                | "QUOTA"
                | "RATE_LIMIT"
                | "SERVER"
                | "STREAM_CLOSED"
                | "TIMEOUT"
                | "TRANSPORT"
                | "UNSUPPORTED_CONTENT"
                | "UNSUPPORTED_REASONING_EFFORT"
        ) || code
            .strip_prefix("HTTP_")
            .and_then(|status| status.parse::<u16>().ok())
            .is_some_and(|status| (100..600).contains(&status)))
    {
        return json!({"code":code, "message":format!("Model request failed ({code})")});
    }
    json!({"message":"DSH run failed"})
}
