//! Shared `serde_json::Value` helpers for the physical decoders and migration
//! stages. These mirror the TS `sessionFormatCount` / `sessionFormatSafeInteger`
//! / exact-keys helpers, with the stage name embedded by the caller.

use serde_json::{Map, Value};

use crate::error::MigrationError;

/// Requires one plain JSON object (TS `releasedV0Record` / `record`).
pub(crate) fn object<'a>(
    value: &'a Value,
    label: &str,
) -> Result<&'a Map<String, Value>, MigrationError> {
    value
        .as_object()
        .ok_or_else(|| MigrationError::malformed(format!("{label} must be an object")))
}

/// TS `sessionFormatCount`: a non-negative integer.
pub(crate) fn count(value: &Value, label: &str) -> Result<u64, MigrationError> {
    if let Some(value) = value.as_u64() {
        return Ok(value);
    }
    if let Some(value) = value.as_i64()
        && value >= 0
    {
        return Ok(value as u64);
    }
    Err(MigrationError::malformed(format!(
        "{label} must be a non-negative integer"
    )))
}

/// Reads a required [`count`] member.
pub(crate) fn required_count(
    record: &Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<u64, MigrationError> {
    let value = record
        .get(key)
        .ok_or_else(|| MigrationError::malformed(format!("{label} lacks required field {key}")))?;
    count(value, label)
}

/// TS `sessionFormatSafeInteger`: any integer (times may be negative).
pub(crate) fn safe_integer(value: &Value, label: &str) -> Result<i64, MigrationError> {
    value
        .as_i64()
        .ok_or_else(|| MigrationError::malformed(format!("{label} must be a safe integer")))
}

/// Reads a required [`safe_integer`] member.
pub(crate) fn required_safe_integer(
    record: &Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<i64, MigrationError> {
    let value = record
        .get(key)
        .ok_or_else(|| MigrationError::malformed(format!("{label} lacks required field {key}")))?;
    safe_integer(value, label)
}

/// TS `assertReleasedV0Keys` / `exactKeys` / `keys`: required members must
/// exist, and no member outside `required + optional` may exist.
pub(crate) fn check_keys(
    record: &Map<String, Value>,
    required: &[&str],
    optional: &[&str],
    label: &str,
) -> Result<(), MigrationError> {
    for key in record.keys() {
        if !required.contains(&key.as_str()) && !optional.contains(&key.as_str()) {
            return Err(MigrationError::malformed(format!(
                "{label} has unexpected member {key:?}"
            )));
        }
    }
    for key in required {
        if !record.contains_key(*key) {
            return Err(MigrationError::malformed(format!(
                "{label} lacks required member {key:?}"
            )));
        }
    }
    Ok(())
}

/// Reads the string `type` member of one event object.
pub(crate) fn event_type<'a>(
    record: &'a Map<String, Value>,
    label: &str,
) -> Result<&'a str, MigrationError> {
    record
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| MigrationError::malformed(format!("{label} type must be a string")))
}

/// Reads the `seq` member of one decoded event.
pub(crate) fn event_seq(record: &Map<String, Value>) -> Result<u64, MigrationError> {
    required_count(record, "seq", "event seq")
}

/// Reads the `time` member of one decoded event.
pub(crate) fn event_time(record: &Map<String, Value>) -> Result<i64, MigrationError> {
    required_safe_integer(record, "time", "event time")
}

/// Reads the `data` object of one event.
pub(crate) fn event_data<'a>(
    record: &'a Map<String, Value>,
    label: &str,
) -> Result<&'a Map<String, Value>, MigrationError> {
    let value = record
        .get("data")
        .ok_or_else(|| MigrationError::malformed(format!("{label} lacks required field data")))?;
    object(value, label)
}

/// JSON text form identical to `JSON.stringify` for the values migrations
/// fingerprint (no whitespace, insertion order is irrelevant for arrays).
pub(crate) fn stringify(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}
