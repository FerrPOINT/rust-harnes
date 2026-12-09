//! Shared fixture helpers for the dsh-session integration tests.
//!
//! Golden rows are normalized (`contracts/NORMALIZATION.md`): event rows
//! carry no `seq`/`time` (restored as line-index-minus-one and `0`), and
//! `request/header` `data.header.tools` may be a `{{tools}}` placeholder or a
//! bare list of tool names (both normalized to `[]`). The header row is not
//! normalized.

// Every integration test compiles this module independently; each test uses
// only the helpers it needs.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use serde_json::Value;

/// The repository's golden fixtures directory.
pub fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .expect("fixtures directory must exist")
}

/// Whether one filename is a current-generation (v4) golden log.
pub fn is_v4_file(name: &str) -> bool {
    name.starts_with("session") && name.ends_with(".v4.jsonl")
}

/// Whether one filename is a historical-generation golden log (v0–v3), the
/// collector of `fixtures/INDEX.md`.
pub fn is_legacy_file(name: &str) -> bool {
    name.starts_with("session")
        && name.ends_with(".jsonl")
        && !name.contains(".v4.")
        && !name.contains(".expected.")
}

/// Collect every golden log under `dir` into `v4` and `legacy`.
pub fn collect_files(dir: &Path, v4: &mut Vec<PathBuf>, legacy: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("readable fixtures directory") {
        let path = entry.expect("readable directory entry").path();
        if path.is_dir() {
            collect_files(&path, v4, legacy);
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_v4_file(name) {
            v4.push(path);
        } else if is_legacy_file(name) {
            legacy.push(path);
        }
    }
}

/// Applies the `contracts/NORMALIZATION.md` substitutions to one event or
/// plugin row (the header row is not normalized).
pub fn normalize_row(value: &mut Value, seq: u64) {
    {
        let object = value.as_object_mut().expect("row is an object");
        object.entry("seq").or_insert_with(|| seq.into());
        object.entry("time").or_insert_with(|| 0.into());
    }
    denormalize_row(value);
}

/// Reverses the fixture-only placeholder substitutions without touching
/// coordinates: `request/header` `data.header.tools` may be a `{{tools}}`
/// placeholder or a bare list of tool names, both restored to a real `[]`.
/// The decoder restores `seq`/`time` itself, and packed rows must not gain a
/// `seq` member.
pub fn denormalize_row(value: &mut Value) {
    if value.get("type").and_then(Value::as_str) == Some("request/header")
        && let Some(tools) = value.pointer_mut("/data/header/tools")
    {
        let is_placeholder = matches!(tools, Value::String(_));
        let is_name_list =
            matches!(tools, Value::Array(items) if items.iter().all(Value::is_string));
        if is_placeholder || is_name_list {
            *tools = Value::Array(Vec::new());
        }
    }
}

/// Structural JSON equality with number-representation tolerance (`1` from a
/// golden row equals `1.0` re-serialized from an `f64` field).
pub fn assert_equiv(actual: &Value, expected: &Value, path: &str) {
    match (actual, expected) {
        (Value::Number(a), Value::Number(e)) => match (a.as_f64(), e.as_f64()) {
            (Some(a), Some(e)) if a == e => {}
            _ => panic!("number mismatch at {path}: {a} != {e}"),
        },
        (Value::Array(a), Value::Array(e)) => {
            assert_eq!(a.len(), e.len(), "array length mismatch at {path}");
            for (index, (a, e)) in a.iter().zip(e.iter()).enumerate() {
                assert_equiv(a, e, &format!("{path}[{index}]"));
            }
        }
        (Value::Object(a), Value::Object(e)) => {
            assert_eq!(
                a.len(),
                e.len(),
                "object keys mismatch at {path}: {a:?} != {e:?}"
            );
            for (key, e) in e {
                let a = a
                    .get(key)
                    .unwrap_or_else(|| panic!("missing key {path}.{key}"));
                assert_equiv(a, e, &format!("{path}.{key}"));
            }
        }
        _ => assert_eq!(actual, expected, "value mismatch at {path}"),
    }
}

/// Read one golden log into its header line and normalized body rows.
pub fn golden_rows(path: &Path) -> (String, Vec<Value>) {
    let text = std::fs::read_to_string(path).expect("fixture file is readable");
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let header = lines.next().expect("fixture has a header line").to_string();
    let rows = lines
        .enumerate()
        .map(|(index, line)| {
            let mut value: Value = serde_json::from_str(line).expect("fixture row is valid JSON");
            normalize_row(&mut value, index as u64);
            value
        })
        .collect();
    (header, rows)
}

/// The fixture file's bytes with the `contracts/NORMALIZATION.md`
/// substitutions reversed: placeholders (`{{tools}}` and bare tool-name lists)
/// become real values, so the log passes the typed admission gate exactly
/// like a log written by the real harness.
pub fn normalized_bytes(path: &Path) -> Vec<u8> {
    let text = std::fs::read_to_string(path).expect("fixture file is readable");
    let mut out = String::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut value: Value = serde_json::from_str(line).expect("fixture row is valid JSON");
        denormalize_row(&mut value);
        out.push_str(&serde_json::to_string(&value).expect("row serializes"));
        out.push('\n');
    }
    out.into_bytes()
}

/// Load one golden fixture through the full migration chain (the typed gate
/// included), with the fixture normalization reversed first.
pub fn load_fixture(path: &Path) -> dsh_session::StoredLog {
    try_load_fixture(path)
        .unwrap_or_else(|error| panic!("{}: migration failed: {error}", path.display()))
}

/// [`load_fixture`] returning the refusal instead of panicking, for fixtures
/// the TS chain consciously refuses to migrate.
pub fn try_load_fixture(path: &Path) -> Result<dsh_session::StoredLog, dsh_session::SessionError> {
    let bytes = normalized_bytes(path);
    dsh_session::load_jsonl_log(&bytes, &[])
}

/// A unique temporary directory per test invocation, cleaned up by the test.
pub fn temp_root(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "dsh-session-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock works")
            .as_nanos()
    ));
    path
}
