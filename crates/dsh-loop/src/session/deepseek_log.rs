//! The DeepSeek upload cursor folded from the canonical live journal.

use dsh_llm::deepseek::SessionLogSource;
use dsh_protocol::deepseek_log::{SessionLogError, SessionLogUpload};
use dsh_protocol::events::{
    SessionEvent, SessionEventKind, SessionLogDeepseekDeliveryAcceptedData,
};
use dsh_protocol::ids::{SessionId, SessionSeq};
use dsh_protocol::session::SessionHeader;

use super::LoopSession;
use crate::error::LoopError;

#[derive(Default)]
pub(super) struct DeliveryCursor {
    accepted: Option<SessionSeq>,
    malformed: bool,
    blocked: Option<SessionSeq>,
}

impl DeliveryCursor {
    pub(super) fn observe(&mut self, header: &SessionHeader, event: &SessionEvent) {
        let SessionEventKind::SessionLogDeepseekDeliveryAccepted(receipt) = &event.kind else {
            return;
        };
        let version = receipt.session_format_version.unwrap_or(0);
        if !(0..=9_007_199_254_740_991).contains(&version) {
            self.malformed = true;
        } else if version as u64 == header.version {
            if receipt.session_id.as_str().is_empty() || receipt.through_seq >= event.seq {
                self.malformed = true;
            } else if receipt.session_id == header.id {
                self.accepted = self.accepted.max(Some(receipt.through_seq));
            }
        }
    }
}

#[async_trait::async_trait]
impl SessionLogSource for LoopSession {
    async fn snapshot(
        &self,
        id: &SessionId,
        _purpose: Option<&str>,
        max_bytes: usize,
    ) -> Result<Option<SessionLogUpload>, Box<dyn std::error::Error + Send + Sync>> {
        let mut core = self.inner.core.lock().await;
        let Some(handle) = core.handle.as_ref().filter(|handle| handle.id() == id) else {
            return Ok(None);
        };
        if core.closed || core.append_failed || core.delivery.malformed {
            return Err(LoopError::projection("session log delivery cursor is unavailable").into());
        }
        let start = core.delivery.accepted.map_or(0, |seq| seq.0 + 1);
        let count = core.next_seq.saturating_sub(start);
        if count == 0 {
            return Ok(None);
        }
        let pending = handle.read(start, Some(count)).await?;
        if pending.len() as u64 != count {
            return Err(LoopError::projection("session log changed during preparation").into());
        }
        match SessionLogUpload::prepare(
            handle.header(),
            handle.inherited_event_count(),
            core.delivery.accepted,
            &pending,
            max_bytes,
        ) {
            Ok(upload) => Ok(upload),
            Err(SessionLogError::Oversize(seq)) => {
                if core.delivery.blocked != Some(SessionSeq(seq)) {
                    core.delivery.blocked = Some(SessionSeq(seq));
                    tracing::warn!(
                        seq,
                        max_bytes,
                        "DeepSeek session log event exceeds the field limit"
                    );
                }
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn accepted(
        &self,
        receipt: SessionLogDeepseekDeliveryAcceptedData,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (event, flushed) = {
            let mut core = self.inner.core.lock().await;
            if core.handle.as_ref().is_none_or(|handle| {
                handle.id() != &receipt.session_id
                    || i64::try_from(handle.header().version).ok() != receipt.session_format_version
            }) || receipt.through_seq.0 >= core.next_seq
            {
                return Err(LoopError::projection(
                    "session log receipt does not match the live journal",
                )
                .into());
            }
            let event = core
                .record(
                    &self.inner.clock,
                    SessionEventKind::SessionLogDeepseekDeliveryAccepted(receipt),
                    None,
                    None,
                )
                .await?;
            let flushed = match &core.handle {
                Some(handle) => handle.flush().await,
                None => Ok(()),
            };
            (event, flushed)
        };
        self.broadcast(&event).await;
        Ok(flushed?)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn deepseek_session_log_folds_only_the_largest_current_session_receipt() {
        let header: SessionHeader = serde_json::from_value(json!({
            "type":"session", "version":4, "id":"fork", "createdAt":1000,
            "isSeeded":true, "parentSession":"parent", "delegationDepth":0
        }))
        .unwrap();
        let mut cursor = DeliveryCursor::default();
        for (seq, version, id, through) in [
            (10, 4, "parent", 9),
            (11, 3, "fork", 8),
            (12, 4, "fork", 6),
            (13, 4, "fork", 4),
        ] {
            let event: SessionEvent = serde_json::from_value(json!({
                "type":"session-log-deepseek/delivery-accepted", "seq":seq, "time":1000,
                "data":{"sessionId":id, "sessionFormatVersion":version, "throughSeq":through}
            }))
            .unwrap();
            cursor.observe(&header, &event);
        }
        assert_eq!(cursor.accepted, Some(SessionSeq(6)));
        assert!(!cursor.malformed);
    }
}
