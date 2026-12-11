//! Resolved caps of the filesystem tools (the TS plugin `Config` after
//! defaulting). Protocol constants (the TS defaults) stay fixed; only the
//! deployment-varying knobs the TS plugin exposes are configurable here.

use std::path::PathBuf;

/// Default and maximum number of lines returned by one `read` call (TS
/// `readLimit`).
pub const READ_LIMIT: u64 = 2000;
/// Default maximum characters returned for a single line (TS `readMaxLineLength`).
pub const READ_MAX_LINE_LENGTH: usize = 2000;
/// Default maximum bytes returned for selected file lines (TS `readMaxBytes`).
pub const READ_MAX_BYTES: usize = 50 * 1024;
/// Default cap on paths retained inline by one `glob` call (TS `globMaxResults`).
pub const GLOB_MAX_RESULTS: usize = 100;
/// Default cap on flat matches retained inline by one `grep` call (TS
/// `grepMaxMatches`).
pub const GREP_MAX_MATCHES: usize = 250;
/// Default cap in bytes on one matched-line preview (TS `grepMaxLineBytes`).
pub const GREP_MAX_LINE_BYTES: usize = 2000;
/// Default cap on serialized search `meta` payloads (TS `searchMetaMaxBytes`).
pub const SEARCH_META_MAX_BYTES: usize = 65_536;

/// Deployment-resolved caps shared by the five tools.
#[derive(Debug, Clone)]
pub struct FsToolsConfig {
    /// Default and maximum number of lines returned by one `read` call.
    pub read_limit: u64,
    /// Maximum characters returned for a single line.
    pub read_max_line_length: usize,
    /// Maximum bytes returned for selected file lines.
    pub read_max_bytes: usize,
    /// Max paths retained inline by one `glob` call.
    pub glob_max_results: usize,
    /// Whether over-cap `glob` pages are sampled across top-level entries
    /// instead of taking the modification-time head (TS
    /// `sampleOverCapGlobResults`).
    pub sample_over_cap_glob_results: bool,
    /// Max flat matches retained inline by one `grep` call.
    pub grep_max_matches: usize,
    /// Max bytes of one matched-line preview.
    pub grep_max_line_bytes: usize,
    /// Max bytes of serialized search `meta` payloads.
    pub search_meta_max_bytes: usize,
    /// Root of the complete-result spill store. `None` disables saving; the
    /// over-cap footer then reports that the complete result could not be
    /// saved (the TS behaviour without a mounted `spillStore`).
    pub spill_root: Option<PathBuf>,
}

impl Default for FsToolsConfig {
    fn default() -> Self {
        Self {
            read_limit: READ_LIMIT,
            read_max_line_length: READ_MAX_LINE_LENGTH,
            read_max_bytes: READ_MAX_BYTES,
            glob_max_results: GLOB_MAX_RESULTS,
            sample_over_cap_glob_results: false,
            grep_max_matches: GREP_MAX_MATCHES,
            grep_max_line_bytes: GREP_MAX_LINE_BYTES,
            search_meta_max_bytes: SEARCH_META_MAX_BYTES,
            spill_root: None,
        }
    }
}
