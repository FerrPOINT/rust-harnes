//! Golden replay of `fixtures/sdk/goal-rounds`: the recorded goal lifecycle
//! (create, two admitted rounds, `get_goal`, `update_goal complete`, the
//! deferred wrap-up) reproduced against the real tools through the pipeline.

mod common;

use common::{fixtures_root, replay_goal_rounds};

#[tokio::test]
async fn goal_rounds_fixture_replays() {
    replay_goal_rounds(&fixtures_root().join("sdk/goal-rounds/session.v4.jsonl")).await;
}
