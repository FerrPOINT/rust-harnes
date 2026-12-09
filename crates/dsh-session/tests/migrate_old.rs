//! Migration of every historical golden fixture (v0–v3) through
//! `load_jsonl_log`: the chain must yield a typed v4 log with dense seqs.
//! Different-generation files of one scenario are independent records, so the
//! test never compares a migration result against another file — the oracle
//! is the typed v4 gate itself.

mod common;

use std::collections::BTreeMap;

use common::{collect_files, fixtures_root, load_fixture, try_load_fixture};
use dsh_protocol::events::SessionEventKind;
use dsh_protocol::session::SessionRecord;
use serde_json::Value;

#[test]
fn all_legacy_fixtures_migrate_to_v4() {
    let mut v4 = Vec::new();
    let mut legacy = Vec::new();
    collect_files(&fixtures_root(), &mut v4, &mut legacy);
    legacy.sort();
    assert_eq!(legacy.len(), 89, "expected the full legacy corpus");

    let mut per_version: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    let mut total_events = 0_u64;
    let mut migrated = 0_u64;
    for file in &legacy {
        let bytes = std::fs::read(file).expect("readable fixture");
        let source_version = header_version(&bytes, file);
        let stored = match try_load_fixture(file) {
            Ok(stored) => stored,
            Err(error) => {
                // The TS chain consciously refuses a v2 log whose first surface
                // event precedes the first step (system-head chronology).
                assert_eq!(
                    file.file_name().and_then(|name| name.to_str()),
                    Some("session.v2.jsonl"),
                    "{}: unexpected refusal: {error}",
                    file.display()
                );
                assert!(
                    file.ends_with("web/schedule-catalog/session.v2.jsonl"),
                    "{}: unexpected refusal: {error}",
                    file.display()
                );
                assert!(
                    error.to_string().contains("cannot acquire a system head"),
                    "{}: unexpected refusal: {error}",
                    file.display()
                );
                println!("  expected refusal: {} ({error})", file.display());
                continue;
            }
        };
        migrated += 1;
        assert_eq!(
            stored.header.version,
            4,
            "{}: migrated log must be v4",
            file.display()
        );
        // The final gate already enforces typed records and dense seqs; the
        // seed contract is header-side.
        if !stored.header.is_seeded {
            assert_eq!(
                stored.inherited_event_count,
                0,
                "{}: unseeded migrated log has inherited events",
                file.display()
            );
        }
        let entry = per_version.entry(source_version).or_default();
        entry.0 += 1;
        entry.1 += stored.records.len() as u64;
        total_events += stored.records.len() as u64;
    }
    assert_eq!(
        migrated,
        legacy.len() as u64 - 1,
        "every legacy fixture migrates except the one expected refusal"
    );
    println!(
        "legacy migration corpus ({} files, {total_events} events):",
        legacy.len()
    );
    for (version, (files, events)) in &per_version {
        println!("  v{version}: {files} files, {events} events");
    }
    assert_eq!(
        per_version.keys().copied().collect::<Vec<_>>(),
        vec![0, 1, 2, 3],
        "the corpus covers every released historical version"
    );
}

/// Reads the header version of a fixture for the per-version report.
fn header_version(bytes: &[u8], file: &std::path::Path) -> u64 {
    let header_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .expect("fixture has a header line");
    let header: Value =
        serde_json::from_slice(&bytes[..header_end]).expect("fixture header is JSON");
    header
        .get("version")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("{}: header has no version", file.display()))
}

/// v0 with packed assistant-chunk runs: the runs must land as embedded
/// assistant records, and turn/step coordinates must survive the chain.
#[test]
fn v0_packed_chunks_migrate_to_embedded_assistant() {
    let file = fixtures_root().join("session/packed-chunks/session.jsonl");
    let stored = load_fixture(&file);
    let mut attempts = 0_u64;
    let mut messages = 0_u64;
    let mut remaining_chunks = 0_u64;
    for record in &stored.records {
        let SessionRecord::Event(event) = record else {
            continue;
        };
        match &event.kind {
            SessionEventKind::AssistantAttempt(_) => attempts += 1,
            SessionEventKind::AssistantMessage(_) => messages += 1,
            _ => {}
        }
        let value = serde_json::to_value(record).expect("record serializes");
        if value.get("type").and_then(Value::as_str) == Some("assistant/chunk") {
            remaining_chunks += 1;
        }
    }
    assert_eq!(remaining_chunks, 0, "no packed chunk may survive the chain");
    assert!(
        attempts > 0 || messages > 0,
        "packed runs must land as assistant attempts or messages"
    );
}

/// The v0→v1 turn reason normalization must produce a typed v4 `turn/end`.
#[test]
fn v0_error_finish_normalizes_turn_end_reason() {
    let file = fixtures_root().join("session/error-finish/session.jsonl");
    let stored = load_fixture(&file);
    let turn_end = stored.records.iter().find_map(|record| {
        let SessionRecord::Event(event) = record else {
            return None;
        };
        match &event.kind {
            SessionEventKind::TurnEnd(data) => Some(data),
            _ => None,
        }
    });
    let reason = turn_end
        .expect("migrated log has a turn/end")
        .reason
        .clone();
    assert!(
        matches!(reason, dsh_protocol::events::TurnEndReason::Error { .. }),
        "error finish must normalize to a typed error reason, got {reason:?}"
    );
}

/// A seeded v2 log keeps its inherited end-seed marker at the inherited count.
#[test]
fn seeded_v2_fixture_keeps_inherited_marker() {
    let file = fixtures_root().join("sdk/subagent-mixed/session.2.v2.jsonl");
    let stored = load_fixture(&file);
    assert!(stored.header.is_seeded, "seeded source stays seeded");
    assert!(stored.inherited_event_count > 0);
    let marker = &stored.records[stored.inherited_event_count as usize];
    let SessionRecord::Event(event) = marker else {
        panic!("inherited marker must be a core event");
    };
    assert!(
        matches!(
            event.kind,
            SessionEventKind::SessionEndSeed(ref data) if data.inherited == Some(true)
        ),
        "inherited marker must be session/end-seed inherited=true at {}",
        stored.inherited_event_count
    );
}

/// The only released v1 fixture must cross the chain with its coordinates
/// intact.
#[test]
fn v1_fixture_migrates() {
    let file = fixtures_root().join("session/text-turn/session.v1.jsonl");
    let stored = load_fixture(&file);
    assert_eq!(stored.header.version, 4);
    assert!(!stored.records.is_empty());
}
