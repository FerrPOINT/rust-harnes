//! Shared driver for the snapshot-parity scenario tests: run one scenario of
//! the frozen phase-2 corpus against the real `dsh-sdk-server` binary and
//! check the run result, the notification stream, and the persisted session
//! log against the normalized oracle.

#![allow(dead_code)]

use dsh_snapshot_parity::compare;
use dsh_snapshot_parity::corpus::{self, ScenarioSpec};
use dsh_snapshot_parity::error::parse_jsonl;
use dsh_snapshot_parity::normalize::{self, CwdPathMode, NormalizeContext};
use dsh_snapshot_parity::runner::{self, RunOutcome};

/// One finished scenario run plus the scratch lifetime guard.
pub struct Evidence {
    /// The collected run evidence.
    pub outcome: RunOutcome,
    /// Keeps the scratch directory alive for diagnostics.
    pub work: tempfile::TempDir,
}

/// Run the scenario, or print `SKIP` and return `None` when the snapshot
/// checkout is unavailable.
pub async fn run_or_skip(spec: &ScenarioSpec) -> Option<Evidence> {
    let root = match corpus::snapshots_root() {
        Ok(root) => root,
        Err(skip) => {
            eprintln!("SKIP {}: {}", spec.name, skip.reason);
            return None;
        }
    };
    let dir = match corpus::scenario_dir(&root, spec) {
        Ok(dir) => dir,
        Err(skip) => {
            eprintln!("SKIP {}: {}", spec.name, skip.reason);
            return None;
        }
    };
    let work = tempfile::tempdir().expect("scratch dir");
    let outcome = runner::run_scenario(spec, &dir, work.path())
        .await
        .unwrap_or_else(|error| panic!("{}: run failed: {error}", spec.name));
    Some(Evidence { outcome, work })
}

/// The raw oracle text of the scenario.
pub fn oracle_text(spec: &ScenarioSpec) -> String {
    let root = corpus::snapshots_root().expect("the checkout was present for the run");
    let dir = corpus::scenario_dir(&root, spec).expect("the scenario dir was present for the run");
    std::fs::read_to_string(dir.join(spec.oracle)).expect("the oracle file reads")
}

/// The full phase-2 assertion set: run result, notification stream, and the
/// persisted log against the normalized oracle.
pub fn assert_full_parity(spec: &ScenarioSpec, evidence: &Evidence) {
    let outcome = &evidence.outcome;
    let log = parse_jsonl(&outcome.log_text, "<actual>").expect("the actual log parses");

    // Run result: the receipt ids and the final assistant text.
    assert!(
        outcome.receipts.iter().all(|id| !id.is_empty()),
        "{}: every prompt receipt carries a messageId: {:?}",
        spec.name,
        outcome.receipts
    );
    let response = compare::final_response(&log).expect("the log has an assistant message");
    assert_eq!(
        response, spec.expected_final_response,
        "{}: final response",
        spec.name
    );

    // Notification stream: self-consistency with the durable log and the
    // running/idle status bracket.
    compare::check_notification_self_consistency(spec.name, &log, &outcome.notifications)
        .unwrap_or_else(|error| panic!("{error}"));
    compare::check_status_bracket(spec.name, &outcome.notifications)
        .unwrap_or_else(|error| panic!("{error}"));

    // Persisted log vs oracle under the ported TS normalization. As in the TS
    // harness, actual and expected are normalized independently.
    let ctx = NormalizeContext {
        session_ids: Vec::new(),
        cwd: outcome.workspace.clone(),
        cwd_aliases: Vec::new(),
    };
    let normalize_one = |text: &str| {
        normalize::normalize_session_snapshots(
            std::slice::from_ref(&text.to_string()),
            &ctx,
            CwdPathMode::Canonical,
            true,
        )
        .expect("the log normalizes")
        .into_iter()
        .next()
        .expect("one normalized log")
    };
    let actual_normalized = parse_jsonl(&normalize_one(&outcome.log_text), "<actual-normalized>")
        .expect("the normalized actual parses");
    let oracle_normalized = parse_jsonl(&normalize_one(&oracle_text(spec)), "<oracle-normalized>")
        .expect("the normalized oracle parses");
    compare::compare_logs(
        spec.name,
        &oracle_normalized,
        &actual_normalized,
        &spec.comparison,
    )
    .unwrap_or_else(|error| panic!("{error}"));
}
