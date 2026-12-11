//! The recorded `snapshots/sdk/goal-rounds` session of the TS harness,
//! replayed against the Rust tools. Per the dsh-snapshot-parity convention
//! the test reports SKIP when no `deepseek-harness` snapshot checkout is
//! available (`DSH_SNAPSHOTS_ROOT` or a sibling checkout).

mod common;

use common::{replay_goal_rounds, snapshots_root};

#[tokio::test]
async fn sdk_goal_rounds_snapshot_replays() {
    let root = match snapshots_root() {
        Ok(root) => root,
        Err(skip) => {
            println!("SKIP sdk_goal_rounds_snapshot_replays: {}", skip.reason);
            return;
        }
    };
    let path = root.join("sdk/goal-rounds/session.v4.jsonl");
    if !path.is_file() {
        println!(
            "SKIP sdk_goal_rounds_snapshot_replays: {} is missing",
            path.display()
        );
        return;
    }
    replay_goal_rounds(&path).await;
}
