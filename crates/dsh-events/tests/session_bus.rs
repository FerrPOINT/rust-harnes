//! Durable-session domain bus tests: broadcast of committed `SessionEvent`
//! facts over `dsh_protocol` types.

use std::sync::{Arc, Mutex};

use dsh_events::SessionEventBus;
use dsh_protocol::SessionEvent;
use dsh_protocol::events::{PlanModeData, SessionEventKind};
use dsh_protocol::ids::{SessionSeq, TimestampMs};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
enum ProjectionError {
    #[error("fold failed")]
    Fold,
}

fn event(seq: u64) -> SessionEvent {
    SessionEvent {
        seq: SessionSeq::new(seq),
        time: TimestampMs::new(1_700_000_000_000),
        ignorable: None,
        surface_op: None,
        source_event_seqs: None,
        kind: SessionEventKind::PlanMode(PlanModeData { active: true }),
    }
}

#[tokio::test]
async fn broadcast_delivers_facts_in_registration_order() {
    let bus: SessionEventBus<ProjectionError> = SessionEventBus::new();
    let seen = Arc::new(Mutex::new(Vec::new()));

    let mut guards = Vec::new();
    for name in ["projection", "telemetry"] {
        let seen = Arc::clone(&seen);
        guards.push(bus.on_fn(move |event: &SessionEvent| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                seen.lock().unwrap().push((name, event.seq));
                Ok(())
            })
        }));
    }

    bus.broadcast(&event(7)).await.unwrap();

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, "projection");
    assert_eq!(seen[1].0, "telemetry");
    assert!(seen.iter().all(|(_, seq)| *seq == SessionSeq::new(7)));
    drop(guards);
}

#[tokio::test]
async fn observer_failure_aggregates_without_stopping_the_broadcast() {
    let bus: SessionEventBus<ProjectionError> = SessionEventBus::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let _failing =
        bus.on_fn(|_event: &SessionEvent| Box::pin(async move { Err(ProjectionError::Fold) }));
    let order_ok = Arc::clone(&order);
    let _ok = bus.on_fn(move |_event: &SessionEvent| {
        let order = Arc::clone(&order_ok);
        Box::pin(async move {
            order.lock().unwrap().push("ok");
            Ok(())
        })
    });

    let result = bus.broadcast(&event(0)).await;

    let error = result.unwrap_err();
    assert_eq!(error.failures(), &[ProjectionError::Fold]);
    assert_eq!(*order.lock().unwrap(), ["ok"]);
}

#[tokio::test]
async fn dropped_observer_is_not_called() {
    let bus: SessionEventBus<ProjectionError> = SessionEventBus::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let order_one = Arc::clone(&order);
    let one = bus.on_fn(move |_event: &SessionEvent| {
        let order = Arc::clone(&order_one);
        Box::pin(async move {
            order.lock().unwrap().push("first");
            Ok(())
        })
    });
    drop(one);

    bus.broadcast(&event(0)).await.unwrap();

    assert!(order.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bus_clones_share_one_listener_table() {
    let bus: SessionEventBus<ProjectionError> = SessionEventBus::new();
    let order = Arc::new(Mutex::new(Vec::new()));

    let order_clone = Arc::clone(&order);
    let _guard = bus.on_fn(move |_event: &SessionEvent| {
        let order = Arc::clone(&order_clone);
        Box::pin(async move {
            order.lock().unwrap().push("observer");
            Ok(())
        })
    });

    // A second handle to the same bus dispatches to the same listeners.
    let clone = bus.clone();
    clone.broadcast(&event(1)).await.unwrap();

    assert_eq!(*order.lock().unwrap(), ["observer"]);
}
