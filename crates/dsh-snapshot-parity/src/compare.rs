//! The deviation-aware session-log comparator.
//!
//! Both sides are fully normalized first (`normalize_session_snapshots`), so
//! volatile values are typed tokens on both sides. The oracle is an ordered
//! subsequence of the actual log: the authored fixtures omit second-turn
//! records (`system/message`, `request/header`, `request/context`) that the
//! ported loop writes for every model call, and the ported composition emits
//! no records for the unported services. Remaining differences are the
//! documented port deviations (crate README): the comparison rules below name
//! each of them.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::error::ParityError;

/// Oracle records the ported composition never emits, or emits differently.
#[derive(Debug, Clone, Copy)]
pub struct OracleDrops {
    /// D1: the skill catalog requires the unported skills service.
    pub skill_catalog: bool,
    /// D4: the runtime-context subagent identity section requires the
    /// unported subagents service.
    pub subagent_identity: bool,
    /// The `session-log-deepseek/delivery-accepted` plugin record (the
    /// delivery plugin is not ported).
    pub delivery_accepted: bool,
    /// The LLM session-title provider records (`session/title-llm-request`
    /// and `session/title` with a provider source); only the deterministic
    /// fallback title is ported.
    pub provider_title: bool,
    /// Turn segments ending in an abort (driven by scenario plugins through
    /// cancel/inject hooks the SDK wire does not expose).
    pub aborted_turn_segments: bool,
    /// `agent/inbox/spliced` records targeting the plugin-owned `next-step`
    /// inbox.
    pub next_step_inbox: bool,
    /// Messages injected by scenario plugins (`source.kind` is `plugin*`).
    pub plugin_sourced_messages: bool,
}

impl Default for OracleDrops {
    fn default() -> Self {
        Self {
            skill_catalog: true,
            subagent_identity: true,
            delivery_accepted: false,
            provider_title: false,
            aborted_turn_segments: false,
            next_step_inbox: false,
            plugin_sourced_messages: false,
        }
    }
}

/// The comparison rules of one scenario.
#[derive(Debug, Clone, Copy, Default)]
pub struct Comparison {
    /// Oracle record drops.
    pub drops: OracleDrops,
    /// The authoring composition has an approval service the replay client
    /// does not use; the actual approval policy is asserted separately.
    pub approval_policy_differs: bool,
    /// Oracle turn numbers lead the actual ones by this many aborted turns.
    pub oracle_turn_offset: u64,
    /// The scenario pinned a different permission preset, so runtime-context
    /// texts differ; compare the source kind and form only.
    pub runtime_context_kind_only: bool,
}

/// One prepared oracle log: the records after drop rules, and the header.
fn prepare_oracle(mut records: Vec<Value>, comparison: &Comparison) -> Vec<Value> {
    if comparison.drops.aborted_turn_segments {
        let mut kept = Vec::with_capacity(records.len());
        let mut index = 0;
        while index < records.len() {
            let record = &records[index];
            if record.get("type").and_then(Value::as_str) == Some("turn/start") {
                if let Some(end) = records[index + 1..].iter().position(|candidate| {
                    candidate.get("type").and_then(Value::as_str) == Some("turn/end")
                }) {
                    let end = index + 1 + end;
                    let aborted = records[end]
                        .get("data")
                        .and_then(|data| data.get("reason"))
                        .and_then(|reason| reason.get("kind"))
                        .and_then(Value::as_str)
                        == Some("aborted");
                    if aborted {
                        index = end + 1;
                        continue;
                    }
                }
            }
            kept.push(records[index].clone());
            index += 1;
        }
        records = kept;
    }
    let drops = &comparison.drops;
    records
        .into_iter()
        .filter(|record| {
            let record_type = record.get("type").and_then(Value::as_str).unwrap_or("");
            if drops.delivery_accepted && record_type == "session-log-deepseek/delivery-accepted" {
                return false;
            }
            if drops.provider_title
                && (record_type == "session/title-llm-request"
                    || (record_type == "session/title"
                        && record
                            .get("data")
                            .and_then(|data| data.get("source"))
                            .and_then(|source| source.get("kind"))
                            .and_then(Value::as_str)
                            == Some("provider")))
            {
                return false;
            }
            if drops.next_step_inbox
                && record_type == "agent/inbox/spliced"
                && record
                    .get("data")
                    .and_then(|data| data.get("target"))
                    .and_then(Value::as_str)
                    == Some("next-step")
            {
                return false;
            }
            true
        })
        .filter_map(|mut record| {
            let record_type = record.get("type").and_then(Value::as_str).unwrap_or("");
            if record_type != "user/message" {
                return Some(record);
            }
            let source_kind = record
                .get("data")
                .and_then(|data| data.get("source"))
                .and_then(|source| source.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if drops.skill_catalog && source_kind == "skill-catalog" {
                return None;
            }
            if drops.plugin_sourced_messages && source_kind.starts_with("plugin") {
                return None;
            }
            if drops.subagent_identity && source_kind == "runtime-context" {
                rebuild_runtime_context(&mut record);
            }
            Some(record)
        })
        .collect()
}

/// D4: rebuild the runtime-context reminder without the subagent identity
/// section.
fn rebuild_runtime_context(record: &mut Value) {
    let Some(source) = record
        .get_mut("data")
        .and_then(Value::as_object_mut)
        .and_then(|data| data.get_mut("source"))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let Some(sections) = source.get_mut("sections").and_then(Value::as_array_mut) else {
        return;
    };
    sections
        .retain(|section| section.get("name").and_then(Value::as_str) != Some("subagent:identity"));
    let joined = sections
        .iter()
        .filter_map(|section| section.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n");
    let text = format!(
        "<system-reminder>\nThe following information describes your current session:\n\n{joined}\n</system-reminder>"
    );
    if let Some(content) = record
        .get_mut("data")
        .and_then(Value::as_object_mut)
        .and_then(|data| data.get_mut("content"))
        .and_then(Value::as_array_mut)
        && let Some(block) = content.first_mut()
        && let Some(block) = block.as_object_mut()
    {
        block.insert("text".to_string(), Value::String(text));
    }
}

/// `{{kind:N}}` token parts.
fn capture_token(text: &str) -> Option<(&str, &str)> {
    let inner = text.strip_prefix("{{")?.strip_suffix("}}")?;
    let (name, index) = inner.split_once(':')?;
    if !name.is_empty()
        && name.chars().all(|ch| ch.is_ascii_lowercase())
        && index.parse::<u64>().is_ok()
    {
        return Some((name, index));
    }
    None
}

/// Token bindings between the oracle and the actual log.
type Bindings = HashMap<String, String>;

fn compare_values(
    expected: &Value,
    actual: &Value,
    comparison: &Comparison,
    bindings: &mut Bindings,
    path: &str,
) -> Result<(), String> {
    if let Some(text) = expected.as_str() {
        // D3: the ported tool registry is empty; a tokenized tools field is
        // skipped whether the actual carries an array or nothing.
        if text == "{{tools}}" {
            return Ok(());
        }
        if text == "{{system}}" {
            return if actual.is_string() {
                Ok(())
            } else {
                Err(format!("{path}: expected a system text block"))
            };
        }
        if let Some((kind, _)) = capture_token(text) {
            let valid_actual = actual
                .as_str()
                .and_then(|value| capture_token(value))
                .is_some_and(|(actual_kind, _)| actual_kind == kind);
            if !valid_actual {
                return Err(format!(
                    "{path}: expected a {kind} token, actual is {actual}"
                ));
            }
            let actual_text = actual.as_str().unwrap_or_default().to_string();
            return match bindings.get(text) {
                Some(bound) if *bound == actual_text => Ok(()),
                Some(bound) => Err(format!(
                    "{path}: placeholder {text} rebound ({bound} vs {actual_text})"
                )),
                None => {
                    bindings.insert(text.to_string(), actual_text);
                    Ok(())
                }
            };
        }
        return if actual.as_str() == Some(text) {
            Ok(())
        } else {
            Err(format!("{path}: text differs ({text:?} vs {actual})"))
        };
    }
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            for (key, expected_value) in expected {
                if expected_value.as_str() == Some("{{tools}}") {
                    continue;
                }
                let Some(actual_value) = actual.get(key) else {
                    return Err(format!(
                        "{path}: missing key {key} (expected {expected_value})"
                    ));
                };
                if key == "messageSeqs" || key == "sourceEventSeqs" {
                    // D5: seq references pin the TS recording's numbering,
                    // which the ported composition's extra records shift.
                    let left = expected_value.as_array().map(Vec::len).unwrap_or(0);
                    let right = actual_value.as_array().map(Vec::len).unwrap_or(0);
                    if left != right {
                        return Err(format!("{path}.{key}: length differs ({left} vs {right})"));
                    }
                    continue;
                }
                if key == "turn"
                    && comparison.oracle_turn_offset > 0
                    && let (Some(left), Some(right)) =
                        (expected_value.as_u64(), actual_value.as_u64())
                {
                    if left != right + comparison.oracle_turn_offset {
                        return Err(format!(
                            "{path}.turn: turn differs ({left} vs {right} + {})",
                            comparison.oracle_turn_offset
                        ));
                    }
                    continue;
                }
                compare_values(
                    expected_value,
                    actual_value,
                    comparison,
                    bindings,
                    &format!("{path}.{key}"),
                )?;
            }
            for (key, actual_value) in actual {
                if !expected.contains_key(key) {
                    return Err(format!(
                        "{path}: unexpected key {key} (actual {actual_value})"
                    ));
                }
            }
            Ok(())
        }
        (Value::Array(expected), Value::Array(actual)) => {
            if expected.len() != actual.len() {
                return Err(format!(
                    "{path}: array length differs ({} vs {})",
                    expected.len(),
                    actual.len()
                ));
            }
            for (index, (left, right)) in expected.iter().zip(actual.iter()).enumerate() {
                compare_values(
                    left,
                    right,
                    comparison,
                    bindings,
                    &format!("{path}[{index}]"),
                )?;
            }
            Ok(())
        }
        _ => {
            if expected == actual {
                Ok(())
            } else {
                Err(format!("{path}: values differ ({expected} vs {actual})"))
            }
        }
    }
}

/// One oracle record against one actual record (bindings committed by the
/// caller on success).
fn match_line(
    expected: &Value,
    actual: &Value,
    comparison: &Comparison,
    bindings: &mut Bindings,
) -> Result<(), String> {
    let expected_type = expected.get("type").and_then(Value::as_str).unwrap_or("");
    if actual.get("type").and_then(Value::as_str) != Some(expected_type) {
        return Err(format!("type differs ({expected_type})"));
    }
    // D2: system/message pins the turn coordinates only; the ported
    // composition assembles fewer sections than the TS service environment.
    if expected_type == "system/message" {
        let mut expected_coords = Map::new();
        let mut actual_coords = Map::new();
        for (target, source) in [
            (&mut expected_coords, expected),
            (&mut actual_coords, actual),
        ] {
            let data = source.get("data").and_then(Value::as_object);
            target.insert(
                "turn".to_string(),
                data.and_then(|data| data.get("turn"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            target.insert(
                "step".to_string(),
                data.and_then(|data| data.get("step"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
        }
        return compare_values(
            &Value::Object(expected_coords),
            &Value::Object(actual_coords),
            comparison,
            bindings,
            "system/message",
        );
    }
    let mut expected = expected.clone();
    let mut actual = actual.clone();
    if expected_type == "assistant/message" {
        // D12: replayState is adapter-specific; compare presence-agnostic.
        for record in [&mut expected, &mut actual] {
            if let Some(source) = record
                .get_mut("data")
                .and_then(Value::as_object_mut)
                .and_then(|data| data.get_mut("message"))
                .and_then(Value::as_object_mut)
                .and_then(|message| message.get_mut("source"))
                .and_then(Value::as_object_mut)
            {
                source.remove("replayState");
            }
        }
    }
    if expected_type == "user/message" && comparison.runtime_context_kind_only {
        let kind_of = |record: &Value| {
            let source = record.get("data").and_then(|data| data.get("source"));
            let kind = source
                .and_then(|source| source.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("");
            (kind == "runtime-context").then(|| {
                let form = source
                    .and_then(|source| source.get("form"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                (kind.to_string(), form.to_string())
            })
        };
        if let (Some(expected), Some(actual)) = (kind_of(&expected), kind_of(&actual)) {
            return if expected == actual {
                Ok(())
            } else {
                Err(format!(
                    "runtime-context kind/form differs ({expected:?} vs {actual:?})"
                ))
            };
        }
    }
    compare_values(&expected, &actual, comparison, bindings, "line")
}

/// Compare one normalized oracle log with the normalized actual log: the
/// oracle records after drop rules must appear as an ordered subsequence of
/// the actual records with consistent identity-token bindings.
pub fn compare_logs(
    scenario: &str,
    oracle: &[Value],
    actual: &[Value],
    comparison: &Comparison,
) -> Result<(), ParityError> {
    let mut oracle = prepare_oracle(oracle.to_vec(), comparison);
    if comparison.approval_policy_differs {
        oracle.retain(|record| record["type"] != "approval/policy");
    }
    let mut bindings = Bindings::new();
    let mut cursor = 0usize;
    for (index, expected) in oracle.iter().enumerate() {
        let mut found: Option<(usize, Bindings)> = None;
        let mut first_error = None;
        for (candidate, actual_line) in actual.iter().enumerate().skip(cursor) {
            if actual_line["type"] != expected["type"] {
                continue;
            }
            let mut trial = bindings.clone();
            match match_line(expected, actual_line, comparison, &mut trial) {
                Ok(()) => {
                    found = Some((candidate, trial));
                    break;
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match found {
            Some((at, trial)) => {
                bindings = trial;
                cursor = at + 1;
            }
            None => {
                let first_error = first_error
                    .as_deref()
                    .unwrap_or("no actual record of the same type");
                return Err(ParityError::Mismatch(format!(
                    "{scenario}: oracle record {} ({}) has no match in the actual log from record \
                     {}: {first_error}\nexpected: {expected}",
                    index + 1,
                    expected.get("type").and_then(Value::as_str).unwrap_or("?"),
                    cursor + 1,
                )));
            }
        }
    }
    Ok(())
}

/// Self-consistency: every durable event past the header and the three setup
/// records was notified, in order, with the same payload (seq/time are
/// volatile). Mirrors the TS harness, where setup events precede the
/// notification observers.
pub fn check_notification_self_consistency(
    scenario: &str,
    log: &[Value],
    notifications: &[Value],
) -> Result<(), ParityError> {
    check_event_notifications(scenario, &log[log.len().min(4)..], notifications)
}

/// Compare events appended after the SDK observer attaches with wire notifications.
pub fn check_event_notifications(
    scenario: &str,
    logged: &[Value],
    notifications: &[Value],
) -> Result<(), ParityError> {
    let events: Vec<&Value> = notifications
        .iter()
        .filter(|notification| {
            notification.get("method").and_then(Value::as_str) == Some("session.event")
        })
        .filter_map(|notification| notification.get("params"))
        .filter_map(|params| params.get("event"))
        .collect();
    if events.len() != logged.len() {
        return Err(ParityError::Mismatch(format!(
            "{scenario}: notification count {} vs observed durable events {}",
            events.len(),
            logged.len()
        )));
    }
    for (index, (notified, persisted)) in events.iter().zip(logged.iter()).enumerate() {
        let mut notified = (*notified).clone();
        let mut persisted = persisted.clone();
        for value in [&mut notified, &mut persisted] {
            if let Some(object) = value.as_object_mut() {
                object.remove("seq");
                object.remove("time");
            }
        }
        if notified != persisted {
            return Err(ParityError::Mismatch(format!(
                "{scenario}: notification {} differs from the durable record\nnotified: \
                 {notified}\npersisted: {persisted}",
                index + 1
            )));
        }
    }
    Ok(())
}

/// The `session.status` notifications bracket the run: a `running` status was
/// notified and the last status is `idle`.
pub fn check_status_bracket(scenario: &str, notifications: &[Value]) -> Result<(), ParityError> {
    let statuses: Vec<&str> = notifications
        .iter()
        .filter(|notification| {
            notification.get("method").and_then(Value::as_str) == Some("session.status")
        })
        .filter_map(|notification| notification.get("params"))
        .filter_map(|params| params.get("status"))
        .filter_map(Value::as_str)
        .collect();
    if !statuses.contains(&"running") {
        return Err(ParityError::Mismatch(format!(
            "{scenario}: no running status was notified: {statuses:?}"
        )));
    }
    if statuses.last() != Some(&"idle") {
        return Err(ParityError::Mismatch(format!(
            "{scenario}: the last status is not idle: {statuses:?}"
        )));
    }
    Ok(())
}

/// The concatenated text blocks of the last assistant message of a log.
pub fn final_response(log: &[Value]) -> Option<String> {
    log.iter()
        .filter(|record| record.get("type").and_then(Value::as_str) == Some("assistant/message"))
        .next_back()
        .and_then(|record| record.get("data"))
        .and_then(|data| data.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text"))
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("")
        })
}
