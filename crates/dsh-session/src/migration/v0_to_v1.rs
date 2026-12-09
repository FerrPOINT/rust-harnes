//! v0 → v1 adjacent migration stage.
//!
//! Ports `session-format-v0-to-v1/src/migration.ts`: retired type renames and
//! refusals, turn-boundary normalization, retry and compaction identity
//! repair, legacy message lifting and the released-v0 payload disposition
//! gate. Packed assistant-chunk runs pass through untouched for the v1→v2
//! stage to embed.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::{
    Item, PackedRun, Stage, assert_v0_payload, check_keys, check_logical_header, count, event_data,
    event_seq, required_count, stringify,
};
use crate::error::MigrationError;

/// TS `migrateHeader`: bumps the header version after checking the source.
pub(crate) fn migrate_header(
    source: &Map<String, Value>,
) -> Result<Map<String, Value>, MigrationError> {
    check_logical_header(source, 0, false)?;
    let mut target = source.clone();
    target.insert("version".to_string(), Value::from(1u64));
    check_logical_header(&target, 1, false)?;
    Ok(target)
}

fn data_label(event_type: &str, seq: u64) -> String {
    format!("{event_type} {seq} data")
}

fn required_string<'a>(
    record: &'a Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<&'a str, MigrationError> {
    record
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| MigrationError::malformed(format!("{label} {key} must be a string")))
}

/// TS `ReleasedV0ToV1Stage`.
pub(crate) struct StageV0ToV1 {
    message_ids: HashMap<u64, String>,
    retry_ids: HashMap<String, String>,
    compaction_id: Option<String>,
    session_id: String,
    source_cut: u64,
    parent_session: bool,
}

impl StageV0ToV1 {
    pub(crate) fn new(
        header: &Map<String, Value>,
        inherited: Option<u64>,
    ) -> Result<Self, MigrationError> {
        let source_cut = inherited.ok_or_else(|| {
            MigrationError::malformed("v0-to-v1 requires the source inherited event count")
        })?;
        Ok(Self {
            message_ids: HashMap::new(),
            retry_ids: HashMap::new(),
            compaction_id: None,
            session_id: header
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            source_cut,
            parent_session: header.contains_key("parentSession"),
        })
    }

    /// TS `normalizeReleasedV0Event`: the ordered legacy normalization chain.
    fn transform_event_impl(
        &mut self,
        mut event: Map<String, Value>,
    ) -> Result<Map<String, Value>, MigrationError> {
        let seq = event_seq(&event)?;
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let label = data_label(&event_type, seq);

        // 1. `compact/*` → `compaction/*`.
        let event_type = if let Some(rest) = event_type.strip_prefix("compact/") {
            let renamed = format!("compaction/{rest}");
            event.insert("type".to_string(), Value::from(renamed.clone()));
            renamed
        } else {
            event_type
        };

        // 2. Refuse retired legacy shapes (`assertSupportedLegacyType`).
        if event_type == "request/header-delta" || event_type == "mode/set" {
            return Err(MigrationError::unsupported(format!(
                "format v0 contains retired event type {event_type:?} at seq {seq}"
            )));
        }
        if event_type == "request/header"
            && event_data(&event, &label)?
                .get("reason")
                .and_then(Value::as_str)
                == Some("fallback")
        {
            return Err(MigrationError::unsupported(format!(
                "format v0 fallback request/header at seq {seq} cannot migrate"
            )));
        }

        // 3-9. Payload normalizations in TS order.
        self.normalize_turn_start(&mut event, &event_type, seq)?;
        self.normalize_turn_end(&mut event, &event_type, seq)?;
        normalize_request_header(&mut event, &event_type, seq)?;
        let event_type = self.normalize_steering_message(&mut event, event_type, seq)?;
        self.normalize_retry(&mut event, &event_type, seq)?;
        self.normalize_compaction(&mut event, &event_type, seq)?;
        let event_type = self.normalize_legacy_message(&mut event, event_type, seq)?;

        // 10. Released payload gate (chunks are validated by the physical decoder).
        if event_type != "assistant/chunk" {
            let data = event_data(&event, &data_label(&event_type, seq))?;
            assert_v0_payload(&event_type, data, false, &data_label(&event_type, seq))?;
        }

        // 11. Track message identities after normalization.
        let data = event_data(&event, &data_label(&event_type, seq))?;
        let id = if event_type == "user/message" {
            data.get("id").and_then(Value::as_str)
        } else {
            data.get("message")
                .and_then(Value::as_object)
                .and_then(|message| message.get("id"))
                .and_then(Value::as_str)
        };
        if let Some(id) = id {
            self.message_ids.insert(seq, id.to_string());
        }

        // 12. `assertSourceDeliveryMarker`.
        if event_type == "session-log-deepseek/delivery-accepted" {
            let data = event_data(&event, &data_label(&event_type, seq))?;
            let accepted_version = match data.get("sessionFormatVersion") {
                Some(value) => count(value, "delivery sessionFormatVersion")?,
                None => 0,
            };
            let inherited = self.parent_session && seq < self.source_cut;
            let session_id = data
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if accepted_version == 0 && !inherited && session_id != self.session_id {
                return Err(MigrationError::malformed(format!(
                    "v0 delivery marker at seq {seq} names Session {session_id:?} without inheritance"
                )));
            }
        }
        Ok(event)
    }

    /// TS `normalizeTurnStart`: drops the legacy trigger payload.
    fn normalize_turn_start(
        &mut self,
        event: &mut Map<String, Value>,
        event_type: &str,
        seq: u64,
    ) -> Result<(), MigrationError> {
        if event_type != "turn/start" {
            return Ok(());
        }
        let label = data_label(event_type, seq);
        let data = event_data(event, &label)?;
        if !data.contains_key("trigger") {
            return Ok(());
        }
        check_keys(data, &["turn", "trigger"], &[], &label)?;
        let turn = required_count(data, "turn", &label)?;
        if turn == 0 {
            return Err(MigrationError::malformed(format!(
                "{label} turn must be positive"
            )));
        }
        let trigger = data
            .get("trigger")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                MigrationError::malformed(format!("{label} trigger must be an object"))
            })?;
        let kind = required_string(trigger, "kind", &label)?;
        if kind.is_empty() {
            return Err(MigrationError::malformed(format!(
                "{label} trigger kind must be nonempty"
            )));
        }
        let mut normalized = Map::new();
        normalized.insert("turn".to_string(), Value::from(turn));
        event.insert("data".to_string(), Value::Object(normalized));
        Ok(())
    }

    /// TS `normalizeTurnEnd`: canonicalizes the legacy reason vocabulary.
    fn normalize_turn_end(
        &mut self,
        event: &mut Map<String, Value>,
        event_type: &str,
        seq: u64,
    ) -> Result<(), MigrationError> {
        if event_type != "turn/end" {
            return Ok(());
        }
        let label = data_label(event_type, seq);
        let data = event_data(event, &label)?;
        if !data.contains_key("reason") {
            return Ok(());
        }
        check_keys(data, &["turn", "reason"], &[], &label)?;
        if required_count(data, "turn", &label)? == 0 {
            return Err(MigrationError::malformed(format!(
                "{label} turn must be positive"
            )));
        }
        let reason = data
            .get("reason")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                MigrationError::malformed(format!("{label} reason must be an object"))
            })?;
        let kind = required_string(reason, "kind", &label)?.to_string();
        let normalized = match kind.as_str() {
            "completed" | "blocked" | "max-tokens" | "interrupted" => {
                check_keys(reason, &["kind"], &[], &format!("{label} reason"))?;
                reason.clone()
            }
            "aborted" => {
                let mut reason = reason.clone();
                reason
                    .entry("reason".to_string())
                    .or_insert_with(|| json!({ "kind": "legacy" }));
                reason
            }
            "disposed" => json!({ "kind": "aborted", "reason": { "kind": "disposed" } })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            "error" => {
                if reason.contains_key("error") {
                    reason.clone()
                } else {
                    normalize_legacy_error_reason(reason, &label)?
                }
            }
            // Unknown kinds pass through; the typed gate owns their semantics.
            _ => reason.clone(),
        };
        event
            .get_mut("data")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| MigrationError::malformed(format!("{label} must be an object")))?
            .insert("reason".to_string(), Value::Object(normalized));
        Ok(())
    }

    /// TS steering/message lift: a wrapped message becomes the user message
    /// itself; the flat legacy form gains identity and role.
    fn normalize_steering_message(
        &mut self,
        event: &mut Map<String, Value>,
        event_type: String,
        seq: u64,
    ) -> Result<String, MigrationError> {
        if event_type != "steering/message" {
            return Ok(event_type);
        }
        let label = data_label(&event_type, seq);
        let data = event_data(event, &label)?;
        if data.contains_key("message") {
            check_keys(data, &["turn", "message"], &[], &label)?;
            required_count(data, "turn", &label)?;
            let message = data
                .get("message")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| {
                    MigrationError::malformed(format!("{label} message must be an object"))
                })?;
            event.insert("type".to_string(), Value::from("user/message"));
            event.insert("data".to_string(), Value::Object(message));
            return Ok("user/message".to_string());
        }
        check_keys(data, &["turn", "content", "source"], &[], &label)?;
        required_count(data, "turn", &label)?;
        let mut lifted = Map::new();
        lifted.insert(
            "id".to_string(),
            Value::from(format!("legacy-message:{}:{seq}", self.session_id)),
        );
        lifted.insert("role".to_string(), Value::from("user"));
        lifted.insert(
            "content".to_string(),
            data.get("content").cloned().unwrap_or(Value::Null),
        );
        lifted.insert(
            "source".to_string(),
            data.get("source").cloned().unwrap_or(Value::Null),
        );
        event.insert("type".to_string(), Value::from("user/message"));
        event.insert("data".to_string(), Value::Object(lifted));
        Ok("user/message".to_string())
    }

    /// TS retry identity repair: chains reuse the first retry id, events
    /// without one gain a deterministic legacy id.
    fn normalize_retry(
        &mut self,
        event: &mut Map<String, Value>,
        event_type: &str,
        seq: u64,
    ) -> Result<(), MigrationError> {
        if event_type != "llm/retry" {
            return Ok(());
        }
        let label = data_label(event_type, seq);
        let data = event_data(event, &label)?;
        let chain = ["turn", "step", "provider", "policyKey"]
            .iter()
            .map(|key| match data.get(*key) {
                Some(value) => stringify(value),
                None => String::new(),
            })
            .collect::<Vec<String>>()
            .join("\0");
        match data.get("retryId") {
            Some(value) => {
                if let Some(id) = value.as_str()
                    && !id.is_empty()
                {
                    self.retry_ids.insert(chain, id.to_string());
                }
                // A present-but-empty retryId stays untouched (TS parity).
                Ok(())
            }
            None => {
                let id = self
                    .retry_ids
                    .get(&chain)
                    .cloned()
                    .unwrap_or_else(|| format!("legacy-retry:{}:{seq}", self.session_id));
                self.retry_ids.insert(chain, id.clone());
                event
                    .get_mut("data")
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| MigrationError::malformed(format!("{label} must be an object")))?
                    .insert("retryId".to_string(), Value::from(id));
                Ok(())
            }
        }
    }

    /// TS compaction identity repair across the compaction lifecycle.
    fn normalize_compaction(
        &mut self,
        event: &mut Map<String, Value>,
        event_type: &str,
        seq: u64,
    ) -> Result<(), MigrationError> {
        let label = data_label(event_type, seq);
        match event_type {
            "session/end-seed" => {
                self.compaction_id = None;
                return Ok(());
            }
            "compaction/start" => {
                let data = event_data(event, &label)?;
                match data.get("compactionId") {
                    Some(value) => {
                        if let Some(id) = value.as_str()
                            && !id.is_empty()
                        {
                            self.compaction_id = Some(id.to_string());
                        }
                        // A present-but-empty id leaves the state untouched.
                    }
                    None => {
                        let id = format!("legacy-compaction:{}:{seq}", self.session_id);
                        self.compaction_id = Some(id.clone());
                        event
                            .get_mut("data")
                            .and_then(Value::as_object_mut)
                            .ok_or_else(|| {
                                MigrationError::malformed(format!("{label} must be an object"))
                            })?
                            .insert("compactionId".to_string(), Value::from(id));
                    }
                }
            }
            "compaction/summary" | "compaction/end" => {
                if let Some(state) = self.compaction_id.clone() {
                    event
                        .get_mut("data")
                        .and_then(Value::as_object_mut)
                        .ok_or_else(|| {
                            MigrationError::malformed(format!("{label} must be an object"))
                        })?
                        .entry("compactionId".to_string())
                        .or_insert(Value::from(state));
                }
                if event_type == "compaction/end" {
                    self.compaction_id = None;
                }
            }
            "user/message" => {
                if let Some(state) = &self.compaction_id {
                    let data = event_data(event, &label)?;
                    if let Some(source) = data.get("source").and_then(Value::as_object)
                        && source.get("kind") == Some(&Value::from("plugin"))
                        && source.get("plugin") == Some(&Value::from("compact"))
                        && !source.contains_key("compactionId")
                    {
                        event
                            .get_mut("data")
                            .and_then(Value::as_object_mut)
                            .and_then(|data| data.get_mut("source"))
                            .and_then(Value::as_object_mut)
                            .ok_or_else(|| {
                                MigrationError::malformed(format!(
                                    "{label} source must be an object"
                                ))
                            })?
                            .insert("compactionId".to_string(), Value::from(state.clone()));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// TS `normalizeLegacyMessage`: lifts v0 flat message forms into the
    /// message wrapper.
    fn normalize_legacy_message(
        &mut self,
        event: &mut Map<String, Value>,
        event_type: String,
        seq: u64,
    ) -> Result<String, MigrationError> {
        let label = data_label(&event_type, seq);
        let legacy_id = format!("legacy-message:{}:{seq}", self.session_id);
        match event_type.as_str() {
            "user/message" => {
                let data = event_data(event, &label)?;
                if !data.contains_key("id")
                    && !data.contains_key("role")
                    && !data.contains_key("message")
                    && data.contains_key("content")
                    && data.contains_key("source")
                {
                    let data = event
                        .get_mut("data")
                        .and_then(Value::as_object_mut)
                        .ok_or_else(|| {
                            MigrationError::malformed(format!("{label} must be an object"))
                        })?;
                    data.insert("id".to_string(), Value::from(legacy_id));
                    data.insert("role".to_string(), Value::from("user"));
                }
            }
            "assistant/message" => {
                let data = event_data(event, &label)?;
                if data.contains_key("content")
                    && data.contains_key("provenance")
                    && !data.contains_key("message")
                {
                    let provenance = data
                        .get("provenance")
                        .and_then(Value::as_object)
                        .ok_or_else(|| {
                            MigrationError::malformed(format!(
                                "{label} provenance must be an object"
                            ))
                        })?;
                    let mut source = provenance.clone();
                    source.insert("kind".to_string(), Value::from("model"));
                    let mut message = Map::new();
                    message.insert("id".to_string(), Value::from(legacy_id));
                    message.insert("role".to_string(), Value::from("assistant"));
                    message.insert(
                        "content".to_string(),
                        data.get("content").cloned().unwrap_or(Value::Null),
                    );
                    message.insert("source".to_string(), Value::Object(source));
                    let data = event
                        .get_mut("data")
                        .and_then(Value::as_object_mut)
                        .ok_or_else(|| {
                            MigrationError::malformed(format!("{label} must be an object"))
                        })?;
                    data.remove("content");
                    data.remove("provenance");
                    data.insert("message".to_string(), Value::Object(message));
                }
            }
            "tool/result" => {
                let data = event_data(event, &label)?;
                if data.contains_key("callId")
                    && data.contains_key("content")
                    && data.contains_key("isError")
                    && !data.contains_key("message")
                {
                    let Some(call_id) = data.get("callId").and_then(Value::as_str) else {
                        return Ok(event_type);
                    };
                    if !data.get("content").is_some_and(Value::is_array)
                        || !data.get("isError").is_some_and(Value::is_boolean)
                    {
                        // Wrong member types keep the legacy row unchanged (TS parity).
                        return Ok(event_type);
                    }
                    let call_id = call_id.to_string();
                    let id = self.tool_result_message_id(event, seq, &legacy_id)?;
                    let mut wrapper = Map::new();
                    wrapper.insert("type".to_string(), Value::from("tool-result"));
                    wrapper.insert("toolCallId".to_string(), Value::from(call_id.clone()));
                    wrapper.insert(
                        "content".to_string(),
                        data.get("content").cloned().unwrap_or(Value::Null),
                    );
                    wrapper.insert(
                        "isError".to_string(),
                        data.get("isError").cloned().unwrap_or(Value::Null),
                    );
                    let mut source = Map::new();
                    source.insert("kind".to_string(), Value::from("tool"));
                    source.insert("callId".to_string(), Value::from(call_id));
                    let mut message = Map::new();
                    message.insert("id".to_string(), Value::from(id));
                    message.insert("role".to_string(), Value::from("user"));
                    message.insert(
                        "content".to_string(),
                        Value::Array(vec![Value::Object(wrapper)]),
                    );
                    message.insert("source".to_string(), Value::Object(source));
                    let data = event
                        .get_mut("data")
                        .and_then(Value::as_object_mut)
                        .ok_or_else(|| {
                            MigrationError::malformed(format!("{label} must be an object"))
                        })?;
                    data.remove("callId");
                    data.remove("content");
                    data.remove("isError");
                    data.insert("message".to_string(), Value::Object(message));
                }
            }
            _ => {}
        }
        Ok(event_type)
    }

    /// The tool-result message id: a surface replacement cites the replaced
    /// message's tracked identity; any other shape gains a legacy id.
    fn tool_result_message_id(
        &self,
        event: &Map<String, Value>,
        seq: u64,
        legacy_id: &str,
    ) -> Result<String, MigrationError> {
        if let Some(surface_op) = event.get("surfaceOp").and_then(Value::as_object)
            && surface_op.get("op").and_then(Value::as_str) == Some("replace")
        {
            let start = count(
                surface_op.get("start").unwrap_or(&Value::Null),
                "surface replacement start",
            )?;
            return self.message_ids.get(&start).cloned().ok_or_else(|| {
                MigrationError::malformed(format!(
                    "tool/result {seq} surface replacement cites a message without identity"
                ))
            });
        }
        Ok(legacy_id.to_string())
    }
}

/// TS `normalizeLegacyErrorReason`: legacy failure records collapse into the
/// v1 `error` member.
fn normalize_legacy_error_reason(
    reason: &Map<String, Value>,
    label: &str,
) -> Result<Map<String, Value>, MigrationError> {
    let reason_label = format!("{label} reason");
    let error = if reason.contains_key("failure") {
        check_keys(reason, &["kind", "step", "failure"], &[], &reason_label)?;
        required_count(reason, "step", &reason_label)?;
        let failure = reason
            .get("failure")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                MigrationError::malformed(format!("{reason_label} failure must be an object"))
            })?;
        check_keys(
            failure,
            &["message", "code"],
            &["status", "providerRetryAfterMs", "requestId"],
            &format!("{reason_label} failure"),
        )?;
        let mut error = Map::new();
        error.insert(
            "message".to_string(),
            Value::from(required_string(failure, "message", &reason_label)?),
        );
        error.insert(
            "code".to_string(),
            Value::from(required_string(failure, "code", &reason_label)?),
        );
        error
    } else {
        check_keys(
            reason,
            &["kind", "step", "message"],
            &["code"],
            &reason_label,
        )?;
        required_count(reason, "step", &reason_label)?;
        let mut error = Map::new();
        error.insert(
            "message".to_string(),
            Value::from(required_string(reason, "message", &reason_label)?),
        );
        let code = match reason.get("code") {
            Some(_) => required_string(reason, "code", &reason_label)?.to_string(),
            None => "UNKNOWN".to_string(),
        };
        error.insert("code".to_string(), Value::from(code));
        error
    };
    let mut normalized = Map::new();
    normalized.insert("kind".to_string(), Value::from("error"));
    normalized.insert("error".to_string(), Value::Object(error));
    Ok(normalized)
}

/// TS request/header normalization: the legacy `messagePrefix` is dropped.
fn normalize_request_header(
    event: &mut Map<String, Value>,
    event_type: &str,
    seq: u64,
) -> Result<(), MigrationError> {
    if event_type != "request/header" {
        return Ok(());
    }
    let label = data_label(event_type, seq);
    let data = event_data(event, &label)?;
    let header = data
        .get("header")
        .and_then(Value::as_object)
        .ok_or_else(|| MigrationError::malformed(format!("{label} header must be an object")))?;
    if !header.contains_key("messagePrefix") {
        return Ok(());
    }
    if !header.get("messagePrefix").is_some_and(Value::is_array) {
        return Err(MigrationError::malformed(format!(
            "{label} messagePrefix must be an array"
        )));
    }
    event
        .get_mut("data")
        .and_then(Value::as_object_mut)
        .and_then(|data| data.get_mut("header"))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| MigrationError::malformed(format!("{label} header must be an object")))?
        .remove("messagePrefix");
    Ok(())
}

impl Stage for StageV0ToV1 {
    fn name(&self) -> &'static str {
        "v0-to-v1"
    }

    fn predeclared_cut(&self) -> Option<u64> {
        Some(self.source_cut)
    }

    fn transform_event(&mut self, event: Map<String, Value>) -> Result<Vec<Item>, MigrationError> {
        Ok(vec![Item::Event(self.transform_event_impl(event)?)])
    }

    /// Packed runs carry no v0 vocabulary; the v1→v2 stage embeds them.
    fn transform_run(&mut self, run: PackedRun) -> Result<Vec<Item>, MigrationError> {
        Ok(vec![Item::Run(run)])
    }

    /// TS `finish`: nothing is generated at the boundary; the source cut is
    /// adopted unchanged.
    fn finish(&mut self) -> Result<(Vec<Item>, u64), MigrationError> {
        Ok((Vec::new(), self.source_cut))
    }
}
