//! Golden-session replay gate: the four single-turn scenarios of
//! `fixtures/session` must reproduce their recorded v4 logs.

mod common;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_turn() {
    let run = common::run_scenario("text-turn").await;
    common::assert_golden("text-turn", &run);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_call_turn() {
    let run = common::run_scenario("tool-call-turn").await;
    common::assert_golden("tool-call-turn", &run);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_tool_calls() {
    let run = common::run_scenario("parallel-tool-calls").await;
    common::assert_golden("parallel-tool-calls", &run);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_response_retry_current() {
    let run = common::run_scenario("empty-response-retry-current").await;
    common::assert_golden("empty-response-retry-current", &run);
}
