//! Several tasks waiting on one shared reconnect must all be woken.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::sync::Barrier;
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_resilience_reconnect::{ReconnectConfig, ReconnectLayer, ReconnectPolicy};

const WAITERS: usize = 8;

/// The first connection breaks once all waiters have a request in flight.
/// Later connections answer normally.
#[derive(Clone)]
struct Connection {
    id: usize,
    in_flight: Arc<Barrier>,
}

impl Service<usize> for Connection {
    type Response = usize;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<usize, io::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: usize) -> Self::Future {
        let id = self.id;
        let in_flight = Arc::clone(&self.in_flight);
        Box::pin(async move {
            if id == 0 {
                in_flight.wait().await;
                Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "connection reset",
                ))
            } else {
                Ok(request)
            }
        })
    }
}

/// Counts how many of the spawned tasks finished within the deadline.
///
/// The deadline is on the join handles only, so it cannot wake a stuck task.
async fn finished_within<T: Send + 'static>(
    handles: Vec<tokio::task::JoinHandle<T>>,
    deadline: Duration,
) -> Vec<T> {
    let mut finished = Vec::new();
    let deadline = tokio::time::Instant::now() + deadline;
    for handle in handles {
        if let Ok(Ok(value)) = tokio::time::timeout_at(deadline, handle).await {
            finished.push(value);
        }
    }
    finished
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_waiters_wake_when_shared_reconnect_completes() {
    let in_flight = Arc::new(Barrier::new(WAITERS));
    let connections = Arc::new(AtomicUsize::new(0));

    let made = Arc::clone(&connections);
    let factory = service_fn(move |(): ()| {
        let id = made.fetch_add(1, Ordering::SeqCst);
        let in_flight = Arc::clone(&in_flight);
        async move {
            if id > 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok::<_, io::Error>(Connection { id, in_flight })
        }
    });

    let config = ReconnectConfig::builder()
        .policy(ReconnectPolicy::fixed(Duration::from_millis(50)))
        .build();
    let mut service = ReconnectLayer::new(config).layer(factory);
    service.ready().await.unwrap();

    let handles = (0..WAITERS)
        .map(|request| {
            let mut service = service.clone();
            tokio::spawn(async move { service.ready().await?.call(request).await })
        })
        .collect();

    let finished = finished_within(handles, Duration::from_secs(2)).await;

    assert_eq!(
        finished.len(),
        WAITERS,
        "only {} of {WAITERS} tasks waiting on the reconnect were woken",
        finished.len()
    );
    assert!(finished.iter().all(Result::is_ok));
    assert_eq!(
        connections.load(Ordering::SeqCst),
        2,
        "the waiters should share one reconnect"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_waiters_wake_when_shared_reconnect_fails() {
    let in_flight = Arc::new(Barrier::new(WAITERS));
    let connections = Arc::new(AtomicUsize::new(0));

    let made = Arc::clone(&connections);
    let factory = service_fn(move |(): ()| {
        let id = made.fetch_add(1, Ordering::SeqCst);
        let in_flight = Arc::clone(&in_flight);
        async move {
            if id > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "factory unavailable",
                ));
            }
            Ok(Connection { id, in_flight })
        }
    });

    let config = ReconnectConfig::builder()
        .policy(ReconnectPolicy::fixed(Duration::from_millis(10)))
        .max_attempts(2)
        .build();
    let mut service = ReconnectLayer::new(config).layer(factory);
    service.ready().await.unwrap();

    let handles = (0..WAITERS)
        .map(|request| {
            let mut service = service.clone();
            tokio::spawn(async move { service.ready().await?.call(request).await })
        })
        .collect();

    let finished = finished_within(handles, Duration::from_secs(2)).await;

    assert_eq!(
        finished.len(),
        WAITERS,
        "only {} of {WAITERS} tasks waiting on the reconnect were woken",
        finished.len()
    );
    assert!(finished.iter().all(Result::is_err));
}
