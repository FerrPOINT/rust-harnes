//! Round-trip deserialization of every `*.v4.jsonl` golden fixture.
//!
//! Golden rows are normalized (`contracts/NORMALIZATION.md`): event rows
//! carry no `seq`/`time` (restored here as line-index-minus-one and `0`),
//! `{{...}}` strings are placeholder substitutions that need no special
//! handling (every string position accepts them), and `request/header`
//! `data.header.tools` may be a `{{tools}}` placeholder or a bare list of
//! tool names instead of `ToolSchema` objects (both normalized to `[]`).
//!
//! Each row must parse into `SessionRecord` (header / `SessionEvent` /
//! `ExtensionRecord`), self-round-trip through serialization, and preserve every
//! JSON value of the normalized input.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use dsh_protocol::events::SessionEventKind;
use dsh_protocol::session::{SessionRecord, SessionRecordError, parse_session_record};
use serde_json::Value;

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .expect("fixtures directory must exist")
}

fn collect_v4_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("readable fixtures directory") {
        let path = entry.expect("readable directory entry").path();
        if path.is_dir() {
            collect_v4_files(&path, out);
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".v4.jsonl"))
        {
            out.push(path);
        }
    }
}

/// Applies the `contracts/NORMALIZATION.md` substitutions to one event or
/// plugin row (the header row is not normalized).
fn normalize_row(value: &mut Value, seq: u64) {
    {
        let object = value.as_object_mut().expect("row is an object");
        object.entry("seq").or_insert_with(|| seq.into());
        object.entry("time").or_insert_with(|| 0.into());
    }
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
fn assert_equiv(actual: &Value, expected: &Value, path: &str) {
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

fn parse_normalized_line(line: &str, seq: u64, location: &str) -> SessionRecord {
    let mut value: Value = serde_json::from_str(line).expect("fixture line is valid JSON");
    let is_header = value.get("type").and_then(Value::as_str) == Some("session");
    if !is_header {
        normalize_row(&mut value, seq);
    }
    let normalized = serde_json::to_string(&value).expect("normalized row serializes");
    let record = parse_session_record(&normalized)
        .unwrap_or_else(|error| panic!("{location}: failed to parse: {error}\nrow: {normalized}"));

    // Self round-trip: serialize and parse again, expecting stability.
    let serialized = serde_json::to_string(&record).expect("record serializes");
    let reparsed =
        parse_session_record(&serialized).unwrap_or_else(|error| panic!("{location}: {error}"));
    assert_eq!(record, reparsed, "{location}: round-trip is not stable");

    // No data may be lost or altered relative to the normalized input.
    let serialized_value: Value = serde_json::from_str(&serialized).expect("serialized is JSON");
    assert_equiv(&serialized_value, &value, location);
    record
}

#[test]
fn all_v4_fixture_rows_round_trip() {
    let mut files = Vec::new();
    collect_v4_files(&fixtures_root(), &mut files);
    files.sort();
    assert!(
        files.len() > 50,
        "expected the full v4 corpus, got {files:?}"
    );

    let mut covered: BTreeMap<String, u64> = BTreeMap::new();
    let mut headers = 0_u64;
    let mut plugins = 0_u64;
    let mut events = 0_u64;

    for file in &files {
        let text = fs::read_to_string(file).expect("fixture file is readable");
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let location = format!("{}:{}", file.display(), index + 1);
            let record = parse_normalized_line(line, index.saturating_sub(1) as u64, &location);
            match record {
                SessionRecord::Header(_) => headers += 1,
                SessionRecord::Extension(_) => plugins += 1,
                SessionRecord::Event(_) => {
                    events += 1;
                    let value: Value = serde_json::from_str(line).expect("valid JSON");
                    let kind = value
                        .get("type")
                        .and_then(Value::as_str)
                        .expect("event row has a type")
                        .to_owned();
                    *covered.entry(kind).or_default() += 1;
                }
            }
        }
    }

    // The golden corpus does not observe these types
    // (`fixtures/COVERAGE.md`); cover them with synthetic rows per schema.
    let synthetic = [
        r#"{"type":"fleet/interaction-requested","data":{"kind":"approval","requestId":"35ebb20a-341a-4dab-a3fc-e116caabb841","prompt":"Confirm the requested action"}}"#,
        r#"{"type":"fleet/interaction-requested","data":{"kind":"question","requestId":"938192e6-97b8-4ed1-bebc-5f9a50a4aa03","questions":[{"id":"output","question":"Which format?","allowCustom":true,"multiSelect":false}]}}"#,
        r#"{"type":"fleet/interaction-closed","data":{"kind":"question","requestId":"938192e6-97b8-4ed1-bebc-5f9a50a4aa03","answered":true}}"#,
        r#"{"type":"schedule/change","data":{"version":1,"operation":"create","schedule":{"id":"s-1","kind":"after","prompt":"ping","afterSeconds":60,"scheduledAt":"2026-12-07T00:00:00Z"}}}"#,
        r#"{"type":"subagent/model-selection-policy","data":{"allowedModels":[{"provider":"deepseek-official","model":"deepseek-v4"}]}}"#,
        r#"{"type":"web/deepseek-search-llm-request","data":{"endpoint":"https://api.deepseek.com/anthropic","apiVersion":"2023-06-01","body":{"model":"deepseek-v4","max_tokens":1024,"messages":[{"role":"user","content":[{"type":"text","text":"query"}]}],"tools":[{"type":"web_search_20250305","name":"web_search","max_uses":1}],"thinking":{"type":"disabled"}}}}"#,
        r#"{"type":"working-directory/change","data":{"cwd":"{{cwd}}"}}"#,
    ];
    for sample in synthetic {
        let location = format!("synthetic: {sample}");
        let record = parse_normalized_line(sample, 0, &location);
        match record {
            SessionRecord::Event(_) => {
                let value: Value = serde_json::from_str(sample).expect("valid JSON");
                let kind = value
                    .get("type")
                    .and_then(Value::as_str)
                    .expect("event row has a type")
                    .to_owned();
                *covered.entry(kind).or_default() += 1;
            }
            _ => panic!("synthetic row must be an event: {location}"),
        }
    }

    let missing: Vec<&&str> = SessionEventKind::ALL_TYPES
        .iter()
        .filter(|kind| !covered.contains_key(**kind))
        .collect();
    assert!(
        missing.is_empty(),
        "event types not covered by the corpus: {missing:?}"
    );

    println!(
        "v4 corpus: {} files, {events} events, {headers} headers, {plugins} plugin records",
        files.len()
    );
    println!(
        "covered event types: {} of {}",
        covered.len(),
        SessionEventKind::ALL_TYPES.len()
    );
    for (kind, count) in &covered {
        println!("  {count:>5}  {kind}");
    }
    assert_eq!(
        covered.len(),
        SessionEventKind::ALL_TYPES.len(),
        "every event type must be covered"
    );
    assert_eq!(
        headers as usize,
        files.len(),
        "every file has one header row"
    );
    assert!(plugins > 0, "plugin:* records must be covered");
}

#[test]
fn journal_retains_only_explicitly_ignorable_unknown_records() {
    for kind in ["external/widget", "plugin:acme/widget"] {
        let row = serde_json::json!({
            "type": kind, "seq": 5, "time": 9, "data": {"original": [null, 12]},
            "ignorable": true, "surfaceOp": null, "sourceEventSeqs": [1, 3]
        });
        let record = parse_session_record(&row.to_string()).expect("ignorable record");
        assert!(matches!(record, SessionRecord::Extension(_)));
        assert_eq!(serde_json::to_value(record).expect("canonical record"), row);

        let mut required = row.clone();
        required
            .as_object_mut()
            .expect("event object")
            .remove("ignorable");
        assert!(matches!(
            SessionRecord::from_value(required),
            Err(SessionRecordError::UnknownRequiredType(found)) if found == kind
        ));

        let mut invalid = row;
        invalid["ignorable"] = Value::Bool(false);
        assert!(matches!(
            SessionRecord::from_value(invalid),
            Err(SessionRecordError::InvalidIgnorable)
        ));
    }
    assert!(matches!(
        parse_session_record(
            r#"{"type":"turn/start","seq":0,"time":0,"data":null,"ignorable":true}"#
        ),
        Err(SessionRecordError::InvalidRecord(_))
    ));
}
