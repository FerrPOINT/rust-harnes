//! Emit channel tests: observation order, failure aggregation, unsubscription.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use dsh_events::EmitListener;
use dsh_events::capability::Emitter;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
enum TestError {
    #[error("boom {0}")]
    Boom(&'static str),
}

#[derive(Debug)]
struct FsObserved {
    path: &'static str,
}

struct Recorder {
    name: &'static str,
    order: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl EmitListener<FsObserved, TestError> for Recorder {
    async fn handle(&self, event: &FsObserved) -> Result<(), TestError> {
        assert_eq!(event.path, "/tmp/x");
        self.order.lock().unwrap().push(self.name);
        Ok(())
    }
}

#[tokio::test]
async fn listeners_observe_in_registration_order() {
    let bus: Emitter<FsObserved, TestError> = Emitter::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let mut guards = Vec::new();
    for name in ["first", "second", "third"] {
        guards.push(bus.on(Recorder {
            name,
            order: Arc::clone(&order),
        }));
    }

    bus.dispatch(&FsObserved { path: "/tmp/x" }).await.unwrap();

    assert_eq!(*order.lock().unwrap(), ["first", "second", "third"]);
    drop(guards);
}

#[tokio::test]
async fn failures_are_aggregated_and_do_not_stop_observation() {
    let bus: Emitter<FsObserved, TestError> = Emitter::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let order_one = Arc::clone(&order);
    let _one = bus.on_fn(move |_event: &FsObserved| {
        let order = Arc::clone(&order_one);
        Box::pin(async move {
            order.lock().unwrap().push("first");
            Err(TestError::Boom("one"))
        })
    });
    let order_two = Arc::clone(&order);
    let _two = bus.on_fn(move |_event: &FsObserved| {
        let order = Arc::clone(&order_two);
        Box::pin(async move {
            order.lock().unwrap().push("second");
            Ok(())
        })
    });
    let order_three = Arc::clone(&order);
    let _three = bus.on_fn(move |_event: &FsObserved| {
        let order = Arc::clone(&order_three);
        Box::pin(async move {
            order.lock().unwrap().push("third");
            Err(TestError::Boom("three"))
        })
    });

    let result = bus.dispatch(&FsObserved { path: "/tmp/x" }).await;

    let error = result.unwrap_err();
    assert_eq!(
        error.failures(),
        &[TestError::Boom("one"), TestError::Boom("three")]
    );
    assert_eq!(
        error.to_string(),
        "2 listener(s) failed while observing an event"
    );
    assert_eq!(*order.lock().unwrap(), ["first", "second", "third"]);
}

#[tokio::test]
async fn zero_listeners_is_ok() {
    let bus: Emitter<FsObserved, TestError> = Emitter::new();
    bus.dispatch(&FsObserved { path: "/tmp/x" }).await.unwrap();
}
