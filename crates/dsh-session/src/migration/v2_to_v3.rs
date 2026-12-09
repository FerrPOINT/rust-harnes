//! v2 → v3 adjacent migration stage.
//!
//! Ports `session-format-v2-to-v3/src/{migration,payload,references}.ts`:
//! audited admission of the v2 inventory, request/header system prompts
//! lifted into generated `system/message` events with deterministic sha256
//! identities, the inherited end-seed and delivery-marker tracking, the
//! code-mode → ptc renames, and the surface/payload canonicalization
//! (`start`/`end` → `startSeq`/`endSeq`) every emitted event passes.
//!
//! The deep payload checks of `assertEvent` (owned content, payload
//! semantics, source kinds, feedback shape, repair identity) are not ported:
//! the typed `dsh-protocol` gate owns those semantics.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    Item, PackedRun, Stage, check_keys, check_logical_header, count, event_data, event_seq,
    event_time, required_count, required_safe_integer, stringify, v2_disposition,
};
use crate::error::MigrationError;

/// TS `SURFACE_TYPES` of v2-to-v3 payload.ts.
const SURFACE_TYPES: [&str; 4] = [
    "system/message",
    "user/message",
    "assistant/message",
    "tool/result",
];

fn is_surface(event_type: &str) -> bool {
    SURFACE_TYPES.contains(&event_type)
}

fn is_feedback(event_type: &str) -> bool {
    event_type == "feedback/message-put" || event_type == "feedback/message-delete"
}

/// TS `migrateHeader`: bumps the version and renames the `code` preset.
pub(crate) fn migrate_header(
    source: &Map<String, Value>,
) -> Result<Map<String, Value>, MigrationError> {
    check_logical_header(source, 2, false)?;
    let mut target = source.clone();
    target.insert("version".to_string(), Value::from(3u64));
    if target.get("agentPreset") == Some(&Value::from("code")) {
        target.insert("agentPreset".to_string(), Value::from("ptc"));
    }
    check_logical_header(&target, 3, false)?;
    Ok(target)
}

/// sha256 hex identical to `createHash('sha256').digest('hex')`.
fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// TS `ReleasedV2ToV3Stage`.
pub(crate) struct StageV2ToV3 {
    mapping: Vec<u64>,
    original_ids: HashSet<String>,
    generated_ids: HashSet<String>,
    target_seq: u64,
    source_cut: Option<u64>,
    target_cut: Option<u64>,
    last_foreign: Option<u64>,
    /// The constructor-supplied inherited count checked at finish.
    inherited: Option<u64>,
    step: Option<(u64, u64)>,
    head: Option<u64>,
    prompt: String,
    session_id: String,
    is_seeded: bool,
    parent_session: bool,
}

impl StageV2ToV3 {
    pub(crate) fn new(
        header: &Map<String, Value>,
        inherited: Option<u64>,
    ) -> Result<Self, MigrationError> {
        let is_seeded = header
            .get("isSeeded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(Self {
            mapping: Vec::new(),
            original_ids: HashSet::new(),
            generated_ids: HashSet::new(),
            target_seq: 0,
            source_cut: if is_seeded { None } else { Some(0) },
            target_cut: if is_seeded { None } else { Some(0) },
            last_foreign: None,
            inherited,
            step: None,
            head: None,
            prompt: String::new(),
            session_id: header
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            is_seeded,
            parent_session: header.contains_key("parentSession"),
        })
    }

    /// TS `emitSystem`.
    fn emit_system(
        &mut self,
        prompt: &str,
        anchor: &Map<String, Value>,
        out: &mut Vec<Item>,
    ) -> Result<(), MigrationError> {
        let Some((turn, step)) = self.step else {
            return Err(MigrationError::unsupported(
                "format v2 changed request prompt outside an open step cannot retain source chronology",
            ));
        };
        let anchor_seq = event_seq(anchor)?;
        let anchor_time = event_time(anchor)?;
        let anchor_type = anchor
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let identity = stringify(&json!([
            "session-format-v2-to-v3",
            self.session_id,
            anchor_seq,
            anchor_type,
        ]));
        let id = format!("v2-to-v3-system-{}", sha256_hex(&identity));
        if self.original_ids.contains(&id) || self.generated_ids.contains(&id) {
            return Err(MigrationError::unsupported(
                "generated system message id collides with an existing message id",
            ));
        }
        self.generated_ids.insert(id.clone());
        let seq = self.target_seq;
        self.target_seq += 1;
        let mut event = Map::new();
        event.insert("type".to_string(), Value::from("system/message"));
        event.insert("seq".to_string(), Value::from(seq));
        event.insert("time".to_string(), Value::from(anchor_time));
        event.insert(
            "data".to_string(),
            json!({
                "turn": turn,
                "step": step,
                "message": {
                    "id": id,
                    "role": "system",
                    "source": { "kind": "plugin", "plugin": "@deepseek-ai/dsh-system-prompt" },
                    "content": if prompt.is_empty() {
                        Value::Array(Vec::new())
                    } else {
                        json!([{ "type": "text", "text": prompt }])
                    },
                },
            }),
        );
        match self.head {
            None => {
                event.insert("surfaceOp".to_string(), Value::from("append"));
            }
            Some(head) => {
                // The generated event enters the pipeline in the v2 envelope
                // form; canonicalize_v3 renames start/end to startSeq/endSeq
                // exactly like TS emitSystem followed by
                // canonicalizeTransformedEvent.
                event.insert(
                    "surfaceOp".to_string(),
                    json!({ "op": "replace", "start": head, "end": head }),
                );
                event.insert(
                    "sourceEventSeqs".to_string(),
                    Value::Array(vec![Value::from(head)]),
                );
            }
        }
        let event = canonicalize_v3(event)?;
        out.push(Item::Event(event));
        self.head = Some(seq);
        self.prompt = prompt.to_string();
        Ok(())
    }

    /// TS `observeMessageIds`.
    fn observe_message_ids(
        &mut self,
        event: &Map<String, Value>,
        event_type: &str,
    ) -> Result<(), MigrationError> {
        let data = event_data(event, &format!("{event_type} data"))?;
        let messages: Vec<Map<String, Value>> = match event_type {
            "user/message" => vec![data.clone()],
            "assistant/message" | "tool/result" => vec![
                data.get("message")
                    .and_then(Value::as_object)
                    .cloned()
                    .ok_or_else(|| {
                        MigrationError::malformed(format!("{event_type} requires a message"))
                    })?,
            ],
            "agent/inbox/spliced" | "session/title-llm-request" => {
                let key = if event_type == "agent/inbox/spliced" {
                    "inserted"
                } else {
                    "messages"
                };
                data.get(key)
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        MigrationError::malformed(format!("{event_type} requires message array"))
                    })?
                    .iter()
                    .map(|message| {
                        message.as_object().cloned().ok_or_else(|| {
                            MigrationError::malformed(format!(
                                "{event_type} requires message objects"
                            ))
                        })
                    })
                    .collect::<Result<Vec<Map<String, Value>>, MigrationError>>()?
            }
            _ => Vec::new(),
        };
        for message in messages {
            if let Some(id) = message.get("id").and_then(Value::as_str) {
                if self.generated_ids.contains(id) {
                    return Err(MigrationError::unsupported(
                        "source message id collides with a generated system message id",
                    ));
                }
                self.original_ids.insert(id.to_string());
            }
        }
        Ok(())
    }

    /// TS `remapEvent` closure `one`.
    fn map_one(&self, value: &Value, event_seq: u64) -> Result<u64, MigrationError> {
        let source = count(value, "source event reference")?;
        if source >= event_seq {
            return Err(MigrationError::malformed(
                "reference must name an earlier source event",
            ));
        }
        // The mapping is dense up to the current source event.
        self.mapping
            .get(source as usize)
            .copied()
            .ok_or_else(|| MigrationError::malformed("reference must name an earlier source event"))
    }

    /// TS `remapEvent` closure `list`.
    fn map_list(&self, value: &Value, event_seq: u64) -> Result<Vec<Value>, MigrationError> {
        let members = value
            .as_array()
            .ok_or_else(|| MigrationError::malformed("sequence references must be an array"))?;
        members
            .iter()
            .map(|member| self.map_one(member, event_seq).map(Value::from))
            .collect()
    }

    /// TS `remapEvent` closure `range`.
    fn map_range(
        &self,
        value: &Value,
        event_seq: u64,
    ) -> Result<Map<String, Value>, MigrationError> {
        let source = value
            .as_object()
            .ok_or_else(|| MigrationError::malformed("sequence range must be an object"))?;
        let mut mapped = source.clone();
        mapped.insert(
            "start".to_string(),
            Value::from(self.map_one(source.get("start").unwrap_or(&Value::Null), event_seq)?),
        );
        mapped.insert(
            "end".to_string(),
            Value::from(self.map_one(source.get("end").unwrap_or(&Value::Null), event_seq)?),
        );
        Ok(mapped)
    }

    /// TS `remapEvent`.
    fn remap_event(
        &self,
        mut event: Map<String, Value>,
    ) -> Result<Map<String, Value>, MigrationError> {
        let event_seq = event_seq(&event)?;
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(data) = event.get_mut("data").and_then(Value::as_object_mut) {
            match event_type.as_str() {
                "command/done" => {
                    if let Some(source) = data.get("sourceEventSeq").cloned() {
                        let mapped = self.map_one(&source, event_seq)?;
                        data.insert("sourceEventSeq".to_string(), Value::from(mapped));
                    }
                }
                "compaction/summary" | "compaction/prune" => {
                    let range = data.get("shadowedRange").cloned().unwrap_or(Value::Null);
                    let range = self.map_range(&range, event_seq)?;
                    let seqs = data.get("shadowedSeqs").cloned().unwrap_or(Value::Null);
                    let seqs = self.map_list(&seqs, event_seq)?;
                    data.insert("shadowedRange".to_string(), Value::Object(range));
                    data.insert("shadowedSeqs".to_string(), Value::Array(seqs));
                }
                "session/title" | "session/title-llm-request" => {
                    let seqs = data.get("messageSeqs").cloned().unwrap_or(Value::Null);
                    let seqs = self.map_list(&seqs, event_seq)?;
                    data.insert("messageSeqs".to_string(), Value::Array(seqs));
                }
                _ => {}
            }
        }
        let envelope_sources = event.get("sourceEventSeqs").cloned();
        if let Some(sources) = envelope_sources {
            let mapped = self.map_list(&sources, event_seq)?;
            event.insert("sourceEventSeqs".to_string(), Value::Array(mapped));
        }
        let surface_op = event.get("surfaceOp").cloned();
        if let Some(surface_op) = surface_op
            && surface_op != "append"
        {
            let mapped = self.map_range(&surface_op, event_seq)?;
            event.insert("surfaceOp".to_string(), Value::Object(mapped));
        }
        event.insert("seq".to_string(), Value::from(self.target_seq));
        Ok(event)
    }
}

/// TS `assertReleasedSurfaceMetadata` with `forbid-assistant`, v2 coordinate
/// form (`start`/`end`).
fn assert_surface_metadata(
    event: &Map<String, Value>,
    seq: u64,
    event_type: &str,
) -> Result<(), MigrationError> {
    let label = format!("{event_type} {seq}");
    let sources = event.get("sourceEventSeqs");
    if event_type == "assistant/message" && sources.is_some() {
        return Err(MigrationError::malformed(format!(
            "assistant/message {seq} retains obsolete chunk references"
        )));
    }
    if let Some(sources) = sources {
        let members = sources.as_array().ok_or_else(|| {
            MigrationError::malformed(format!("{label} sourceEventSeqs must be an array"))
        })?;
        let mut seen = HashSet::new();
        for member in members {
            let current = count(member, &format!("{label} sourceEventSeqs member"))?;
            if current >= seq || !seen.insert(current) {
                return Err(MigrationError::malformed(format!(
                    "{label} sourceEventSeqs must be unique earlier seqs"
                )));
            }
        }
        if members.is_empty() && event_type != "assistant/message" {
            return Err(MigrationError::malformed(format!(
                "{label} sourceEventSeqs must be non-empty"
            )));
        }
    }
    let operation = event.get("surfaceOp");
    if operation.is_none() || operation == Some(&Value::from("append")) {
        return Ok(());
    }
    let replacement = operation
        .and_then(Value::as_object)
        .ok_or_else(|| MigrationError::malformed(format!("{label} surfaceOp must be an object")))?;
    check_keys(
        replacement,
        &["op", "start", "end"],
        &[],
        &format!("{label} surfaceOp"),
    )?;
    if replacement.get("op") != Some(&Value::from("replace")) {
        return Err(MigrationError::malformed(format!(
            "{label} surfaceOp must replace"
        )));
    }
    let start = count(
        replacement.get("start").unwrap_or(&Value::Null),
        &format!("{label} surface start"),
    )?;
    let end = count(
        replacement.get("end").unwrap_or(&Value::Null),
        &format!("{label} surface end"),
    )?;
    if start >= seq || end >= seq {
        return Err(MigrationError::malformed(format!(
            "{label} has an invalid surface replacement"
        )));
    }
    Ok(())
}

/// TS `assertEvent(event, 2)` minus the deep payload checks the typed gate
/// owns (owned content, payload semantics, source kinds, feedback shape,
/// repair identity).
fn assert_event_v2(event: &Map<String, Value>) -> Result<(), MigrationError> {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let seq = event_seq(event)?;
    let disposition = v2_disposition(event_type);
    let feedback = is_feedback(event_type);
    if disposition.is_none() && !feedback {
        return Err(MigrationError::unsupported(format!(
            "format v2 to v3 cannot safely transform unclassified event {event_type}"
        )));
    }
    let surface = is_surface(event_type);
    let optional: &[&str] = if surface {
        &["ignorable", "sourceEventSeqs", "surfaceOp"]
    } else {
        &["ignorable"]
    };
    check_keys(
        event,
        &["type", "seq", "time", "data"],
        optional,
        event_type,
    )?;
    if let Some(ignorable) = event.get("ignorable")
        && ignorable != &Value::Bool(true)
    {
        return Err(MigrationError::malformed(format!(
            "{event_type} {seq} ignorable must be true"
        )));
    }
    if surface {
        assert_surface_metadata(event, seq, event_type)?;
        if !event.contains_key("surfaceOp") {
            return Err(MigrationError::malformed(format!(
                "{event_type} requires surfaceOp"
            )));
        }
    }
    let data = event_data(event, &format!("{event_type} data"))?;
    // Feedback payloads return before disposition keys in TS; their deep
    // shape is owned by the typed gate.
    if feedback {
        return Ok(());
    }
    let (required, optional) = disposition.unwrap_or((&[], &[]));
    check_keys(data, required, optional, &format!("{event_type} data"))?;
    if event_type == "assistant/message" || event_type == "assistant/attempt" {
        for coordinate in ["turn", "step"] {
            if required_count(data, coordinate, "assistant data")? == 0 {
                return Err(MigrationError::malformed(format!(
                    "{coordinate} must be positive"
                )));
            }
        }
    }
    if event_type == "session/end-seed"
        && data.get("inherited").is_some()
        && data.get("inherited") != Some(&Value::Bool(true))
    {
        return Err(MigrationError::malformed(
            "session/end-seed inherited must be true",
        ));
    }
    Ok(())
}

/// TS `renameMessageSource`.
fn rename_message_source(message: &mut Map<String, Value>) {
    let Some(source) = message.get_mut("source").and_then(Value::as_object_mut) else {
        return;
    };
    if source.get("kind").and_then(Value::as_str) == Some("plugin")
        && source.get("plugin").and_then(Value::as_str) == Some("tools-code-mode")
    {
        source.insert("plugin".to_string(), Value::from("tools-ptc"));
    }
}

/// TS `renamePtcEvent`.
fn rename_ptc(mut event: Map<String, Value>) -> Map<String, Value> {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    match event_type.as_str() {
        "agent-preset/selected" => {
            if let Some(data) = event.get_mut("data").and_then(Value::as_object_mut)
                && data.get("agentPreset") == Some(&Value::from("code"))
            {
                data.insert("agentPreset".to_string(), Value::from("ptc"));
            }
        }
        "tool/code-dispatch-start" => {
            event.insert("type".to_string(), Value::from("tool/ptc-dispatch-start"));
        }
        "tool/code-dispatch" => {
            event.insert("type".to_string(), Value::from("tool/ptc-dispatch"));
        }
        "user/message" => {
            if let Some(data) = event.get_mut("data").and_then(Value::as_object_mut) {
                rename_message_source(data);
            }
        }
        "agent/inbox/spliced" | "session/title-llm-request" => {
            let key = if event_type == "agent/inbox/spliced" {
                "inserted"
            } else {
                "messages"
            };
            if let Some(messages) = event
                .get_mut("data")
                .and_then(Value::as_object_mut)
                .and_then(|data| data.get_mut(key))
                .and_then(Value::as_array_mut)
            {
                for message in messages.iter_mut() {
                    if let Some(message) = message.as_object_mut() {
                        rename_message_source(message);
                    }
                }
            }
        }
        _ => {}
    }
    event
}

/// TS `assertV3StructuralRow` (the system-message shape admits the plugin
/// source the stage itself emits).
fn assert_v3_structural(event: &Map<String, Value>) -> Result<(), MigrationError> {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let data = event_data(event, &format!("{event_type} data"))?;
    if event_type == "request/header" {
        let header = data
            .get("header")
            .and_then(Value::as_object)
            .ok_or_else(|| MigrationError::malformed("request header must be an object"))?;
        if header.contains_key("system") {
            return Err(MigrationError::unsupported(
                "format v3 request/header rejects retired header.system",
            ));
        }
    }
    if event_type == "system/message" {
        check_keys(
            data,
            &["turn", "step", "message"],
            &[],
            "system/message data",
        )?;
        for coordinate in ["turn", "step"] {
            if required_count(data, coordinate, "system/message data")? == 0 {
                return Err(MigrationError::malformed(format!(
                    "{coordinate} must be positive"
                )));
            }
        }
        let message = data
            .get("message")
            .and_then(Value::as_object)
            .ok_or_else(|| MigrationError::malformed("system message must be an object"))?;
        check_keys(
            message,
            &["id", "role", "source", "content"],
            &[],
            "system message",
        )?;
        let id = message.get("id").and_then(Value::as_str);
        if id.is_none_or(str::is_empty) || message.get("role") != Some(&Value::from("system")) {
            return Err(MigrationError::malformed(
                "system message requires an id and system role",
            ));
        }
        let source = message
            .get("source")
            .and_then(Value::as_object)
            .ok_or_else(|| MigrationError::malformed("system source must be an object"))?;
        let plugin = source.get("plugin").and_then(Value::as_str);
        if source.get("kind") != Some(&Value::from("plugin")) || plugin.is_none_or(str::is_empty) {
            return Err(MigrationError::malformed(
                "system message requires plugin source",
            ));
        }
    }
    Ok(())
}

/// TS `assertCanonicalPayload`.
fn assert_canonical_payload(event: &Map<String, Value>) -> Result<(), MigrationError> {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let seq = event_seq(event)?;
    let subject = format!("format v3 {event_type} at seq {seq}");
    if event_type == "request/header" {
        let data = event_data(event, &format!("{subject} data"))?;
        let header = data
            .get("header")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                MigrationError::malformed(format!("{subject} header must be an object"))
            })?;
        let empty_tools = header
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        let empty_defaults = header
            .get("adapterDefaults")
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty);
        if empty_tools || empty_defaults {
            return Err(MigrationError::malformed(format!(
                "{subject} empty optional header fields must be omitted"
            )));
        }
    }
    if event_type == "tool/result" {
        let data = event_data(event, &format!("{subject} data"))?;
        if data.get("error").is_none() {
            return Ok(());
        }
        let message = data
            .get("message")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                MigrationError::malformed(format!("{subject} message must be an object"))
            })?;
        let content = message.get("content").and_then(Value::as_array);
        let valid = content.is_some_and(|content| {
            content.len() == 1
                && content[0].as_object().is_some_and(|block| {
                    block.get("type") == Some(&Value::from("tool-result"))
                        && block.get("isError") == Some(&Value::Bool(true))
                })
        });
        if !valid {
            return Err(MigrationError::malformed(format!(
                "{subject} carries error metadata for a non-error tool result"
            )));
        }
    }
    Ok(())
}

/// TS `assertV3Event`.
fn assert_v3_event(event: &Map<String, Value>) -> Result<(), MigrationError> {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let seq = event_seq(event)?;
    let subject = format!("format v3 {event_type} at seq {seq}");
    let obsolete = event_type == "tool/code-dispatch-start" || event_type == "tool/code-dispatch";
    let known = !obsolete
        && (is_surface(event_type)
            || v2_disposition(event_type).is_some()
            || event_type == "tool/ptc-dispatch-start"
            || event_type == "tool/ptc-dispatch"
            || is_feedback(event_type));
    let opaque = !known;
    let optional: &[&str] = if is_surface(event_type) || opaque {
        &["ignorable", "surfaceOp", "sourceEventSeqs"]
    } else {
        &["ignorable"]
    };
    check_keys(event, &["type", "seq", "time", "data"], optional, &subject)?;
    required_count(event, "seq", &subject)?;
    required_safe_integer(event, "time", &subject)?;
    if let Some(ignorable) = event.get("ignorable")
        && ignorable != &Value::Bool(true)
    {
        return Err(MigrationError::malformed(format!(
            "{subject} ignorable must be true when present"
        )));
    }
    if is_surface(event_type) {
        let operation = event.get("surfaceOp").ok_or_else(|| {
            MigrationError::malformed(format!("{subject} requires a surfaceOp marker"))
        })?;
        if operation != &Value::from("append") {
            let replace = operation.as_object().ok_or_else(|| {
                MigrationError::malformed(format!("{subject} surfaceOp must be an object"))
            })?;
            if replace.len() != 3
                || replace.get("op") != Some(&Value::from("replace"))
                || !replace.contains_key("startSeq")
                || !replace.contains_key("endSeq")
            {
                return Err(MigrationError::malformed(format!(
                    "{subject} requires exact replace fields op/startSeq/endSeq"
                )));
            }
            for key in ["startSeq", "endSeq"] {
                if count(
                    replace.get(key).unwrap_or(&Value::Null),
                    &format!("{subject} surfaceOp {key}"),
                )? >= seq
                {
                    return Err(MigrationError::malformed(format!(
                        "{subject} replacement endpoints must reference earlier events"
                    )));
                }
            }
        }
        let sources = event.get("sourceEventSeqs");
        if event_type == "assistant/message" && sources.is_some() {
            return Err(MigrationError::malformed(format!(
                "{subject} embeds its stream and cannot carry sourceEventSeqs"
            )));
        }
        if let Some(sources) = sources {
            let members = sources.as_array().ok_or_else(|| {
                MigrationError::malformed(format!(
                    "{subject} sourceEventSeqs must be a non-empty array"
                ))
            })?;
            if members.is_empty() {
                return Err(MigrationError::malformed(format!(
                    "{subject} sourceEventSeqs must be a non-empty array"
                )));
            }
            let mut seen = HashSet::new();
            for member in members {
                let source = count(member, &format!("{subject} sourceEventSeqs member"))?;
                if source >= seq || !seen.insert(source) {
                    return Err(MigrationError::malformed(format!(
                        "{subject} sourceEventSeqs must be unique earlier seqs"
                    )));
                }
            }
        }
    }
    assert_v3_structural(event)?;
    assert_canonical_payload(event)
}

/// TS `canonicalizeTransformedEvent`.
fn canonicalize_v3(mut event: Map<String, Value>) -> Result<Map<String, Value>, MigrationError> {
    let seq = event_seq(&event)?;
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(operation) = event.get("surfaceOp").cloned()
        && operation != "append"
    {
        let replace = operation.as_object().ok_or_else(|| {
            MigrationError::malformed(format!(
                "format v2 {event_type} at seq {seq} surfaceOp must be an object"
            ))
        })?;
        if replace.len() != 3
            || replace.get("op") != Some(&Value::from("replace"))
            || !replace.contains_key("start")
            || !replace.contains_key("end")
        {
            return Err(MigrationError::malformed(format!(
                "format v2 {event_type} at seq {seq} requires exact replace fields op/start/end"
            )));
        }
        let start = count(
            replace.get("start").unwrap_or(&Value::Null),
            "replace start",
        )?;
        let end = count(replace.get("end").unwrap_or(&Value::Null), "replace end")?;
        event.insert(
            "surfaceOp".to_string(),
            json!({ "op": "replace", "startSeq": start, "endSeq": end }),
        );
    }
    if event_type == "request/header" {
        let data = event_data(&event, &format!("{event_type} data"))?;
        let header = data
            .get("header")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                MigrationError::malformed(format!("{event_type} header must be an object"))
            })?;
        let drop_tools = header
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        let drop_defaults = header
            .get("adapterDefaults")
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty);
        if drop_tools || drop_defaults {
            let mut canonical = header.clone();
            if drop_tools {
                canonical.remove("tools");
            }
            if drop_defaults {
                canonical.remove("adapterDefaults");
            }
            event
                .get_mut("data")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| {
                    MigrationError::malformed(format!("{event_type} data must be an object"))
                })?
                .insert("header".to_string(), Value::Object(canonical));
        }
    }
    assert_v3_event(&event)?;
    Ok(event)
}

impl Stage for StageV2ToV3 {
    fn name(&self) -> &'static str {
        "v2-to-v3"
    }

    fn predeclared_cut(&self) -> Option<u64> {
        if self.is_seeded { None } else { Some(0) }
    }

    fn transform_event(&mut self, event: Map<String, Value>) -> Result<Vec<Item>, MigrationError> {
        let seq = event_seq(&event)?;
        if seq != self.mapping.len() as u64 {
            return Err(MigrationError::malformed(
                "format v2 source events must be dense",
            ));
        }
        assert_event_v2(&event)?;
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.observe_message_ids(&event, &event_type)?;
        let mut out = Vec::new();
        let mut source = event;
        if event_type == "request/header" {
            let data = event_data(&source, "request/header data")?;
            let header = data
                .get("header")
                .and_then(Value::as_object)
                .ok_or_else(|| MigrationError::malformed("request header must be an object"))?;
            let prompt = header
                .get("system")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut canonical_header = header.clone();
            canonical_header.remove("system");
            if prompt != self.prompt {
                self.emit_system(&prompt, &source, &mut out)?;
            }
            source
                .get_mut("data")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| MigrationError::malformed("request/header data must be an object"))?
                .insert("header".to_string(), Value::Object(canonical_header));
        }
        if is_surface(&event_type) && self.head.is_none() {
            return Err(MigrationError::unsupported(
                "format v2 surface before first step cannot acquire a system head without changing chronology",
            ));
        }
        if event_type == "session/end-seed"
            && source
                .get("data")
                .and_then(Value::as_object)
                .and_then(|data| data.get("inherited"))
                == Some(&Value::Bool(true))
        {
            if !self.is_seeded {
                return Err(MigrationError::malformed(
                    "format v2 unseeded Session contains an inherited end-seed marker",
                ));
            }
            self.source_cut = Some(seq);
            self.target_cut = Some(self.target_seq);
        }
        if event_type == "session-log-deepseek/delivery-accepted" {
            let data = event_data(&source, "delivery-accepted data")?;
            if data.get("sessionFormatVersion") == Some(&Value::from(3u64)) {
                return Err(MigrationError::malformed(
                    "format v2 delivery marker claims target format v3",
                ));
            }
            if data.get("sessionFormatVersion") == Some(&Value::from(2u64))
                && data
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    != self.session_id
            {
                self.last_foreign = Some(seq);
            }
        }
        let target = self.remap_event(source.clone())?;
        self.mapping.push(self.target_seq);
        self.target_seq += 1;
        let target = canonicalize_v3(rename_ptc(target))?;
        out.push(Item::Event(target));
        if event_type == "step/start" {
            let data = event_data(&source, "step/start data")?;
            let turn = required_count(data, "turn", "step/start data")?;
            let step = required_count(data, "step", "step/start data")?;
            self.step = Some((turn, step));
            if self.head.is_none() {
                self.emit_system("", &source, &mut out)?;
            }
        } else if event_type == "step/end" || event_type == "turn/end" {
            self.step = None;
        }
        Ok(out)
    }

    /// Packed runs are consumed by the v1→v2 stage; none may reach this edge.
    fn transform_run(&mut self, _run: PackedRun) -> Result<Vec<Item>, MigrationError> {
        Err(MigrationError::malformed(
            "packed assistant chunk run reached the v2-to-v3 stage",
        ))
    }

    /// TS `finish`.
    fn finish(&mut self) -> Result<(Vec<Item>, u64), MigrationError> {
        let cut = self.source_cut.ok_or_else(|| {
            MigrationError::malformed("format v2 inherited end-seed marker is missing")
        })?;
        if let Some(inherited) = self.inherited
            && inherited != cut
        {
            return Err(MigrationError::malformed(
                "format v2 inherited end-seed marker disagrees with its source cut",
            ));
        }
        if let Some(foreign) = self.last_foreign
            && (!self.parent_session || foreign >= cut)
        {
            return Err(MigrationError::malformed(
                "current-generation delivery marker names the wrong Session",
            ));
        }
        let target_cut = self.target_cut.ok_or_else(|| {
            MigrationError::malformed("format v3 inherited event count is missing")
        })?;
        Ok((Vec::new(), target_cut))
    }
}
