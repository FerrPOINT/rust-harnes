//! The crate error type: typed failures, no panics outside tests.

use std::path::PathBuf;

/// One failure of the snapshot-parity runner.
#[derive(Debug, thiserror::Error)]
pub enum ParityError {
    /// A filesystem operation failed.
    #[error("io error at {path}: {source}")]
    Io {
        /// The path being read or written.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// A JSONL line did not parse.
    #[error("invalid JSON at {path} line {line}: {source}")]
    Jsonl {
        /// The file being parsed (`<memory>` for in-memory text).
        path: String,
        /// The 1-based line number.
        line: usize,
        /// The underlying error.
        source: serde_json::Error,
    },
    /// A static normalization pattern did not compile.
    #[error("normalization pattern {name} is invalid: {source}")]
    Pattern {
        /// The pattern's role.
        name: &'static str,
        /// The underlying error.
        source: regex::Error,
    },
    /// `decodeSeqRanges` rejected a stored `sourceEventSeqs` value.
    #[error("invalid sourceEventSeqs: {0}")]
    SeqRanges(String),
    /// The session log does not start with a session header.
    #[error("session snapshot must start with a session header")]
    MissingSessionHeader,
    /// The replay input carries no extractable assistant stream.
    #[error("replay derivation failed: {0}")]
    Replay(String),
    /// The `dsh-sdk-server` binary could not be built or located.
    #[error("dsh-sdk-server binary unavailable: {0}")]
    Binary(String),
    /// The server process or the wire protocol failed.
    #[error("sdk-server wire error: {0}")]
    Wire(String),
    /// The server returned a JSON-RPC error.
    #[error("JSON-RPC error {code}: {message}")]
    Rpc {
        /// The wire error code.
        code: i64,
        /// The wire error message.
        message: String,
    },
    /// A comparison found a difference.
    #[error("comparison failed: {0}")]
    Mismatch(String),
}

impl ParityError {
    /// Attach a path to an IO error.
    pub fn io(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}

/// Parse one JSONL text into records, reporting line numbers.
pub fn parse_jsonl(text: &str, path: &str) -> Result<Vec<serde_json::Value>, ParityError> {
    text.split('\n')
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str(line).map_err(|source| ParityError::Jsonl {
                path: path.to_string(),
                line: index + 1,
                source,
            })
        })
        .collect()
}
