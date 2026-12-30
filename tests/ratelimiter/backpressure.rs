//! Backpressure mode: a token belongs to a call, not to a readiness check.

use std::time::Duration;
use tokio::time::Instant;
use tower::{Layer, Service, ServiceExt};
use tower_resilience_ratelimiter::{RateLimiterConfigBuilder, RateLimiterLayer, WindowType};

const PERIOD: Duration = Duration::from_secs(60);

fn algorithms() -> Vec<(&'static str, RateLimiterConfigBuilder)> {
    let base = || {
        RateLimiterLayer::builder()
            .refresh_period(PERIOD)
            .backpressure()
    };
    vec![
        ("fixed", base().window_type(WindowType::Fixed)),
        ("sliding log", base().window_type(WindowType::SlidingLog)),
        (
            "sliding counter",
            base().window_type(WindowType::SlidingCounter),
        ),
        ("token bucket", base().burst_size(0)),
    ]
}

fn echo() -> impl Service<
    u32,
    Response = u32,
    Error = std::io::Error,
    Future = impl Send + 'static + std::future::Future<Output = Result<u32, std::io::Error>>,
> + Clone
+ Send
+ 'static {
    tower::service_fn(|req: u32| async move { Ok::<_, std::io::Error>(req) })
}

#[tokio::test(start_paused = true)]
async fn backpressure_readied_clone_dropped_without_call_costs_no_token() {
    for (name, builder) in algorithms() {
        let layer = builder.limit_for_period(1).build().unwrap();
        let service = layer.layer(echo());
        let start = Instant::now();

        // A speculative readiness check that never becomes a call.
        let mut probe = service.clone();
        probe.ready().await.unwrap();
        drop(probe);

        // The only token of the period is still there for a real call.
        let mut caller = service.clone();
        let response = caller.ready().await.unwrap().call(7).await.unwrap();
        assert_eq!(response, 7);
        assert_eq!(
            start.elapsed(),
            Duration::ZERO,
            "{name}: the dropped readiness check must not cost a token"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn backpressure_dropped_readiness_checks_do_not_change_the_limit() {
    for (name, builder) in algorithms() {
        let (layer, handle) = builder.limit_for_period(3).build_with_handle().unwrap();
        let service = layer.layer(echo());
        let start = Instant::now();

        for _ in 0..10 {
            let mut probe = service.clone();
            probe.ready().await.unwrap();
            drop(probe);
        }
        assert_eq!(handle.available_permits(), 3, "{name}");

        // Exactly the configured three calls pass in the first period.
        let mut caller = service.clone();
        for i in 0..3 {
            caller.ready().await.unwrap().call(i).await.unwrap();
        }
        assert_eq!(start.elapsed(), Duration::ZERO, "{name}");
        assert_eq!(handle.available_permits(), 0, "{name}");

        caller.ready().await.unwrap().call(3).await.unwrap();
        assert!(
            start.elapsed() > Duration::ZERO,
            "{name}: the fourth call must wait for a new token"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn backpressure_readied_service_keeps_its_token_until_called() {
    for (name, builder) in algorithms() {
        let layer = builder.limit_for_period(1).build().unwrap();
        let service = layer.layer(echo());
        let start = Instant::now();

        let mut first = service.clone();
        first.ready().await.unwrap();

        // The token is held for `first`, so a second clone has to wait.
        let mut second = service.clone();
        let waited = tokio::time::timeout(Duration::from_millis(1), second.ready()).await;
        assert!(waited.is_err(), "{name}: only one clone can be ready");

        // A service that reported ready can be called without waiting.
        let called_at = start.elapsed();
        assert_eq!(first.call(1).await.unwrap(), 1, "{name}");
        assert_eq!(start.elapsed(), called_at, "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn backpressure_token_from_an_earlier_period_is_not_returned_twice() {
    for (name, builder) in algorithms() {
        let (layer, handle) = builder.limit_for_period(2).build_with_handle().unwrap();
        let service = layer.layer(echo());

        // Readied in one period, dropped long after it ended.
        let mut probe = service.clone();
        probe.ready().await.unwrap();
        tokio::time::advance(PERIOD * 3).await;
        let mut caller = service.clone();
        caller.ready().await.unwrap().call(0).await.unwrap();
        drop(probe);

        assert_eq!(
            handle.available_permits(),
            1,
            "{name}: one call was made in this period"
        );
    }
}
