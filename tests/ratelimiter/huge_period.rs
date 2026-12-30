//! A refresh period too large for the wait arithmetic must not panic.

use std::future::poll_fn;
use std::task::Poll;
use std::time::Duration;
use tower::{Layer, Service, ServiceExt};
use tower_resilience_ratelimiter::{
    RateLimiterConfigBuilder, RateLimiterLayer, RateLimiterServiceError, WindowType,
};

fn algorithms() -> Vec<(&'static str, RateLimiterConfigBuilder)> {
    let base = || {
        RateLimiterLayer::builder()
            .limit_for_period(1)
            .refresh_period(Duration::MAX)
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

#[tokio::test(start_paused = true)]
async fn huge_refresh_period_rejects_instead_of_panicking() {
    for (name, builder) in algorithms() {
        let layer = builder
            .timeout_duration(Duration::from_millis(10))
            .build()
            .unwrap();
        let mut service = layer.layer(tower::service_fn(|req: u32| async move {
            Ok::<_, std::io::Error>(req)
        }));

        assert_eq!(service.ready().await.unwrap().call(1).await.unwrap(), 1);

        // The period never ends, so later calls are rejected. The second call
        // must not panic, and it must not leave the limiter unusable either.
        for attempt in 2..=4 {
            let result = service.ready().await.unwrap().call(attempt).await;
            assert!(
                matches!(result, Err(RateLimiterServiceError::RateLimited)),
                "{name}: call {attempt} should be rate limited"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn huge_refresh_period_backpressure_waits_without_spinning() {
    for (name, builder) in algorithms() {
        let layer = builder.backpressure().build().unwrap();
        let mut service = layer.layer(tower::service_fn(|req: u32| async move {
            Ok::<_, std::io::Error>(req)
        }));

        assert_eq!(service.ready().await.unwrap().call(1).await.unwrap(), 1);

        let mut polls = 0;
        let waited = tokio::time::timeout(
            Duration::from_secs(3600),
            poll_fn(|cx| {
                polls += 1;
                match Service::<u32>::poll_ready(&mut service, cx) {
                    Poll::Ready(result) => Poll::Ready(result.map(|_| ())),
                    Poll::Pending => Poll::Pending,
                }
            }),
        )
        .await;

        assert!(waited.is_err(), "{name}: no permit can arrive");
        assert!(
            polls <= 5,
            "{name}: polled {polls} times in an hour while waiting"
        );
    }
}
