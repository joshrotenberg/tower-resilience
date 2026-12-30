//! Backpressure mode: readiness while an instance is ejected.

use std::future::poll_fn;
use std::time::Duration;
use tower::{Layer, Service};
use tower_resilience_outlier::{OutlierDetectionLayer, OutlierDetector};

fn make_ok_svc() -> tower::util::BoxCloneService<String, String, std::io::Error> {
    tower::util::BoxCloneService::new(tower::service_fn(|req: String| async move {
        Ok::<_, std::io::Error>(req)
    }))
}

#[tokio::test]
async fn poll_ready_does_not_busy_spin_while_ejected() {
    let detector = OutlierDetector::new()
        .max_ejection_percent(100)
        .base_ejection_duration(Duration::from_millis(400));
    detector.register("backend-1", 1);

    let layer = OutlierDetectionLayer::builder()
        .detector(detector.clone())
        .instance_name("backend-1")
        .build()
        .unwrap();
    let mut svc = layer.layer(make_ok_svc());

    assert!(detector.record_failure("backend-1"));

    // While ejected, readiness stays pending without waking itself.
    let mut polls = 0usize;
    let waited = tokio::time::timeout(
        Duration::from_millis(200),
        poll_fn(|cx| {
            polls += 1;
            Service::<String>::poll_ready(&mut svc, cx)
        }),
    )
    .await;
    assert!(waited.is_err(), "service was ready while ejected");
    assert!(
        polls <= 5,
        "poll_ready was polled {polls} times in 200ms while ejected"
    );

    // Readiness resolves once the ejection ends, without any outside wake-up.
    let ready = tokio::time::timeout(
        Duration::from_secs(5),
        poll_fn(|cx| Service::<String>::poll_ready(&mut svc, cx)),
    )
    .await;
    assert!(
        matches!(ready, Ok(Ok(()))),
        "service did not become ready after the ejection ended"
    );
    assert!(!detector.is_ejected("backend-1"));

    let resp = svc.call("hello".into()).await;
    assert_eq!(resp.unwrap(), "hello");
}
