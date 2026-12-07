//! Behavior on pre-v4 session logs (`session.jsonl`, `*.v1..v3.jsonl`).
//!
//! dsh-protocol models the current v4 contract only; reading and migrating
//! old versions is the session crate's business (T1.1). The fixed behavior
//! asserted here: the header row of every old-generation fixture fails with
//! the typed `SessionRecordError::UnsupportedVersion` naming the found
//! version — never a panic, never a schema-level parse error.

use std::fs;
use std::path::{Path, PathBuf};

use dsh_protocol::session::{SessionRecordError, parse_session_record};

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .expect("fixtures directory must exist")
}

/// Collects session log files of old generations: `session.jsonl` (v0) and
/// `session[.N].v{1,2,3}.jsonl`. Expected-output files are not session logs.
fn collect_old_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("readable fixtures directory") {
        let path = entry.expect("readable directory entry").path();
        if path.is_dir() {
            collect_old_files(&path, out);
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let is_session_log = name.starts_with("session") && name.ends_with(".jsonl");
        let is_current = name.contains(".v4.");
        let is_expected = name.contains(".expected.");
        if is_session_log && !is_current && !is_expected {
            out.push(path);
        }
    }
}

#[test]
fn pre_v4_logs_fail_with_unsupported_version() {
    let mut files = Vec::new();
    collect_old_files(&fixtures_root(), &mut files);
    files.sort();
    assert!(
        files.len() > 50,
        "expected the old-format corpus, got {files:?}"
    );

    let mut seen_versions = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("fixture file is readable");
        let header = text
            .lines()
            .find(|line| !line.trim().is_empty())
            .expect("session log has a header row");
        match parse_session_record(header) {
            Err(SessionRecordError::UnsupportedVersion { found, expected }) => {
                assert_eq!(expected, 4);
                assert!(
                    found <= 3,
                    "{}: unexpected old version {found}",
                    file.display()
                );
                seen_versions.push(found);
            }
            other => panic!(
                "{}: old header must fail with UnsupportedVersion, got {other:?}",
                file.display()
            ),
        }
    }

    seen_versions.sort_unstable();
    seen_versions.dedup();
    println!(
        "old-format corpus: {} files, versions found: {seen_versions:?}",
        files.len()
    );
}

#[test]
fn unsupported_version_error_message_is_clear() {
    let header = r#"{"type":"session","version":2,"id":"s","createdAt":0,"isSeeded":false,"delegationDepth":0}"#;
    let error = parse_session_record(header).expect_err("v2 header is rejected");
    assert_eq!(
        error.to_string(),
        "unsupported session format version: found 2, expected 4"
    );
}
