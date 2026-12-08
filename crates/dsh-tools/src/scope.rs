//! Scope and source identities.
//!
//! TS scopes are object identities (`ScopeKey = object`) linked into a parent
//! chain by `@deepseek-ai/dsh-scope`. The Rust port keeps the same shape with
//! opaque numeric ids owned by a [`crate::ToolRegistry`]: the registry creates
//! scopes, records the parent links, and walks the chain on every lookup.

use std::sync::atomic::{AtomicU64, Ordering};

/// Identity of one contribution scope (an agent scope in TS terms).
///
/// `None` passed to registry methods denotes the unscoped view, whose
/// contributions live in the global layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeId(pub(crate) u64);

impl ScopeId {
    /// The raw numeric id (for diagnostics only).
    pub fn raw(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for ScopeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "scope#{}", self.0)
    }
}

/// Identity of an includable tool source, used for inclusion-cycle detection.
///
/// Every [`crate::ToolRegistry`] mints one at construction; foreign
/// [`crate::ToolSource`] implementations must mint their own with
/// [`SourceId::new`] so a cycle back into the same source is detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceId(u64);

impl SourceId {
    /// Mint a fresh, process-unique source id.
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for SourceId {
    fn default() -> Self {
        Self::new()
    }
}
