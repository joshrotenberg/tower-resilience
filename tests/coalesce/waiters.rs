//! Tests for how coalesce waiters are polled and woken.

use super::TestError;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tower::{Layer, Service, ServiceExt};
use tower_resilience_coalesce::{CoalesceError, CoalesceLayer};

/// Counts how many times the wrapped future is polled.
struct CountPolls<F> {
    inner: Pin<Box<F>>,
    polls: Arc<AtomicUsize>,
}

impl<F: Future> Future for CountPolls<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        self.inner.as_mut().poll(cx)
    }
}

#[tokio::test]
async fn waiter_does_not_busy_spin_while_leader_in_flight() {
    let call_count = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&call_count);

    let service = tower::service_fn(move |req: String| {
        let count = cc.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok::<_, TestError>(format!("response: {}", req))
        }
    });
    let service = CoalesceLayer::new(|req: &String| req.clone()).layer(service);

    let mut leader_svc = service.clone();
    let leader = tokio::spawn(async move {
        leader_svc
            .ready()
            .await
            .unwrap()
            .call("key".to_string())
            .await
    });

    // Let the leader start its call.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(call_count.load(Ordering::SeqCst), 1);

    let polls = Arc::new(AtomicUsize::new(0));
    let mut waiter_svc = service.clone();
    let waiter = waiter_svc.ready().await.unwrap().call("key".to_string());
    let result = CountPolls {
        inner: Box::pin(waiter),
        polls: Arc::clone(&polls),
    }
    .await;

    assert_eq!(result.unwrap(), "response: key");
    assert_eq!(leader.await.unwrap().unwrap(), "response: key");
    assert_eq!(call_count.load(Ordering::SeqCst), 1);

    let polls = polls.load(Ordering::SeqCst);
    assert!(
        polls <= 5,
        "waiter was polled {polls} times while the leader was in flight"
    );
}

#[tokio::test]
async fn waiters_are_woken_when_leader_is_cancelled() {
    let service = tower::service_fn(|req: String| async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok::<_, TestError>(req)
    });
    let service = CoalesceLayer::new(|req: &String| req.clone()).layer(service);

    let mut leader_svc = service.clone();
    let leader = tokio::spawn(async move {
        leader_svc
            .ready()
            .await
            .unwrap()
            .call("key".to_string())
            .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    let mut waiters = Vec::new();
    for _ in 0..3 {
        let mut svc = service.clone();
        waiters.push(tokio::spawn(async move {
            svc.ready().await.unwrap().call("key".to_string()).await
        }));
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Dropping the leader fails every waiter; no waiter takes over.
    leader.abort();

    for waiter in waiters {
        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter was not woken after the leader was cancelled")
            .unwrap();
        assert!(matches!(result, Err(CoalesceError::LeaderCancelled)));
    }
}

#[tokio::test]
async fn waiter_releases_inner_readiness() {
    use tower::limit::ConcurrencyLimitLayer;

    let service = tower::service_fn(|req: String| async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok::<_, TestError>(req)
    });
    let service = tower::ServiceBuilder::new()
        .layer(CoalesceLayer::new(|req: &String| req.clone()))
        .layer(ConcurrencyLimitLayer::new(2))
        .service(service);

    // The leader holds the first permit while its call is in flight.
    let mut leader_svc = service.clone();
    let leader = tokio::spawn(async move {
        leader_svc
            .ready()
            .await
            .unwrap()
            .call("key".to_string())
            .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    // The waiter reserves the second permit in `poll_ready` but never calls
    // the inner service.
    let mut waiter_svc = service.clone();
    let waiter = waiter_svc.ready().await.unwrap().call("key".to_string());

    // Another clone can use that permit while the waiter is still alive.
    let mut other = service.clone();
    tokio::time::timeout(Duration::from_millis(100), other.ready())
        .await
        .expect("waiter kept the inner service's readiness reservation")
        .unwrap();

    assert_eq!(waiter.await.unwrap(), "key");
    assert_eq!(leader.await.unwrap().unwrap(), "key");
    drop(waiter_svc);
}
