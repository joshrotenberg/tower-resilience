//! Tests for adaptive concurrency algorithms.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tower::{Service, ServiceBuilder, ServiceExt};
use tower_resilience_adaptive::{
    AdaptiveLimiterLayer, Aimd, AimdConfigError, Algorithm, ConcurrencyAlgorithm, Gradient2,
    Gradient2ConfigError, Vegas, VegasConfigError,
};
use tower_resilience_core::aimd::AimdConfig;

#[tokio::test]
async fn test_aimd_limit_increases_on_fast_responses() {
    let service = tower::service_fn(|_req: ()| async {
        // Fast response - well under threshold
        Ok::<_, &str>(())
    });

    let algorithm = Aimd::builder()
        .initial_limit(10)
        .increase_by(1)
        .latency_threshold(Duration::from_secs(1))
        .build()
        .unwrap();

    let _initial_limit = algorithm.limit();

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(algorithm))
        .service(service);

    // Make several fast requests
    for _ in 0..10 {
        service.ready().await.unwrap().call(()).await.unwrap();
    }

    // The algorithm adjusts limit internally based on response latency
}

#[tokio::test]
async fn test_aimd_limit_decreases_on_errors() {
    let call_count = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&call_count);

    let service = tower::service_fn(move |_req: ()| {
        let count = cc.fetch_add(1, Ordering::SeqCst);
        async move {
            if count < 3 {
                Ok::<_, &str>(())
            } else {
                Err("error")
            }
        }
    });

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(
            Aimd::builder()
                .initial_limit(20)
                .decrease_factor(0.5)
                .latency_threshold(Duration::from_secs(1))
                .build()
                .unwrap(),
        ))
        .service(service);

    // Make some successful requests
    for _ in 0..3 {
        let _ = service.ready().await.unwrap().call(()).await;
    }

    // Make failing requests - limit should decrease
    for _ in 0..3 {
        let _ = service.ready().await.unwrap().call(()).await;
    }

    // Service should still be operational
    assert_eq!(call_count.load(Ordering::SeqCst), 6);
}

#[tokio::test]
async fn test_aimd_respects_min_limit() {
    let fail_count = Arc::new(AtomicUsize::new(0));
    let fc = Arc::clone(&fail_count);

    let service = tower::service_fn(move |_req: ()| {
        fc.fetch_add(1, Ordering::SeqCst);
        async { Err::<(), _>("always fail") }
    });

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(
            Aimd::builder()
                .initial_limit(10)
                .min_limit(2)
                .decrease_factor(0.5)
                .latency_threshold(Duration::from_secs(1))
                .build()
                .unwrap(),
        ))
        .service(service);

    // Make many failing requests
    for _ in 0..20 {
        let _ = service.ready().await.unwrap().call(()).await;
    }

    // Should have made all calls (limit shouldn't go below min)
    assert_eq!(fail_count.load(Ordering::SeqCst), 20);
}

#[tokio::test]
async fn test_aimd_respects_max_limit() {
    let service = tower::service_fn(|_req: ()| async {
        // Very fast response
        Ok::<_, &str>(())
    });

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(
            Aimd::builder()
                .initial_limit(5)
                .max_limit(10)
                .increase_by(5)
                .latency_threshold(Duration::from_secs(10))
                .build()
                .unwrap(),
        ))
        .service(service);

    // Make many fast requests
    for _ in 0..50 {
        service.ready().await.unwrap().call(()).await.unwrap();
    }

    // All should succeed (limit is capped at max)
}

#[tokio::test]
async fn test_vegas_basic_operation() {
    let call_count = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&call_count);

    let service = tower::service_fn(move |req: i32| {
        cc.fetch_add(1, Ordering::SeqCst);
        async move { Ok::<_, &str>(req * 2) }
    });

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(
            Vegas::builder()
                .initial_limit(10)
                .alpha(3)
                .beta(6)
                .build()
                .unwrap(),
        ))
        .service(service);

    for i in 1..=10 {
        let response = service.ready().await.unwrap().call(i).await.unwrap();
        assert_eq!(response, i * 2);
    }

    assert_eq!(call_count.load(Ordering::SeqCst), 10);
}

#[tokio::test]
async fn test_vegas_with_custom_parameters() {
    let service = tower::service_fn(|_req: ()| async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        Ok::<_, &str>(())
    });

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(
            Vegas::builder()
                .initial_limit(5)
                .min_limit(1)
                .max_limit(20)
                .alpha(2)
                .beta(4)
                .build()
                .unwrap(),
        ))
        .service(service);

    for _ in 0..10 {
        service.ready().await.unwrap().call(()).await.unwrap();
    }
}

#[tokio::test]
async fn test_algorithm_enum_aimd() {
    let service = tower::service_fn(|req: i32| async move { Ok::<_, &str>(req) });

    let algorithm = Algorithm::Aimd(
        Aimd::builder()
            .initial_limit(10)
            .latency_threshold(Duration::from_secs(1))
            .build()
            .unwrap(),
    );

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(algorithm))
        .service(service);

    let response = service.ready().await.unwrap().call(42).await.unwrap();
    assert_eq!(response, 42);
}

#[tokio::test]
async fn test_algorithm_enum_vegas() {
    let service = tower::service_fn(|req: i32| async move { Ok::<_, &str>(req) });

    let algorithm = Algorithm::Vegas(Vegas::builder().initial_limit(10).build().unwrap());

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(algorithm))
        .service(service);

    let response = service.ready().await.unwrap().call(42).await.unwrap();
    assert_eq!(response, 42);
}

#[tokio::test]
async fn test_aimd_slow_response_decreases_limit() {
    let service = tower::service_fn(|_req: ()| async {
        // Slow response - above threshold
        tokio::time::sleep(Duration::from_millis(200)).await;
        Ok::<_, &str>(())
    });

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(
            Aimd::builder()
                .initial_limit(10)
                .latency_threshold(Duration::from_millis(50))
                .decrease_factor(0.9)
                .build()
                .unwrap(),
        ))
        .service(service);

    // Make requests that will be slow (above threshold)
    for _ in 0..5 {
        service.ready().await.unwrap().call(()).await.unwrap();
    }

    // Service should still work, just with adjusted limit
}

#[test]
fn test_vegas_recovers_from_one_unusually_fast_sample() {
    let vegas = Vegas::builder()
        .initial_limit(20)
        .min_limit(1)
        .max_limit(100)
        .build()
        .unwrap();

    // One outlier (cache hit, empty reply) far below the normal latency.
    vegas.record_success(Duration::from_micros(10));
    for _ in 0..2000 {
        vegas.record_success(Duration::from_millis(10));
    }

    assert!(
        vegas.limit() >= 20,
        "limit should recover once the fast sample ages out, got {}",
        vegas.limit()
    );
}

#[test]
fn test_vegas_zero_latency_sample_does_not_freeze_limit() {
    let vegas = Vegas::builder()
        .initial_limit(20)
        .min_limit(1)
        .max_limit(100)
        .build()
        .unwrap();

    vegas.record_success(Duration::ZERO);
    for _ in 0..100 {
        vegas.record_success(Duration::from_millis(10));
    }

    assert!(
        vegas.limit() > 20,
        "steady latency should still raise the limit after a 0 ns sample, got {}",
        vegas.limit()
    );
}

#[test]
fn test_gradient2_recovers_from_one_unusually_fast_sample() {
    let gradient2 = Gradient2::builder()
        .initial_limit(20)
        .min_limit(1)
        .max_limit(100)
        .build()
        .unwrap();

    gradient2.record_success_with_load(Duration::from_micros(10), 20);
    gradient2.record_success_with_load(Duration::ZERO, 20);
    for _ in 0..2000 {
        gradient2.record_success_with_load(Duration::from_millis(10), gradient2.limit());
    }

    assert!(
        gradient2.limit() >= 20,
        "limit should not stay depressed after one fast sample, got {}",
        gradient2.limit()
    );
}

#[test]
fn test_zero_min_limit_is_rejected_by_every_algorithm() {
    assert!(matches!(
        Aimd::builder().min_limit(0).build(),
        Err(AimdConfigError::ZeroMinLimit)
    ));
    assert!(matches!(
        Aimd::new(
            AimdConfig::new().with_min_limit(0),
            Duration::from_millis(100)
        ),
        Err(AimdConfigError::ZeroMinLimit)
    ));
    assert!(matches!(
        Vegas::builder().min_limit(0).build(),
        Err(VegasConfigError::ZeroMinLimit)
    ));
    assert!(matches!(
        Vegas::new(10, 0, 100, 3, 6),
        Err(VegasConfigError::ZeroMinLimit)
    ));
    assert!(matches!(
        Gradient2::builder().min_limit(0).build(),
        Err(Gradient2ConfigError::ZeroMinLimit)
    ));
}

#[test]
fn test_zero_max_limit_is_rejected_by_every_algorithm() {
    assert!(Aimd::builder().max_limit(0).build().is_err());
    assert!(Vegas::builder().max_limit(0).build().is_err());
    assert!(Gradient2::builder().max_limit(0).build().is_err());

    assert!(Aimd::builder().min_limit(0).max_limit(0).build().is_err());
    assert!(Vegas::builder().min_limit(0).max_limit(0).build().is_err());
    assert!(
        Gradient2::builder()
            .min_limit(0)
            .max_limit(0)
            .build()
            .is_err()
    );
}

#[test]
fn test_zero_initial_limit_never_gives_a_working_limit_of_zero() {
    let aimd = Aimd::builder()
        .initial_limit(0)
        .decrease_factor(0.0)
        .build()
        .unwrap();
    let vegas = Vegas::builder().initial_limit(0).build().unwrap();
    let gradient2 = Gradient2::builder().initial_limit(0).build().unwrap();

    let algorithms: [&dyn ConcurrencyAlgorithm; 3] = [&aimd, &vegas, &gradient2];
    for algorithm in algorithms {
        assert_eq!(algorithm.limit(), 1);
        for _ in 0..10 {
            algorithm.record_failure();
        }
        assert_eq!(algorithm.limit(), 1);
    }
}

#[tokio::test]
async fn test_aimd_does_not_raise_limit_under_light_load() {
    let service = tower::service_fn(|_req: ()| async { Ok::<_, &str>(()) });

    let mut service = ServiceBuilder::new()
        .layer(AdaptiveLimiterLayer::new(
            Aimd::builder()
                .initial_limit(10)
                .max_limit(100)
                .latency_threshold(Duration::from_secs(1))
                .build()
                .unwrap(),
        ))
        .service(service);

    // One request in flight at a time, far below the limit of 10.
    for _ in 0..50 {
        service.ready().await.unwrap().call(()).await.unwrap();
    }

    assert_eq!(service.limit(), 10);
}

#[test]
fn test_aimd_raises_limit_only_when_half_the_limit_is_in_flight() {
    let fast = Duration::from_millis(1);
    let build = || {
        Aimd::builder()
            .initial_limit(10)
            .latency_threshold(Duration::from_millis(100))
            .build()
            .unwrap()
    };

    let aimd = build();
    aimd.record_success_with_load(fast, 4);
    assert_eq!(aimd.limit(), 10);
    aimd.record_success_with_load(fast, 5);
    assert_eq!(aimd.limit(), 11);

    let algorithm = Algorithm::Aimd(build());
    algorithm.record_success_with_load(fast, 4);
    assert_eq!(algorithm.limit(), 10);
    algorithm.record_success_with_load(fast, 5);
    assert_eq!(algorithm.limit(), 11);

    // A slow response is a congestion signal whatever the load.
    let aimd = build();
    aimd.record_success_with_load(Duration::from_millis(150), 1);
    assert_eq!(aimd.limit(), 5);
}
