//! The spill store of the shell tool.
//!
//! Reduced port of `packages/spill/spill` + `packages/spill/spill-local`
//! (`SpillStore.saveText`): oversized text is persisted verbatim under the
//! spill root and the model-facing notice carries the locator plus retrieval
//! guidance. Storage is best-effort: a failure never turns a successful
//! command into an error; the caller degrades to its inline text (the TS
//! spill-policy catch) or reports `(unavailable)` (the executor-level
//! truncation notice).

/// A saved spill artifact (the TS `SpillRef`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillRef {
    /// The model-facing locator (an absolute path in the spill root).
    pub locator: String,
    /// How the model retrieves the saved text; pinned verbatim from the TS
    /// spill-local hint the golden corpus records.
    pub retrieval_hint: String,
}

/// The fixed retrieval hint of a saved text (the TS spill-local hint
/// recorded in the golden corpus).
pub const RETRIEVAL_HINT: &str =
    "Use read with offset/limit, or grep this path to search within it.";

/// The collision-free file name of one spill artifact: a random id prefix
/// keeps two saves of the same suggested name from colliding (the TS
/// backend-sanitized name convention).
pub fn spill_file_name(suggested_name: &str) -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("{}-{suggested_name}", &id[..12])
}

/// Save the complete `content` under `root` and return its locator. A
/// storage failure logs a warning and returns `None` — the caller decides
/// how to degrade.
pub fn save_text(root: &std::path::Path, suggested_name: &str, content: &str) -> Option<SpillRef> {
    if let Err(error) = std::fs::create_dir_all(root) {
        tracing::warn!(
            "dsh-shell: could not create spill dir {}: {error}",
            root.display()
        );
        return None;
    }
    let path = root.join(spill_file_name(suggested_name));
    if let Err(error) = std::fs::write(&path, content) {
        tracing::warn!(
            "dsh-shell: could not save spill {}: {error}",
            path.display()
        );
        return None;
    }
    Some(SpillRef {
        locator: path.to_string_lossy().replace('\\', "/"),
        retrieval_hint: RETRIEVAL_HINT.to_string(),
    })
}
