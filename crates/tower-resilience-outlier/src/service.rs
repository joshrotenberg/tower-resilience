//! Tower Service implementation for outlier detection.

use crate::config::OutlierDetectionConfig;
use crate::detector::OutlierDetector;
use crate::error::{OutlierDetectionError, OutlierDetectionServiceError};
use pin_project_lite::pin_project;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::time::{Instant, Sleep};
use tower::Service;
use tower_resilience_core::classifier::FailureClassifier;

/// A Tower Service that applies outlier detection to an inner service.
///
/// This wraps a single backend instance. The shared
/// [`OutlierDetector`] coordinates ejection state across all instances.
///
/// # Backpressure vs Error Mode
///
/// - **Backpressure (default)**: `poll_ready()` returns `Pending` when ejected,
///   causing Tower load balancers to route around this instance. The task is
///   woken by a Tokio timer when the ejection ends, so `poll_ready()` must be
///   called within a Tokio runtime with the time driver enabled.
/// - **Error mode**: `call()` returns `OutlierDetectionError::Ejected`.
pub struct OutlierDetectionService<S, C> {
    inner: S,
    config: OutlierDetectionConfig<C>,
    /// Timer for the end of the current ejection (backpressure mode only).
    ///
    /// The timer holds no state a panic could leave half-updated: it is
    /// reset or replaced before every use. Asserting unwind safety keeps the
    /// service `UnwindSafe` whenever `S` and `C` are, as it was before the
    /// timer was added.
    recovery: AssertUnwindSafe<Option<Pin<Box<Sleep>>>>,
}

impl<S, C> OutlierDetectionService<S, C> {
    /// Creates a new `OutlierDetectionService`.
    pub(crate) fn new(inner: S, config: OutlierDetectionConfig<C>) -> Self {
        Self {
            inner,
            config,
            recovery: AssertUnwindSafe(None),
        }
    }

    /// Returns the name of this instance.
    pub fn instance_name(&self) -> &str {
        &self.config.instance_name
    }

    /// Returns `true` if this instance is currently ejected.
    pub fn is_ejected(&self) -> bool {
        self.config.detector.is_ejected(&self.config.instance_name)
    }

    /// Returns a reference to the inner service.
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// Returns a mutable reference to the inner service.
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    /// Consumes this service, returning the inner service.
    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S: Clone, C: Clone> Clone for OutlierDetectionService<S, C> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            config: self.config.clone(),
            recovery: AssertUnwindSafe(None),
        }
    }
}

impl<S, C, Request> Service<Request> for OutlierDetectionService<S, C>
where
    S: Service<Request> + Clone,
    C: FailureClassifier<S::Response, S::Error> + Clone,
{
    type Response = S::Response;
    type Error = OutlierDetectionServiceError<S::Error>;
    type Future = OutlierDetectionFuture<S::Future, C>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // In backpressure mode, return Pending while ejected. Recovery is
        // timer-based, so the waker is registered with a timer set to the end
        // of the ejection. The load balancer tries other backends meanwhile.
        if self.config.backpressure {
            while let Some(remaining) = self
                .config
                .detector
                .ejection_remaining(&self.config.instance_name)
            {
                let deadline = Instant::now() + remaining;
                let timer = match &mut *self.recovery {
                    Some(timer) => {
                        timer.as_mut().reset(deadline);
                        timer
                    }
                    slot => slot.insert(Box::pin(tokio::time::sleep_until(deadline))),
                };
                if timer.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
            }
            *self.recovery = None;
        }

        // Check inner service readiness
        match self.inner.poll_ready(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Err(OutlierDetectionServiceError::Inner(e))),
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
        }
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let instance_name = self.config.instance_name.clone();
        let detector = self.config.detector.clone();
        let classifier = self.config.classifier.clone();
        let backpressure = self.config.backpressure;

        // In error mode, check ejection in call()
        if !backpressure && detector.is_ejected(&instance_name) {
            return OutlierDetectionFuture::Rejected {
                name: Some(instance_name),
            };
        }

        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        OutlierDetectionFuture::Called {
            future: inner.call(request),
            instance_name,
            detector,
            classifier,
        }
    }
}

pin_project! {
    #[project = OutlierDetectionFutureProj]
    /// Future returned by [`OutlierDetectionService::call`].
    ///
    /// Wraps the inner service's future directly (no heap allocation) with
    /// one exception: error mode's pre-ejected path, which is a plain
    /// already-computed result and needs no inner future at all.
    pub enum OutlierDetectionFuture<F, C> {
        /// Error mode already determined the instance is ejected in `call()`;
        /// there is no inner future to drive.
        Rejected {
            name: Option<String>,
        },
        /// The inner future is being driven; its result is classified and
        /// recorded against the shared detector when it completes.
        Called {
            #[pin]
            future: F,
            instance_name: String,
            detector: OutlierDetector,
            classifier: C,
        },
    }
}

impl<F, C, Res, E> Future for OutlierDetectionFuture<F, C>
where
    F: Future<Output = Result<Res, E>>,
    C: FailureClassifier<Res, E>,
{
    type Output = Result<Res, OutlierDetectionServiceError<E>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project() {
            OutlierDetectionFutureProj::Rejected { name } => {
                let name = name
                    .take()
                    .expect("OutlierDetectionFuture polled after completion");
                Poll::Ready(Err(OutlierDetectionServiceError::OutlierDetection(
                    OutlierDetectionError::Ejected { name },
                )))
            }
            OutlierDetectionFutureProj::Called {
                future,
                instance_name,
                detector,
                classifier,
            } => match future.poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(result) => {
                    let is_failure = classifier.classify(&result);

                    if is_failure {
                        detector.record_failure(instance_name);
                    } else {
                        detector.record_success(instance_name);
                    }

                    Poll::Ready(result.map_err(OutlierDetectionServiceError::Inner))
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OutlierDetector;
    use tower::ServiceExt;

    async fn make_service(
        detector: OutlierDetector,
        name: &str,
        backpressure: bool,
    ) -> OutlierDetectionService<
        tower::util::BoxCloneService<String, String, std::io::Error>,
        tower_resilience_core::classifier::DefaultClassifier,
    > {
        let svc = tower::service_fn(|req: String| async move { Ok::<_, std::io::Error>(req) });
        let boxed = tower::util::BoxCloneService::new(svc);
        let mut builder = crate::OutlierDetectionLayer::builder()
            .detector(detector)
            .instance_name(name);
        if !backpressure {
            builder = builder.error_on_ejection();
        }
        let layer = builder.build().unwrap();
        tower::Layer::layer(&layer, boxed)
    }

    #[tokio::test]
    async fn accessors_expose_the_inner_service() {
        let detector = OutlierDetector::new();
        detector.register("backend-1", 5);

        let mut svc = make_service(detector, "backend-1", false).await;
        let _: &_ = svc.get_ref();
        let _: &mut _ = svc.get_mut();
        let _inner = svc.into_inner();
    }

    #[tokio::test]
    async fn test_healthy_instance_passes_through() {
        let detector = OutlierDetector::new();
        detector.register("backend-1", 5);

        let mut svc = make_service(detector, "backend-1", false).await;
        let resp = svc.ready().await.unwrap().call("hello".to_string()).await;
        assert!(resp.is_ok());
        assert_eq!(resp.unwrap(), "hello");
    }

    #[tokio::test]
    async fn test_error_mode_rejects_ejected() {
        let detector = OutlierDetector::new().max_ejection_percent(100);
        detector.register("backend-1", 1);

        // Create a failing service to trigger ejection
        let fail_svc = tower::service_fn(|_req: String| async {
            Err::<String, std::io::Error>(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "down",
            ))
        });
        let boxed = tower::util::BoxCloneService::new(fail_svc);
        let layer = crate::OutlierDetectionLayer::builder()
            .detector(detector.clone())
            .instance_name("backend-1")
            .error_on_ejection()
            .build()
            .unwrap();
        let mut svc = tower::Layer::layer(&layer, boxed);

        // First call fails (inner error) and triggers ejection
        let resp = svc.ready().await.unwrap().call("hello".to_string()).await;
        assert!(resp.is_err());
        assert!(resp.unwrap_err().is_inner());

        // Second call should be rejected by outlier detection
        let resp = svc.ready().await.unwrap().call("hello".to_string()).await;
        assert!(resp.is_err());
        assert!(resp.unwrap_err().is_outlier_detection());
    }

    // A named error type standing in for an infrastructure client error.
    #[derive(Debug)]
    struct RedisError {
        connection: bool,
    }

    impl RedisError {
        fn is_connection(&self) -> bool {
            self.connection
        }
    }

    // A named classifier with a blanket impl over the response type `Res`: one
    // value classifies for every command's response type against a `RedisError`.
    // `Clone` is required by the outlier `Layer` impl to clone the config.
    #[derive(Clone)]
    struct RedisFailureClassifier;

    impl<Res> crate::FailureClassifier<Res, RedisError> for RedisFailureClassifier {
        fn classify(&self, result: &Result<Res, RedisError>) -> bool {
            matches!(result, Err(e) if e.is_connection())
        }
    }

    #[tokio::test]
    async fn failure_classifier_type_ejects_on_classified_failure() {
        let detector = OutlierDetector::new().max_ejection_percent(100);
        detector.register("backend-1", 1);

        // Service always fails with a connection error the classifier counts.
        let fail_svc = tower::service_fn(|_req: String| async {
            Err::<String, RedisError>(RedisError { connection: true })
        });
        let boxed = tower::util::BoxCloneService::new(fail_svc);
        let layer = crate::OutlierDetectionLayer::builder()
            .detector(detector)
            .instance_name("backend-1")
            .error_on_ejection()
            .failure_classifier_type(RedisFailureClassifier)
            .build()
            .unwrap();
        let mut svc = tower::Layer::layer(&layer, boxed);

        // First call fails (inner error) and triggers ejection.
        let resp = svc.ready().await.unwrap().call("cmd".to_string()).await;
        assert!(resp.is_err());
        assert!(resp.unwrap_err().is_inner());

        // Second call is rejected by outlier detection.
        let resp = svc.ready().await.unwrap().call("cmd".to_string()).await;
        assert!(resp.is_err());
        assert!(resp.unwrap_err().is_outlier_detection());
    }

    #[test]
    fn failure_classifier_type_one_instance_serves_two_response_types() {
        use crate::FailureClassifier;

        // Compile-level assertion: a single classifier value satisfies
        // `FailureClassifier` for two different response types, because the impl
        // is blanket over `Res`.
        fn assert_serves<C>(c: &C)
        where
            C: FailureClassifier<String, RedisError> + FailureClassifier<u64, RedisError>,
        {
            assert!(FailureClassifier::<String, RedisError>::classify(
                c,
                &Err(RedisError { connection: true })
            ));
            assert!(!FailureClassifier::<u64, RedisError>::classify(c, &Ok(7)));
        }

        assert_serves(&RedisFailureClassifier);
    }
}
