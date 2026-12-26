//! The frozen phase-2 corpus: scenario specs and snapshot checkout location.
//!
//! The corpus is pinned by the task (multi-turn, serial-created,
//! session-title-after-turn); the snapshot manifests (`snapshot.yml`) are
//! mirrored here as static data so the crate needs no YAML parser. Phase 3
//! (tool-bearing scenarios) should replace this table with manifest parsing.

use std::path::{Path, PathBuf};

use crate::compare::Comparison;

/// Environment variable overriding the snapshot checkout location.
pub const SNAPSHOTS_ROOT_ENV: &str = "DSH_SNAPSHOTS_ROOT";

/// The fixed SDK session id the TS driver uses (`sdk.snapshot.ts`).
pub const ROOT_SESSION_ID: &str = "fixture-root-session";

const TS_DRIVER_TIME_ZONE: &str = "UTC";

/// One phase-2 scenario: replay input, oracle, and comparison rules.
pub struct ScenarioSpec {
    /// The scenario directory under `snapshots/sdk`.
    pub name: &'static str,
    /// The replay input fixture (highest selected generation).
    pub replay_input: &'static str,
    /// The oracle the persisted log is compared against.
    pub oracle: &'static str,
    /// The expected final assistant text of the last run.
    pub expected_final_response: &'static str,
    /// Caller zone supplied by the snapshot driver independently of the recording.
    pub driver_time_zone: Option<&'static str>,
    /// Replay user commands recorded outside a turn.
    pub replay_standalone_commands: bool,
    /// The deviation-aware comparison rules.
    pub comparison: Comparison,
}

/// The frozen phase-2 corpus.
pub fn phase2_corpus() -> Vec<ScenarioSpec> {
    vec![
        ScenarioSpec {
            name: "multi-turn",
            replay_input: "session.v2.jsonl",
            oracle: "writer.expected.jsonl",
            expected_final_response: "TWO",
            driver_time_zone: Some(TS_DRIVER_TIME_ZONE),
            replay_standalone_commands: false,
            comparison: Comparison::default(),
        },
        ScenarioSpec {
            name: "serial-created",
            replay_input: "session.v4.jsonl",
            oracle: "session.v4.jsonl",
            expected_final_response: "SDK snapshot OK",
            driver_time_zone: Some(TS_DRIVER_TIME_ZONE),
            replay_standalone_commands: false,
            comparison: Comparison {
                approval_policy_differs: true,
                oracle_turn_offset: 1,
                runtime_context_kind_only: true,
                drops: crate::compare::OracleDrops {
                    delivery_accepted: true,
                    aborted_turn_segments: true,
                    next_step_inbox: true,
                    plugin_sourced_messages: true,
                    ..crate::compare::OracleDrops::default()
                },
            },
        },
        ScenarioSpec {
            name: "session-title-after-turn",
            replay_input: "session.v4.jsonl",
            oracle: "session.v4.jsonl",
            expected_final_response: "TITLE_DONE",
            driver_time_zone: Some(TS_DRIVER_TIME_ZONE),
            replay_standalone_commands: false,
            comparison: Comparison {
                drops: crate::compare::OracleDrops {
                    provider_title: true,
                    ..crate::compare::OracleDrops::default()
                },
                ..Comparison::default()
            },
        },
    ]
}

/// Why a scenario test skips.
#[derive(Debug)]
pub struct Skip {
    /// The human-readable reason (printed by the test).
    pub reason: String,
}

/// The snapshot checkout root: `DSH_SNAPSHOTS_ROOT`, else the sibling
/// `deepseek-harness` checkout of this workspace.
pub fn snapshots_root() -> Result<PathBuf, Skip> {
    if let Some(root) = std::env::var_os(SNAPSHOTS_ROOT_ENV) {
        let root = PathBuf::from(root);
        return require_dir(root, "sdk");
    }
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    if let Some(root) = workspace
        .and_then(|root| root.parent().map(|parent| parent.join("deepseek-harness")))
        .map(|checkout| checkout.join("snapshots"))
    {
        return require_dir(root, "sdk");
    }
    Err(Skip {
        reason: format!(
            "no snapshot checkout: set {SNAPSHOTS_ROOT_ENV} or place a deepseek-harness checkout \
             next to the rust-harnes workspace"
        ),
    })
}

/// The scenario directory of `spec` under the snapshot checkout.
pub fn scenario_dir(root: &Path, spec: &ScenarioSpec) -> Result<PathBuf, Skip> {
    let dir = root.join("sdk").join(spec.name);
    if dir.is_dir() {
        return Ok(dir);
    }
    Err(Skip {
        reason: format!("scenario directory {} is missing", dir.display()),
    })
}

fn require_dir(root: PathBuf, child: &str) -> Result<PathBuf, Skip> {
    if root.join(child).is_dir() {
        return Ok(root);
    }
    Err(Skip {
        reason: format!(
            "{} is not a snapshot checkout (no {child}/)",
            root.display()
        ),
    })
}
