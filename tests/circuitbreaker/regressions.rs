//! Regression tests for specific circuit breaker faults.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tower::{Layer, Service};
use tower_resilience_circuitbreaker::{CircuitBreakerLayer, CircuitState, SlidingWindowType};

/// A service that fails while `fail` is set.
fn toggled(
    fail: Arc<AtomicBool>,
) -> impl Service<
    (),
    Response = (),
    Error = &'static str,
    Future = impl Future<Output = Result<(), &'static str>> + Send,
> + Clone
+ Send {
    tower::service_fn(move |_req: ()| {
        let fail = fail.load(Ordering::SeqCst);
        async move { if fail { Err("boom") } else { Ok(()) } }
    })
}

/// The count-based window covers only the last `sliding_window_size` calls,
/// so a long healthy history must not delay opening.
#[tokio::test]
async fn count_window_slides_after_long_healthy_history() {
    let fail = Arc::new(AtomicBool::new(false));
    let layer = CircuitBreakerLayer::builder()
        .failure_rate_threshold(0.5)
        .sliding_window_size(10)
        .minimum_number_of_calls(10)
        .build()
        .unwrap();
    let mut breaker = layer.layer(toggled(Arc::clone(&fail)));

    for _ in 0..1000 {
        breaker.call(()).await.unwrap();
    }
    let metrics = breaker.metrics().await;
    assert_eq!(metrics.total_calls, 10, "window holds the last 10 calls");

    fail.store(true, Ordering::SeqCst);
    let mut opened_after = None;
    for i in 1..=10 {
        let _ = breaker.call(()).await;
        if breaker.state().await == CircuitState::Open {
            opened_after = Some(i);
            break;
        }
    }
    assert_eq!(
        opened_after,
        Some(5),
        "5 failures in the last 10 calls reach the 50% threshold"
    );
}

/// The slow-call rate uses the same sliding count window as the failure rate.
#[tokio::test]
async fn count_window_slides_for_slow_call_rate() {
    let slow = Arc::new(AtomicBool::new(false));
    let slow_flag = Arc::clone(&slow);
    let service = tower::service_fn(move |_req: ()| {
        let slow = slow_flag.load(Ordering::SeqCst);
        async move {
            if slow {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            Ok::<(), &'static str>(())
        }
    });
    let layer = CircuitBreakerLayer::builder()
        .failure_rate_threshold(1.0)
        .slow_call_duration_threshold(Duration::from_millis(5))
        .slow_call_rate_threshold(0.5)
        .sliding_window_size(10)
        .minimum_number_of_calls(10)
        .build()
        .unwrap();
    let mut breaker = layer.layer(service);

    for _ in 0..500 {
        breaker.call(()).await.unwrap();
    }

    slow.store(true, Ordering::SeqCst);
    let mut opened_after = None;
    for i in 1..=10 {
        let _ = breaker.call(()).await;
        if breaker.state().await == CircuitState::Open {
            opened_after = Some(i);
            break;
        }
    }
    assert_eq!(opened_after, Some(5));
}

/// Half-open closes after `permitted_calls_in_half_open` successful probes
/// even when the probes are further apart than the time window.
#[tokio::test]
async fn half_open_closes_when_probes_outlast_time_window() {
    let fail = Arc::new(AtomicBool::new(true));
    let layer = CircuitBreakerLayer::builder()
        .failure_rate_threshold(0.5)
        .sliding_window_type(SlidingWindowType::TimeBased)
        .sliding_window_duration(Duration::from_millis(200))
        .minimum_number_of_calls(3)
        .wait_duration_in_open(Duration::from_millis(50))
        .permitted_calls_in_half_open(3)
        .build()
        .unwrap();
    let mut breaker = layer.layer(toggled(Arc::clone(&fail)));

    for _ in 0..5 {
        let _ = breaker.call(()).await;
    }
    assert_eq!(breaker.state().await, CircuitState::Open);

    tokio::time::sleep(Duration::from_millis(80)).await;
    fail.store(false, Ordering::SeqCst);

    for probe in 1..=3 {
        breaker.call(()).await.expect("probe is admitted");
        if probe < 3 {
            assert_eq!(breaker.state().await, CircuitState::HalfOpen);
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    assert_eq!(
        breaker.state().await,
        CircuitState::Closed,
        "three successful probes close the circuit whatever their age"
    );
}
