//! The complete-result spill store of the search tools.
//!
//! Reduced port of `packages/fs/tool-fs-search/src/search-core.ts`
//! (`trySaveFormattedResult`): when a `glob`/`grep` result exceeds its inline
//! cap, the COMPLETE formatted result is written to a local spill file and
//! the model-facing footer carries its locator. Without a configured root
//! (`spillStore` not mounted in TS) the footer reports that the complete
//! result could not be saved — search success never turns into an error
//! because spill storage is unavailable.

/// A saved complete result (the TS `SpillRef`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillRef {
    /// The model-facing locator (an absolute path in the deployment's spill
    /// root).
    pub locator: String,
    /// How the model retrieves the saved result; pinned verbatim from the TS
    /// spill hints the golden corpus records.
    pub retrieval_hint: String,
}

/// The fixed retrieval hint of a saved search result (the TS spill-local
/// hint recorded in the golden corpus).
pub const RETRIEVAL_HINT: &str =
    "Use read with offset/limit, or grep this path to search within it.";

/// Save the complete formatted result under `root` and return its locator;
/// the id prefix keeps two runs from colliding (the TS backend-sanitized
/// name convention).
pub fn save_formatted_result(
    root: &std::path::Path,
    suggested_name: &str,
    content: &str,
) -> Option<SpillRef> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = root.join(format!("{}-{suggested_name}", &id[..12]));
    if let Err(error) = std::fs::write(&path, content) {
        // Best-effort storage: a failure must never fail the search; the
        // footer reports the unsaved remainder instead.
        tracing::warn!("dsh-fs: could not save spill {}: {error}", path.display());
        return None;
    }
    Some(SpillRef {
        locator: path.to_string_lossy().replace('\\', "/"),
        retrieval_hint: RETRIEVAL_HINT.to_string(),
    })
}
