//! Latency mode covers a slow primary, not a failed one.

use super::TestError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_resilience_core::FnListener;
use tower_resilience_hedge::{HedgeError, HedgeEvent, HedgeLayer};

#[tokio::test(start_paused = true)]
async fn primary_error_before_hedge_delay_returns_at_once_without_hedge() {
    let call_count = Arc::new(AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));

    let cc = Arc::clone(&call_count);
    let service = service_fn(move |_req: String| {
        let cc = Arc::clone(&cc);
        async move {
            cc.fetch_add(1, Ordering::SeqCst);
            Err::<String, _>(TestError::new("primary failed"))
        }
    });

    let ev = Arc::clone(&events);
    let layer = HedgeLayer::builder()
        .delay(Duration::from_millis(200))
        .max_hedged_attempts(3)
        .on_event(FnListener::new(move |e: &HedgeEvent| {
            ev.lock().unwrap().push(e.clone());
        }))
        .build();
    let mut service = layer.layer(service);

    let start = Instant::now();
    let result = service
        .ready()
        .await
        .unwrap()
        .call("test".to_string())
        .await;

    match result {
        Err(HedgeError::AllAttemptsFailed(e)) => assert_eq!(e.message, "primary failed"),
        other => panic!("expected the primary's error, got {other:?}"),
    }
    assert_eq!(
        start.elapsed(),
        Duration::ZERO,
        "the error must not wait for the hedge delay"
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "no hedge may be sent after the primary failed"
    );

    let events = events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, HedgeEvent::HedgeStarted { .. }))
    );
    let attempts = events.iter().find_map(|e| match e {
        HedgeEvent::AllFailed { attempts, .. } => Some(*attempts),
        _ => None,
    });
    assert_eq!(attempts, Some(1), "AllFailed reports the attempts made");
}

#[tokio::test(start_paused = true)]
async fn primary_error_after_a_hedge_started_waits_for_it_and_sends_no_more() {
    let call_count = Arc::new(AtomicUsize::new(0));

    let cc = Arc::clone(&call_count);
    let service = service_fn(move |_req: String| {
        let cc = Arc::clone(&cc);
        async move {
            if cc.fetch_add(1, Ordering::SeqCst) == 0 {
                // Primary: slow enough for one hedge, then fails.
                tokio::time::sleep(Duration::from_millis(150)).await;
                Err(TestError::new("primary failed"))
            } else {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Ok::<_, TestError>("hedge".to_string())
            }
        }
    });

    let layer = HedgeLayer::builder()
        .delay(Duration::from_millis(100))
        .max_hedged_attempts(3)
        .build();
    let mut service = layer.layer(service);

    let result = service
        .ready()
        .await
        .unwrap()
        .call("test".to_string())
        .await;

    // The hedge that was already in flight still wins.
    assert_eq!(result.unwrap(), "hedge");
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        2,
        "no further hedge may be sent after the primary failed"
    );
}
