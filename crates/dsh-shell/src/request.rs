//! The explicit request/spec split (`ShellExecRequest` →
//! [`ShellContext::resolve`] → [`ShellExecSpec`]).
//!
//! Port of the seam contract of `packages/shell/shell/src/types.ts` and the
//! `LocalBashExecutor.resolve` defaulting of
//! `packages/shell/bash-local/src/index.ts`: the request is what a caller
//! (the model-facing tool) supplies; `resolve` owns every default and cap and
//! returns a fully-specified spec; execution receives only the spec. There
//! are no hidden defaults inside the run path.

use std::path::PathBuf;

use crate::ShellContext;
use crate::error::ShellError;

/// A caller's execution REQUEST (`ShellExecRequest` in TS): optional fields
/// are filled by [`ShellContext::resolve`] from the deployment configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellExecRequest {
    /// The bash command line (run through `eval` in the persistent shell).
    pub command: String,
    /// Working directory override; a relative path resolves against the
    /// workspace root. An explicit workdir becomes the persistent shell's
    /// current directory (a `cd` the following calls inherit).
    pub workdir: Option<String>,
    /// Timeout override in milliseconds (capped by the configuration).
    pub timeout_ms: Option<u64>,
}

/// A resolved execution spec (`ShellExecSpec` in TS): every field explicit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellExecSpec {
    /// The bash command line.
    pub command: String,
    /// The workdir echoed into the canonical value's `cwd` when the marker
    /// did not report one (and the spawn directory of a fresh shell).
    pub default_workdir: PathBuf,
    /// The explicitly requested workdir: the command is preceded by a
    /// persistent `cd` to it. `None` keeps the shell's current directory.
    pub requested_workdir: Option<PathBuf>,
    /// The effective timeout in milliseconds (after defaulting and capping).
    pub timeout_ms: u64,
    /// Per-stream in-memory output cap in bytes.
    pub max_output_bytes: usize,
    /// Per-stream spill-file cap in bytes.
    pub max_spill_bytes: usize,
}

impl ShellContext {
    /// Apply the configuration's defaults and caps to a request (the TS
    /// `LocalBashExecutor.resolve`): fill the timeout from
    /// `default_timeout_ms`, clamp it to `max_timeout_ms`, and resolve the
    /// working directory against the workspace root (a relative request
    /// path is joined lexically, an absolute path wins — the TS
    /// `resolveWorkdir`).
    pub fn resolve(&self, request: ShellExecRequest) -> Result<ShellExecSpec, ShellError> {
        self.config.assert_serviceable()?;
        let timeout_ms = request
            .timeout_ms
            .unwrap_or(self.config.default_timeout_ms)
            .min(self.config.max_timeout_ms);
        let requested_workdir = request.workdir.map(|workdir| {
            let path = PathBuf::from(&workdir);
            if path.is_absolute() {
                path
            } else {
                self.root.join(path)
            }
        });
        Ok(ShellExecSpec {
            command: request.command,
            default_workdir: requested_workdir
                .clone()
                .unwrap_or_else(|| self.root.clone()),
            requested_workdir,
            timeout_ms,
            max_output_bytes: self.config.max_output_bytes,
            max_spill_bytes: self.config.max_spill_bytes,
        })
    }
}
