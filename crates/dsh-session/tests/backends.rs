//! Behavioral coverage of the two backends (filesystem JSONL and SQLite):
//! ownership, access modes, handle lifecycle, append validation, durability,
//! torn-tail recovery, legacy-generation publishing and the SQLite guards
//! (append-only triggers, application id, schema version).

mod common;

use common::temp_root;
use dsh_protocol::events::SessionEvent;
use dsh_protocol::ids::{SessionSeq, TimestampMs};
use dsh_protocol::session::{PluginRecord, SessionHeader, SessionRecord};
use dsh_session::{
    CreateOptions, FormatStatus, JsonlStore, SessionAccess, SessionError, SessionStore, SqliteStore,
};
use serde_json::{Value, json};

/// A v4 header for synthetic sessions.
fn header(id: &str, cwd: Option<&str>) -> SessionHeader {
    let mut value = json!({
        "type": "session",
        "version": 4,
        "id": id,
        "createdAt": 1_700_000_000_000i64,
        "isSeeded": false,
        "delegationDepth": 0,
    });
    if let Some(cwd) = cwd {
        value["cwd"] = json!(cwd);
    }
    serde_json::from_value(value).expect("test header must deserialize")
}

/// One typed event wrapped as a session record.
fn event_record(seq: u64, time: i64, kind: &str, data: Value) -> SessionRecord {
    let value = json!({"seq": seq, "time": time, "type": kind, "data": data});
    let event: SessionEvent = serde_json::from_value(value)
        .unwrap_or_else(|error| panic!("{kind} event must deserialize: {error}"));
    SessionRecord::Event(Box::new(event))
}

fn turn_start(seq: u64) -> SessionRecord {
    event_record(seq, 0, "turn/start", json!({"turn": 1}))
}

fn turn_end(seq: u64) -> SessionRecord {
    event_record(
        seq,
        0,
        "turn/end",
        json!({"turn": 1, "reason": {"kind": "completed"}}),
    )
}

fn plugin_record(seq: u64) -> SessionRecord {
    SessionRecord::Plugin(PluginRecord {
        record_type: "plugin:test/marker".to_string(),
        seq: SessionSeq::new(seq),
        time: TimestampMs::new(0),
        data: json!({"note": "kept verbatim"}),
        ignorable: Some(true),
    })
}

/// Matches one store error variant with a message check.
macro_rules! assert_err {
    ($result:expr, $pattern:pat $(if $guard:expr)?) => {
        let error = match $result {
            Err(error) => error,
            Ok(_) => panic!("the operation must fail"),
        };
        assert!(
            matches!(error, $pattern $(if $guard)?),
            "unexpected error: {error:?}"
        );
    };
}

// ---------------------------------------------------------------------------
// Local copies of the JSONL backend's private path encoders (TS encodeSegment
// / projectKey), so tests can address artifacts on disk without re-exporting
// the helpers from the crate.
// ---------------------------------------------------------------------------

fn encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for unit in raw.encode_utf16() {
        match char::from_u32(u32::from(unit)) {
            Some(ch)
                if ch != '~' && (ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')) =>
            {
                out.push(ch);
            }
            _ => out.push_str(&format!("~{unit:04X}")),
        }
    }
    out
}

fn project_key(cwd: &str) -> String {
    let mut readable = String::with_capacity(cwd.len() + 4);
    let mut separator_run = false;
    for unit in cwd.encode_utf16() {
        let ch = char::from_u32(u32::from(unit));
        match ch {
            Some('/' | '\\' | ':') => {
                if !separator_run {
                    readable.push('-');
                }
                separator_run = true;
            }
            Some(ch)
                if ch != '~' && (ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')) =>
            {
                readable.push(ch);
                separator_run = false;
            }
            _ => {
                readable.push_str(&format!("~{unit:04X}"));
                separator_run = false;
            }
        }
    }
    let slug = readable.trim_start_matches('-');
    let slug = if slug.is_empty() { "root" } else { slug };
    format!("--{slug}--")
}

fn session_file(
    root: &std::path::Path,
    header: &SessionHeader,
    version: u64,
) -> std::path::PathBuf {
    let project = match header.cwd.as_deref() {
        None => "_no-cwd".to_string(),
        Some(cwd) => project_key(cwd),
    };
    let name = if version == 4 {
        "session.v4.jsonl".to_string()
    } else {
        format!("session.v{version}.jsonl")
    };
    root.join(project)
        .join(encode_segment(header.id.as_str()))
        .join(name)
}

// ---------------------------------------------------------------------------
// JSONL backend.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn jsonl_full_flow_and_access_rules() {
    let root = temp_root("jsonl-flow");
    let store = JsonlStore::new(&root);
    let header = header("s1", Some("/tmp/x"));

    // open on an absent session refuses.
    assert_err!(
        store.open(&header.id, SessionAccess::Read).await,
        SessionError::NotFound { .. }
    );

    // create → write handle; a second create refuses.
    let write = store
        .create(&header, CreateOptions::default())
        .await
        .expect("create");
    assert_eq!(write.access(), SessionAccess::Write);
    assert_eq!(write.inherited_event_count(), 0);
    assert_err!(
        store.create(&header, CreateOptions::default()).await,
        SessionError::AlreadyExists { .. }
    );

    // A second write open while the first lives refuses ownership.
    assert_err!(
        store.open(&header.id, SessionAccess::Write).await,
        SessionError::AlreadyOwned { .. }
    );

    // Append validation: header rows and non-contiguous seqs refuse; an empty
    // batch is a no-op.
    let records = vec![turn_start(0), plugin_record(1), turn_end(2)];
    assert_err!(
        write.append(&[SessionRecord::Header(header.clone())]).await,
        SessionError::InvalidInput(_)
    );
    let mut misordered = turn_end(0);
    if let SessionRecord::Event(event) = &mut misordered {
        event.seq = SessionSeq::new(99);
    }
    assert_err!(
        write.append(&[misordered]).await,
        SessionError::AppendSeqMismatch {
            expected: 0,
            index: 0,
            got: 99,
            ..
        }
    );
    write.append(&[]).await.expect("empty append is a no-op");
    write.append(&records).await.expect("append");
    write.flush().await.expect("flush");

    // stat/list observe the created session; the revision changes after an
    // append.
    let snapshot = store
        .stat(&header.id)
        .await
        .expect("stat")
        .expect("stat finds the session");
    assert_eq!(snapshot.format_status, Some(FormatStatus::Current));
    assert!(snapshot.size_bytes.is_some());
    assert!(snapshot.location.is_some());
    let revision_before = snapshot.revision.clone();
    assert_eq!(store.list().await.expect("list").len(), 1);

    let extra = turn_end(3);
    write
        .append(std::slice::from_ref(&extra))
        .await
        .expect("second append");
    let revision_after = store
        .stat(&header.id)
        .await
        .expect("stat")
        .expect("stat finds the session")
        .revision;
    assert_ne!(
        revision_before, revision_after,
        "an append must change the revision"
    );

    write.close().await.expect("close");
    assert_err!(
        write.read(0, None).await,
        SessionError::HandleClosed {
            operation: "read",
            ..
        }
    );
    // close is idempotent.
    write.close().await.expect("close again");

    // After the owner closes, write ownership is claimable again.
    let write_again = store
        .open(&header.id, SessionAccess::Write)
        .await
        .expect("reclaim write");
    write_again.close().await.expect("close reclaimed");

    // Read handle: slices and read-only refusals.
    let read = store
        .open(&header.id, SessionAccess::Read)
        .await
        .expect("open read");
    let mut expected = records.clone();
    expected.push(extra);
    assert_eq!(read.read(0, None).await.expect("read all"), expected);
    assert_eq!(
        read.read(1, Some(2)).await.expect("read slice"),
        expected[1..3]
    );
    assert!(
        read.read(u64::MAX, None)
            .await
            .expect("read past end")
            .is_empty()
    );
    assert_err!(
        read.append(&[turn_end(4)]).await,
        SessionError::ReadOnly {
            operation: "append",
            ..
        }
    );
    assert_err!(
        read.flush().await,
        SessionError::ReadOnly {
            operation: "flush",
            ..
        }
    );
    read.close().await.expect("close read");

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn jsonl_torn_tail_is_hidden_then_truncated_on_append() {
    let root = temp_root("jsonl-torn");
    let store = JsonlStore::new(&root);
    let header = header("torn", Some("/tmp/x"));
    let first = turn_start(0);
    let second = turn_end(1);

    let write = store
        .create(&header, CreateOptions::default())
        .await
        .expect("create");
    write
        .append(std::slice::from_ref(&first))
        .await
        .expect("append");
    write.flush().await.expect("flush");
    write.close().await.expect("close");

    // Simulate a crash mid-line: incomplete bytes without a trailing newline.
    let path = session_file(&root, &header, 4);
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open artifact");
    file.write_all(b"{\"type\":\"bogus-incomplete")
        .expect("write torn bytes");
    drop(file);

    // A reader never observes the torn tail.
    let read = store
        .open(&header.id, SessionAccess::Read)
        .await
        .expect("open read");
    assert_eq!(read.read(0, None).await.expect("read"), vec![first.clone()]);
    read.close().await.expect("close read");

    // A write open truncates the torn tail lazily before its first append.
    let write = store
        .open(&header.id, SessionAccess::Write)
        .await
        .expect("open write");
    write
        .append(std::slice::from_ref(&second))
        .await
        .expect("append after torn tail");
    write.close().await.expect("close write");

    let bytes = std::fs::read(&path).expect("read artifact");
    let text = String::from_utf8(bytes).expect("artifact is UTF-8");
    assert!(
        !text.contains("bogus-incomplete"),
        "torn tail must be truncated"
    );
    let read = store
        .open(&header.id, SessionAccess::Read)
        .await
        .expect("reopen read");
    assert_eq!(read.read(0, None).await.expect("read"), vec![first, second]);
    read.close().await.expect("close read");

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn jsonl_write_open_publishes_migrated_legacy_generation() {
    let root = temp_root("jsonl-legacy");
    let fixture = common::fixtures_root().join("session/text-turn/session.v1.jsonl");
    // The physical artifact is a real log, so the fixture normalization is
    // reversed before it lands on disk (golden placeholders are test-only).
    let bytes = common::normalized_bytes(&fixture);
    let stored = common::load_fixture(&fixture);
    assert_eq!(stored.header.version, 4, "the migrated header is current");

    // Place the historical artifact into the backend layout under a v1 name.
    let dir = root
        .join(project_key(
            stored.header.cwd.as_deref().expect("fixture has a cwd"),
        ))
        .join(encode_segment(stored.header.id.as_str()));
    std::fs::create_dir_all(&dir).expect("create session dir");
    let legacy_path = dir.join("session.v1.jsonl");
    std::fs::write(&legacy_path, &bytes).expect("write legacy artifact");

    let store = JsonlStore::new(&root);
    // stat reports the historical generation before any write open.
    let snapshot = store
        .stat(&stored.header.id)
        .await
        .expect("stat")
        .expect("stat finds the legacy session");
    assert_eq!(
        snapshot.format_status,
        Some(FormatStatus::MigrationRequired)
    );

    // Opening for write publishes the migrated v4 artifact next to the
    // historical file, which is preserved untouched.
    let write = store
        .open(&stored.header.id, SessionAccess::Write)
        .await
        .expect("open write on legacy");
    assert_eq!(write.access(), SessionAccess::Write);
    assert!(
        legacy_path.exists(),
        "the historical generation is preserved"
    );
    let current_path = dir.join("session.v4.jsonl");
    assert!(
        current_path.exists(),
        "the migrated generation is published"
    );
    assert_eq!(write.read(0, None).await.expect("read"), stored.records);
    write.close().await.expect("close");

    // stat now selects the published current generation.
    let snapshot = store
        .stat(&stored.header.id)
        .await
        .expect("stat")
        .expect("stat finds the session");
    assert_eq!(snapshot.format_status, Some(FormatStatus::Current));

    std::fs::remove_dir_all(&root).ok();
}

// ---------------------------------------------------------------------------
// SQLite backend.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_full_flow_on_memory_and_file() {
    for url in ["sqlite::memory:".to_string(), {
        let root = temp_root("sqlite-flow");
        let url = format!("sqlite:{}", root.join("sessions.db").display());
        std::fs::create_dir_all(&root).expect("create temp dir");
        url
    }] {
        let store = SqliteStore::connect(&url).await.expect("connect");
        let header = header("sql1", None);

        assert_err!(
            store.open(&header.id, SessionAccess::Read).await,
            SessionError::NotFound { .. }
        );

        let write = store
            .create(&header, CreateOptions::default())
            .await
            .expect("create");
        assert_err!(
            store.create(&header, CreateOptions::default()).await,
            SessionError::AlreadyExists { .. }
        );
        assert_err!(
            store.open(&header.id, SessionAccess::Write).await,
            SessionError::AlreadyOwned { .. }
        );

        let records = vec![turn_start(0), plugin_record(1), turn_end(2)];
        assert_err!(
            write.append(&[SessionRecord::Header(header.clone())]).await,
            SessionError::InvalidInput(_)
        );
        write.append(&records).await.expect("append");
        write.flush().await.expect("flush barrier");
        write.close().await.expect("close");

        let read = store
            .open(&header.id, SessionAccess::Read)
            .await
            .expect("open read");
        assert_eq!(read.read(0, None).await.expect("read all"), records);
        assert_eq!(
            read.read(1, Some(1)).await.expect("read slice"),
            records[1..2]
        );
        assert!(
            read.read(u64::MAX, None)
                .await
                .expect("read past end")
                .is_empty()
        );
        assert_err!(
            read.append(&[turn_end(3)]).await,
            SessionError::ReadOnly {
                operation: "append",
                ..
            }
        );
        read.close().await.expect("close read");

        // Snapshot reports an exact event count and a changing revision.
        let snapshot = store
            .stat(&header.id)
            .await
            .expect("stat")
            .expect("stat finds the session");
        assert_eq!(snapshot.event_count, Some(3));
        assert_eq!(snapshot.format_status, Some(FormatStatus::Current));
        let revision = snapshot.revision.clone();

        let write = store
            .open(&header.id, SessionAccess::Write)
            .await
            .expect("reclaim write");
        write
            .append(&[turn_end(3)])
            .await
            .expect("append after reopen");
        write.close().await.expect("close");
        let snapshot = store
            .stat(&header.id)
            .await
            .expect("stat")
            .expect("stat finds the session");
        assert_eq!(snapshot.event_count, Some(4));
        assert_ne!(
            snapshot.revision, revision,
            "an append must change the revision"
        );

        assert_eq!(store.list().await.expect("list").len(), 1);
    }
}

#[tokio::test]
async fn sqlite_events_table_is_append_only() {
    let root = temp_root("sqlite-triggers");
    std::fs::create_dir_all(&root).expect("create temp dir");
    let url = format!("sqlite:{}", root.join("sessions.db").display());
    let store = SqliteStore::connect(&url).await.expect("connect");
    let header = header("immutable", None);
    let write = store
        .create(&header, CreateOptions::default())
        .await
        .expect("create");
    write.append(&[turn_start(0)]).await.expect("append");
    write.close().await.expect("close");
    drop(store);

    // A foreign connection may not rewrite or remove history.
    let pool = sqlx::SqlitePool::connect(&url).await.expect("raw connect");
    let update = sqlx::query("UPDATE events SET record = '{}' ")
        .execute(&pool)
        .await;
    let error = update.expect_err("the append-only trigger must refuse UPDATE");
    assert!(
        error.to_string().contains("append-only"),
        "unexpected error: {error}"
    );
    let delete = sqlx::query("DELETE FROM events").execute(&pool).await;
    let error = delete.expect_err("the append-only trigger must refuse DELETE");
    assert!(
        error.to_string().contains("append-only"),
        "unexpected error: {error}"
    );
    pool.close().await;

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn sqlite_refuses_foreign_application_id_and_newer_schema() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;

    let root = temp_root("sqlite-guards");
    std::fs::create_dir_all(&root).expect("create temp dir");
    let raw_pool = async |url: &str| {
        let options = SqliteConnectOptions::from_str(url)
            .expect("valid sqlite URL")
            .create_if_missing(true);
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("raw connect")
    };

    // A file carrying a foreign application id is not a session store.
    let foreign_url = format!("sqlite:{}", root.join("foreign.db").display());
    let pool = raw_pool(&foreign_url).await;
    sqlx::query("PRAGMA application_id = 287454020") // 0x11223344
        .execute(&pool)
        .await
        .expect("set application id");
    pool.close().await;
    assert_err!(
        SqliteStore::connect(&foreign_url).await,
        SessionError::FormatUnsupported(_)
    );

    // A file written by a newer harness fails closed.
    let newer_url = format!("sqlite:{}", root.join("newer.db").display());
    let pool = raw_pool(&newer_url).await;
    sqlx::query("PRAGMA application_id = 1111638851") // 0x44535043 ("DSPC")
        .execute(&pool)
        .await
        .expect("set application id");
    sqlx::query("PRAGMA user_version = 99")
        .execute(&pool)
        .await
        .expect("set user version");
    pool.close().await;
    assert_err!(
        SqliteStore::connect(&newer_url).await,
        SessionError::FormatUnsupported(_)
    );

    std::fs::remove_dir_all(&root).ok();
}
