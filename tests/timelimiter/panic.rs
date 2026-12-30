//! Panic propagation tests for tower-timelimiter.
//!
//! A panic in the inner service must reach the caller as a panic in both
//! cancellation modes. It is not a timeout.

use super::TestError;
use std::time::Duration;
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_resilience_timelimiter::TimeLimiterLayer;

async fn panicking_call(_req: ()) -> Result<&'static str, TestError> {
    tokio::task::yield_now().await;
    panic!("inner service panicked")
}

/// Runs one call whose inner future panics and returns the panic message
/// the caller's task ended with.
async fn panic_seen_by_caller(cancel_running_future: bool) -> String {
    let layer = TimeLimiterLayer::builder()
        .timeout_duration(Duration::from_millis(500))
        .cancel_running_future(cancel_running_future)
        .build();

    let mut service = layer.layer(service_fn(panicking_call));
    let caller = tokio::spawn(async move { service.ready().await.unwrap().call(()).await });

    match caller.await {
        Ok(result) => panic!(
            "the caller should see the panic, got a result (is_timeout: {})",
            result.is_err_and(|error| error.is_timeout())
        ),
        Err(join_error) => {
            let payload = join_error.into_panic();
            payload
                .downcast_ref::<&str>()
                .map(|message| message.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_default()
        }
    }
}

#[tokio::test]
async fn panic_in_cancelling_mode_is_resumed_in_caller() {
    assert_eq!(panic_seen_by_caller(true).await, "inner service panicked");
}

#[tokio::test]
async fn panic_in_non_cancelling_mode_is_resumed_in_caller_not_timeout() {
    assert_eq!(panic_seen_by_caller(false).await, "inner service panicked");
}
