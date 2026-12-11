//! Resolved caps of the shell tool (the TS plugin `Config` after
//! defaulting). Defaults equal the TS constants of
//! `packages/shell/bash-local`; only the deployment-varying knobs are
//! configurable here.

use std::path::PathBuf;

use crate::error::ShellError;

/// Default foreground timeout of one command (TS `timeoutMs`).
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// Upper bound for per-call timeout overrides (TS `maxTimeoutMs`).
pub const MAX_TIMEOUT_MS: u64 = 600_000;
/// Per-stream in-memory output cap in bytes; overflow spills to a file and
/// the model sees the retained tail (TS `maxOutputBytes`).
pub const MAX_OUTPUT_BYTES: usize = 64_000;
/// Per-stream spill-file cap in bytes; a larger stream retains only its
/// in-memory tail (TS `maxSpillBytes`).
pub const MAX_SPILL_BYTES: usize = 64 * 1024 * 1024;

/// Deployment-resolved caps of the shell tool.
#[derive(Debug, Clone)]
pub struct ShellToolsConfig {
    /// Default timeout of one command in milliseconds.
    pub default_timeout_ms: u64,
    /// Upper bound for per-call `timeoutMs` overrides.
    pub max_timeout_ms: u64,
    /// Per-stream in-memory output cap in bytes (the retained tail).
    pub max_output_bytes: usize,
    /// Per-stream spill-file cap in bytes.
    pub max_spill_bytes: usize,
    /// Root of the spill store (executor-level full-stream files and the
    /// retention hook's complete results). `None` uses a lazily created
    /// private per-process directory under the OS temp dir.
    pub spill_root: Option<PathBuf>,
    /// Token budget of the retained inline result (the TS spill-policy
    /// `maxInlineTokens`). `None` disables the retention hook: results pass
    /// through unmodified.
    pub max_inline_tokens: Option<usize>,
}

impl Default for ShellToolsConfig {
    fn default() -> Self {
        Self {
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            max_timeout_ms: MAX_TIMEOUT_MS,
            max_output_bytes: MAX_OUTPUT_BYTES,
            max_spill_bytes: MAX_SPILL_BYTES,
            spill_root: None,
            max_inline_tokens: None,
        }
    }
}

impl ShellToolsConfig {
    /// Reject a resolved configuration no command could run with (the TS
    /// `assertServiceableBashConfig`): every budget must be positive.
    pub fn assert_serviceable(&self) -> Result<(), ShellError> {
        for (field, value) in [
            ("timeoutMs", self.default_timeout_ms as usize),
            ("maxTimeoutMs", self.max_timeout_ms as usize),
            ("maxOutputBytes", self.max_output_bytes),
            ("maxSpillBytes", self.max_spill_bytes),
        ] {
            if value == 0 {
                return Err(ShellError::Config { field });
            }
        }
        Ok(())
    }
}
