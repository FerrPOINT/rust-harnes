//! Unsubscription race semantics, fixed for every mode.
//!
//! A dispatch walks a snapshot of the listener table taken at its start and
//! re-checks liveness at each listener's turn: a guard dropped before its
//! listener's turn prevents the call, while registrations during a dispatch
//! apply from the next dispatch.

use std::sync::{Arc, Mutex};

use std::convert::Infallible;

use dsh_events::agent::{Emitter, Serial, Subscription};

#[derive(Debug)]
struct AgentStatus;

#[tokio::test]
async fn unsubscribe_during_emit_dispatch_skips_the_pending_listener() {
    let bus: Emitter<AgentStatus, Infallible> = Emitter::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    let slot: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));

    let slot_first = Arc::clone(&slot);
    let order_first = Arc::clone(&order);
    let _one = bus.on_fn(move |_event: &AgentStatus| {
        let slot = Arc::clone(&slot_first);
        let order = Arc::clone(&order_first);
        Box::pin(async move {
            order.lock().unwrap().push("first");
            drop(slot.lock().unwrap().take());
            Ok(())
        })
    });
    let order_second = Arc::clone(&order);
    let two = bus.on_fn(move |_event: &AgentStatus| {
        let order = Arc::clone(&order_second);
        Box::pin(async move {
            order.lock().unwrap().push("second");
            Ok(())
        })
    });
    *slot.lock().unwrap() = Some(two);
    let order_third = Arc::clone(&order);
    let _three = bus.on_fn(move |_event: &AgentStatus| {
        let order = Arc::clone(&order_third);
        Box::pin(async move {
            order.lock().unwrap().push("third");
            Ok(())
        })
    });

    bus.dispatch(&AgentStatus).await.unwrap();

    assert_eq!(*order.lock().unwrap(), ["first", "third"]);
}

#[tokio::test]
async fn unsubscribe_during_serial_dispatch_skips_the_pending_listener() {
    let bus: Serial<AgentStatus, (), Infallible> = Serial::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    let slot: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));

    let slot_first = Arc::clone(&slot);
    let order_first = Arc::clone(&order);
    let _one = bus.on_fn(move |_event: &AgentStatus| {
        let slot = Arc::clone(&slot_first);
        let order = Arc::clone(&order_first);
        Box::pin(async move {
            order.lock().unwrap().push("first");
            drop(slot.lock().unwrap().take());
            Ok(None)
        })
    });
    let order_second = Arc::clone(&order);
    let two = bus.on_fn(move |_event: &AgentStatus| {
        let order = Arc::clone(&order_second);
        Box::pin(async move {
            order.lock().unwrap().push("second");
            Ok(None)
        })
    });
    *slot.lock().unwrap() = Some(two);
    let order_third = Arc::clone(&order);
    let _three = bus.on_fn(move |_event: &AgentStatus| {
        let order = Arc::clone(&order_third);
        Box::pin(async move {
            order.lock().unwrap().push("third");
            Ok(None)
        })
    });

    let result = bus.dispatch(&AgentStatus).await.unwrap();

    assert_eq!(result, None);
    assert_eq!(*order.lock().unwrap(), ["first", "third"]);
}

#[tokio::test]
async fn registration_during_dispatch_applies_from_the_next_dispatch() {
    let bus: Emitter<AgentStatus, Infallible> = Emitter::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    let late_order = Arc::new(Mutex::new(Vec::new()));
    let late_slot: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));

    let bus_clone = bus.clone();
    let order_first = Arc::clone(&order);
    let late_slot_first = Arc::clone(&late_slot);
    let late_order_first = Arc::clone(&late_order);
    let _one = bus.on_fn(move |_event: &AgentStatus| {
        let bus_clone = bus_clone.clone();
        let order = Arc::clone(&order_first);
        let late_slot = Arc::clone(&late_slot_first);
        let late_order = Arc::clone(&late_order_first);
        Box::pin(async move {
            order.lock().unwrap().push("first");
            // Registering a listener mid-dispatch must not extend this dispatch.
            let mut slot = late_slot.lock().unwrap();
            if slot.is_none() {
                *slot = Some(bus_clone.on_fn(move |_event: &AgentStatus| {
                    let late_order = Arc::clone(&late_order);
                    Box::pin(async move {
                        late_order.lock().unwrap().push("late");
                        Ok(())
                    })
                }));
            }
            Ok(())
        })
    });

    bus.dispatch(&AgentStatus).await.unwrap();
    assert_eq!(*order.lock().unwrap(), ["first"]);
    assert!(late_order.lock().unwrap().is_empty());

    bus.dispatch(&AgentStatus).await.unwrap();
    assert_eq!(*order.lock().unwrap(), ["first", "first"]);
    assert_eq!(*late_order.lock().unwrap(), ["late"]);
}

#[tokio::test]
async fn dropping_the_channel_then_the_guard_is_a_noop() {
    let bus: Emitter<AgentStatus, Infallible> = Emitter::new();
    let guard = bus.on_fn(|_event: &AgentStatus| Box::pin(async move { Ok(()) }));
    assert!(guard.is_active());
    drop(bus);
    // Dropping the guard after its channel is gone must not panic.
    drop(guard);
}
