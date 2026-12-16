//! Session format migrations and the physical JSONL log reader.
//!
//! Ports the TS `session-format` chain (`packages/session/session-format`,
//! `session-format-v0-to-v1`, `session-format-v1-to-v2`,
//! `session-format-v2-to-v3`, `session-format-v3-to-v4`) and the strict part
//! of the `session-persistence-jsonl` scanner:
//!
//! - physical decoders for v0/v1 (packed assistant-chunk runs included) and
//!   the shared v2/v3/v4 framing;
//! - the adjacent migration chain v0 → v1 → v2 → v3 → v4 (all migration work
//!   happens on `serde_json::Value`; the typed `dsh-protocol` model is the
//!   final admission gate);
//! - [`load_jsonl_log`], the one entry point that reads a session log of any
//!   released version and returns its current (v4) typed form.
//!
//! Golden fixtures omit `seq`/`time` on event rows and `seq0`/`time0` on
//! packed rows; the decoders restore them (`seq` = dense position, `time` = 0)
//! exactly like the TS test normalization does.

mod json_util;
mod stream;
mod v0_to_v1;
mod v1_to_v2;
mod v2_to_v3;
mod v3_to_v4;

use dsh_protocol::session::{SESSION_FORMAT_VERSION, SessionHeader, SessionRecord};
use serde_json::{Map, Value};

use crate::error::{MigrationError, SessionError};
use crate::store::decode_stored_record;

pub(crate) use json_util::{
    check_keys, count, event_data, event_seq, event_time, event_type, required_count,
    required_safe_integer, safe_integer, stringify,
};

/// Current physical header version this crate reads and writes.
pub const CURRENT_FORMAT_VERSION: u64 = SESSION_FORMAT_VERSION;

/// One decoded migration item: a logical event or a packed v0/v1
/// assistant-chunk run (TS `ReleasedAssistantChunkRun`).
#[derive(Debug)]
pub(crate) enum Item {
    Event(Map<String, Value>),
    Run(PackedRun),
}

/// A packed v0/v1 assistant-chunk row, retained until v1→v2 embeds it.
#[derive(Debug)]
pub(crate) struct PackedRun {
    pub first_seq: u64,
    pub event_count: u64,
    pub turn: u64,
    pub step: u64,
    pub last_seq: u64,
    pub last_time: i64,
    /// The durable packed stream record (`text-chunks` / `reasoning-chunks` /
    /// `tool-call-chunks`).
    pub stream: Value,
}

/// The current typed form of a session log.
#[derive(Debug)]
pub struct StoredLog {
    /// Typed v4 header.
    pub header: SessionHeader,
    /// Exact fork-inherited prefix length (`0` when the log is not seeded).
    pub inherited_event_count: u64,
    /// Dense records after the header row (events and plugin records).
    pub records: Vec<SessionRecord>,
    /// Byte offset after the last complete record; a torn tail without a
    /// trailing newline sits at/after this offset.
    pub committed_bytes: u64,
}

// ---------------------------------------------------------------------------
// Released event vocabulary (TS `dispositions.ts` of v0-to-v1 / v1-to-v2 and
// `extension-identities.ts` of v3-to-v4).
// ---------------------------------------------------------------------------

/// TS `RELEASED_V0_EVENT_DISPOSITIONS`: required and optional payload members
/// per released-v0 event type.
pub(crate) fn v0_disposition(
    event_type: &str,
) -> Option<(&'static [&'static str], &'static [&'static str])> {
    let entry: (&[&str], &[&str]) = match event_type {
        "agent-preset/selected" => (&["agentPreset"], &[]),
        "agent/inbox/spliced" => (
            &["target", "start", "inserted"],
            &["removedCount", "outcome"],
        ),
        "approval/asked" => (&["id", "toolName"], &["callId", "reason"]),
        "approval/decided" => (&["id", "outcome"], &[]),
        "approval/policy" => (&["policy"], &["source"]),
        "assistant/chunk" => (&["turn", "step", "chunk"], &[]),
        "assistant/message" => (&["turn", "step", "message"], &["usage", "interrupted"]),
        "command/done" => (&["commandId", "kind"], &["text", "sourceEventSeq"]),
        "command/run" => (&["commandId", "name", "source"], &["args"]),
        "compaction/end" => (&["compactionId", "turn"], &["sourceCommandId", "error"]),
        "compaction/prune" => (
            &["shadowedRange", "shadowedSeqs", "shadowedTokenCount"],
            &[],
        ),
        "compaction/start" => (&["compactionId", "turn"], &["sourceCommandId"]),
        "compaction/summary" => (
            &[
                "compactionId",
                "summary",
                "shadowedRange",
                "shadowedSeqs",
                "shadowedTokenCount",
                "provider",
                "model",
            ],
            &[
                "sourceCommandId",
                "maxTokens",
                "usage",
                "rawOutput",
                "llmStreamCall",
            ],
        ),
        "feedback/record" => (&["text"], &[]),
        "goal/change" => (
            &["kind", "version", "operation"],
            &[
                "goal",
                "roundsStarted",
                "createdAt",
                "updatedAt",
                "cleared",
                "clearedAt",
            ],
        ),
        "hook/invoked" => (&["turn", "point", "dialect", "handlerId"], &["matcher"]),
        "hook/result" => (
            &["turn", "point", "handlerId", "decision", "durationMs"],
            &["exitCode", "stderrSummary"],
        ),
        "llm/retry" => (
            &[
                "retryId",
                "turn",
                "step",
                "provider",
                "mode",
                "policyKey",
                "retry",
                "delayMs",
                "failure",
            ],
            &["maxRetries"],
        ),
        "llm/retry-started" => (&["retryId", "turn", "step", "retry"], &[]),
        "model/selection" => (&["provider", "model"], &["reasoningEffort"]),
        "permission/preset" => (&["preset"], &[]),
        "plan/mode" => (&["active"], &[]),
        "request/context" => (&["provider", "model"], &["contextWindow"]),
        "request/header" => (&["header", "reason"], &["startsSeries"]),
        "sandbox/mode" => (&["mode"], &["source"]),
        "schedule/change" => (&["version", "operation"], &["schedule", "id", "acceptedAt"]),
        "session-log-deepseek/delivery-accepted" => (&["sessionId", "throughSeq"], &[]),
        "session/end-seed" => (&[], &[]),
        "session/title" => (&["title", "messageSeqs", "source"], &[]),
        "session/title-llm-request" => (
            &[
                "titleProvider",
                "messageSeqs",
                "route",
                "system",
                "messages",
                "maxTokens",
            ],
            &[],
        ),
        "step/end" => (&["turn", "step"], &[]),
        "step/start" => (&["turn", "step"], &[]),
        "subagent/descriptor" => (
            &["version", "provider"],
            &[
                "mode",
                "label",
                "agentProvider",
                "agentModel",
                "agentReasoningEffort",
                "persona",
                "toolFilter",
            ],
        ),
        "subagent/model-selection-policy" => (&["allowedModels"], &[]),
        "team/member" => (&["version", "teamId", "member"], &[]),
        "team/message/delivered" => (&["version", "teamId", "messageId", "targetId"], &[]),
        "team/message/queued" => (&["version", "teamId", "message"], &[]),
        "team/task" => (&["version", "teamId", "task"], &[]),
        "todo/write" => (&["todos"], &[]),
        "tool-workflow/agent-end" => (&["runId", "seq", "outcome"], &[]),
        "tool-workflow/agent-start" => (&["runId", "seq", "label", "childId"], &["phase"]),
        "tool-workflow/run-end" => (&["runId", "stopReason"], &[]),
        "tool-workflow/run-start" => (&["runId", "name"], &[]),
        "tool/call" => (&["turn", "step", "callId", "name", "arguments"], &[]),
        "tool/code-dispatch" => (
            &[
                "rootCallId",
                "parentCallId",
                "subCallId",
                "name",
                "arguments",
                "isError",
                "content",
            ],
            &[],
        ),
        "tool/code-dispatch-start" => (
            &[
                "rootCallId",
                "parentCallId",
                "subCallId",
                "name",
                "arguments",
            ],
            &[],
        ),
        "tool/result" => (&["turn", "step", "message"], &["error", "meta"]),
        "turn/end" => (&["turn", "reason"], &[]),
        "turn/start" => (&["turn"], &[]),
        "user/message" => (&["role", "id", "content", "source"], &[]),
        "web/deepseek-search-llm-request" => (&["endpoint", "apiVersion", "body"], &[]),
        _ => return None,
    };
    Some(entry)
}

/// TS `assertReleasedEventPayload`: exact key admission of one released v0/v1
/// payload. `v1_mode` is the v1 flavour the v1→v2 stage applies to rows it
/// decoded itself: descriptor versions stop being refused and
/// `sessionFormatVersion` joins the optional delivery-accepted members.
/// (The TS `opaque` lossless-JSON member check is a no-op here — every
/// `serde_json::Value` is already lossless JSON.)
pub(crate) fn assert_v0_payload(
    event_type: &str,
    data: &Map<String, Value>,
    v1_mode: bool,
    label: &str,
) -> Result<(), MigrationError> {
    let Some((required, optional)) = v0_disposition(event_type) else {
        return Err(MigrationError::unsupported(format!(
            "format {} contains unknown historical event type {event_type:?} at {label}; \
             migration refuses unknown historical events even when ignorable",
            if v1_mode { "v1" } else { "v0" }
        )));
    };
    if event_type == "subagent/descriptor"
        && !matches!(data.get("version").and_then(Value::as_u64), Some(1..=3))
    {
        let descriptor_version = count(
            data.get("version").unwrap_or(&Value::Null),
            "subagent/descriptor version",
        )?;
        if !v1_mode {
            return Err(MigrationError::unsupported(format!(
                "{label} uses unsupported descriptor version {descriptor_version}"
            )));
        }
        // v1 admits every descriptor version and skips the key check.
        return Ok(());
    }
    let mut optional_owned: Vec<&str> = optional.to_vec();
    if v1_mode && event_type == "session-log-deepseek/delivery-accepted" {
        optional_owned.push("sessionFormatVersion");
    }
    check_keys(data, required, &optional_owned, label)
}

/// TS `RELEASED_V2_EVENT_DISPOSITIONS`: the v0 inventory minus the retired
/// `assistant/chunk`, with the v2 shapes of `assistant/message`,
/// `session-log-deepseek/delivery-accepted` and `session/end-seed`, plus the
/// new `assistant/attempt`.
pub(crate) fn v2_disposition(
    event_type: &str,
) -> Option<(&'static [&'static str], &'static [&'static str])> {
    match event_type {
        "assistant/chunk" => None,
        "assistant/attempt" => Some((&["turn", "step", "stream"], &[])),
        "assistant/message" => Some((
            &["turn", "step", "message", "stream"],
            &["usage", "interrupted"],
        )),
        "session-log-deepseek/delivery-accepted" => {
            Some((&["sessionId", "throughSeq"], &["sessionFormatVersion"]))
        }
        "session/end-seed" => Some((&[], &["inherited"])),
        other => v0_disposition(other),
    }
}

/// TS `RELEASED_V3_EVENT_TYPES`.
pub(crate) const RELEASED_V3_EVENT_TYPES: &[&str] = &[
    "agent-preset/selected",
    "agent/inbox/spliced",
    "approval/asked",
    "approval/decided",
    "approval/policy",
    "assistant/attempt",
    "assistant/message",
    "command/done",
    "command/run",
    "compaction/end",
    "compaction/prune",
    "compaction/start",
    "compaction/summary",
    "deliverables/presented",
    "feedback/message-delete",
    "feedback/message-put",
    "feedback/record",
    "goal/change",
    "hook/invoked",
    "hook/result",
    "image/offload",
    "llm/retry",
    "llm/retry-started",
    "model/selection",
    "permission/preset",
    "plan/mode",
    "request/context",
    "request/header",
    "sandbox/mode",
    "schedule/change",
    "session-log-deepseek/delivery-accepted",
    "session/end-seed",
    "session/title",
    "session/title-llm-request",
    "step/end",
    "step/start",
    "subagent/catalog",
    "subagent/descriptor",
    "subagent/model-selection-policy",
    "system/message",
    "team/member",
    "team/message/delivered",
    "team/message/queued",
    "team/task",
    "todo/write",
    "tool-workflow/agent-end",
    "tool-workflow/agent-start",
    "tool-workflow/run-end",
    "tool-workflow/run-start",
    "tool/call",
    "tool/ptc-dispatch",
    "tool/ptc-dispatch-start",
    "tool/result",
    "turn/end",
    "turn/start",
    "user/message",
    "web/deepseek-search-llm-request",
    "workspace/changes",
];

pub(crate) fn is_released_v3_type(event_type: &str) -> bool {
    RELEASED_V3_EVENT_TYPES.contains(&event_type)
}

// Retired v0-only event names that the v0 artifact inventory admits and the
// v0→v1 edge rewrites or refuses (TS `LEGACY_SOURCE_TYPES` is consulted here
// only for documentation; the stage owns the behavior).

// ---------------------------------------------------------------------------
// Physical row decoding
// ---------------------------------------------------------------------------

const PACKED_TAGS: [&str; 3] = ["text-chunks", "reasoning-chunks", "tool-call-chunks"];

/// TS `decodeSeqRanges` of the v0/v1 codec: numbers and `[start, end]` pairs;
/// bounded by entry count only, ranges strictly increasing when present.
fn decode_seq_ranges_v0(value: &Value, max_entries: u64) -> Result<Vec<u64>, MigrationError> {
    let entries = value
        .as_array()
        .ok_or_else(|| MigrationError::malformed("sourceEventSeqs must be an array"))?;
    let mut output: Vec<u64> = Vec::new();
    let mut has_range = false;
    for entry in entries {
        if let Some(seq) = entry.as_u64() {
            if output.len() as u64 >= max_entries {
                return Err(MigrationError::malformed(
                    "sourceEventSeqs exceeds its event seq",
                ));
            }
            output.push(seq);
            continue;
        }
        let pair = entry.as_array().ok_or_else(|| {
            MigrationError::malformed("sourceEventSeqs range must be a [start, end] pair")
        })?;
        if pair.len() != 2 {
            return Err(MigrationError::malformed(
                "sourceEventSeqs range must be a [start, end] pair",
            ));
        }
        let start = count(&pair[0], "sourceEventSeqs range start")?;
        let end = count(&pair[1], "sourceEventSeqs range end")?;
        if end < start || end - start + 1 > max_entries.saturating_sub(output.len() as u64) {
            return Err(MigrationError::malformed(
                "sourceEventSeqs range exceeds its event seq",
            ));
        }
        output.extend(start..=end);
        has_range = true;
    }
    if has_range && output.windows(2).any(|pair| pair[1] <= pair[0]) {
        return Err(MigrationError::malformed(
            "sourceEventSeqs ranges must be strictly increasing",
        ));
    }
    Ok(output)
}

/// TS `decodeSeqRanges` of the v2 codec (shared by v2/v3/v4): unique earlier
/// seqs, ranges strictly increasing when present.
fn decode_seq_ranges_v2(value: &Value, max_entries: u64) -> Result<Vec<u64>, MigrationError> {
    let entries = value
        .as_array()
        .ok_or_else(|| MigrationError::malformed("sourceEventSeqs must be an array"))?;
    let mut output: Vec<u64> = Vec::new();
    let mut has_range = false;
    for entry in entries {
        if !entry.is_array() {
            output.push(count(entry, "sourceEventSeqs member")?);
            continue;
        }
        let pair = entry.as_array().cloned().unwrap_or_default();
        if pair.len() != 2 {
            return Err(MigrationError::malformed(
                "sourceEventSeqs range must be a [start, end] pair",
            ));
        }
        let start = count(&pair[0], "sourceEventSeqs range start")?;
        let end = count(&pair[1], "sourceEventSeqs range end")?;
        if start > end || end >= max_entries || end - start + 1 > max_entries - output.len() as u64
        {
            return Err(MigrationError::malformed(
                "sourceEventSeqs range exceeds its event seq",
            ));
        }
        output.extend(start..=end);
        has_range = true;
    }
    let mut seen = std::collections::HashSet::new();
    for source in &output {
        if *source >= max_entries || !seen.insert(*source) {
            return Err(MigrationError::malformed(
                "sourceEventSeqs ranges must contain unique earlier seqs",
            ));
        }
    }
    if has_range && output.windows(2).any(|pair| pair[1] <= pair[0]) {
        return Err(MigrationError::malformed(
            "sourceEventSeqs ranges must be strictly increasing",
        ));
    }
    Ok(output)
}

/// TS `encodeSeqRanges`: strictly increasing inputs compress runs of three or
/// more into `[start, end]` pairs; any descent keeps the flat list.
pub(crate) fn encode_seq_ranges(values: &[u64]) -> Vec<Value> {
    if values.windows(2).any(|pair| pair[1] <= pair[0]) {
        return values.iter().map(|value| Value::from(*value)).collect();
    }
    let mut output = Vec::new();
    let mut index = 0;
    while index < values.len() {
        let start = values[index];
        let mut end = start;
        while index + 1 < values.len() && values[index + 1] == end + 1 {
            index += 1;
            end += 1;
        }
        if end - start >= 2 {
            output.push(Value::from(vec![Value::from(start), Value::from(end)]));
        } else {
            output.push(Value::from(start));
            if end - start == 1 {
                output.push(Value::from(end));
            }
        }
        index += 1;
    }
    output
}

/// Restores the golden-stripped `seq`/`time` envelope members and validates
/// them against the dense cursor.
fn restore_coordinates(
    row: &mut Map<String, Value>,
    cursor: u64,
    label: &str,
) -> Result<(), MigrationError> {
    row.entry("seq".to_string())
        .or_insert_with(|| Value::from(cursor));
    row.entry("time".to_string())
        .or_insert_with(|| Value::from(0));
    let seq = required_count(row, "seq", label)?;
    if seq != cursor {
        return Err(MigrationError::malformed(format!(
            "released Session row has seq gap (expected {cursor}, got {seq})"
        )));
    }
    required_safe_integer(row, "time", label)?;
    Ok(())
}

/// Decodes one v0/v1 event row (envelope validation of the TS v0/v1 artifact
/// coordinate check; payload admission belongs to the v0→v1 stage).
fn decode_v01_event(
    mut row: Map<String, Value>,
    cursor: u64,
    row_index: usize,
) -> Result<Item, MigrationError> {
    let label = format!("released Session row {row_index}");
    restore_coordinates(&mut row, cursor, &label)?;
    check_keys(
        &row,
        &["type", "seq", "time", "data"],
        &["ignorable", "sourceEventSeqs", "surfaceOp"],
        &label,
    )?;
    event_type(&row, &label)?;
    if let Some(ignorable) = row.get("ignorable")
        && ignorable != &Value::Bool(true)
    {
        return Err(MigrationError::malformed(format!(
            "{label} ignorable must be true when present"
        )));
    }
    if let Some(sources) = row.get("sourceEventSeqs") {
        let decoded = decode_seq_ranges_v0(sources, cursor)?;
        row.insert(
            "sourceEventSeqs".to_string(),
            Value::Array(decoded.into_iter().map(Value::from).collect()),
        );
    }
    Ok(Item::Event(row))
}

/// Decodes one packed v0/v1 assistant-chunk row (TS `decodePackedRun`).
fn decode_packed_run(
    mut row: Map<String, Value>,
    cursor: u64,
    row_index: usize,
) -> Result<Item, MigrationError> {
    let row_type = row
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let label = format!("released {row_type} row {row_index}");
    row.entry("seq0".to_string())
        .or_insert_with(|| Value::from(cursor));
    row.entry("time0".to_string())
        .or_insert_with(|| Value::from(0));
    check_keys(&row, &["type", "seq0", "time0", "data"], &[], &label)?;
    let seq0 = required_count(&row, "seq0", &label)?;
    if seq0 != cursor {
        return Err(MigrationError::malformed(format!(
            "released Session row {row_index} has seq gap (expected {cursor}, got {seq0})"
        )));
    }
    let time0 = required_safe_integer(&row, "time0", &label)?;
    let data = row
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| MigrationError::malformed(format!("{label} data must be an object")))?;
    let is_tool = row_type == "tool-call-chunks";
    check_keys(
        data,
        if is_tool {
            &["turn", "step", "index", "id", "dt", "args"]
        } else {
            &["turn", "step", "index", "dt", "texts"]
        },
        if is_tool { &["name"] } else { &[] },
        &format!("{label} data"),
    )?;
    let payload_key = if is_tool { "args" } else { "texts" };
    let payload = data
        .get(payload_key)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MigrationError::malformed(format!("{label} payload must be a non-empty string array"))
        })?;
    if payload.is_empty() || payload.iter().any(|member| !member.is_string()) {
        return Err(MigrationError::malformed(format!(
            "{label} payload must be a non-empty string array"
        )));
    }
    let dt = data.get("dt").and_then(Value::as_array).ok_or_else(|| {
        MigrationError::malformed(format!("{label} dt length must match its payload"))
    })?;
    if dt.len() != payload.len() - 1 {
        return Err(MigrationError::malformed(format!(
            "{label} dt length must match its payload"
        )));
    }
    let mut last_time = time0;
    for gap in dt {
        let gap = safe_integer(gap, &format!("{label} dt member"))?;
        last_time = last_time
            .checked_add(gap)
            .ok_or_else(|| MigrationError::malformed(format!("{label} member time overflow")))?;
    }
    let turn = required_count(data, "turn", &label)?;
    let step = required_count(data, "step", &label)?;
    let index = required_count(data, "index", &label)?;
    if is_tool {
        let id = data.get("id").and_then(Value::as_str);
        let name = data.get("name");
        if id.is_none_or(str::is_empty) || name.is_some_and(|name| !name.is_string()) {
            return Err(MigrationError::malformed(format!(
                "{label} id and optional name must be strings"
            )));
        }
    }
    let mut stream = Map::new();
    stream.insert("type".to_string(), Value::from(row_type));
    stream.insert("time0".to_string(), Value::from(time0));
    stream.insert("index".to_string(), Value::from(index));
    stream.insert(
        "dt".to_string(),
        data.get("dt").cloned().unwrap_or(Value::Null),
    );
    if is_tool {
        stream.insert(
            "id".to_string(),
            data.get("id").cloned().unwrap_or(Value::Null),
        );
        if let Some(name) = data.get("name") {
            stream.insert("name".to_string(), name.clone());
        }
    }
    stream.insert(
        payload_key.to_string(),
        data.get(payload_key).cloned().unwrap_or(Value::Null),
    );
    let event_count = payload.len() as u64;
    Ok(Item::Run(PackedRun {
        first_seq: seq0,
        event_count,
        turn,
        step,
        last_seq: seq0 + event_count - 1,
        last_time,
        stream: Value::Object(stream),
    }))
}

/// Decodes the event rows of a v0/v1 physical log.
fn decode_v01_rows(rows: Vec<Map<String, Value>>) -> Result<Vec<Item>, MigrationError> {
    let mut items = Vec::new();
    let mut cursor = 0u64;
    for (row_index, row) in rows.into_iter().enumerate() {
        let row_type = row.get("type").and_then(Value::as_str).unwrap_or("");
        let item = if PACKED_TAGS.contains(&row_type) {
            decode_packed_run(row, cursor, row_index)?
        } else {
            decode_v01_event(row, cursor, row_index)?
        };
        cursor += match &item {
            Item::Event(_) => 1,
            Item::Run(run) => run.event_count,
        };
        items.push(item);
    }
    Ok(items)
}

/// TS `assertV3StructuralRow` + `assertV3EventAdmission` (row-level v3
/// admission, applied before envelope decoding like the v3 codec does).
fn assert_v3_row_admission(row: &Map<String, Value>) -> Result<(), MigrationError> {
    let row_type = row.get("type").and_then(Value::as_str).unwrap_or("");
    if (row_type == "tool/code-dispatch-start" || row_type == "tool/code-dispatch")
        && row.get("ignorable") != Some(&Value::Bool(true))
    {
        return Err(MigrationError::unsupported(format!(
            "format v3 contains unknown event type {row_type:?} at seq {}",
            row.get("seq").cloned().unwrap_or(Value::Null)
        )));
    }
    match row_type {
        "request/header" => {
            let data = event_data(row, "request/header data")?;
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
        "system/message" => {
            let data = event_data(row, "system/message data")?;
            check_keys(
                data,
                &["turn", "step", "message"],
                &[],
                "system/message data",
            )?;
            for key in ["turn", "step"] {
                if required_count(data, key, "system/message data")? == 0 {
                    return Err(MigrationError::malformed(format!(
                        "system/message {key} must be positive"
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
            if source.get("kind") != Some(&Value::from("plugin"))
                || plugin.is_none_or(str::is_empty)
            {
                return Err(MigrationError::malformed(
                    "system message requires plugin source",
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Decodes one v2/v3/v4 event row (the shared framing of the TS v2 codec).
/// `version` selects the row-level admissions of the owning codec.
fn decode_v234_event(
    mut row: Map<String, Value>,
    cursor: u64,
    row_index: usize,
    version: u64,
) -> Result<Item, MigrationError> {
    let label = format!("released v{version} row {row_index}");
    if version == 3 {
        assert_v3_row_admission(&row)?;
    }
    restore_coordinates(&mut row, cursor, &label)?;
    check_keys(
        &row,
        &["type", "seq", "time", "data"],
        &["ignorable", "sourceEventSeqs", "surfaceOp"],
        &label,
    )?;
    event_type(&row, &label)?;
    if let Some(ignorable) = row.get("ignorable")
        && ignorable != &Value::Bool(true)
    {
        return Err(MigrationError::malformed(format!(
            "{label} ignorable must be true when present"
        )));
    }
    if let Some(sources) = row.get("sourceEventSeqs") {
        let decoded = decode_seq_ranges_v2(sources, cursor)?;
        row.insert(
            "sourceEventSeqs".to_string(),
            Value::Array(decoded.into_iter().map(Value::from).collect()),
        );
    }
    Ok(Item::Event(row))
}

/// Decodes the event rows of a v2/v3/v4 physical log and tracks the inherited
/// end-seed marker (TS v2 codec `createDecoder`).
fn decode_v234_rows(
    rows: Vec<Map<String, Value>>,
    version: u64,
    is_seeded: bool,
) -> Result<(Vec<Item>, u64), MigrationError> {
    let mut items = Vec::new();
    let mut inherited_marker: Option<u64> = None;
    for (row_index, row) in rows.into_iter().enumerate() {
        let item = decode_v234_event(row, row_index as u64, row_index, version)?;
        if let Item::Event(event) = &item {
            if event.get("type").and_then(Value::as_str) == Some("session/end-seed")
                && event
                    .get("data")
                    .and_then(Value::as_object)
                    .and_then(|data| data.get("inherited"))
                    == Some(&Value::Bool(true))
            {
                inherited_marker = Some(row_index as u64);
            }
        }
        items.push(item);
    }
    if is_seeded && inherited_marker.is_none() {
        return Err(MigrationError::malformed(format!(
            "released v{version} seeded Session lacks an inherited end-seed marker"
        )));
    }
    if !is_seeded && inherited_marker.is_some() {
        return Err(MigrationError::malformed(format!(
            "released v{version} unseeded Session contains an inherited end-seed marker"
        )));
    }
    Ok((items, inherited_marker.unwrap_or(0)))
}

// ---------------------------------------------------------------------------
// Physical header decoding
// ---------------------------------------------------------------------------

/// Validates the logical header shared by all released generations (TS
/// `assertReleasedSessionFormatHeader` / `assertReleasedV2Header` /
/// `assertReleasedV3Header` / `assertReleasedV4Header`, minus the
/// `isAbsolute(cwd)` check — the golden corpus uses `{{cwd}}` placeholders).
pub(crate) fn check_logical_header(
    header: &Map<String, Value>,
    version: u64,
    allow_side_origin: bool,
) -> Result<(), MigrationError> {
    let label = format!("format v{version} header");
    check_keys(
        header,
        &["version", "id", "createdAt", "isSeeded", "delegationDepth"],
        &["cwd", "parentSession", "origin", "agentPreset"],
        &label,
    )?;
    if header.get("version") != Some(&Value::from(version)) {
        return Err(MigrationError::malformed(format!(
            "expected format v{version} header"
        )));
    }
    if !header.get("id").is_some_and(Value::is_string) {
        return Err(MigrationError::malformed(format!(
            "{label} id must be a string"
        )));
    }
    required_count(header, "createdAt", &label)?;
    required_count(header, "delegationDepth", &label)?;
    if !header.get("isSeeded").is_some_and(Value::is_boolean) {
        return Err(MigrationError::malformed(format!(
            "{label} isSeeded must be a boolean"
        )));
    }
    for key in ["cwd", "parentSession", "agentPreset"] {
        if let Some(value) = header.get(key)
            && !value.is_string()
        {
            return Err(MigrationError::malformed(format!(
                "{label} {key} must be a string"
            )));
        }
    }
    match header.get("origin").and_then(Value::as_str) {
        None | Some("subagent") => {}
        Some("side") if allow_side_origin => {}
        _ => {
            return Err(MigrationError::malformed(format!(
                "{label} origin must be \"subagent\"{}",
                if allow_side_origin {
                    " or \"side\""
                } else {
                    ""
                }
            )));
        }
    }
    Ok(())
}

/// Decodes one v0/v1 physical header into the logical header plus the
/// inherited prefix length (TS `decodePhysicalHeader` of the v0/v1 codec).
fn decode_header_v01(
    header: &Map<String, Value>,
    version: u64,
) -> Result<(Map<String, Value>, u64), MigrationError> {
    let label = format!("released v{version} physical header");
    check_keys(
        header,
        &["type", "version", "id", "createdAt", "delegationDepth"],
        &[
            "cwd",
            "parentSession",
            "seedLength",
            "origin",
            "agentPreset",
        ],
        &label,
    )?;
    if header.get("type") != Some(&Value::from("session"))
        || header.get("version") != Some(&Value::from(version))
    {
        return Err(MigrationError::malformed(format!(
            "expected released v{version} physical Session header"
        )));
    }
    if !header.get("id").is_some_and(Value::is_string) {
        return Err(MigrationError::malformed(format!(
            "released v{version} header id must be a string"
        )));
    }
    required_count(header, "createdAt", &label)?;
    required_count(header, "delegationDepth", &label)?;
    let seed_length = match header.get("seedLength") {
        None => None,
        Some(value) => Some(count(value, &format!("{label} seedLength"))?),
    };
    for key in ["cwd", "parentSession", "agentPreset"] {
        if let Some(value) = header.get(key)
            && !value.is_string()
        {
            return Err(MigrationError::malformed(format!(
                "released v{version} header {key} must be a string"
            )));
        }
    }
    match header.get("origin") {
        None => {}
        Some(value) if value == &Value::from("subagent") => {}
        _ => {
            return Err(MigrationError::malformed(format!(
                "released v{version} header origin must be \"subagent\""
            )));
        }
    }
    let mut logical = Map::new();
    logical.insert("version".to_string(), Value::from(version));
    logical.insert(
        "id".to_string(),
        header.get("id").cloned().unwrap_or(Value::Null),
    );
    logical.insert(
        "createdAt".to_string(),
        header.get("createdAt").cloned().unwrap_or(Value::Null),
    );
    for key in ["cwd", "parentSession"] {
        if let Some(value) = header.get(key) {
            logical.insert(key.to_string(), value.clone());
        }
    }
    logical.insert("isSeeded".to_string(), Value::from(seed_length.is_some()));
    if let Some(value) = header.get("origin") {
        logical.insert("origin".to_string(), value.clone());
    }
    logical.insert(
        "delegationDepth".to_string(),
        header
            .get("delegationDepth")
            .cloned()
            .unwrap_or(Value::Null),
    );
    if let Some(value) = header.get("agentPreset") {
        logical.insert("agentPreset".to_string(), value.clone());
    }
    check_logical_header(&logical, version, false)?;
    Ok((logical, seed_length.unwrap_or(0)))
}

/// Decodes one v2/v3/v4 physical header into the logical header (TS
/// `decodePhysicalHeader` of the v2 codec, with the v4 `side` origin split of
/// the v4 codec).
fn decode_header_v234(
    header: &Map<String, Value>,
    version: u64,
) -> Result<Map<String, Value>, MigrationError> {
    let label = format!("released v{version} physical header");
    check_keys(
        header,
        &[
            "type",
            "version",
            "id",
            "createdAt",
            "isSeeded",
            "delegationDepth",
        ],
        &["cwd", "parentSession", "origin", "agentPreset"],
        &label,
    )?;
    if header.get("type") != Some(&Value::from("session"))
        || header.get("version") != Some(&Value::from(version))
    {
        return Err(MigrationError::malformed(format!(
            "expected released v{version} physical Session header"
        )));
    }
    if !header.get("id").is_some_and(Value::is_string) {
        return Err(MigrationError::malformed(format!(
            "released v{version} header id must be a string"
        )));
    }
    required_count(header, "createdAt", &label)?;
    required_count(header, "delegationDepth", &label)?;
    if !header.get("isSeeded").is_some_and(Value::is_boolean) {
        return Err(MigrationError::malformed(format!(
            "released v{version} header isSeeded must be boolean"
        )));
    }
    for key in ["cwd", "parentSession", "agentPreset"] {
        if let Some(value) = header.get(key)
            && !value.is_string()
        {
            return Err(MigrationError::malformed(format!(
                "released v{version} header {key} must be a string"
            )));
        }
    }
    match header.get("origin").and_then(Value::as_str) {
        None | Some("subagent") => {}
        Some("side") if version == 4 => {}
        _ => {
            return Err(MigrationError::malformed(format!(
                "released v{version} header origin must be \"subagent\""
            )));
        }
    }
    let mut logical = header.clone();
    logical.remove("type");
    check_logical_header(&logical, version, version == 4)?;
    Ok(logical)
}

// ---------------------------------------------------------------------------
// Migration chain driver (TS `CompiledSessionFormatMigrationStream`)
// ---------------------------------------------------------------------------

/// One adjacent migration stage.
pub(crate) trait Stage {
    /// Migration name used in diagnostics (the TS package name suffix).
    fn name(&self) -> &'static str;
    /// The predeclared inherited cut (TS `headerInheritedEventCount`), checked
    /// against the computed cut at `finish`.
    fn predeclared_cut(&self) -> Option<u64>;
    fn transform_event(&mut self, event: Map<String, Value>) -> Result<Vec<Item>, MigrationError>;
    fn transform_run(&mut self, run: PackedRun) -> Result<Vec<Item>, MigrationError>;
    /// Returns the events emitted at the end of the source and the computed
    /// target inherited cut.
    fn finish(&mut self) -> Result<(Vec<Item>, u64), MigrationError>;
}

fn feed_item(
    stages: &mut [Box<dyn Stage>],
    item: Item,
    output: &mut Vec<Map<String, Value>>,
) -> Result<(), MigrationError> {
    let mut current = vec![item];
    for stage in stages.iter_mut() {
        let mut next = Vec::new();
        for item in current {
            match item {
                Item::Event(event) => next.extend(stage.transform_event(event)?),
                Item::Run(run) => next.extend(stage.transform_run(run)?),
            }
        }
        current = next;
    }
    for item in current {
        match item {
            Item::Event(event) => output.push(event),
            // No stage past v1→v2 may see a packed run; the chain consumes it.
            Item::Run(_) => {
                return Err(MigrationError::malformed(
                    "packed assistant chunk run escaped the v1-to-v2 stage",
                ));
            }
        }
    }
    Ok(())
}

/// Runs the adjacent migration chain from `from_version` to v4 (TS
/// The migrated chain result: the v4 logical header, the inherited cut and
/// the dense v4 event rows.
type MigratedChain = (Map<String, Value>, u64, Vec<Map<String, Value>>);

/// Run the adjacent chain over a decoded log (TS
/// `createSessionFormatChain(...).createStream` + `finish`).
///
/// `source_header` is the decoded logical header (without `type`),
/// `source_cut` the inherited prefix length of the source, `items` the dense
/// decoded rows and `children` the v3→v4 catalog evidence (empty when the
/// session has no known subagent children).
pub(crate) fn run_migration_chain(
    from_version: u64,
    source_header: Map<String, Value>,
    source_cut: u64,
    items: Vec<Item>,
    children: &[Value],
) -> Result<MigratedChain, MigrationError> {
    // Build the plan and advance the header through every edge first, exactly
    // like `createStream` constructs stages with already-advanced headers.
    let mut headers: Vec<Map<String, Value>> = vec![source_header];
    for version in from_version..CURRENT_FORMAT_VERSION {
        let previous = headers
            .last()
            .ok_or_else(|| MigrationError::malformed("migration chain lacks a source header"))?;
        let target = match version {
            0 => v0_to_v1::migrate_header(previous),
            1 => v1_to_v2::migrate_header(previous),
            2 => v2_to_v3::migrate_header(previous),
            _ => v3_to_v4::migrate_header(previous),
        }?;
        headers.push(target);
    }
    let mut inherited: Option<u64> = Some(source_cut);
    let mut stages: Vec<Box<dyn Stage>> = Vec::new();
    for (offset, version) in (from_version..CURRENT_FORMAT_VERSION).enumerate() {
        // Each stage receives the source header of its own edge (TS
        // `SessionFormatMigrationStageInput.sourceHeader`); the seed and
        // identity fields stages read are invariant across the version bump.
        let stage: Box<dyn Stage> = match version {
            0 => Box::new(v0_to_v1::StageV0ToV1::new(&headers[offset], inherited)?),
            // TS `sourceKind === 'decoded'` only for the first stage of the chain.
            1 => Box::new(v1_to_v2::StageV1ToV2::new(
                &headers[offset],
                inherited,
                offset == 0,
            )?),
            2 => Box::new(v2_to_v3::StageV2ToV3::new(&headers[offset], inherited)?),
            _ => Box::new(v3_to_v4::StageV3ToV4::new(
                &headers[offset],
                inherited,
                children,
            )?),
        };
        inherited = stage.predeclared_cut();
        stages.push(stage);
    }
    let mut output = Vec::new();
    for item in items {
        feed_item(&mut stages, item, &mut output)?;
    }
    // Finish cascade: each stage's trailing events flow through the remaining
    // stages, and each stage's computed cut is checked against its declaration.
    let mut cut = Some(source_cut);
    for index in 0..stages.len() {
        let (emitted, computed) = stages[index].finish()?;
        if let Some(predeclared) = stages[index].predeclared_cut()
            && predeclared != computed
        {
            return Err(MigrationError::malformed(format!(
                "{} changed its predeclared inherited cut",
                stages[index].name()
            )));
        }
        cut = Some(computed);
        for item in emitted {
            feed_item(&mut stages[index + 1..], item, &mut output)?;
        }
    }
    let header = headers
        .pop()
        .ok_or_else(|| MigrationError::malformed("migration chain lost its target header"))?;
    let cut = cut.ok_or_else(|| MigrationError::malformed("migration chain lost its cut"))?;
    Ok((header, cut, output))
}

// ---------------------------------------------------------------------------
// load_jsonl_log
// ---------------------------------------------------------------------------

fn corruption(message: impl Into<String>) -> SessionError {
    SessionError::Corruption(message.into())
}

/// Header-only read used by store `stat`/`list` snapshots: decode the physical
/// header of any released generation into its current typed form, with the
/// source format version alongside (TS `currentHeader` of the JSONL backend).
///
/// The header is normalized exactly the way [`load_jsonl_log`] decodes it, but
/// no event rows are consumed here.
pub(crate) fn snapshot_header(line: &str) -> Result<(SessionHeader, u64), SessionError> {
    let value: Value =
        serde_json::from_str(line).map_err(|_| corruption("header line is not valid JSON"))?;
    let header_object = value
        .as_object()
        .ok_or_else(|| corruption("first line is not a JSON object"))?;
    if header_object.contains_key("sandboxMode") || header_object.contains_key("approvalPolicy") {
        return Err(corruption(
            "session header uses retired policy baseline fields",
        ));
    }
    let version = header_object
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| corruption("first line is not a session header"))?;
    if version > CURRENT_FORMAT_VERSION {
        let id_text = header_object
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("?");
        return Err(SessionError::FormatUnsupported(format!(
            "session \"{id_text}\" uses log format v{version}, but this harness reads only \
             v{CURRENT_FORMAT_VERSION}: the log was written by a newer harness — upgrade the \
             harness to open it"
        )));
    }
    let mut logical = match version {
        0 | 1 => decode_header_v01(header_object, version)?.0,
        _ => decode_header_v234(header_object, version)?,
    };
    logical.insert("type".to_string(), Value::from("session"));
    let header: SessionHeader = serde_json::from_value(Value::Object(logical))
        .map_err(|error| corruption(format!("first line is not a session header: {error}")))?;
    Ok((header, version))
}

/// Historical discovery for a child's direct parent, before applying the
/// parent-dependent catalog migration. Use the same physical codecs as the
/// regular loader and ignore descriptors inherited through the fork cut.
pub(crate) fn import_child_fact(
    bytes: &[u8],
    header: &SessionHeader,
    version: u64,
) -> Result<Value, SessionError> {
    let header_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(|| corruption("empty or header-less session log"))?;
    let (rows, _) = physical_rows(&bytes[header_end + 1..])?;
    let (items, cut) = match version {
        0 | 1 => {
            let physical: Map<String, Value> = serde_json::from_slice(&bytes[..header_end])
                .map_err(|_| corruption("header line is not a JSON object"))?;
            let (_, cut) = decode_header_v01(&physical, version)?;
            (decode_v01_rows(rows)?, cut)
        }
        _ => decode_v234_rows(rows, version, header.is_seeded)?,
    };
    let mut count = 0;
    let mut descriptor = Value::Null;
    for item in items {
        if let Item::Event(event) = item
            && event_type(&event, "historical child event")? == "subagent/descriptor"
            && event_seq(&event)? >= cut
        {
            count += 1;
            if count == 1 {
                descriptor = event.get("data").cloned().unwrap_or(Value::Null);
            }
        }
    }
    Ok(serde_json::json!({
        "childId": header.id,
        "childCreatedAt": header.created_at,
        "descriptorCount": count,
        "descriptor": descriptor,
    }))
}

/// Decode complete JSONL body rows and return the end of the committed prefix.
fn physical_rows(body: &[u8]) -> Result<(Vec<Map<String, Value>>, usize), SessionError> {
    let mut rows = Vec::new();
    let mut cursor = 0usize;
    while cursor < body.len() {
        let rest = &body[cursor..];
        let Some(newline) = rest.iter().position(|byte| *byte == b'\n') else {
            break;
        };
        let value: Value = serde_json::from_slice(&rest[..newline]).map_err(|_| {
            corruption(format!(
                "unparsable committed event at line {}",
                rows.len() + 1
            ))
        })?;
        let Value::Object(row) = value else {
            return Err(corruption("event row is not a JSON object"));
        };
        rows.push(row);
        cursor += newline + 1;
    }
    Ok((rows, cursor))
}

/// Reads one session log of any released format version and returns its
/// current (v4) typed form.
///
/// - v4 logs are validated and adopted directly;
/// - v0–v3 logs run through the migration chain (strict mode: the recoverable
///   tail-trimming mode of the TS scanner is not ported — only a torn final
///   line without a trailing newline is dropped);
/// - `children` supplies the historical child evidence the v3→v4 catalog
///   completion needs (pass an empty slice for a session without known
///   children; [`crate::jsonl::JsonlStore`] opens legacy logs this way).
///
/// A header version newer than v4 is refused as "written by a newer harness".
pub fn load_jsonl_log(bytes: &[u8], children: &[Value]) -> Result<StoredLog, SessionError> {
    let header_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(|| corruption("empty or header-less session log"))?;
    let header_value: Value = serde_json::from_slice(&bytes[..header_end])
        .map_err(|_| corruption("header line is not valid JSON"))?;
    let header_object = header_value
        .as_object()
        .ok_or_else(|| corruption("first line is not a JSON object"))?;
    if header_object.contains_key("sandboxMode") || header_object.contains_key("approvalPolicy") {
        return Err(corruption(
            "session header uses retired policy baseline fields",
        ));
    }
    let id_text = header_object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let version = match header_object.get("version") {
        Some(value) => value
            .as_u64()
            .ok_or_else(|| corruption("first line is not a session header"))?,
        None => return Err(corruption("first line is not a session header")),
    };
    if version > CURRENT_FORMAT_VERSION {
        return Err(SessionError::FormatUnsupported(format!(
            "session \"{id_text}\" uses log format v{version}, but this harness reads only \
             v{CURRENT_FORMAT_VERSION}: the log was written by a newer harness — upgrade the \
             harness to open it"
        )));
    }

    // Split the body into complete lines; a fragment without a trailing
    // newline is a torn tail and never joins the committed prefix.
    let (rows, committed_body) = physical_rows(&bytes[header_end + 1..])?;
    let committed = (header_end + 1 + committed_body) as u64;

    match version {
        0 | 1 => {
            let (header, source_cut) = decode_header_v01(header_object, version)?;
            let items = decode_v01_rows(rows)?;
            let event_count: u64 = items
                .iter()
                .map(|item| match item {
                    Item::Event(_) => 1,
                    Item::Run(run) => run.event_count,
                })
                .sum();
            if source_cut > event_count {
                return Err(SessionError::Migration(MigrationError::malformed(
                    "Session inheritedEventCount exceeds its event count",
                )));
            }
            let (header, cut, events) =
                run_migration_chain(version, header, source_cut, items, children)?;
            finalize_v4(header, cut, events, bytes.len() as u64)
        }
        2 | 3 => {
            let header = decode_header_v234(header_object, version)?;
            let is_seeded = header
                .get("isSeeded")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (items, source_cut) = decode_v234_rows(rows, version, is_seeded)?;
            let (header, cut, events) =
                run_migration_chain(version, header, source_cut, items, children)?;
            finalize_v4(header, cut, events, bytes.len() as u64)
        }
        _ => {
            let header = decode_header_v234(header_object, 4)?;
            let is_seeded = header
                .get("isSeeded")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (items, cut) = decode_v234_rows(rows, 4, is_seeded)?;
            let mut events = Vec::new();
            for item in items {
                match item {
                    Item::Event(event) => events.push(event),
                    Item::Run(_) => {
                        return Err(corruption("format v4 log contains a packed row"));
                    }
                }
            }
            finalize_v4(header, cut, events, committed)
        }
    }
}

/// Shared final gate: every output record of a migration (or every row of a
/// v4 read) is adopted into the typed v4 model, with dense seqs.
fn finalize_v4(
    mut header: Map<String, Value>,
    inherited_event_count: u64,
    events: Vec<Map<String, Value>>,
    committed_bytes: u64,
) -> Result<StoredLog, SessionError> {
    header.insert("type".to_string(), Value::from("session"));
    let header: SessionHeader = serde_json::from_value(Value::Object(header))
        .map_err(|error| corruption(format!("first line is not a session header: {error}")))?;
    if !header.is_seeded && inherited_event_count != 0 {
        return Err(corruption(
            "unseeded format v4 Session has inherited events",
        ));
    }
    let id = header.id.clone();
    let mut records = Vec::with_capacity(events.len());
    for (index, event) in events.into_iter().enumerate() {
        let seq = event_seq(&event).map_err(|error| corruption(error.to_string()))?;
        if seq != index as u64 {
            return Err(corruption(format!("format v4 event {index} is not dense")));
        }
        records.push(decode_stored_record(id.as_str(), Value::Object(event))?);
    }
    Ok(StoredLog {
        header,
        inherited_event_count,
        records,
        committed_bytes,
    })
}

/// Rebuilds the physical header line of a v4 log from its typed header (TS
/// `toHeaderLine` of the JSONL backend; `inherited_event_count` only
/// cross-checks the seed contract — the marker row itself carries the cut).
pub(crate) fn header_line_value(
    header: &SessionHeader,
    inherited_event_count: u64,
) -> Result<Value, SessionError> {
    if header.is_seeded && inherited_event_count == 0 {
        // A seeded log inherits zero events only when the marker sits at seq 0;
        // that is legal, so this is not an error — kept as documentation.
    }
    if !header.is_seeded && inherited_event_count != 0 {
        return Err(SessionError::InvalidInput(
            "unseeded session header inherited event count must be 0".to_string(),
        ));
    }
    serde_json::to_value(header).map_err(|error| {
        SessionError::InvalidInput(format!(
            "session metadata must be JSON-serializable: {error}"
        ))
    })
}

/// Serializes one record to its physical JSONL line (TS `eventLine`).
/// Source references use the same physical range encoding for all events.
pub(crate) fn record_line(record: &SessionRecord) -> Result<String, SessionError> {
    let mut value = serde_json::to_value(record).map_err(|error| {
        SessionError::InvalidInput(format!("record is not serializable: {error}"))
    })?;
    let sources = match record {
        SessionRecord::Event(event) => event.source_event_seqs.as_deref(),
        SessionRecord::Extension(extension) => extension.source_event_seqs.as_deref(),
        SessionRecord::Header(_) => None,
    };
    if let Some(sources) = sources
        && let Some(object) = value.as_object_mut()
    {
        let flat: Vec<u64> = sources.iter().map(|seq| seq.0).collect();
        object.insert(
            "sourceEventSeqs".to_string(),
            Value::Array(encode_seq_ranges(&flat)),
        );
    }
    serde_json::to_string(&value)
        .map_err(|error| SessionError::InvalidInput(format!("record is not serializable: {error}")))
}

/// TS `sessionFormatLogFilename`: v0 keeps `session.jsonl`, later generations
/// carry `.vN`.
pub(crate) fn generation_log_filename(version: u64) -> String {
    if version == 0 {
        "session.jsonl".to_string()
    } else {
        format!("session.v{version}.jsonl")
    }
}

/// TS `parseSessionFormatLogFilename`: `session.jsonl` → 0, `session.vN.jsonl`
/// → N (no leading zeros, no other names).
pub(crate) fn parse_generation_log_filename(filename: &str) -> Option<u64> {
    let rest = filename.strip_prefix("session")?;
    if rest == ".jsonl" {
        return Some(0);
    }
    let version = rest.strip_prefix(".v")?.strip_suffix(".jsonl")?;
    if version.is_empty()
        || version.starts_with('0')
        || !version.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    version.parse().ok()
}
