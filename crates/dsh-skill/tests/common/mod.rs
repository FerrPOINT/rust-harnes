//! Shared helpers for the snapshot-replay tests: locating the TS
//! `deepseek-harness` snapshot checkout and materializing its workspace
//! fixture into a temp directory.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// Environment variable naming the snapshots checkout (the container mount).
pub const SNAPSHOTS_ROOT_ENV: &str = "DSH_SNAPSHOTS_ROOT";

/// Why a snapshot-dependent test skipped.
pub struct Skip {
    /// Human-readable skip reason.
    pub reason: String,
}

/// The TS snapshots root: `$DSH_SNAPSHOTS_ROOT` or a `deepseek-harness`
/// checkout next to the rust-harnes workspace (the dsh-snapshot-parity
/// convention).
pub fn snapshots_root() -> Result<PathBuf, Skip> {
    let root = std::env::var_os(SNAPSHOTS_ROOT_ENV)
        .map(PathBuf::from)
        .or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .map(|workspace| workspace.join("deepseek-harness").join("snapshots"))
        });
    match root {
        Some(root) if root.join("session").is_dir() => Ok(root),
        Some(root) => Err(Skip {
            reason: format!("{} has no session/ corpus", root.display()),
        }),
        None => Err(Skip {
            reason: format!(
                "no snapshot checkout: set {SNAPSHOTS_ROOT_ENV} or place a deepseek-harness \
                 checkout next to the rust-harnes workspace"
            ),
        }),
    }
}

/// Copy the snapshot workspace fixture into a temp directory, so project-root
/// resolution stays inside the fixture (the snapshot checkout itself carries
/// a `.git`, which would otherwise become the project root).
pub fn copy_workspace(source: &Path, target: &Path) {
    for entry in std::fs::read_dir(source).expect("workspace reads") {
        let entry = entry.expect("entry");
        let destination = target.join(entry.file_name());
        let file_type = entry.file_type().expect("file type");
        if file_type.is_dir() {
            std::fs::create_dir_all(&destination).expect("mkdir");
            copy_workspace(&entry.path(), &destination);
        } else {
            std::fs::copy(entry.path(), &destination).expect("copy");
        }
    }
}
