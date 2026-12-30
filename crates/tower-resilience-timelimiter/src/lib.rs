//! Advanced timeout handling for Tower services.
//!
//! Provides timeout functionality with:
//! - Configurable timeout duration (fixed or per-request)
//! - Optional future cancellation on timeout
//! - Event system for observability (onSuccess, onError, onTimeout)
//! - Metrics integration
//!
//! ## What the timeout covers
//!
//! `TimeLimiter` starts its timer when [`Service::call`]
//! is invoked and stops it when that future returns a response or error.
//! [`Service::poll_ready`] is delegated directly,
//! so time spent waiting for readiness is **not** part of the timeout.
//!
//! For an HTTP service, returning `http::Response<B>` completes the service
//! future. Response-body frames produced by `B` afterwards are therefore not
//! timed. If the service consumes request-body frames before returning its
//! response, that work remains inside the service future, but TimeLimiter does
//! not apply an independent timeout between request-body frames.
//!
//! For idle or absolute HTTP body limits, compose this layer with `tower-http`
//! 0.7 or later:
//!
//! - `RequestBodyTimeoutLayer` / `ResponseBodyTimeoutLayer` reset their timer
//!   after every frame and detect idle transfers.
//! - `RequestBodyDeadlineLayer` / `ResponseBodyDeadlineLayer` use one
//!   wall-clock timer from body-wrapper construction and cap total transfer
//!   time.
//!
//! A response-body deadline starts after the response is produced; it is not a
//! continuation of TimeLimiter's service-future deadline. The two layers
//! intentionally have independent clocks. Body timeout errors are emitted by
//! the body after the response status and headers already exist, so those
//! response parts are preserved.
//!
//! ## Presets
//!
//! ```rust
//! use tower_resilience_timelimiter::TimeLimiterLayer;
//!
//! let fast = TimeLimiterLayer::fast().build();        // 1s, cancel on timeout
//! let standard = TimeLimiterLayer::standard().build(); // 5s, cancel on timeout
//! let slow = TimeLimiterLayer::slow().build();         // 30s, cancel on timeout
//! let detached = TimeLimiterLayer::detached().build(); // 60s, continue call in background
//! ```
//!
//! Presets return builders, so you can customize further:
//!
//! ```rust
//! use tower_resilience_timelimiter::TimeLimiterLayer;
//!
//! let layer = TimeLimiterLayer::fast()
//!     .name("api-timeout")
//!     .on_timeout(|| eprintln!("Request timed out!"))
//!     .build();
//! ```
//!
//! ## Basic Example (Fixed Timeout - No Type Parameters!)
//!
//! ```rust
//! use tower_resilience_timelimiter::TimeLimiterLayer;
//! use tower::{Layer, service_fn};
//! use std::time::Duration;
//!
//! # async fn example() {
//! // No type parameters needed for fixed timeout!
//! let layer = TimeLimiterLayer::builder()
//!     .timeout_duration(Duration::from_secs(5))
//!     .cancel_running_future(true)
//!     .on_timeout(|| {
//!         eprintln!("Request timed out!");
//!     })
//!     .build();
//!
//! let svc = service_fn(|req: String| async move {
//!     Ok::<String, ()>(req)
//! });
//!
//! let mut service = layer.layer(svc);
//! # }
//! ```
//!
//! ## Per-Request Timeout
//!
//! Extract timeout from the request itself for different SLAs:
//!
//! ```rust
//! use tower_resilience_timelimiter::TimeLimiterLayer;
//! use tower::{Layer, service_fn};
//! use std::time::Duration;
//!
//! #[derive(Clone)]
//! struct MyRequest {
//!     operation: String,
//!     timeout_ms: Option<u64>,
//! }
//!
//! # async fn example() {
//! // Types inferred from closure signature
//! let layer = TimeLimiterLayer::builder()
//!     .timeout_fn(|req: &MyRequest| {
//!         req.timeout_ms
//!             .map(Duration::from_millis)
//!             .unwrap_or(Duration::from_secs(5))
//!     })
//!     .build();
//!
//! let svc = service_fn(|req: MyRequest| async move {
//!     Ok::<String, ()>(format!("Processed: {}", req.operation))
//! });
//!
//! let mut service = layer.layer(svc);
//! # }
//! ```
//!
//! ## Event Listeners
//!
//! ```rust
//! use tower_resilience_timelimiter::TimeLimiterLayer;
//! use std::time::Duration;
//!
//! # async fn example() {
//! let layer = TimeLimiterLayer::builder()
//!     .timeout_duration(Duration::from_secs(5))
//!     .on_success(|duration| {
//!         println!("Call succeeded in {:?}", duration);
//!     })
//!     .on_error(|duration| {
//!         println!("Call failed after {:?}", duration);
//!     })
//!     .on_timeout(|| {
//!         println!("Call timed out");
//!     })
//!     .build();
//! # }
//! ```

use futures::future::BoxFuture;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;
use tokio::time::timeout;
use tower::Service;

#[cfg(feature = "metrics")]
use metrics::{counter, describe_counter, describe_histogram, histogram};

#[cfg(feature = "tracing")]
use tracing::{debug, warn};

pub use config::{
    DynamicTimeout, FixedTimeout, TimeLimiterConfig, TimeLimiterConfigBuilder, TimeoutFn,
};
pub use error::TimeLimiterError;
pub use events::TimeLimiterEvent;
pub use layer::TimeLimiterLayer;

mod config;
mod error;
mod events;
mod layer;

/// A Tower service that applies timeout limiting to an inner service's call future.
///
/// The timeout begins in [`Service::call`] and does not include
/// [`Service::poll_ready`]. It ends when the inner call future yields its
/// response, so asynchronously produced response data (such as HTTP body
/// frames) is outside this service's deadline.
///
/// The type parameter `T` is the timeout source:
/// - `FixedTimeout` - uses the same timeout for all requests
/// - `DynamicTimeout<F>` - extracts timeout from each request using closure F
pub struct TimeLimiter<S, T> {
    inner: S,
    config: Arc<TimeLimiterConfig<T>>,
}

impl<S: Clone, T> Clone for TimeLimiter<S, T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            config: Arc::clone(&self.config),
        }
    }
}

impl<S, T> TimeLimiter<S, T> {
    /// Creates a new time limiter wrapping the given service.
    pub(crate) fn new(inner: S, config: Arc<TimeLimiterConfig<T>>) -> Self {
        #[cfg(feature = "metrics")]
        {
            describe_counter!(
                "timelimiter_calls_total",
                "Total number of time limiter calls (success, error, or timeout)"
            );
            describe_histogram!(
                "timelimiter_call_duration_seconds",
                "Duration of calls (successful or failed)"
            );
        }

        Self { inner, config }
    }

    /// Returns a reference to the inner service.
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// Returns a mutable reference to the inner service.
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    /// Consumes the time limiter, returning the inner service.
    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S, T, Req> Service<Req> for TimeLimiter<S, T>
where
    S: Service<Req> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Response: Send + 'static,
    S::Error: Send + 'static,
    Req: Send + 'static,
    T: TimeoutFn<Req> + 'static,
{
    type Response = S::Response;
    type Error = TimeLimiterError<S::Error>;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Readiness has no request to inspect and is deliberately outside the
        // per-call timeout budget.
        self.inner.poll_ready(cx).map_err(TimeLimiterError::Inner)
    }

    fn call(&mut self, req: Req) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let config = Arc::clone(&self.config);

        // Extract timeout from request before moving it
        let timeout_duration = config.timeout_source.get_timeout(&req);
        let cancel_on_timeout = config.cancel_running_future;

        Box::pin(async move {
            let start = Instant::now();

            // Use Option to represent timeout (None = timed out, Some = got result)
            let result: Option<Result<S::Response, S::Error>> = if cancel_on_timeout {
                // Default behavior: timeout cancels the future by dropping it
                timeout(timeout_duration, inner.call(req)).await.ok()
            } else {
                // Non-cancelling behavior: spawn the future and let it continue on timeout
                let mut task = tokio::spawn(async move { inner.call(req).await });

                tokio::select! {
                    joined = &mut task => match joined {
                        Ok(result) => Some(result),
                        // A panic in the task is the caller's panic, as it
                        // is when the future runs inline.
                        Err(error) if error.is_panic() => {
                            std::panic::resume_unwind(error.into_panic())
                        }
                        // The task was cancelled by a runtime shutdown.
                        Err(_) => None,
                    },
                    _ = tokio::time::sleep(timeout_duration) => {
                        // Timeout fired. Dropping the handle detaches the
                        // task, which continues running.
                        None
                    }
                }
            };

            match result {
                Some(Ok(response)) => {
                    let duration = start.elapsed();
                    config.event_listeners.emit(&TimeLimiterEvent::Success {
                        pattern_name: config.name.clone(),
                        timestamp: Instant::now(),
                        duration,
                    });

                    #[cfg(feature = "metrics")]
                    {
                        counter!("timelimiter_calls_total", "timelimiter" => config.name.clone(), "result" => "success").increment(1);
                        histogram!("timelimiter_call_duration_seconds", "timelimiter" => config.name.clone())
                            .record(duration.as_secs_f64());
                    }

                    #[cfg(feature = "tracing")]
                    debug!(
                        timelimiter = %config.name,
                        duration_ms = duration.as_millis(),
                        "Call succeeded within timeout"
                    );

                    Ok(response)
                }
                Some(Err(err)) => {
                    let duration = start.elapsed();
                    config.event_listeners.emit(&TimeLimiterEvent::Error {
                        pattern_name: config.name.clone(),
                        timestamp: Instant::now(),
                        duration,
                    });

                    #[cfg(feature = "metrics")]
                    {
                        counter!("timelimiter_calls_total", "timelimiter" => config.name.clone(), "result" => "error").increment(1);
                        histogram!("timelimiter_call_duration_seconds", "timelimiter" => config.name.clone())
                            .record(duration.as_secs_f64());
                    }

                    #[cfg(feature = "tracing")]
                    debug!(
                        timelimiter = %config.name,
                        duration_ms = duration.as_millis(),
                        "Call failed within timeout"
                    );

                    Err(TimeLimiterError::Inner(err))
                }
                None => {
                    config.event_listeners.emit(&TimeLimiterEvent::Timeout {
                        pattern_name: config.name.clone(),
                        timestamp: Instant::now(),
                        timeout_duration,
                    });

                    #[cfg(feature = "metrics")]
                    {
                        counter!("timelimiter_calls_total", "timelimiter" => config.name.clone(), "result" => "timeout").increment(1);
                    }

                    #[cfg(feature = "tracing")]
                    warn!(
                        timelimiter = %config.name,
                        timeout_ms = timeout_duration.as_millis(),
                        "Call timed out"
                    );

                    Err(TimeLimiterError::Timeout)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::time::sleep;
    use tower::{service_fn, Layer, ServiceExt};

    #[test]
    fn accessors_expose_the_inner_service() {
        let layer = TimeLimiterLayer::builder()
            .timeout_duration(Duration::from_millis(100))
            .build();
        let mut service = layer.layer(service_fn(|_req: ()| async {
            Ok::<_, std::convert::Infallible>(())
        }));

        let _: &_ = service.get_ref();
        let _: &mut _ = service.get_mut();
        let _inner = service.into_inner();
    }

    #[tokio::test(start_paused = true)]
    async fn test_success_within_timeout() {
        // No type parameters needed!
        let layer = TimeLimiterLayer::builder()
            .timeout_duration(Duration::from_millis(100))
            .build();

        let svc = service_fn(|_req: ()| async {
            sleep(Duration::from_millis(10)).await;
            Ok::<_, ()>("success")
        });

        let mut service = layer.layer(svc);
        let result = service.ready().await.unwrap().call(()).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "success");
    }

    #[tokio::test(start_paused = true)]
    async fn test_timeout_occurs() {
        let layer = TimeLimiterLayer::builder()
            .timeout_duration(Duration::from_millis(10))
            .build();

        let svc = service_fn(|_req: ()| async {
            sleep(Duration::from_millis(100)).await;
            Ok::<_, ()>("success")
        });

        let mut service = layer.layer(svc);
        let result = service.ready().await.unwrap().call(()).await;

        assert!(result.is_err());
        assert!(result.unwrap_err().is_timeout());
    }

    #[tokio::test]
    async fn test_inner_error_propagates() {
        let layer = TimeLimiterLayer::builder()
            .timeout_duration(Duration::from_millis(100))
            .build();

        let svc = service_fn(|_req: ()| async { Err::<(), _>("inner error") });

        let mut service = layer.layer(svc);
        let result = service.ready().await.unwrap().call(()).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(!err.is_timeout());
        assert_eq!(err.into_inner(), Some("inner error"));
    }

    #[tokio::test(start_paused = true)]
    async fn test_event_listeners() {
        let success_count = Arc::new(AtomicUsize::new(0));
        let timeout_count = Arc::new(AtomicUsize::new(0));

        let sc = Arc::clone(&success_count);
        let tc = Arc::clone(&timeout_count);

        let layer = TimeLimiterLayer::builder()
            .timeout_duration(Duration::from_millis(50))
            .on_success(move |_| {
                sc.fetch_add(1, Ordering::SeqCst);
            })
            .on_timeout(move || {
                tc.fetch_add(1, Ordering::SeqCst);
            })
            .build();

        // Test success
        let svc = service_fn(|_req: ()| async {
            sleep(Duration::from_millis(10)).await;
            Ok::<_, ()>("ok")
        });
        let mut service = layer.layer(svc);
        let _ = service.ready().await.unwrap().call(()).await;
        assert_eq!(success_count.load(Ordering::SeqCst), 1);

        // Test timeout
        let svc = service_fn(|_req: ()| async {
            sleep(Duration::from_millis(100)).await;
            Ok::<_, ()>("ok")
        });
        let mut service = layer.layer(svc);
        let _ = service.ready().await.unwrap().call(()).await;
        assert_eq!(timeout_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_per_request_timeout() {
        #[derive(Clone)]
        struct Request {
            timeout_ms: u64,
            sleep_ms: u64,
        }

        // Types inferred from closure
        let layer = TimeLimiterLayer::builder()
            .timeout_fn(|req: &Request| Duration::from_millis(req.timeout_ms))
            .build();

        let svc = service_fn(|req: Request| async move {
            sleep(Duration::from_millis(req.sleep_ms)).await;
            Ok::<_, ()>("done")
        });

        let mut service = layer.layer(svc);

        // Request with long timeout, short sleep - should succeed
        let result = service
            .ready()
            .await
            .unwrap()
            .call(Request {
                timeout_ms: 100,
                sleep_ms: 10,
            })
            .await;
        assert!(result.is_ok());

        // Request with short timeout, long sleep - should timeout
        let result = service
            .ready()
            .await
            .unwrap()
            .call(Request {
                timeout_ms: 10,
                sleep_ms: 100,
            })
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().is_timeout());
    }

    #[tokio::test(start_paused = true)]
    async fn test_different_timeouts_per_request() {
        #[derive(Clone)]
        struct Request {
            #[allow(dead_code)]
            id: u32,
            timeout_ms: Option<u64>,
        }

        let layer = TimeLimiterLayer::builder()
            .timeout_fn(|req: &Request| {
                req.timeout_ms
                    .map(Duration::from_millis)
                    .unwrap_or(Duration::from_millis(50)) // default
            })
            .build();

        let svc = service_fn(|_req: Request| async move {
            sleep(Duration::from_millis(30)).await;
            Ok::<_, ()>("done")
        });

        let mut service = layer.layer(svc);

        // Request with custom timeout (100ms) - should succeed (30ms < 100ms)
        let result = service
            .ready()
            .await
            .unwrap()
            .call(Request {
                id: 1,
                timeout_ms: Some(100),
            })
            .await;
        assert!(result.is_ok());

        // Request with custom timeout (10ms) - should timeout (30ms > 10ms)
        let result = service
            .ready()
            .await
            .unwrap()
            .call(Request {
                id: 2,
                timeout_ms: Some(10),
            })
            .await;
        assert!(result.is_err());

        // Request with default timeout (50ms) - should succeed (30ms < 50ms)
        let result = service
            .ready()
            .await
            .unwrap()
            .call(Request {
                id: 3,
                timeout_ms: None,
            })
            .await;
        assert!(result.is_ok());
    }

    // Note: The cancel_running_future flag is tested in tests/timelimiter/cancellation.rs
}
