//! Typed failures of the filesystem tools.
//!
//! [`FsError`] carries the `FS_*` codes of `@deepseek-ai/dsh-fs` plus the
//! workspace-boundary code `FS_OUTSIDE_ROOT` this crate owns (the TS stack
//! enforces boundaries in the sandbox layer, which is not ported).
//! [`SearchError`] carries the `SEARCH_*` codes of
//! `@deepseek-ai/dsh-tool-fs-search`. Invalid model arguments become the
//! `ToolArgsError`/`INVALID_ARGS` identity of `packages/core/tools`.

use dsh_protocol::events::ToolError as ToolErrorInfo;
use dsh_tools::ToolFailure;

/// Error name recorded for filesystem failures (`FsError`).
pub const FS_ERROR_NAME: &str = "FsError";
/// Error name recorded for search failures (`SearchError`).
pub const SEARCH_ERROR_NAME: &str = "SearchError";
/// Error name recorded for invalid model arguments (`ToolArgsError`).
pub const ARGS_ERROR_NAME: &str = "ToolArgsError";
/// Code of `ToolArgsError` (`INVALID_ARGS`).
pub const INVALID_ARGS: &str = "INVALID_ARGS";

/// A filesystem failure with its stable `FS_*` code.
#[derive(Debug, thiserror::Error)]
pub enum FsError {
    /// The resolved path escapes the workspace root (crate-owned boundary
    /// policy; no fallback to another base).
    #[error("cannot access \"{path}\": the path escapes the workspace root \"{root}\"")]
    OutsideRoot {
        /// The offending display path.
        path: String,
        /// The workspace root display path.
        root: String,
    },
    /// The target does not exist.
    #[error("cannot {verb} \"{path}\": not found")]
    NotFound {
        /// Operation verb (`read`/`write`/`edit`).
        verb: &'static str,
        /// Display path.
        path: String,
    },
    /// A `read` window starts past the end of the file (TS keeps the
    /// `FS_NOT_FOUND` code for this failure).
    #[error("offset {offset} is out of range for \"{path}\" ({total_lines} lines)")]
    OffsetOutOfRange {
        /// The requested 1-based first line.
        offset: u64,
        /// Display path.
        path: String,
        /// Exact total line count of the file.
        total_lines: u64,
    },
    /// The target exists but is not a regular file.
    #[error("cannot {verb} \"{path}\": not a regular file")]
    NotRegularFile {
        /// Operation verb.
        verb: &'static str,
        /// Display path.
        path: String,
    },
    /// The target is not readable UTF-8 text.
    #[error("cannot {verb} \"{path}\": {reason}")]
    NotText {
        /// Operation verb.
        verb: &'static str,
        /// Display path.
        path: String,
        /// `binary file` or `invalid UTF-8 text`.
        reason: &'static str,
    },
    /// `old_string` was not found in the file, or is empty at the provider
    /// boundary (TS `FS_EDIT_NOT_FOUND`).
    #[error("old_string was not found in \"{path}\"")]
    EditNotFound {
        /// Display path.
        path: String,
    },
    /// `old_string` matched more than once without `replace_all` (TS
    /// `FS_AMBIGUOUS_EDIT`).
    #[error(
        "old_string matched {matches} times in \"{path}\"; provide a more specific old_string or set replace_all to true"
    )]
    AmbiguousEdit {
        /// Display path.
        path: String,
        /// Number of occurrences found.
        matches: u64,
    },
    /// The host denied the operation.
    #[error("cannot {verb} \"{path}\": permission denied")]
    PermissionDenied {
        /// Operation verb.
        verb: &'static str,
        /// Display path.
        path: String,
    },
    /// Any other I/O failure; the host error text rides along.
    #[error("cannot {verb} \"{path}\": {detail}")]
    Io {
        /// Operation verb.
        verb: &'static str,
        /// Display path.
        path: String,
        /// The host error text.
        detail: String,
    },
}

impl FsError {
    /// The stable machine-routable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::OutsideRoot { .. } => "FS_OUTSIDE_ROOT",
            Self::NotFound { .. } | Self::OffsetOutOfRange { .. } => "FS_NOT_FOUND",
            Self::NotRegularFile { .. } => "FS_NOT_REGULAR_FILE",
            Self::NotText { .. } => "FS_NOT_TEXT",
            Self::EditNotFound { .. } => "FS_EDIT_NOT_FOUND",
            Self::AmbiguousEdit { .. } => "FS_AMBIGUOUS_EDIT",
            Self::PermissionDenied { .. } => "FS_PERMISSION_DENIED",
            Self::Io { .. } => "FS_IO_ERROR",
        }
    }

    /// Map one host I/O error to the `FS_*` vocabulary for `verb` on `path`,
    /// following the classification of `fileOperationError`
    /// (`packages/util/file-operations`): ENOENT is `FS_NOT_FOUND`, EPERM is
    /// `FS_PERMISSION_DENIED`, a directory where a file is required is
    /// `FS_NOT_REGULAR_FILE`, everything else `FS_IO_ERROR`.
    pub fn from_io(error: &std::io::Error, verb: &'static str, path: &str) -> Self {
        use std::io::ErrorKind;
        match error.kind() {
            ErrorKind::NotFound => Self::NotFound {
                verb,
                path: path.to_string(),
            },
            ErrorKind::PermissionDenied => Self::PermissionDenied {
                verb,
                path: path.to_string(),
            },
            ErrorKind::IsADirectory => Self::NotRegularFile {
                verb,
                path: path.to_string(),
            },
            _ => Self::Io {
                verb,
                path: path.to_string(),
                detail: error.to_string(),
            },
        }
    }
}

/// A search (`glob`/`grep`) failure with its stable `SEARCH_*` code.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    /// The regular expression or glob was rejected (TS `SEARCH_INVALID_PATTERN`).
    #[error("{0}")]
    InvalidPattern(String),
    /// The search could not run or its result could not be produced (TS
    /// `SEARCH_FAILED`).
    #[error("{0}")]
    Failed(String),
}

impl SearchError {
    /// The stable machine-routable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidPattern(_) => "SEARCH_INVALID_PATTERN",
            Self::Failed(_) => "SEARCH_FAILED",
        }
    }
}

/// `ToolArgsError`: violations of the parameter schema and of the value
/// constraints the schema cannot express, as one `invalid arguments: ...`
/// failure (TS `packages/core/tools/src/schema.ts`).
pub fn args_error(violations: Vec<String>) -> ToolFailure {
    ToolFailure::with_info(
        format!("invalid arguments: {}", violations.join("; ")),
        ToolErrorInfo {
            name: ARGS_ERROR_NAME.to_string(),
            code: INVALID_ARGS.to_string(),
            reason: None,
        },
    )
}

/// Classified failure identity of one filesystem or search error.
fn info(name: &str, code: &str) -> ToolErrorInfo {
    ToolErrorInfo {
        name: name.to_string(),
        code: code.to_string(),
        reason: None,
    }
}

impl From<FsError> for ToolFailure {
    fn from(error: FsError) -> Self {
        ToolFailure::with_info(error.to_string(), info(FS_ERROR_NAME, error.code()))
    }
}

impl From<SearchError> for ToolFailure {
    fn from(error: SearchError) -> Self {
        ToolFailure::with_info(error.to_string(), info(SEARCH_ERROR_NAME, error.code()))
    }
}
