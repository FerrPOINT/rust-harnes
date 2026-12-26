//! Wire contribution for the official DeepSeek Messages session log.
//! Schema: contracts/common/deepseek-session-log.json.

use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use thiserror::Error;

use crate::events::{SessionEventKind, SessionLogDeepseekDeliveryAcceptedData};
use crate::ids::{SessionId, SessionSeq, TimestampMs};
use crate::session::{SessionHeader, SessionOrigin, SessionRecord};

/// The body of the `dsh_session_log` field and its matching journal receipt.
pub struct SessionLogUpload {
    /// Serialized field sent in the model request.
    pub body: Box<RawValue>,
    /// Exact sequence and session identity acknowledged by this field.
    pub receipt: SessionLogDeepseekDeliveryAcceptedData,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireSession<'a> {
    version: u64,
    id: &'a SessionId,
    created_at: TimestampMs,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_session: Option<&'a SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seed_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<SessionOrigin>,
    delegation_depth: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_preset: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a> {
    version: u8,
    session_format_version: u64,
    session: WireSession<'a>,
    after_seq: i64,
    through_seq: u64,
    events: &'a [Box<RawValue>],
}

/// Could not prepare a canonical, contiguous provider contribution.
#[derive(Debug, Error)]
pub enum SessionLogError {
    #[error("invalid session log sequence")]
    Sequence,
    #[error("session log at seq {0} does not fit the configured field size")]
    Oversize(u64),
    #[error("could not encode the session log")]
    Encoding(#[from] serde_json::Error),
}

impl SessionLogUpload {
    /// Prepare the longest contiguous prefix of the supplied pending records
    /// that fits the complete field's UTF-8 byte budget.
    pub fn prepare(
        header: &SessionHeader,
        inherited_count: u64,
        accepted: Option<SessionSeq>,
        pending: &[SessionRecord],
        max_bytes: usize,
    ) -> Result<Option<Self>, SessionLogError> {
        if pending.is_empty() {
            return Ok(None);
        }
        let mut envelope = Envelope {
            version: 1,
            session_format_version: header.version,
            session: WireSession {
                version: header.version,
                id: &header.id,
                created_at: header.created_at,
                cwd: header.cwd.as_deref(),
                parent_session: header.parent_session.as_ref(),
                seed_length: header.is_seeded.then_some(inherited_count),
                origin: header.origin,
                delegation_depth: header.delegation_depth,
                agent_preset: header.agent_preset.as_deref(),
            },
            after_seq: accepted
                .map(|seq| i64::try_from(seq.0).map_err(|_| SessionLogError::Sequence))
                .transpose()?
                .unwrap_or(-1),
            through_seq: 0,
            events: &[],
        };
        // Account for the throughSeq digits of each candidate separately.
        let mut bytes = to_raw_value(&envelope)?.get().len() - 1;
        let mut events = Vec::new();
        let mut next = accepted.map_or(0, |seq| seq.0 + 1);
        for record in pending {
            let (seq, _) = record.coordinates().ok_or(SessionLogError::Sequence)?;
            if seq.0 != next {
                return Err(SessionLogError::Sequence);
            }
            let entry = wire_event(record)?;
            let event_bytes = bytes
                .saturating_add(usize::from(!events.is_empty()))
                .saturating_add(entry.get().len());
            if event_bytes.saturating_add(next.to_string().len()) > max_bytes {
                if events.is_empty() {
                    return Err(SessionLogError::Oversize(next));
                }
                break;
            }
            events.push(entry);
            bytes = event_bytes;
            envelope.through_seq = next;
            next = next.checked_add(1).ok_or(SessionLogError::Sequence)?;
        }
        envelope.events = &events;
        Ok(Some(Self {
            body: to_raw_value(&envelope)?,
            receipt: SessionLogDeepseekDeliveryAcceptedData {
                session_id: header.id.clone(),
                session_format_version: Some(
                    i64::try_from(header.version).map_err(|_| SessionLogError::Sequence)?,
                ),
                through_seq: SessionSeq(envelope.through_seq),
            },
        }))
    }
}

fn wire_event(record: &SessionRecord) -> Result<Box<RawValue>, SessionLogError> {
    let SessionRecord::Event(event) = record else {
        return Ok(to_raw_value(record)?);
    };
    let mut value = serde_json::to_value(event)?;
    // Current surface events have explicit placement. The assistant stream
    // embeds its own provider metadata. Extension envelopes stay opaque.
    if let Some(object) = value.as_object_mut() {
        match &event.kind {
            SessionEventKind::DeveloperMessage(_)
            | SessionEventKind::SystemMessage(_)
            | SessionEventKind::UserMessage(_)
            | SessionEventKind::ToolResult(_) => {}
            SessionEventKind::AssistantMessage(_) => {
                object.remove("sourceEventSeqs");
            }
            _ => {
                object.remove("surfaceOp");
                object.remove("sourceEventSeqs");
            }
        }
    }
    Ok(to_raw_value(&value)?)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::session::SessionHeaderType;

    #[test]
    fn deepseek_session_log_uses_exact_utf8_budget_and_wire_header() {
        let header = SessionHeader {
            record_type: SessionHeaderType::Expected,
            version: 4,
            id: SessionId::new("fork"),
            created_at: TimestampMs(10),
            cwd: Some("/пример".into()),
            parent_session: Some(SessionId::new("parent")),
            is_seeded: true,
            origin: None,
            delegation_depth: 0,
            agent_preset: None,
        };
        let records = [9, 10].map(|seq| {
            SessionRecord::from_value(json!({
                "type":"plugin:fixture/example", "seq":seq, "time":11, "data":{"text":"🌱"},
                "ignorable":true, "surfaceOp":null, "sourceEventSeqs":[1]
            }))
            .unwrap()
        });
        let accepted = Some(SessionSeq(8));
        let full = SessionLogUpload::prepare(&header, 2, accepted, &records, usize::MAX)
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_str(full.body.get()).unwrap();
        assert_eq!(body["version"], 1);
        assert_eq!(body["sessionFormatVersion"], 4);
        assert_eq!(
            body["session"],
            json!({
                "version":4,"id":"fork","createdAt":10,"cwd":"/пример",
                "parentSession":"parent","seedLength":2,"delegationDepth":0
            })
        );
        assert_eq!(body["throughSeq"], 10);
        assert_eq!(body["afterSeq"], 8);
        assert_eq!(
            body["events"][0],
            serde_json::to_value(&records[0]).unwrap()
        );
        let exactly = full.body.get().len();
        let same = SessionLogUpload::prepare(&header, 2, accepted, &records, exactly)
            .unwrap()
            .unwrap();
        assert_eq!(same.body.get(), full.body.get());
        let prefix = SessionLogUpload::prepare(&header, 2, accepted, &records, exactly - 1)
            .unwrap()
            .unwrap();
        assert_eq!(prefix.receipt.through_seq, SessionSeq(9));
        assert!(matches!(
            SessionLogUpload::prepare(&header, 2, accepted, &records, prefix.body.get().len() - 1),
            Err(SessionLogError::Oversize(9))
        ));
        assert!(matches!(
            SessionLogUpload::prepare(&header, 2, accepted, &records[1..], exactly),
            Err(SessionLogError::Sequence)
        ));
    }
}
