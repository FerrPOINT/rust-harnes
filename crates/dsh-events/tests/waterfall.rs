//! Waterfall chain tests: registration order, short-circuit, result
//! replacement, mid-dispatch removal, typed errors.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use dsh_events::agent::{Subscription, Waterfall};
use dsh_events::{Next, WaterfallListener};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
enum TestError {
    #[error("boom")]
    Boom,
    #[error("cancelled")]
    Cancelled,
}

#[derive(Debug, Default)]
struct Request {
    tags: Vec<&'static str>,
}

#[derive(Debug, PartialEq, Eq)]
struct Decision {
    detail: String,
}

fn decision_of(detail: &str) -> Decision {
    Decision {
        detail: detail.to_string(),
    }
}

struct Tag {
    name: &'static str,
    order: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl WaterfallListener<Request, Decision, TestError> for Tag {
    async fn handle(
        &self,
        args: &mut Request,
        next: Next<'_, Request, Decision, TestError>,
    ) -> Result<Decision, TestError> {
        self.order.lock().unwrap().push(self.name);
        args.tags.push(self.name);
        next.call(args).await
    }
}

#[tokio::test]
async fn listeners_run_outermost_first_in_registration_order() {
    let chain: Waterfall<Request, Decision, TestError> = Waterfall::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let mut guards = Vec::new();
    for name in ["first", "second", "third"] {
        guards.push(chain.on(Tag {
            name,
            order: Arc::clone(&order),
        }));
    }

    let mut request = Request::default();
    let decision = chain
        .dispatch(&mut request, |args: &mut Request| {
            Box::pin(async move {
                args.tags.push("terminal");
                Ok(decision_of("base"))
            })
        })
        .await
        .unwrap();

    assert_eq!(*order.lock().unwrap(), ["first", "second", "third"]);
    assert_eq!(request.tags, ["first", "second", "third", "terminal"]);
    assert_eq!(decision, decision_of("base"));
}

#[tokio::test]
async fn mutations_thread_through_and_results_wrap_on_the_way_out() {
    let chain: Waterfall<Request, Decision, TestError> = Waterfall::new();

    let _one = chain.on_fn(
        |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            Box::pin(async move {
                args.tags.push("outer");
                let mut decision = next.call(args).await?;
                decision.detail.push_str("+outer");
                Ok(decision)
            })
        },
    );
    let _two = chain.on_fn(
        |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            Box::pin(async move {
                args.tags.push("inner");
                let mut decision = next.call(args).await?;
                decision.detail.push_str("+inner");
                Ok(decision)
            })
        },
    );

    let mut request = Request::default();
    let decision = chain
        .dispatch(&mut request, |args: &mut Request| {
            Box::pin(async move {
                args.tags.push("terminal");
                Ok(decision_of("base"))
            })
        })
        .await
        .unwrap();

    assert_eq!(request.tags, ["outer", "inner", "terminal"]);
    assert_eq!(decision, decision_of("base+inner+outer"));
}

#[tokio::test]
async fn short_circuit_skips_downstream_listeners_and_terminal() {
    let chain: Waterfall<Request, Decision, TestError> = Waterfall::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    let terminal_ran = Arc::new(AtomicBool::new(false));

    let order_first = Arc::clone(&order);
    let _one = chain.on_fn(
        move |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            let order = Arc::clone(&order_first);
            Box::pin(async move {
                order.lock().unwrap().push("first");
                // The outer link still sees the short-circuit value.
                next.call(args).await
            })
        },
    );
    let order_second = Arc::clone(&order);
    let _two = chain.on_fn(
        move |_args: &mut Request, _next: Next<'_, Request, Decision, TestError>| {
            let order = Arc::clone(&order_second);
            Box::pin(async move {
                order.lock().unwrap().push("second");
                Ok(decision_of("veto"))
            })
        },
    );
    let order_third = Arc::clone(&order);
    let _three = chain.on_fn(
        move |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            let order = Arc::clone(&order_third);
            Box::pin(async move {
                order.lock().unwrap().push("third");
                next.call(args).await
            })
        },
    );

    let ran = Arc::clone(&terminal_ran);
    let mut request = Request::default();
    let decision = chain
        .dispatch(&mut request, move |_args: &mut Request| {
            let ran = Arc::clone(&ran);
            Box::pin(async move {
                ran.store(true, Ordering::SeqCst);
                Ok(decision_of("base"))
            })
        })
        .await
        .unwrap();

    assert_eq!(decision, decision_of("veto"));
    assert_eq!(*order.lock().unwrap(), ["first", "second"]);
    assert!(!terminal_ran.load(Ordering::SeqCst));
}

#[tokio::test]
async fn result_replacement_after_next_wins_over_the_chain() {
    let chain: Waterfall<Request, Decision, TestError> = Waterfall::new();

    let _one = chain.on_fn(
        |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            Box::pin(async move {
                let _downstream = next.call(args).await?;
                Ok(decision_of("replaced"))
            })
        },
    );

    let mut request = Request::default();
    let decision = chain
        .dispatch(&mut request, |_args: &mut Request| {
            Box::pin(async move { Ok(decision_of("base")) })
        })
        .await
        .unwrap();

    assert_eq!(decision, decision_of("replaced"));
}

#[tokio::test]
async fn listener_error_aborts_the_chain_with_the_typed_error() {
    let chain: Waterfall<Request, Decision, TestError> = Waterfall::new();
    let downstream_ran = Arc::new(AtomicBool::new(false));

    let _one = chain.on_fn(
        |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            Box::pin(async move { next.call(args).await })
        },
    );
    let _two = chain.on_fn(
        |_args: &mut Request, _next: Next<'_, Request, Decision, TestError>| {
            Box::pin(async move { Err(TestError::Boom) })
        },
    );
    let ran = Arc::clone(&downstream_ran);
    let _three = chain.on_fn(
        move |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            let ran = Arc::clone(&ran);
            Box::pin(async move {
                ran.store(true, Ordering::SeqCst);
                next.call(args).await
            })
        },
    );

    let mut request = Request::default();
    let result = chain
        .dispatch(&mut request, |_args: &mut Request| {
            Box::pin(async move { Ok(decision_of("base")) })
        })
        .await;

    assert_eq!(result.unwrap_err(), TestError::Boom);
    assert!(!downstream_ran.load(Ordering::SeqCst));
}

#[tokio::test]
async fn cancellation_is_a_typed_listener_error() {
    let chain: Waterfall<Request, Decision, TestError> = Waterfall::new();
    let cancelled = Arc::new(AtomicBool::new(true));

    let flag = Arc::clone(&cancelled);
    let _one = chain.on_fn(
        move |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            let flag = Arc::clone(&flag);
            Box::pin(async move {
                if flag.load(Ordering::SeqCst) {
                    return Err(TestError::Cancelled);
                }
                next.call(args).await
            })
        },
    );

    let mut request = Request::default();
    let result = chain
        .dispatch(&mut request, |_args: &mut Request| {
            Box::pin(async move { Ok(decision_of("base")) })
        })
        .await;

    assert_eq!(result.unwrap_err(), TestError::Cancelled);
}

#[tokio::test]
async fn removed_listener_is_skipped_as_if_it_delegated() {
    let chain: Waterfall<Request, Decision, TestError> = Waterfall::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    let slot: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));

    let slot_first = Arc::clone(&slot);
    let order_first = Arc::clone(&order);
    let _one = chain.on_fn(
        move |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            let slot = Arc::clone(&slot_first);
            let order = Arc::clone(&order_first);
            Box::pin(async move {
                order.lock().unwrap().push("first");
                // Unsubscribe the middle listener mid-dispatch, before delegating.
                drop(slot.lock().unwrap().take());
                next.call(args).await
            })
        },
    );
    let order_second = Arc::clone(&order);
    let two = chain.on_fn(
        move |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            let order = Arc::clone(&order_second);
            Box::pin(async move {
                order.lock().unwrap().push("second");
                next.call(args).await
            })
        },
    );
    *slot.lock().unwrap() = Some(two);
    let order_third = Arc::clone(&order);
    let _three = chain.on_fn(
        move |args: &mut Request, next: Next<'_, Request, Decision, TestError>| {
            let order = Arc::clone(&order_third);
            Box::pin(async move {
                order.lock().unwrap().push("third");
                next.call(args).await
            })
        },
    );

    let mut request = Request::default();
    let decision = chain
        .dispatch(&mut request, |_args: &mut Request| {
            Box::pin(async move { Ok(decision_of("base")) })
        })
        .await
        .unwrap();

    assert_eq!(decision, decision_of("base"));
    assert_eq!(*order.lock().unwrap(), ["first", "third"]);
}

#[tokio::test]
async fn dropping_the_last_listener_leaves_the_terminal() {
    let chain: Waterfall<Request, Decision, TestError> = Waterfall::new();

    let one = chain.on_fn(
        |_args: &mut Request, _next: Next<'_, Request, Decision, TestError>| {
            Box::pin(async move { Ok(decision_of("listener")) })
        },
    );
    drop(one);

    let mut request = Request::default();
    let decision = chain
        .dispatch(&mut request, |_args: &mut Request| {
            Box::pin(async move { Ok(decision_of("base")) })
        })
        .await
        .unwrap();

    assert_eq!(decision, decision_of("base"));
}

#[tokio::test]
async fn empty_chain_runs_the_terminal_directly() {
    let chain: Waterfall<Request, Decision, TestError> = Waterfall::new();

    let mut request = Request::default();
    let decision = chain
        .dispatch(&mut request, |args: &mut Request| {
            Box::pin(async move {
                args.tags.push("terminal");
                Ok(decision_of("base"))
            })
        })
        .await
        .unwrap();

    assert_eq!(decision, decision_of("base"));
    assert_eq!(request.tags, ["terminal"]);
}
