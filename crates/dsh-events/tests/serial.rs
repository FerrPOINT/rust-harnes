//! Serial channel tests: strict ordering, bail, error abort, unsubscription
//! (`agent/created` / `agent/turn-stopping` contract).

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use dsh_events::SerialListener;
use dsh_events::agent::Serial;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
enum TestError {
    #[error("boom")]
    Boom,
}

#[derive(Debug)]
struct TurnStopping {
    turn: u64,
}

struct Recorder {
    name: &'static str,
    order: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl SerialListener<TurnStopping, &'static str, TestError> for Recorder {
    async fn handle(&self, event: &TurnStopping) -> Result<Option<&'static str>, TestError> {
        assert!(event.turn > 0);
        self.order.lock().unwrap().push(self.name);
        Ok(None)
    }
}

#[tokio::test]
async fn listeners_run_strictly_in_registration_order() {
    let bus: Serial<TurnStopping, &'static str, TestError> = Serial::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let mut guards = Vec::new();
    for name in ["first", "second", "third"] {
        guards.push(bus.on(Recorder {
            name,
            order: Arc::clone(&order),
        }));
    }

    let result = bus.dispatch(&TurnStopping { turn: 1 }).await.unwrap();

    assert_eq!(result, None);
    assert_eq!(*order.lock().unwrap(), ["first", "second", "third"]);
    drop(guards);
}

#[tokio::test]
async fn first_bail_value_stops_the_chain() {
    let bus: Serial<TurnStopping, &'static str, TestError> = Serial::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let order_one = Arc::clone(&order);
    let _one = bus.on_fn(move |_event: &TurnStopping| {
        let order = Arc::clone(&order_one);
        Box::pin(async move {
            order.lock().unwrap().push("first");
            Ok(None)
        })
    });
    let order_two = Arc::clone(&order);
    let _two = bus.on_fn(move |_event: &TurnStopping| {
        let order = Arc::clone(&order_two);
        Box::pin(async move {
            order.lock().unwrap().push("second");
            Ok(Some("stop"))
        })
    });
    let order_three = Arc::clone(&order);
    let _three = bus.on_fn(move |_event: &TurnStopping| {
        let order = Arc::clone(&order_three);
        Box::pin(async move {
            order.lock().unwrap().push("third");
            Ok(None)
        })
    });

    let result = bus.dispatch(&TurnStopping { turn: 1 }).await.unwrap();

    assert_eq!(result, Some("stop"));
    assert_eq!(*order.lock().unwrap(), ["first", "second"]);
}

#[tokio::test]
async fn listener_error_aborts_the_chain() {
    let bus: Serial<TurnStopping, &'static str, TestError> = Serial::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let _one = bus.on_fn(|_event: &TurnStopping| Box::pin(async move { Err(TestError::Boom) }));
    let order_two = Arc::clone(&order);
    let _two = bus.on_fn(move |_event: &TurnStopping| {
        let order = Arc::clone(&order_two);
        Box::pin(async move {
            order.lock().unwrap().push("second");
            Ok(None)
        })
    });

    let result = bus.dispatch(&TurnStopping { turn: 1 }).await;

    assert_eq!(result.unwrap_err(), TestError::Boom);
    assert!(order.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dropped_listener_is_not_called() {
    let bus: Serial<TurnStopping, &'static str, TestError> = Serial::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let order_one = Arc::clone(&order);
    let one = bus.on_fn(move |_event: &TurnStopping| {
        let order = Arc::clone(&order_one);
        Box::pin(async move {
            order.lock().unwrap().push("first");
            Ok(None)
        })
    });
    let order_two = Arc::clone(&order);
    let _two = bus.on_fn(move |_event: &TurnStopping| {
        let order = Arc::clone(&order_two);
        Box::pin(async move {
            order.lock().unwrap().push("second");
            Ok(None)
        })
    });
    assert!(one.is_active());
    drop(one);

    let result = bus.dispatch(&TurnStopping { turn: 1 }).await.unwrap();

    assert_eq!(result, None);
    assert_eq!(*order.lock().unwrap(), ["second"]);
}
