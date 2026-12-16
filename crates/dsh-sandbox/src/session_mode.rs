//! Per-session sandbox-mode override: the session log as the store (port of
//! `packages/sandbox/sandbox-policy/src/session-mode.ts`). A runtime switch is
//! recorded as one `sandbox/mode` event on the session it applies to;
//! `effective = fold state ?? the deployment default`, so an override survives
//! restart by replay, two sessions can never see each other's state, and there
//! is no external config store. The event is log-only (the `approval/*`
//! precedent): durable and replayable, never in the model transcript.

use dsh_protocol::events::{DelegationSource, SandboxMode, SandboxModeData, SessionEventKind};

/// Every [`SandboxMode`], for option advertisement and runtime validation of
/// untrusted mode strings (TS `SANDBOX_MODES`).
pub const SANDBOX_MODES: [SandboxMode; 3] = [
    SandboxMode::ReadOnly,
    SandboxMode::WorkspaceWrite,
    SandboxMode::DangerFullAccess,
];

/// THE write-path payload of a session's sandbox-mode override (TS
/// `setSandboxMode`): exactly one `sandbox/mode` event — the switch IS its
/// event; nothing mutates mode state out of band. The caller appends the
/// returned kind through its session handle; the override takes effect on the
/// session's next confined call.
pub fn sandbox_mode_event(mode: SandboxMode) -> SessionEventKind {
    SessionEventKind::SandboxMode(SandboxModeData { mode, source: None })
}

/// The delegation-seeded variant of [`sandbox_mode_event`]
/// (`source: 'delegation'`), written into a child session at delegation.
pub fn sandbox_mode_delegation_event(mode: SandboxMode) -> SessionEventKind {
    SessionEventKind::SandboxMode(SandboxModeData {
        mode,
        source: Some(DelegationSource::Expected),
    })
}

/// The `sandboxMode` projection fold (TS registers it with `stateVersion` 1):
/// the session's override is the LAST logged `sandbox/mode` mode, or none
/// without one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SandboxModeFold {
    state: Option<SandboxMode>,
}

impl SandboxModeFold {
    /// The unit's `stateVersion` from its TS definition.
    pub const STATE_VERSION: u32 = 1;

    /// A fresh fold without any event.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one event of the session log.
    pub fn apply(&mut self, kind: &SessionEventKind) {
        if let SessionEventKind::SandboxMode(data) = kind {
            self.state = Some(data.mode);
        }
    }

    /// The last logged mode, or `None` without one (TS
    /// `SandboxPolicyService.overrideOf`).
    pub fn state(&self) -> Option<SandboxMode> {
        self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_modes_list_every_mode() {
        assert_eq!(
            SANDBOX_MODES,
            [
                SandboxMode::ReadOnly,
                SandboxMode::WorkspaceWrite,
                SandboxMode::DangerFullAccess
            ]
        );
    }

    #[test]
    fn the_event_payload_matches_the_ts_wire_form() {
        let kind = sandbox_mode_event(SandboxMode::WorkspaceWrite);
        let wire = serde_json::to_value(&kind).expect("serializes");
        assert_eq!(
            wire,
            serde_json::json!({"type": "sandbox/mode", "data": {"mode": "workspace-write"}})
        );

        let delegated = sandbox_mode_delegation_event(SandboxMode::ReadOnly);
        let wire = serde_json::to_value(&delegated).expect("serializes");
        assert_eq!(
            wire,
            serde_json::json!({"type": "sandbox/mode", "data": {"mode": "read-only", "source": "delegation"}})
        );
    }

    #[test]
    fn the_fold_keeps_the_last_switch_or_none() {
        let mut fold = SandboxModeFold::new();
        assert_eq!(SandboxModeFold::STATE_VERSION, 1);
        assert_eq!(fold.state(), None);
        fold.apply(&sandbox_mode_event(SandboxMode::WorkspaceWrite));
        fold.apply(&sandbox_mode_event(SandboxMode::ReadOnly));
        assert_eq!(fold.state(), Some(SandboxMode::ReadOnly));
        // Unrelated events do not move the fold.
        let title = SessionEventKind::SessionTitle(dsh_protocol::events::SessionTitleData {
            title: "t".to_string(),
            message_seqs: Vec::new(),
            source: dsh_protocol::events::SessionTitleSource::Fallback,
        });
        fold.apply(&title);
        assert_eq!(fold.state(), Some(SandboxMode::ReadOnly));
    }
}
