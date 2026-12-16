use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use dsh_attachment::AttachmentStore;
use dsh_protocol::ids::SessionId;
use dsh_protocol::jsonrpc::InlineImageBlock;
use dsh_session::{
    BranchDiagnostic, ImportReceipt, JsonlStore, RecoveredTail, SessionAccess, SessionStore,
    import_jsonl_catalog, list_subagent_descendants, load_jsonl_log, profile_sessions_dir,
};
use serde_json::{Value, json};

fn log_header(id: &str) -> Value {
    json!({"type": "session", "version": 4, "id": id, "createdAt": 10,
           "cwd": "/projects/dsh", "isSeeded": false, "delegationDepth": 0})
}

fn lines(rows: &[Value]) -> Vec<u8> {
    rows.iter()
        .flat_map(|row| format!("{row}\n").into_bytes())
        .collect()
}

fn frame(content: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 3).expect("Zstandard encoder");
    encoder.include_checksum(true).expect("include checksum");
    encoder.write_all(content).expect("compress input");
    encoder.finish().expect("finish frame")
}

fn artifact(root: &Path, id: &str, name: &str, bytes: &[u8]) -> PathBuf {
    let directory = root.join("--projects-dsh--").join(id);
    fs::create_dir_all(&directory).expect("source session directory");
    let path = directory.join(name);
    fs::write(&path, bytes).expect("source log");
    path
}

#[tokio::test]
async fn imports_typed_file_and_image_references_from_compressed_logs() {
    let temp = tempfile::tempdir().expect("scratch");
    let source = temp.path().join("sessions");
    let destination = temp.path().join("rust-sessions");
    let attachments = AttachmentStore::new(temp.path().join("attachments/v1"));
    let file = attachments
        .save_file(&b"file bytes"[..], "source.bin")
        .expect("file fixture");
    let team_file = attachments
        .save_file(&b"team file bytes"[..], "handover.bin")
        .expect("team file fixture");
    let images = attachments.admit(vec![
        serde_json::from_value::<InlineImageBlock>(json!({
            "type":"image",
            "data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGMQVDL+DwACFAFmBODefwAAAABJRU5ErkJggg==",
            "mimeType":"image/png",
        })).expect("image fixture"),
    ]).await.expect("admit image");
    let event = json!({
        "type":"user/message", "seq":0, "time":11,
        "data":{"id":"fixture","role":"user","source":{"kind":"user"},
                "content":[{"type":"file","attachment":file}]}
    });
    let dispatch = json!({
        "type":"tool/ptc-dispatch", "seq":1, "time":12,
        "data":{"rootCallId":"root-call","parentCallId":"root-call","subCallId":"child-call",
                "name":"fixture_tool","arguments":{},"isError":false,
                "content":[{"type":"image","attachment":images[0]}]}
    });
    let team_message = json!({
        "type":"team/message/queued", "seq":2, "time":13,
        "data":{"version":2,"teamId":"team","message":{"id":"handover","senderId":"sender",
                "senderName":"Sender","targetId":"root",
                "content":[{"type":"file","attachment":team_file}]}}
    });
    let mut compressed = frame(&lines(&[log_header("root")]));
    compressed.extend(frame(&lines(&[event, dispatch, team_message])));
    let source_log = artifact(&source, "root", "session.v4.jsonl.zstd", &compressed);
    assert!(
        profile_sessions_dir(temp.path())
            .unwrap_err()
            .to_string()
            .contains("import the existing session catalog")
    );
    std::fs::create_dir(&destination).expect("empty destination");
    assert!(profile_sessions_dir(temp.path()).is_err());
    std::fs::remove_dir(&destination).expect("remove empty test destination");
    let missing = import_jsonl_catalog(&source, &destination, None).expect_err("missing source");
    assert!(
        missing.to_string().contains("--attachments-from"),
        "{missing}"
    );
    assert!(!destination.exists());
    let receipt =
        import_jsonl_catalog(&source, &destination, Some(attachments.root())).expect("import");
    assert_eq!(receipt.attachments, 3);
    let selected = profile_sessions_dir(temp.path()).expect("select imported home");
    assert_eq!(selected, destination.canonicalize().unwrap());
    assert_eq!(fs::read(source_log).unwrap(), compressed);
    let restored = AttachmentStore::under_catalog(&selected);
    let path = restored.file_path(&file).expect("stored alias path");
    assert_eq!(fs::read(&path).expect("stored file"), b"file bytes");
    restored.verify_image(&images[0]).expect("image");
    let team_path = restored.file_path(&team_file).expect("team alias path");
    assert_eq!(fs::read(team_path).expect("team file"), b"team file bytes");
    fs::remove_file(path).expect("remove only the test destination alias");
    let error = import_jsonl_catalog(&source, &destination, Some(attachments.root()))
        .expect_err("incomplete existing catalog");
    assert!(error.to_string().contains("imported file attachment"));
}

#[cfg(unix)]
#[test]
fn profile_rejects_an_alias_of_its_source_catalog() {
    let temp = tempfile::tempdir().expect("scratch home");
    let source = temp.path().join("sessions");
    fs::create_dir(&source).expect("source");
    std::os::unix::fs::symlink(&source, temp.path().join("rust-sessions")).expect("alias fixture");
    assert!(
        profile_sessions_dir(temp.path())
            .unwrap_err()
            .to_string()
            .contains("must be disjoint")
    );
}

#[tokio::test]
async fn imports_all_frames_and_preserves_a_seeded_child() {
    let temp = tempfile::tempdir().expect("temporary catalog");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    let root_header = log_header("root");
    let policy =
        json!({"type": "sandbox/mode", "seq": 0, "time": 10, "data": {"mode": "read-only"}});
    let plugin = json!({"type": "plugin:test/marker", "seq": 1, "time": 11, "ignorable": true, "data": {"note": "opaque data"}});
    let mut compressed = frame(&lines(&[root_header.clone()]));
    compressed.extend(frame(&lines(&[policy.clone()])));
    compressed.extend(frame(&lines(&[plugin.clone()])));
    let original = artifact(&source, "root", "session.v4.jsonl.zstd", &compressed);

    let mut child = log_header("child");
    child["parentSession"] = json!("root");
    child["origin"] = json!("subagent");
    child["isSeeded"] = json!(true);
    child["delegationDepth"] = json!(1);
    let seed_end =
        json!({"type": "session/end-seed", "seq": 1, "time": 12, "data": {"inherited": true}});
    let child_bytes = lines(&[child, policy.clone(), seed_end]);
    artifact(&source, "child", "session.v4.jsonl", &child_bytes);

    let receipt = import_jsonl_catalog(&source, &destination, None).expect("offline import");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&destination)
            .expect("imported store metadata")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "staged and published session logs stay private"
        );
    }
    assert_eq!(
        receipt,
        ImportReceipt {
            sessions: 2,
            records: 4,
            attachments: 0,
            already_imported: false,
            recovered_tails: Vec::new(),
        }
    );
    let store = JsonlStore::new(&destination);
    let root = store
        .open(&SessionId::new("root"), SessionAccess::Read)
        .await
        .expect("open root session");
    let expected =
        load_jsonl_log(&lines(&[root_header, policy, plugin]), &[]).expect("expected root");
    assert_eq!(root.header(), &expected.header);
    assert_eq!(
        root.read(0, None).await.expect("root records"),
        expected.records
    );
    let child = store
        .open(&SessionId::new("child"), SessionAccess::Read)
        .await
        .expect("open child");
    assert_eq!(child.inherited_event_count(), 1);
    assert_eq!(
        child
            .header()
            .parent_session
            .as_ref()
            .map(SessionId::as_str),
        Some("root")
    );
    assert_eq!(
        child.read(0, None).await.expect("child records"),
        load_jsonl_log(&child_bytes, &[])
            .expect("expected child")
            .records
    );
    assert_eq!(
        fs::read(original).expect("unchanged compressed source"),
        compressed
    );
    assert!(
        import_jsonl_catalog(&source, &destination, None)
            .expect("idempotent import")
            .already_imported
    );
}

#[test]
fn refuses_a_bad_checksum_without_publishing_any_session() {
    let temp = tempfile::tempdir().expect("temporary catalog");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    artifact(
        &source,
        "first",
        "session.v4.jsonl",
        &lines(&[log_header("first")]),
    );
    let mut damaged = frame(&lines(&[log_header("second")]));
    *damaged.last_mut().expect("frame checksum") ^= 0x55;
    // The following, genuinely incomplete frame must not excuse a bad checksum.
    damaged.extend_from_slice(&[0x28, 0xb5]);
    let original = artifact(&source, "second", "session.v4.jsonl.zstd", &damaged);

    let error = import_jsonl_catalog(&source, &destination, None).expect_err("checksum failure");
    assert!(error.to_string().contains("second"), "{error}");
    assert!(!destination.exists());
    assert_eq!(fs::read(original).expect("original bytes"), damaged);
}

#[tokio::test]
async fn migrates_a_historical_parent_with_its_discovered_child_descriptor() {
    let temp = tempfile::tempdir().expect("temporary catalog");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    let mut parent = log_header("parent");
    parent["version"] = json!(3);
    artifact(&source, "parent", "session.v3.jsonl", &lines(&[parent]));

    let mut child = log_header("child");
    child["version"] = json!(3);
    child["parentSession"] = json!("parent");
    child["origin"] = json!("subagent");
    child["delegationDepth"] = json!(1);
    let descriptor = json!({"type": "subagent/descriptor", "seq": 0, "time": 11,
        "data": {"version": 3, "mode": "continuable", "provider": "spawn", "label": "Research"}});
    let mut compressed = frame(&lines(&[child]));
    compressed.extend(frame(&lines(&[descriptor])));
    artifact(&source, "child", "session.v3.jsonl.zstd", &compressed);

    assert_eq!(
        import_jsonl_catalog(&source, &destination, None)
            .expect("import v3 catalog")
            .sessions,
        2
    );
    let written = fs::read(destination.join("--projects-dsh--/parent/session.v4.jsonl"))
        .expect("parent migrated");
    let parent = load_jsonl_log(&written, &[]).expect("read current parent");
    assert_eq!(parent.records.len(), 1);
    let catalog = serde_json::to_value(&parent.records[0]).expect("serialize catalog event");
    assert_eq!(catalog["type"], "subagent/catalog");
    assert_eq!(catalog["data"]["childId"], "child");
    assert_eq!(catalog["data"]["mode"], "continuable");
    assert_eq!(catalog["data"]["label"], "Research");
    let rows = list_subagent_descendants(&JsonlStore::new(&destination), &SessionId::new("parent"))
        .await
        .expect("discover imported catalog");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].child.child_id.as_str(), "child");
    assert_eq!(rows[0].path, None);
    assert_eq!(rows[0].diagnostic, None);
}

#[tokio::test]
async fn subagent_discovery_uses_the_own_catalog_and_refuses_foreign_branches() {
    let temp = tempfile::tempdir().expect("catalog fixture");
    let root = temp.path();
    let catalog = |seq, id, name| {
        json!({"type":"subagent/catalog","seq":seq,"time":20,"data":{
            "version":3,"childId":id,"childCreatedAt":10,"mode":"continuable","name":name,"label":"fixture"
        }})
    };
    let child = |id, parent, depth, seeded| {
        let mut header = log_header(id);
        header["parentSession"] = json!(parent);
        header["origin"] = json!("subagent");
        header["delegationDepth"] = json!(depth);
        header["isSeeded"] = json!(seeded);
        header
    };
    for (id, rows) in [
        (
            "root",
            vec![
                log_header("root"),
                catalog(0, "child", "review"),
                catalog(1, "foreign", "foreign"),
                catalog(2, "missing", "missing"),
            ],
        ),
        (
            "child",
            vec![
                child("child", "root", 1, true),
                catalog(0, "unowned", "inherited"),
                json!({"type":"session/end-seed","seq":1,"time":21,"data":{"inherited":true}}),
                catalog(2, "nested", "check"),
            ],
        ),
        ("nested", vec![child("nested", "child", 2, false)]),
        (
            "foreign",
            vec![
                child("foreign", "another-root", 1, false),
                catalog(0, "private", "private"),
            ],
        ),
    ] {
        artifact(root, id, "session.v4.jsonl", &lines(&rows));
    }
    let store = JsonlStore::new(root);
    let rows = list_subagent_descendants(&store, &SessionId::new("root"))
        .await
        .unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|branch| (branch.path.as_deref(), branch.diagnostic))
        .collect();
    assert_eq!(
        actual,
        [
            (Some("review"), None),
            (Some("review/check"), None),
            (Some("foreign"), Some(BranchDiagnostic::Corrupt)),
            (Some("missing"), Some(BranchDiagnostic::Unavailable)),
        ]
    );
    assert!(
        list_subagent_descendants(&store, &SessionId::new("child"))
            .await
            .is_err()
    );
}

#[test]
fn refuses_a_torn_header_and_conflicting_destination_histories() {
    let temp = tempfile::tempdir().expect("temporary catalog");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    let saved = lines(&[log_header("saved")]);
    let mut first = frame(&saved);
    first.pop();
    let original = artifact(&source, "saved", "session.v4.jsonl.zstd", &first);
    assert!(import_jsonl_catalog(&source, &destination, None).is_err());
    assert!(!destination.exists());

    let mut changed = log_header("saved");
    changed["createdAt"] = json!(11);
    let change = frame(&lines(&[changed]));
    fs::write(original, change).expect("complete source frame");
    let existing = artifact(&destination, "saved", "session.v4.jsonl", &saved);
    let error =
        import_jsonl_catalog(&source, &destination, None).expect_err("destination conflict");
    assert!(error.to_string().contains("different catalog"), "{error}");
    assert_eq!(
        fs::read(existing).expect("existing destination stays intact"),
        saved
    );
}

#[test]
fn recovers_complete_rows_from_an_unfinished_block_stream() {
    let temp = tempfile::tempdir().expect("temporary catalog");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    let header = log_header("recovered");
    let policy =
        json!({"type": "sandbox/mode", "seq": 0, "time": 10, "data": {"mode": "read-only"}});
    let plugin = json!({"type": "plugin:test/marker", "seq": 1, "time": 11, "ignorable": true, "data": {"note": "already flushed"}});
    let mut compressed = frame(&lines(std::slice::from_ref(&header)));
    compressed.extend(frame(&lines(std::slice::from_ref(&policy))));
    let offset = compressed.len();
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 3).expect("Zstandard encoder");
    encoder.include_checksum(true).expect("include checksum");
    encoder
        .write_all(&lines(std::slice::from_ref(&plugin)))
        .expect("complete row");
    encoder
        .write_all(b"{\"type\":\"user/")
        .expect("incomplete row");
    encoder.flush().expect("flush without ending the frame");
    compressed.extend_from_slice(encoder.get_ref());
    let original = artifact(&source, "recovered", "session.v4.jsonl.zstd", &compressed);

    let receipt =
        import_jsonl_catalog(&source, &destination, None).expect("recover offline catalog");
    assert_eq!(receipt.records, 2);
    assert_eq!(
        receipt.recovered_tails,
        [RecoveredTail {
            session_id: SessionId::new("recovered"),
            frame_offset: offset,
            recovered_rows: 1,
        }]
    );
    let published = fs::read(destination.join("--projects-dsh--/recovered/session.v4.jsonl"))
        .expect("recovered log");
    let actual = load_jsonl_log(&published, &[]).expect("recovered history is valid");
    let expected = load_jsonl_log(&lines(&[header, policy, plugin]), &[]).expect("expected log");
    assert_eq!(actual.records, expected.records);
    assert_eq!(fs::read(original).expect("untouched source"), compressed);
    let retry = import_jsonl_catalog(&source, &destination, None).expect("idempotent recovery");
    assert!(retry.already_imported);
    assert_eq!(retry.recovered_tails, receipt.recovered_tails);
}

#[test]
fn reports_a_torn_frame_without_recovered_rows() {
    let temp = tempfile::tempdir().expect("temporary catalog");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    let mut compressed = frame(&lines(&[log_header("saved")]));
    let offset = compressed.len();
    compressed.extend_from_slice(&[0x28, 0xb5]);
    artifact(&source, "saved", "session.v4.jsonl.zstd", &compressed);
    let receipt =
        import_jsonl_catalog(&source, &destination, None).expect("retain the committed header");
    assert_eq!(receipt.records, 0);
    assert_eq!(
        receipt.recovered_tails,
        [RecoveredTail {
            session_id: SessionId::new("saved"),
            frame_offset: offset,
            recovered_rows: 0,
        }]
    );
}

#[test]
fn refuses_an_incomplete_row_in_complete_frames_before_a_torn_frame() {
    let temp = tempfile::tempdir().expect("temporary catalog");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    let mut compressed = frame(&lines(&[log_header("saved")]));
    compressed.extend(frame(b"{\"type\":"));
    compressed.extend_from_slice(&[0x28, 0xb5]);
    artifact(&source, "saved", "session.v4.jsonl.zstd", &compressed);
    let error = import_jsonl_catalog(&source, &destination, None).expect_err("committed fragment");
    assert!(
        error
            .to_string()
            .contains("complete Zstandard frames contain an incomplete JSONL record")
    );
    assert!(!destination.exists());
}
