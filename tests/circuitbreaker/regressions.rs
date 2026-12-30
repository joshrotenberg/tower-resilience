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

/// A service whose calls complete when the test sends their result.
type Gate = tokio::sync::oneshot::Receiver<Result<(), &'static str>>;

fn gated() -> impl Service<
    Gate,
    Response = (),
    Error = &'static str,
    Future = impl Future<Output = Result<(), &'static str>> + Send,
> + Clone
+ Send {
    tower::service_fn(|gate: Gate| async move { gate.await.unwrap_or(Err("gate dropped")) })
}

/// A failure from a call admitted while closed must not re-open a half-open
/// circuit or restart its open timer.
#[tokio::test]
async fn stale_failure_does_not_reopen_half_open_circuit() {
    let layer = CircuitBreakerLayer::builder()
        .failure_rate_threshold(0.5)
        .sliding_window_size(2)
        .minimum_number_of_calls(2)
        .wait_duration_in_open(Duration::from_millis(50))
        .permitted_calls_in_half_open(2)
        .build()
        .unwrap();
    let mut breaker = layer.layer(gated());

    // A slow call is admitted while the circuit is closed.
    let (slow_tx, slow_rx) = tokio::sync::oneshot::channel();
    let slow = tokio::spawn(breaker.call(slow_rx));
    tokio::time::sleep(Duration::from_millis(10)).await;

    for _ in 0..2 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(Err("boom")).unwrap();
        let _ = breaker.call(rx).await;
    }
    assert_eq!(breaker.state().await, CircuitState::Open);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // First of two probes succeeds.
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(Ok(())).unwrap();
    breaker.call(rx).await.unwrap();
    assert_eq!(breaker.state().await, CircuitState::HalfOpen);

    // The slow call from before the trip now fails.
    slow_tx.send(Err("late")).unwrap();
    assert!(slow.await.unwrap().is_err());
    assert_eq!(
        breaker.state().await,
        CircuitState::HalfOpen,
        "a stale failure must not re-open the circuit"
    );

    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(Ok(())).unwrap();
    breaker.call(rx).await.unwrap();
    assert_eq!(breaker.state().await, CircuitState::Closed);
}

/// A success from a call admitted while closed must not count as a half-open
/// probe.
#[tokio::test]
async fn stale_success_does_not_close_half_open_circuit() {
    let layer = CircuitBreakerLayer::builder()
        .failure_rate_threshold(0.5)
        .sliding_window_size(2)
        .minimum_number_of_calls(2)
        .wait_duration_in_open(Duration::from_millis(50))
        .permitted_calls_in_half_open(1)
        .build()
        .unwrap();
    let mut breaker = layer.layer(gated());

    let (slow_tx, slow_rx) = tokio::sync::oneshot::channel();
    let slow = tokio::spawn(breaker.call(slow_rx));
    tokio::time::sleep(Duration::from_millis(10)).await;

    for _ in 0..2 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(Err("boom")).unwrap();
        let _ = breaker.call(rx).await;
    }
    assert_eq!(breaker.state().await, CircuitState::Open);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // The only probe is admitted and still in flight.
    let (probe_tx, probe_rx) = tokio::sync::oneshot::channel();
    let probe = tokio::spawn(breaker.call(probe_rx));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(breaker.state().await, CircuitState::HalfOpen);

    // The slow call from before the trip now succeeds.
    slow_tx.send(Ok(())).unwrap();
    slow.await.unwrap().unwrap();
    assert_eq!(
        breaker.state().await,
        CircuitState::HalfOpen,
        "a stale success must not close the circuit"
    );

    // The probe decides: it fails, so the circuit re-opens.
    probe_tx.send(Err("boom")).unwrap();
    assert!(probe.await.unwrap().is_err());
    assert_eq!(breaker.state().await, CircuitState::Open);
}

/// Runs `control` on the handle while a backpressure waiter is parked on an
/// open circuit, and returns whether the waiter became ready within 100 ms.
async fn backpressure_waiter_wakes_after<F, Fut>(control: F) -> bool
where
    F: FnOnce(tower_resilience_circuitbreaker::CircuitBreakerHandle) -> Fut,
    Fut: Future<Output = ()>,
{
    use tower::ServiceExt;

    let (layer, handle) = CircuitBreakerLayer::builder()
        .wait_duration_in_open(Duration::from_secs(5))
        .backpressure()
        .build_with_handle()
        .unwrap();
    let mut breaker = layer.layer(toggled(Arc::new(AtomicBool::new(false))));

    handle.force_open().await;
    let waiter = tokio::spawn(async move {
        breaker.ready().await.unwrap();
        breaker.call(()).await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!waiter.is_finished(), "waiter is parked while open");

    control(handle).await;
    match tokio::time::timeout(Duration::from_millis(100), waiter).await {
        Ok(result) => {
            result.unwrap().unwrap();
            true
        }
        Err(_) => false,
    }
}

/// `force_closed()` wakes backpressure waiters without waiting for
/// `wait_duration_in_open`.
#[tokio::test]
async fn force_closed_wakes_backpressure_waiters() {
    let woke = backpressure_waiter_wakes_after(|handle| async move {
        handle.force_closed().await;
    })
    .await;
    assert!(woke, "waiter was not woken within 100 ms of force_closed()");
}

/// `reset()` wakes backpressure waiters without waiting for
/// `wait_duration_in_open`.
#[tokio::test]
async fn reset_wakes_backpressure_waiters() {
    let woke = backpressure_waiter_wakes_after(|handle| async move {
        handle.reset().await;
    })
    .await;
    assert!(woke, "waiter was not woken within 100 ms of reset()");
}

/// Trips a breaker with window 2 by sending two failures through `breaker`.
async fn trip<S>(breaker: &mut S)
where
    S: Service<()>,
{
    for _ in 0..2 {
        let _ = breaker.call(()).await;
    }
}

/// By design, a layer from plain `build()` gives every `Layer::layer` call
/// its own circuit, while `build_with_handle()` shares one circuit across
/// them. Frameworks that re-apply the layer per request need the latter.
#[tokio::test]
async fn plain_build_gives_each_layer_call_its_own_circuit() {
    let always_fail = || toggled(Arc::new(AtomicBool::new(true)));

    let layer = CircuitBreakerLayer::builder()
        .failure_rate_threshold(0.5)
        .sliding_window_size(2)
        .minimum_number_of_calls(2)
        .build()
        .unwrap();
    let mut first = layer.layer(always_fail());
    let second = layer.layer(always_fail());
    trip(&mut first).await;
    assert_eq!(first.state().await, CircuitState::Open);
    assert_eq!(
        second.state().await,
        CircuitState::Closed,
        "plain build(): the second service has its own circuit"
    );
    assert_eq!(
        first.clone().state().await,
        CircuitState::Open,
        "clones of one service share its circuit"
    );

    let (layer, handle) = CircuitBreakerLayer::builder()
        .failure_rate_threshold(0.5)
        .sliding_window_size(2)
        .minimum_number_of_calls(2)
        .build_with_handle()
        .unwrap();
    let mut first = layer.layer(always_fail());
    let second = layer.layer(always_fail());
    trip(&mut first).await;
    assert_eq!(first.state().await, CircuitState::Open);
    assert_eq!(
        second.state().await,
        CircuitState::Open,
        "build_with_handle(): every service from the layer shares one circuit"
    );
    assert!(handle.is_open());
}
