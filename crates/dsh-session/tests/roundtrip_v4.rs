//! Round-trip of every `*.v4.jsonl` golden fixture through the JSONL backend:
//! load → create → (append) → flush → reopen → read must reproduce the typed
//! log, and the written physical lines must equal the normalized golden rows.

mod common;

use common::{
    assert_equiv, collect_files, fixtures_root, golden_rows, is_v4_file, load_fixture, temp_root,
};
use dsh_protocol::session::SessionRecord;
use dsh_session::{CreateOptions, JsonlStore, ParentSource, SessionAccess, SessionStore};

#[tokio::test]
async fn all_v4_fixtures_jsonl_backend_round_trip() {
    let mut v4 = Vec::new();
    let mut legacy = Vec::new();
    collect_files(&fixtures_root(), &mut v4, &mut legacy);
    v4.sort();
    assert_eq!(
        v4.len(),
        66,
        "expected the full v4 corpus, got {}",
        v4.len()
    );

    let mut total_records = 0_u64;
    for file in &v4 {
        let location = || format!("{}", file.display());
        let stored = load_fixture(file);
        assert_eq!(stored.header.version, 4, "{}", location());
        // Golden ids are placeholders shared across fixtures, so each fixture
        // gets its own store root.
        let root = temp_root("v4");
        let store = JsonlStore::new(&root);
        let options = if stored.header.is_seeded {
            CreateOptions {
                inherited_event_count: Some(stored.inherited_event_count),
                parent_source: Some(ParentSource {
                    session_id: stored
                        .header
                        .parent_session
                        .clone()
                        .expect("seeded fixture has parentSession"),
                    end_seq: stored.inherited_event_count,
                    events: stored.records.clone(),
                }),
            }
        } else {
            CreateOptions::default()
        };
        let handle = store
            .create(&stored.header, options)
            .await
            .unwrap_or_else(|error| panic!("{}: create failed: {error}", location()));
        assert_eq!(handle.access(), SessionAccess::Write, "{}", location());
        assert_eq!(
            handle.inherited_event_count(),
            stored.inherited_event_count,
            "{}",
            location()
        );
        if !stored.header.is_seeded {
            handle
                .append(&stored.records)
                .await
                .unwrap_or_else(|error| panic!("{}: append failed: {error}", location()));
        }
        handle.flush().await.expect("flush");
        handle.close().await.expect("close");

        // Reopen and read the whole log back.
        let read_handle = store
            .open(&stored.header.id, SessionAccess::Read)
            .await
            .expect("open read");
        let all = read_handle.read(0, None).await.expect("read all");
        assert_eq!(all.len(), stored.records.len(), "{}", location());
        assert_eq!(all, stored.records, "{}", location());
        // A mid-log slice matches the same window of the stored log.
        let start = stored.records.len().min(2);
        let end = (start + 3).min(stored.records.len());
        let slice = read_handle
            .read(start as u64, Some(3))
            .await
            .expect("read slice");
        assert_eq!(slice, stored.records[start..end], "{}", location());
        let empty = read_handle
            .read(u64::MAX, None)
            .await
            .expect("read past end");
        assert!(empty.is_empty(), "{}", location());
        read_handle.close().await.expect("close read");

        // The written physical lines must equal the normalized golden rows.
        let written = written_lines(&root);
        let (header_line, golden_rows) = golden_rows(file);
        assert_eq!(written.len(), golden_rows.len() + 1, "{}", location());
        let written_header: serde_json::Value =
            serde_json::from_str(&written[0]).expect("written header is JSON");
        let golden_header: serde_json::Value =
            serde_json::from_str(&header_line).expect("golden header is JSON");
        assert_equiv(&written_header, &golden_header, "header");
        for (index, (written_line, golden_row)) in
            written[1..].iter().zip(golden_rows.iter()).enumerate()
        {
            let written_value: serde_json::Value = serde_json::from_str(written_line)
                .unwrap_or_else(|_| {
                    panic!("{}: written line {} is not JSON", location(), index + 2)
                });
            assert_equiv(&written_value, golden_row, &format!("row {}", index + 2));
        }

        // stat reports the same header with a current-format classification.
        let snapshot = store
            .stat(&stored.header.id)
            .await
            .expect("stat")
            .expect("stat returns the created session");
        assert_eq!(snapshot.header, stored.header, "{}", location());
        assert_eq!(
            snapshot.format_status,
            Some(dsh_session::FormatStatus::Current),
            "{}",
            location()
        );
        assert!(snapshot.size_bytes.is_some(), "{}", location());
        assert!(snapshot.location.is_some(), "{}", location());
        std::fs::remove_dir_all(&root).ok();
        total_records += stored.records.len() as u64;
    }
    println!(
        "v4 JSONL round-trip: {} files, {total_records} records",
        v4.len()
    );
}

/// The one written artifact of a single-session store root, as lines.
fn written_lines(root: &std::path::Path) -> Vec<String> {
    let mut artifact = None;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("readable store root") {
            let path = entry.expect("readable entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_v4_file)
            {
                assert!(artifact.is_none(), "single-session store has one artifact");
                artifact = Some(path);
            }
        }
    }
    let artifact = artifact.expect("store root contains one artifact");
    std::fs::read_to_string(artifact)
        .expect("written artifact is readable")
        .lines()
        .map(str::to_string)
        .collect()
}

/// A seeded fixture's inherited marker must sit at the inherited count.
#[test]
fn seeded_v4_fixture_has_marker_at_inherited_count() {
    let root = fixtures_root();
    let file = root.join("sdk/subagent-mixed/session.2.v4.jsonl");
    let stored = load_fixture(&file);
    assert!(stored.header.is_seeded);
    assert!(stored.inherited_event_count > 0);
    let marker = &stored.records[stored.inherited_event_count as usize];
    let SessionRecord::Event(event) = marker else {
        panic!("inherited marker must be a core event");
    };
    assert!(
        matches!(
            event.kind,
            dsh_protocol::events::SessionEventKind::SessionEndSeed(ref data)
                if data.inherited == Some(true)
        ),
        "inherited marker at {} must be session/end-seed inherited=true",
        stored.inherited_event_count
    );
}
