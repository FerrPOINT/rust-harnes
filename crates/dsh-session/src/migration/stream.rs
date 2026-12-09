//! Compact assistant-stream records as JSON values: the incremental
//! accumulator the v1→v2 migration embeds into `assistant/attempt` events.
//!
//! Ported from `packages/llm/llm/src/assistant-stream.ts`
//! (`AssistantStreamAccumulator`, `recordLastTime`-equivalent) and the
//! `appendStreamRecord` merge of `session-format-v1-to-v2/src/migration.ts`.
//! The migration works on untyped `serde_json::Value`s, so the accumulator
//! keeps TS field names and validates at its boundary.

use serde_json::{Map, Value, json};

use super::json_util::{count, safe_integer};
use crate::error::MigrationError;

/// One compact stream record paired with the last member time (the TS
/// `MutableRecord.lastTime`, kept out of the serialized value).
pub(crate) struct TimedRecord {
    pub record: Value,
    pub last_time: i64,
}

/// The gap between two member times, when it round-trips exactly (TS
/// `safeGap`; `i64` checked arithmetic replaces the safe-integer test).
fn safe_gap(previous: i64, next: i64) -> Option<i64> {
    let gap = next.checked_sub(previous)?;
    if previous.checked_add(gap)? == next {
        Some(gap)
    } else {
        None
    }
}

/// TS `recordLastTime`: `chunk` records use their own time; packed runs
/// accumulate `dt` onto `time0`.
pub(crate) fn record_last_time(record: &Value) -> Result<i64, MigrationError> {
    let object = record
        .as_object()
        .ok_or_else(|| MigrationError::malformed("stream record must be an object"))?;
    let record_type = object.get("type").and_then(Value::as_str).unwrap_or("");
    if record_type == "chunk" {
        return safe_integer(
            object.get("time").unwrap_or(&Value::Null),
            "chunk record time",
        );
    }
    let time0 = safe_integer(
        object.get("time0").unwrap_or(&Value::Null),
        "packed record time0",
    )?;
    let dt = object
        .get("dt")
        .and_then(Value::as_array)
        .ok_or_else(|| MigrationError::malformed("packed record dt must be an array"))?;
    let mut time = time0;
    for gap in dt {
        let gap = safe_integer(gap, "packed record dt member")?;
        time = time
            .checked_add(gap)
            .ok_or_else(|| MigrationError::malformed("packed record member time overflow"))?;
    }
    Ok(time)
}

/// TS `AssistantStreamAccumulator`: compacts `assistant/chunk` events into
/// durable packed records.
#[derive(Default)]
pub(crate) struct StreamAccumulator {
    records: Vec<TimedRecord>,
}

impl StreamAccumulator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Adds one timed chunk (TS `push` minus the detached-copy return).
    pub(crate) fn push(&mut self, time: i64, chunk: &Value) -> Result<(), MigrationError> {
        let chunk_object = chunk
            .as_object()
            .ok_or_else(|| MigrationError::malformed("stream chunk must be an object"))?;
        let chunk_type = chunk_object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("");
        match chunk_type {
            "text-delta" | "reasoning-delta" => {
                let index = count(
                    chunk_object.get("index").unwrap_or(&Value::Null),
                    "chunk index",
                )?;
                let text = chunk_object
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| MigrationError::malformed("delta text must be a string"))?;
                let packed_type = if chunk_type == "text-delta" {
                    "text-chunks"
                } else {
                    "reasoning-chunks"
                };
                let merge = match self.records.last() {
                    Some(TimedRecord { record, last_time }) => {
                        let previous = record.as_object();
                        previous.is_some_and(|previous| {
                            previous.get("type").and_then(Value::as_str) == Some(packed_type)
                                && previous.get("index").and_then(Value::as_u64) == Some(index)
                        }) && safe_gap(*last_time, time).is_some()
                    }
                    None => false,
                };
                if merge {
                    let previous = self
                        .records
                        .last_mut()
                        .ok_or_else(|| MigrationError::malformed("stream records vanished"))?;
                    push_member(
                        &mut previous.record,
                        time,
                        previous.last_time,
                        "texts",
                        text,
                    )?;
                    previous.last_time = time;
                } else {
                    self.records.push(TimedRecord {
                        record: json!({
                            "type": packed_type,
                            "time0": time,
                            "index": index,
                            "dt": [],
                            "texts": [text],
                        }),
                        last_time: time,
                    });
                }
                Ok(())
            }
            "tool-call-delta" => {
                let index = count(
                    chunk_object.get("index").unwrap_or(&Value::Null),
                    "chunk index",
                )?;
                let id = chunk_object
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        MigrationError::malformed("tool-call-delta id must be a string")
                    })?;
                let name = chunk_object.get("name");
                if let Some(name) = name
                    && !name.is_string()
                {
                    return Err(MigrationError::malformed(
                        "tool-call-delta name must be a string",
                    ));
                }
                let arguments_delta = chunk_object
                    .get("argumentsDelta")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        MigrationError::malformed("tool-call-delta argumentsDelta must be a string")
                    })?;
                // An empty id or an explicitly empty name keeps the chunk raw.
                if id.is_empty() || name.and_then(Value::as_str) == Some("") {
                    self.records.push(TimedRecord {
                        record: json!({ "type": "chunk", "time": time, "chunk": chunk }),
                        last_time: time,
                    });
                    return Ok(());
                }
                let merge = match self.records.last() {
                    Some(TimedRecord { record, last_time }) => {
                        let previous = record.as_object();
                        previous.is_some_and(|previous| {
                            previous.get("type").and_then(Value::as_str) == Some("tool-call-chunks")
                                && previous.get("index").and_then(Value::as_u64) == Some(index)
                                && previous.get("id").and_then(Value::as_str) == Some(id)
                                && previous.contains_key("name")
                                    == chunk_object.contains_key("name")
                                && previous.get("name") == chunk_object.get("name")
                        }) && safe_gap(*last_time, time).is_some()
                    }
                    None => false,
                };
                if merge {
                    let previous = self
                        .records
                        .last_mut()
                        .ok_or_else(|| MigrationError::malformed("stream records vanished"))?;
                    push_member(
                        &mut previous.record,
                        time,
                        previous.last_time,
                        "args",
                        arguments_delta,
                    )?;
                    previous.last_time = time;
                } else {
                    let mut record = Map::new();
                    record.insert("type".to_string(), json!("tool-call-chunks"));
                    record.insert("time0".to_string(), json!(time));
                    record.insert("index".to_string(), json!(index));
                    record.insert("dt".to_string(), json!([]));
                    record.insert("id".to_string(), json!(id));
                    if let Some(name) = name {
                        record.insert("name".to_string(), name.clone());
                    }
                    record.insert("args".to_string(), json!([arguments_delta]));
                    self.records.push(TimedRecord {
                        record: Value::Object(record),
                        last_time: time,
                    });
                }
                Ok(())
            }
            "block-start" | "block-end" | "usage" | "finish" => {
                self.records.push(TimedRecord {
                    record: json!({ "type": "chunk", "time": time, "chunk": chunk }),
                    last_time: time,
                });
                Ok(())
            }
            other => Err(MigrationError::malformed(format!(
                "unsupported assistant stream chunk {other:?}"
            ))),
        }
    }

    /// TS `snapshot`: the compact records without their private last times.
    pub(crate) fn snapshot(&self) -> Vec<Value> {
        self.records
            .iter()
            .map(|entry| entry.record.clone())
            .collect()
    }
}

/// Appends one member to a packed record during a merge: pushes the gap onto
/// `dt` and the member onto `field`.
fn push_member(
    record: &mut Value,
    time: i64,
    last_time: i64,
    field: &str,
    member: &str,
) -> Result<(), MigrationError> {
    let gap = safe_gap(last_time, time)
        .ok_or_else(|| MigrationError::malformed("stream member time gap is not exact"))?;
    let object = record
        .as_object_mut()
        .ok_or_else(|| MigrationError::malformed("packed record must be an object"))?;
    let dt = object
        .get_mut("dt")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| MigrationError::malformed("packed record dt must be an array"))?;
    dt.push(json!(gap));
    let members = object
        .get_mut(field)
        .and_then(Value::as_array_mut)
        .ok_or_else(|| MigrationError::malformed("packed record members must be an array"))?;
    members.push(json!(member));
    Ok(())
}

/// TS `appendStreamRecord` of the v1→v2 migration: appends one packed run to
/// a group's stream, merging with the last packed record of the same shape.
pub(crate) fn append_stream_record(
    stream: &mut Vec<TimedRecord>,
    record: Value,
    last_time: i64,
) -> Result<(), MigrationError> {
    let source_type = record.get("type").and_then(Value::as_str).unwrap_or("");
    let merge = match stream.last() {
        Some(previous) if source_type != "chunk" => {
            let previous_record = previous.record.as_object();
            let source = record.as_object();
            match (previous_record, source) {
                (Some(previous_record), Some(source)) => {
                    previous_record.get("type").and_then(Value::as_str) == Some(source_type)
                        && previous_record.get("index") == source.get("index")
                        && safe_gap(
                            previous.last_time,
                            safe_integer(
                                source.get("time0").unwrap_or(&Value::Null),
                                "packed record time0",
                            )?,
                        )
                        .is_some()
                        && (source_type != "tool-call-chunks"
                            || (previous_record.get("id") == source.get("id")
                                && previous_record.get("name") == source.get("name")))
                }
                _ => false,
            }
        }
        _ => false,
    };
    if !merge {
        stream.push(TimedRecord { record, last_time });
        return Ok(());
    }
    let previous = stream
        .last_mut()
        .ok_or_else(|| MigrationError::malformed("stream records vanished"))?;
    let gap = safe_gap(
        previous.last_time,
        safe_integer(
            record.get("time0").unwrap_or(&Value::Null),
            "packed record time0",
        )?,
    )
    .ok_or_else(|| MigrationError::malformed("stream record gap is not exact"))?;
    let field = if source_type == "tool-call-chunks" {
        "args"
    } else {
        "texts"
    };
    let previous_record = previous
        .record
        .as_object_mut()
        .ok_or_else(|| MigrationError::malformed("packed record must be an object"))?;
    previous_record
        .get_mut("dt")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| MigrationError::malformed("packed record dt must be an array"))?
        .push(json!(gap));
    let source = record
        .as_object()
        .ok_or_else(|| MigrationError::malformed("packed record must be an object"))?;
    let source_dt = source
        .get("dt")
        .and_then(Value::as_array)
        .ok_or_else(|| MigrationError::malformed("packed record dt must be an array"))?
        .clone();
    let source_members = source
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| MigrationError::malformed("packed record members must be an array"))?
        .clone();
    previous_record
        .get_mut("dt")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| MigrationError::malformed("packed record dt must be an array"))?
        .extend(source_dt);
    previous_record
        .get_mut(field)
        .and_then(Value::as_array_mut)
        .ok_or_else(|| MigrationError::malformed("packed record members must be an array"))?
        .extend(source_members);
    previous.last_time = last_time;
    Ok(())
}
