//! dsh-sandbox — process-confinement policy and admission seam.
//!
//! Rust port of the TypeScript `packages/sandbox` group of the DeepSeek
//! Harness:
//!
//! - [`policy`]: the capability vocabulary of `packages/sandbox/sandbox`
//!   (`SandboxMode`, `SandboxPolicy`, `ConfinedArgv`, the `SandboxProvider`
//!   seam). Process confinement shares the host kernel and filesystem;
//!   containers, microVMs, and remote execution replace the seam instead.
//! - [`roots`]: the writable-root derivation (`writableRoots` /
//!   `workspaceWritableRoots`) every enforcement dialect shares.
//! - [`diagnostics`]: runner-failure and denial classification
//!   (`classifyRunnerFailure`, `matchesSignature`, `isRunnerSpawnFailure`).
//! - [`escalation`] + [`locales`]: the `sandbox_permissions` widening ladder,
//!   approval choreography (`approveEscalation`), and the localized approval
//!   texts.
//! - [`remote`]: the derivation of the policy an environment run carries
//!   (`remoteSandboxPolicy`).
//! - [`service`]: `packages/sandbox/sandbox-policy` — the deployment default
//!   plus per-session resolution home (`ctx.sandboxPolicy`).
//! - [`session_mode`]: the `sandbox/mode` session kit: the write path event
//!   and its fold.
//! - [`local`]: the API surface of `packages/sandbox/sandbox-local` —
//!   `LocalSandboxProvider` with Bubblewrap on Linux and Seatbelt on macOS.
//!
//! `packages/sandbox/sandbox-windows-acl` is deliberately not ported (Windows
//! ACL mechanics are outside the Rust kernel's scope); on hosts without a
//! usable runner [`policy::SandboxProvider::confine`] fails closed with
//! `SANDBOX_UNAVAILABLE` instead of running unconfined.

pub mod diagnostics;
pub mod error;
pub mod escalation;
pub mod local;
pub mod locales;
pub mod policy;
pub mod remote;
pub mod roots;
pub mod service;
pub mod session_mode;

pub use error::{
    SANDBOX_INVALID_ROOT, SANDBOX_PREPARATION_ERROR_CODES, SANDBOX_PREPARATION_FAILED,
    SANDBOX_UNAVAILABLE, SandboxConfigError, SandboxError,
};
pub use escalation::{
    ESCALATION_TARGETS, EscalationApproval, EscalationApprover, EscalationEnvironment,
    EscalationFailure, EscalationOutcome, EscalationRequest, approve_escalation,
    escalation_hint_marker, sandbox_denial_marker, sandbox_permissions_description,
    validate_escalation_args, wider_modes,
};
pub use locales::{LocalizedReason, escalation_display_reason};
pub use policy::{
    ConfinedArgv, ConfinedSandboxMode, RunnerFailureMatch, RunnerFailureRule, SandboxEnforcement,
    SandboxExecutionPolicy, SandboxPolicy, SandboxProvider, mode_str,
};
pub use remote::remote_sandbox_policy;
pub use roots::{canonical_path, workspace_writable_roots, writable_roots};
pub use service::{
    SandboxPolicyConfig, SandboxPolicyRequest, SandboxPolicyService, SessionPolicyContext,
    WritableRootRegistration, render_policy_context,
};
pub use session_mode::{SANDBOX_MODES, SandboxModeFold, sandbox_mode_event};

pub use dsh_protocol::events::SandboxMode;
