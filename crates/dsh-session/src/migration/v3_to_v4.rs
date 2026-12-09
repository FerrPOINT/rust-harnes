//! v3 → v4 adjacent migration stage.
//!
//! Ports `session-format-v3-to-v4/src/{migration,sources,references,content,
//! tool-role,facts}.ts`: interrupted-turn insertion across inbox splices,
//! plugin producer-kind rewrite of message sources, first-class tool-role
//! result messages, `plugin:`-namespaced extension content and envelope
//! types, local reference remapping, and catalog completion from supplied
//! historical child evidence.
//!
//! The deep relationship validations of `assertReleasedV4Relationships`
//! (developer data, fork results, assertV4ToolResultMessage) are not ported:
//! the typed `dsh-protocol` gate owns those semantics.

use serde_json::{Map, Value, json};

use super::{
    Item, PackedRun, Stage, check_logical_header, count, event_data, event_seq, event_time,
    is_released_v3_type, required_count,
};
use crate::error::MigrationError;

/// TS `V3_BLOCK_TYPES`.
const V3_BLOCK_TYPES: [&str; 6] = [
    "text",
    "reasoning",
    "image",
    "file",
    "tool-call",
    "tool-result",
];

/// TS `RELEASED_SAME_NAME_PRODUCERS`.
const SAME_NAME_PRODUCERS: [&str; 25] = [
    "agent-instructions",
    "session-reference",
    "team-message",
    "goal",
    "skill-invocation",
    "skill-catalog",
    "coordinator",
    "subagent-report",
    "subagent-settled",
    "webhook",
    "agent-message",
    "model-selection",
    "plan-mode",
    "time-context",
    "tmux-context",
    "user-approval",
    "repeat-tool-reminder",
    "tool-cordis",
    "cordis-host-runner",
    "tool-goal",
    "tool-jobs",
    "hooks-codex",
    "hooks-claude-code",
    "schedule",
    "dsh-session-title-llm",
];

/// TS `migrateHeader`.
pub(crate) fn migrate_header(
    source: &Map<String, Value>,
) -> Result<Map<String, Value>, MigrationError> {
    check_logical_header(source, 3, false)?;
    let mut target = source.clone();
    target.insert("version".to_string(), Value::from(4u64));
    check_logical_header(&target, 4, true)?;
    Ok(target)
}

/// TS `producerKind`.
fn producer_kind(plugin: &str, role: Option<&str>) -> String {
    if plugin == "@deepseek-ai/dsh-system-prompt" && role == Some("system") {
        return "system-prompt".to_string();
    }
    match plugin {
        "compact" => "compact-checkpoint".to_string(),
        "tools-code-mode" | "tools-ptc" => "ptc-mode".to_string(),
        "dsh-compaction-basic" => "compact-basic".to_string(),
        "@deepseek-ai/dsh-system-prompt" => "runtime-context".to_string(),
        plugin if SAME_NAME_PRODUCERS.contains(&plugin) => plugin.to_string(),
        plugin => format!("plugin:{plugin}"),
    }
}

/// TS `ReleasedV3ToV4Stage`.
pub(crate) struct StageV3ToV4 {
    candidates: Vec<Map<String, Value>>,
    catalogs: Vec<Value>,
    cut: Option<u64>,
    source_cut: Option<u64>,
    mapping: Vec<u64>,
    turn: Option<u64>,
    step_open: bool,
    next_turn_spliced: bool,
    next_seq: u64,
    time: i64,
    foreign: Option<u64>,
    /// The constructor-supplied inherited count checked at finish.
    inherited: Option<u64>,
    session_id: String,
    is_seeded: bool,
    parent_session: bool,
}

impl StageV3ToV4 {
    pub(crate) fn new(
        header: &Map<String, Value>,
        inherited: Option<u64>,
        children: &[Value],
    ) -> Result<Self, MigrationError> {
        let is_seeded = header
            .get("isSeeded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut candidates = children
            .iter()
            .map(child_catalog_source)
            .collect::<Result<Vec<Map<String, Value>>, MigrationError>>()?;
        candidates.sort_by(|left, right| {
            let left_created = left
                .get("childCreatedAt")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let right_created = right
                .get("childCreatedAt")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            left_created.cmp(&right_created).then_with(|| {
                let left_id = left
                    .get("childId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let right_id = right
                    .get("childId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                left_id.cmp(right_id)
            })
        });
        let cut = if is_seeded { None } else { Some(0) };
        Ok(Self {
            candidates,
            catalogs: Vec::new(),
            cut,
            source_cut: cut,
            mapping: Vec::new(),
            turn: None,
            step_open: false,
            next_turn_spliced: false,
            next_seq: 0,
            time: required_count(header, "createdAt", "v3-to-v4 header")? as i64,
            foreign: None,
            inherited,
            session_id: header
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            is_seeded,
            parent_session: header.contains_key("parentSession"),
        })
    }

    /// TS `observeRestart`.
    fn observe_restart(
        &mut self,
        event_type: &str,
        event: &Map<String, Value>,
    ) -> Result<Option<u64>, MigrationError> {
        let data = event.get("data").and_then(Value::as_object);
        let interrupted = if event_type == "turn/start"
            && self.turn.is_some()
            && !self.step_open
            && self.next_turn_spliced
        {
            let turn = data
                .and_then(|data| data.get("turn"))
                .map(|value| count(value, "turn/start turn"))
                .transpose()?;
            if turn == self.turn.map(|open| open + 1) {
                self.turn
            } else {
                None
            }
        } else {
            None
        };
        self.next_turn_spliced = event_type == "agent/inbox/spliced"
            && data.is_some_and(|data| {
                data.get("target").and_then(Value::as_str) == Some("next-turn")
                    && data
                        .get("inserted")
                        .and_then(Value::as_array)
                        .is_some_and(|inserted| !inserted.is_empty())
            });
        match event_type {
            "turn/start" => {
                if let Some(turn) = data
                    .and_then(|data| data.get("turn"))
                    .and_then(Value::as_u64)
                {
                    self.turn = Some(turn);
                }
            }
            "turn/end" => {
                self.turn = None;
            }
            "step/start" => {
                self.step_open = true;
            }
            "step/end" => {
                self.step_open = false;
            }
            _ => {}
        }
        Ok(interrupted)
    }

    /// TS `remapV3References` closure `reference`.
    fn map_reference(&self, value: &Value, event_seq: u64) -> Result<u64, MigrationError> {
        let source = count(value, "V3 source event reference")?;
        if source >= event_seq {
            return Err(MigrationError::malformed(
                "V3 reference must name an earlier source event",
            ));
        }
        self.mapping.get(source as usize).copied().ok_or_else(|| {
            MigrationError::malformed("V3 reference must name an earlier source event")
        })
    }

    /// TS `remapV3References` closure `references`.
    fn map_references(&self, value: &Value, event_seq: u64) -> Result<Vec<Value>, MigrationError> {
        let members = value
            .as_array()
            .ok_or_else(|| MigrationError::malformed("V3 event references must be an array"))?;
        members
            .iter()
            .map(|member| self.map_reference(member, event_seq).map(Value::from))
            .collect()
    }

    /// TS `remapV3References`; unchanged events retain their identity.
    fn remap_v3(
        &self,
        mut event: Map<String, Value>,
        target_seq: u64,
    ) -> Result<Map<String, Value>, MigrationError> {
        let event_seq = event_seq(&event)?;
        if target_seq == event_seq {
            return Ok(event);
        }
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(data) = event.get_mut("data").and_then(Value::as_object_mut) {
            match event_type.as_str() {
                "command/done" => {
                    if let Some(source) = data.get("sourceEventSeq").cloned() {
                        let mapped = self.map_reference(&source, event_seq)?;
                        data.insert("sourceEventSeq".to_string(), Value::from(mapped));
                    }
                }
                "compaction/summary" | "compaction/prune" => {
                    let range = data
                        .get("shadowedRange")
                        .and_then(Value::as_object)
                        .cloned()
                        .ok_or_else(|| {
                            MigrationError::malformed(
                                "V3 event reference container must be an object",
                            )
                        })?;
                    let start =
                        self.map_reference(range.get("start").unwrap_or(&Value::Null), event_seq)?;
                    let end =
                        self.map_reference(range.get("end").unwrap_or(&Value::Null), event_seq)?;
                    let mut mapped_range = range;
                    mapped_range.insert("start".to_string(), Value::from(start));
                    mapped_range.insert("end".to_string(), Value::from(end));
                    data.insert("shadowedRange".to_string(), Value::Object(mapped_range));
                    let seqs = data.get("shadowedSeqs").cloned().unwrap_or(Value::Null);
                    data.insert(
                        "shadowedSeqs".to_string(),
                        Value::Array(self.map_references(&seqs, event_seq)?),
                    );
                }
                "session/title" | "session/title-llm-request" => {
                    let seqs = data.get("messageSeqs").cloned().unwrap_or(Value::Null);
                    data.insert(
                        "messageSeqs".to_string(),
                        Value::Array(self.map_references(&seqs, event_seq)?),
                    );
                }
                "image/offload" => {
                    let targets = data
                        .get("targets")
                        .and_then(Value::as_array)
                        .cloned()
                        .ok_or_else(|| {
                            MigrationError::malformed("V3 image offload targets must be an array")
                        })?;
                    let mut mapped = Vec::new();
                    for target in targets {
                        let mut target = target.as_object().cloned().ok_or_else(|| {
                            MigrationError::malformed(
                                "V3 event reference container must be an object",
                            )
                        })?;
                        let seq = self
                            .map_reference(target.get("seq").unwrap_or(&Value::Null), event_seq)?;
                        target.insert("seq".to_string(), Value::from(seq));
                        mapped.push(Value::Object(target));
                    }
                    data.insert("targets".to_string(), Value::Array(mapped));
                }
                _ => {}
            }
        }
        let envelope_sources = event.get("sourceEventSeqs").cloned();
        if let Some(sources) = envelope_sources {
            let mapped = self.map_references(&sources, event_seq)?;
            event.insert("sourceEventSeqs".to_string(), Value::Array(mapped));
        }
        let surface_op = event.get("surfaceOp").cloned();
        if let Some(surface_op) = surface_op
            && surface_op != "append"
        {
            let range = surface_op.as_object().cloned().ok_or_else(|| {
                MigrationError::malformed("V3 event reference container must be an object")
            })?;
            let start_seq =
                self.map_reference(range.get("startSeq").unwrap_or(&Value::Null), event_seq)?;
            let end_seq =
                self.map_reference(range.get("endSeq").unwrap_or(&Value::Null), event_seq)?;
            let mut mapped = range;
            mapped.insert("startSeq".to_string(), Value::from(start_seq));
            mapped.insert("endSeq".to_string(), Value::from(end_seq));
            event.insert("surfaceOp".to_string(), Value::Object(mapped));
        }
        event.insert("seq".to_string(), Value::from(target_seq));
        Ok(event)
    }
}

/// TS `validateDeliveryAccepted(event, 3)`.
fn validate_delivery_accepted(
    event: &Map<String, Value>,
    current_version: u64,
) -> Result<Option<String>, MigrationError> {
    if event.get("type").and_then(Value::as_str) != Some("session-log-deepseek/delivery-accepted") {
        return Ok(None);
    }
    let seq = event_seq(event)?;
    let data = event_data(event, "delivery-accepted data")?;
    let version = match data.get("sessionFormatVersion") {
        Some(value) => count(value, "delivery sessionFormatVersion")?,
        None => 0,
    };
    if version != current_version {
        return Ok(None);
    }
    let through_seq = count(
        data.get("throughSeq").unwrap_or(&Value::Null),
        "delivery throughSeq",
    )?;
    if through_seq >= seq {
        return Err(MigrationError::malformed(
            "delivery throughSeq must precede its marker",
        ));
    }
    let id = data.get("sessionId").and_then(Value::as_str);
    if id.is_none_or(str::is_empty) {
        return Err(MigrationError::malformed(
            "delivery requires a nonempty Session id",
        ));
    }
    Ok(id.map(str::to_string))
}

/// TS `childCatalogSubject`.
fn child_catalog_subject(source: &Map<String, Value>) -> String {
    let id = source
        .get("childId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match source.get("sourcePath").and_then(Value::as_str) {
        Some(path) => format!("Session {id} (raw log: {path})"),
        None => format!("Session {id}"),
    }
}

/// TS `childCatalogSource`.
fn child_catalog_source(value: &Value) -> Result<Map<String, Value>, MigrationError> {
    let source = value.as_object().ok_or_else(|| {
        MigrationError::unsupported(
            "catalog migration requires historical child identity and descriptor evidence",
        )
    })?;
    if !source.get("childId").is_some_and(Value::is_string) || !source.contains_key("descriptor") {
        return Err(MigrationError::unsupported(
            "catalog migration requires historical child identity and descriptor evidence",
        ));
    }
    count(
        source.get("childCreatedAt").unwrap_or(&Value::Null),
        "catalog child creation time",
    )?;
    count(
        source.get("descriptorCount").unwrap_or(&Value::Null),
        "child descriptor count",
    )?;
    Ok(source.clone())
}

/// TS `catalogFact` (`SessionFormatError` classification).
fn catalog_fact(
    value: &Map<String, Value>,
    subject: &str,
) -> Result<Map<String, Value>, MigrationError> {
    let version = value.get("version").and_then(Value::as_u64);
    let child_id = value.get("childId").and_then(Value::as_str);
    let mode = value.get("mode").and_then(Value::as_str);
    let label = value.get("label");
    let valid = matches!(version, Some(0..=2))
        && child_id.is_some()
        && matches!(
            mode,
            Some("continuable" | "one-shot" | "external" | "unknown")
        )
        && (version == Some(2)) == (mode == Some("external"))
        && !(version == Some(0) && mode == Some("unknown"))
        && (mode != Some("continuable") || label.is_some_and(Value::is_string))
        && label.is_none_or(Value::is_string);
    if !valid {
        return Err(MigrationError::malformed(format!(
            "{subject} requires a supported versioned catalog fact"
        )));
    }
    count(
        value.get("childCreatedAt").unwrap_or(&Value::Null),
        "catalog child creation time",
    )?;
    Ok(value.clone())
}

/// TS `childCatalogFact`.
fn child_catalog_fact(
    source: &Map<String, Value>,
) -> Result<Option<Map<String, Value>>, MigrationError> {
    let subject = child_catalog_subject(source);
    let id = source
        .get("childId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let descriptor = source.get("descriptor");
    let descriptor_count = count(
        source.get("descriptorCount").unwrap_or(&Value::Null),
        "child descriptor count",
    )?;
    let known = descriptor
        .and_then(Value::as_object)
        .and_then(|descriptor| descriptor.get("version"))
        .and_then(Value::as_u64)
        .is_some_and(|version| matches!(version, 1..=3));
    if descriptor_count != 1 || !known {
        return Ok(None);
    }
    let descriptor = descriptor.and_then(Value::as_object).ok_or_else(|| {
        MigrationError::malformed(format!("{subject} descriptor must be an object"))
    })?;
    if !descriptor.get("provider").is_some_and(Value::is_string) {
        return Err(MigrationError::unsupported(format!(
            "{subject} has an invalid subagent descriptor provider"
        )));
    }
    let version = descriptor
        .get("version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mode = descriptor.get("mode").and_then(Value::as_str);
    if version != 1 && !matches!(mode, Some("continuable" | "one-shot")) {
        return Err(MigrationError::unsupported(format!(
            "{subject} has an invalid subagent descriptor mode"
        )));
    }
    let mut fact = Map::new();
    fact.insert("version".to_string(), Value::from(0u64));
    fact.insert("childId".to_string(), Value::from(id));
    fact.insert(
        "childCreatedAt".to_string(),
        source.get("childCreatedAt").cloned().unwrap_or(Value::Null),
    );
    fact.insert(
        "mode".to_string(),
        if version == 1 {
            Value::from("continuable")
        } else {
            descriptor.get("mode").cloned().unwrap_or(Value::Null)
        },
    );
    if let Some(label) = descriptor.get("label") {
        fact.insert("label".to_string(), label.clone());
    }
    Ok(Some(catalog_fact(&fact, &subject)?))
}

/// TS `rewritePluginSource`.
fn rewrite_plugin_source(
    source: &Map<String, Value>,
    seq: u64,
    role: Option<&str>,
) -> Result<Map<String, Value>, MigrationError> {
    let plugin = source
        .get("plugin")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            MigrationError::malformed(format!(
                "plugin source at seq {seq} is not canonical: plugin requires a string"
            ))
        })?;
    let kind = producer_kind(plugin, role);
    if source.len() == 2 {
        let mut out = Map::new();
        out.insert("kind".to_string(), Value::from(kind));
        return Ok(out);
    }
    let mut out = Map::new();
    for (key, value) in source {
        if key == "plugin" {
            continue;
        }
        if key == "kind" {
            out.insert(key.clone(), Value::from(kind.clone()));
        } else {
            out.insert(key.clone(), value.clone());
        }
    }
    Ok(out)
}

/// TS `rewriteV3MessageSource`.
fn rewrite_v3_message_source(
    source: &Map<String, Value>,
    seq: u64,
    role: Option<&str>,
) -> Result<Map<String, Value>, MigrationError> {
    let kind = source.get("kind").and_then(Value::as_str);
    if kind.is_none_or(str::is_empty) {
        return Err(MigrationError::malformed(format!(
            "message source at seq {seq} requires a nonempty kind"
        )));
    }
    if kind == Some("plugin") {
        return rewrite_plugin_source(source, seq, role);
    }
    Ok(source.clone())
}

/// TS `mapEventMessages` transform signature.
type MessageTransform<'a> =
    dyn Fn(&Map<String, Value>) -> Result<Map<String, Value>, MigrationError> + 'a;

/// TS `mapEventMessages` with a fallible transform.
fn map_event_messages(
    mut event: Map<String, Value>,
    transform: &MessageTransform<'_>,
) -> Result<Map<String, Value>, MigrationError> {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if event_type == "user/message" {
        let data = event
            .get("data")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| {
                MigrationError::malformed(format!("{event_type} data must be an object"))
            })?;
        let data = transform(&data)?;
        event.insert("data".to_string(), Value::Object(data));
        return Ok(event);
    }
    if matches!(
        event_type.as_str(),
        "developer/message" | "system/message" | "assistant/message" | "tool/result"
    ) {
        let data = event
            .get("data")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| {
                MigrationError::malformed(format!("{event_type} data must be an object"))
            })?;
        let message = data
            .get("message")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| MigrationError::malformed(format!("{event_type} requires a message")))?;
        let message = transform(&message)?;
        let mut data = data;
        data.insert("message".to_string(), Value::Object(message));
        event.insert("data".to_string(), Value::Object(data));
        return Ok(event);
    }
    let key = match event_type.as_str() {
        "agent/inbox/spliced" => "inserted",
        "session/title-llm-request" => "messages",
        _ => return Ok(event),
    };
    let data = event
        .get("data")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| MigrationError::malformed(format!("{event_type} data must be an object")))?;
    let messages = data
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| MigrationError::malformed(format!("{event_type} requires message array")))?;
    let mut mapped = Vec::with_capacity(messages.len());
    for message in messages {
        let message = message.as_object().ok_or_else(|| {
            MigrationError::malformed(format!("{event_type} requires message objects"))
        })?;
        mapped.push(Value::Object(transform(message)?));
    }
    let mut data = data;
    data.insert(key.to_string(), Value::Array(mapped));
    event.insert("data".to_string(), Value::Object(data));
    Ok(event)
}

/// TS `extensionFields`.
fn extension_fields(
    value: &Map<String, Value>,
    fields: &[&str],
    owner: &str,
) -> Vec<(String, Value)> {
    value
        .iter()
        .filter(|(key, _)| !fields.contains(&key.as_str()))
        .map(|(key, field)| (format!("plugin:{owner}:{key}"), field.clone()))
        .collect()
}

/// TS `resultContent`.
fn result_content(value: &Value, subject: &str) -> Result<Vec<Value>, MigrationError> {
    let content = value.as_array().ok_or_else(|| {
        MigrationError::malformed(format!("{subject} tool-result content must be an array"))
    })?;
    if content.iter().any(|block| {
        block
            .as_object()
            .is_some_and(|block| block.get("type") == Some(&Value::from("tool-result")))
    }) {
        return Err(MigrationError::unsupported(format!(
            "{subject} contains a nested tool-result unsupported by this converter"
        )));
    }
    Ok(content.clone())
}

/// TS `liftToolResult`.
fn lift_tool_result(mut event: Map<String, Value>) -> Result<Map<String, Value>, MigrationError> {
    if event.get("type").and_then(Value::as_str) != Some("tool/result") {
        return Ok(event);
    }
    let seq = event_seq(&event)?;
    let subject = format!("format v3 tool/result at seq {seq}");
    let data = match event.get("data").and_then(Value::as_object) {
        Some(data) => data.clone(),
        None => return Ok(event),
    };
    let message = match data.get("message").and_then(Value::as_object) {
        Some(message) if message.get("role") == Some(&Value::from("user")) => message.clone(),
        _ => return Ok(event),
    };
    let source = message.get("source").and_then(Value::as_object);
    let call_id = source
        .and_then(|source| source.get("callId"))
        .and_then(Value::as_str);
    let content = message.get("content").and_then(Value::as_array);
    let block = match content {
        Some(content) if content.len() == 1 => content[0].as_object(),
        _ => None,
    };
    let id = message.get("id").and_then(Value::as_str);
    let valid = id.is_some_and(|id| !id.is_empty())
        && source.is_some_and(|source| source.get("kind") == Some(&Value::from("tool")))
        && call_id.is_some_and(|call_id| !call_id.is_empty())
        && block.is_some()
        && block.is_some_and(|wrapper| {
            wrapper.get("type") == Some(&Value::from("tool-result"))
                && wrapper.get("toolCallId").and_then(Value::as_str) == call_id
        });
    if !valid {
        return Err(MigrationError::malformed(format!(
            "{subject} requires exactly one tool-result wrapper matching its tool source"
        )));
    }
    let wrapper = block.unwrap_or(&Map::new()).clone();
    let id = id.unwrap_or_default().to_string();
    let call_id = call_id.unwrap_or_default().to_string();
    let source = source.cloned().unwrap_or_default();
    let is_error = wrapper.get("isError");
    if is_error.is_some() && !is_error.is_some_and(Value::is_boolean) {
        return Err(MigrationError::malformed(format!(
            "{subject} tool-result isError must be boolean"
        )));
    }
    let content = result_content(wrapper.get("content").unwrap_or(&Value::Null), &subject)?;
    let mut target = Map::new();
    target.insert("role".to_string(), Value::from("tool"));
    target.insert("source".to_string(), Value::Object(source));
    target.insert("toolCallId".to_string(), Value::from(call_id));
    target.insert("content".to_string(), Value::Array(content));
    if let Some(is_error) = is_error {
        target.insert("isError".to_string(), is_error.clone());
    }
    target.insert("id".to_string(), Value::from(id));
    for (key, field) in extension_fields(&message, &["id", "role", "source", "content"], "message")
    {
        target.insert(key, field);
    }
    for (key, field) in extension_fields(
        &wrapper,
        &["type", "toolCallId", "content", "isError"],
        "result",
    ) {
        target.insert(key, field);
    }
    let mut data = data;
    data.insert("message".to_string(), Value::Object(target));
    event.insert("data".to_string(), Value::Object(data));
    Ok(event)
}

/// TS `migrateBlock`.
fn migrate_block(block: &Value, subject: &str) -> Result<Value, MigrationError> {
    let object = block.as_object().ok_or_else(|| {
        MigrationError::malformed(format!(
            "{subject} requires content blocks with string type tags"
        ))
    })?;
    let block_type = object.get("type").and_then(Value::as_str).ok_or_else(|| {
        MigrationError::malformed(format!(
            "{subject} requires content blocks with string type tags"
        ))
    })?;
    if V3_BLOCK_TYPES.contains(&block_type) {
        return Ok(block.clone());
    }
    let mut mapped = object.clone();
    mapped.insert(
        "type".to_string(),
        Value::from(format!("plugin:{block_type}")),
    );
    Ok(Value::Object(mapped))
}

/// TS `migrateV3Content`.
fn migrate_v3_content(value: &Value, subject: &str) -> Result<Vec<Value>, MigrationError> {
    let blocks = value
        .as_array()
        .ok_or_else(|| MigrationError::malformed(format!("{subject} content must be an array")))?;
    blocks
        .iter()
        .enumerate()
        .map(|(index, block)| migrate_block(block, &format!("{subject}[{index}]")))
        .collect()
}

/// TS `migrateMessage`.
fn migrate_message(
    message: &Map<String, Value>,
    subject: &str,
) -> Result<Map<String, Value>, MigrationError> {
    let content = migrate_v3_content(message.get("content").unwrap_or(&Value::Null), subject)?;
    let mut mapped = message.clone();
    mapped.insert("content".to_string(), Value::Array(content));
    Ok(mapped)
}

/// TS `migrateChunk`.
fn migrate_chunk(chunk: &Value, subject: &str) -> Result<Value, MigrationError> {
    let Some(object) = chunk.as_object() else {
        return Ok(chunk.clone());
    };
    let chunk_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if chunk_type == "block-end" {
        let block = migrate_block(
            object.get("block").unwrap_or(&Value::Null),
            &format!("{subject}.block"),
        )?;
        if &block != object.get("block").unwrap_or(&Value::Null) {
            let mut mapped = object.clone();
            mapped.insert("block".to_string(), block);
            return Ok(Value::Object(mapped));
        }
        return Ok(chunk.clone());
    }
    if chunk_type != "block-start" {
        return Ok(chunk.clone());
    }
    let original = object
        .get("blockType")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            MigrationError::malformed(format!("{subject} blockType must be a string"))
        })?;
    if V3_BLOCK_TYPES.contains(&original) {
        return Ok(chunk.clone());
    }
    let mut mapped = object.clone();
    mapped.insert(
        "blockType".to_string(),
        Value::from(format!("plugin:{original}")),
    );
    Ok(Value::Object(mapped))
}

/// TS `migrateV3EventContent`.
fn migrate_event_content(event: Map<String, Value>) -> Result<Map<String, Value>, MigrationError> {
    let seq = event_seq(&event)?;
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let subject = format!("format v3 {event_type} at seq {seq}");
    let mut event = {
        let transform = |message: &Map<String, Value>| migrate_message(message, &subject);
        map_event_messages(event, &transform)?
    };
    event = {
        let mut event = event;
        let Some(data) = event.get("data").and_then(Value::as_object).cloned() else {
            return Ok(event);
        };
        let mut data = data;
        if event_type == "compaction/summary" {
            let summary = migrate_v3_content(
                data.get("summary").unwrap_or(&Value::Null),
                &format!("{subject}.summary"),
            )?;
            data.insert("summary".to_string(), Value::Array(summary));
            if let Some(raw_output) = data.get("rawOutput").cloned() {
                let raw_output = migrate_v3_content(&raw_output, &format!("{subject}.rawOutput"))?;
                data.insert("rawOutput".to_string(), Value::Array(raw_output));
            }
        } else if event_type == "tool/ptc-dispatch" {
            let content = migrate_v3_content(
                data.get("content").unwrap_or(&Value::Null),
                &format!("{subject}.content"),
            )?;
            data.insert("content".to_string(), Value::Array(content));
        } else if event_type == "team/message/queued"
            && data.get("message").is_some_and(Value::is_object)
        {
            let message = data
                .get("message")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    MigrationError::malformed(format!("{subject} message must be an object"))
                })?;
            let message = migrate_message(message, &subject)?;
            data.insert("message".to_string(), Value::Object(message));
        }
        if event_type == "request/header"
            && let Some(header) = data.get("header").and_then(Value::as_object)
        {
            if let Some(tools) = header.get("tools").and_then(Value::as_array) {
                for (index, tool) in tools.iter().enumerate() {
                    if tool
                        .as_object()
                        .is_some_and(|tool| tool.contains_key("deferLoading"))
                    {
                        return Err(MigrationError::unsupported(format!(
                            "{subject}.header.tools[{index}] contains deferLoading, which is only defined in V4"
                        )));
                    }
                }
            }
        }
        if (event_type == "assistant/message" || event_type == "assistant/attempt")
            && let Some(stream) = data.get("stream").and_then(Value::as_array)
        {
            let mut converted = Vec::with_capacity(stream.len());
            for (index, entry) in stream.iter().enumerate() {
                let Some(entry_object) = entry.as_object() else {
                    converted.push(entry.clone());
                    continue;
                };
                if entry_object.get("type").and_then(Value::as_str) != Some("chunk") {
                    converted.push(entry.clone());
                    continue;
                }
                let chunk = migrate_chunk(
                    entry_object.get("chunk").unwrap_or(&Value::Null),
                    &format!("{subject}.stream[{index}]"),
                )?;
                if &chunk != entry_object.get("chunk").unwrap_or(&Value::Null) {
                    let mut entry_object = entry_object.clone();
                    entry_object.insert("chunk".to_string(), chunk);
                    converted.push(Value::Object(entry_object));
                } else {
                    converted.push(entry.clone());
                }
            }
            data.insert("stream".to_string(), Value::Array(converted));
        }
        event.insert("data".to_string(), Value::Object(data));
        event
    };
    Ok(event)
}

impl Stage for StageV3ToV4 {
    fn name(&self) -> &'static str {
        "v3-to-v4"
    }

    fn predeclared_cut(&self) -> Option<u64> {
        if self.is_seeded { None } else { Some(0) }
    }

    fn transform_event(&mut self, event: Map<String, Value>) -> Result<Vec<Item>, MigrationError> {
        let seq = event_seq(&event)?;
        if seq != self.mapping.len() as u64 {
            return Err(MigrationError::malformed("V3 source events must be dense"));
        }
        let time = event_time(&event)?;
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut out = Vec::new();
        let interrupted = self.observe_restart(&event_type, &event)?;
        if let Some(old_turn) = interrupted {
            let mut generated = Map::new();
            generated.insert("type".to_string(), Value::from("turn/end"));
            generated.insert("seq".to_string(), Value::from(self.next_seq));
            generated.insert("time".to_string(), Value::from(time));
            generated.insert(
                "data".to_string(),
                json!({ "turn": old_turn, "reason": { "kind": "interrupted" } }),
            );
            out.push(Item::Event(generated));
            self.next_seq += 1;
        }
        let target_seq = self.next_seq;
        self.next_seq += 1;
        self.time = time;
        let data = event_data(&event, &format!("{event_type} data"))?;
        if event_type == "session/end-seed" && data.get("inherited") == Some(&Value::Bool(true)) {
            if !self.is_seeded {
                return Err(MigrationError::malformed(
                    "unseeded format v3 Session contains an inherited end-seed marker",
                ));
            }
            self.source_cut = Some(seq);
            self.cut = Some(target_seq);
            self.catalogs.clear();
        } else if event_type == "subagent/catalog" {
            self.catalogs.push(Value::Object(data.clone()));
        }
        let delivery_id = validate_delivery_accepted(&event, 3)?;
        if event_type == "session-log-deepseek/delivery-accepted" {
            if data.get("sessionFormatVersion") == Some(&Value::from(4u64)) {
                return Err(MigrationError::unsupported(
                    "format v3 delivery marker claims target format v4",
                ));
            }
            if let Some(id) = delivery_id
                && id != self.session_id
            {
                self.foreign = Some(seq);
            }
        }
        if event.get("ignorable") == Some(&Value::Bool(true)) && !is_released_v3_type(&event_type) {
            // TS `namespaceV3OpaqueEvent`: unknown ignorable events keep their
            // unvalidated envelope references; only `seq` moves.
            let mut opaque = event;
            opaque.insert(
                "type".to_string(),
                Value::from(format!("plugin:{event_type}")),
            );
            opaque.insert("seq".to_string(), Value::from(target_seq));
            opaque.insert("ignorable".to_string(), Value::Bool(true));
            self.mapping.push(target_seq);
            out.push(Item::Event(opaque));
            return Ok(out);
        }
        if !is_released_v3_type(&event_type) {
            return Err(MigrationError::unsupported(format!(
                "format v3 contains unknown event type {event_type:?} at seq {seq}"
            )));
        }
        let remapped = self.remap_v3(event, target_seq)?;
        self.mapping.push(target_seq);
        let seq = target_seq;
        let rewritten = map_event_messages(remapped, &|message| {
            let role = message.get("role").and_then(Value::as_str);
            let source = message.get("source").and_then(Value::as_object);
            match source {
                Some(source) => {
                    let converted = rewrite_v3_message_source(source, seq, role)?;
                    let mut message = message.clone();
                    message.insert("source".to_string(), Value::Object(converted));
                    Ok(message)
                }
                None => Ok(message.clone()),
            }
        })?;
        let lifted = lift_tool_result(rewritten)?;
        let migrated = migrate_event_content(lifted)?;
        out.push(Item::Event(migrated));
        Ok(out)
    }

    /// Packed runs are consumed by the v1→v2 stage; none may reach this edge.
    fn transform_run(&mut self, _run: PackedRun) -> Result<Vec<Item>, MigrationError> {
        Err(MigrationError::malformed(
            "packed assistant chunk run reached the v3-to-v4 stage",
        ))
    }

    /// TS `finish`.
    fn finish(&mut self) -> Result<(Vec<Item>, u64), MigrationError> {
        let cut = self
            .cut
            .ok_or_else(|| MigrationError::malformed("V3 inherited event count is missing"))?;
        let source_cut = self.source_cut.ok_or_else(|| {
            MigrationError::malformed("V3 source inherited event count is missing")
        })?;
        // Catalog payloads belong to this Session only after the final
        // inherited cut.
        let mut existing: Map<String, Value> = Map::new();
        for data in &self.catalogs {
            let fact = catalog_fact(
                data.as_object().ok_or_else(|| {
                    MigrationError::malformed("subagent/catalog data must be an object")
                })?,
                "subagent/catalog",
            )?;
            let id = fact
                .get("childId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if existing.contains_key(&id) {
                return Err(MigrationError::unsupported(format!(
                    "duplicate catalog child {id}"
                )));
            }
            existing.insert(id, Value::Object(fact));
        }
        if let Some(inherited) = self.inherited
            && inherited != source_cut
        {
            return Err(MigrationError::malformed(
                "format v3 inherited cut disagrees with its source marker",
            ));
        }
        if let Some(foreign) = self.foreign
            && (!self.parent_session || foreign >= source_cut)
        {
            return Err(MigrationError::malformed(
                "current-generation delivery marker names the wrong Session",
            ));
        }
        let mut out = Vec::new();
        let candidates = std::mem::take(&mut self.candidates);
        for source in &candidates {
            let subject = child_catalog_subject(source);
            let id = source
                .get("childId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let fact = child_catalog_fact(source)?;
            if let Some(existing_fact) = existing.get(&id) {
                let existing_fact = existing_fact.as_object().ok_or_else(|| {
                    MigrationError::malformed("subagent/catalog data must be an object")
                })?;
                if existing_fact.get("childCreatedAt") != source.get("childCreatedAt") {
                    return Err(MigrationError::unsupported(format!(
                        "{subject} conflicts with its parent catalog"
                    )));
                }
                if let Some(fact) = &fact {
                    for key in ["mode", "label"] {
                        if existing_fact.get(key) != fact.get(key) {
                            return Err(MigrationError::unsupported(format!(
                                "{subject} conflicts with its parent catalog"
                            )));
                        }
                    }
                }
                continue;
            }
            let entry = fact.unwrap_or_else(|| {
                let mut entry = Map::new();
                entry.insert("version".to_string(), Value::from(1u64));
                entry.insert("childId".to_string(), Value::from(id.clone()));
                entry.insert(
                    "childCreatedAt".to_string(),
                    source.get("childCreatedAt").cloned().unwrap_or(Value::Null),
                );
                entry.insert("mode".to_string(), Value::from("unknown"));
                entry
            });
            existing.insert(id, Value::Object(entry.clone()));
            let mut generated = Map::new();
            generated.insert("type".to_string(), Value::from("subagent/catalog"));
            generated.insert("seq".to_string(), Value::from(self.next_seq));
            generated.insert("time".to_string(), Value::from(self.time));
            generated.insert("data".to_string(), Value::Object(entry));
            out.push(Item::Event(generated));
            self.next_seq += 1;
        }
        Ok((out, cut))
    }
}
