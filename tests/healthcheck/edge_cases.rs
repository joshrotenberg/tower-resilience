//! Edge cases that used to stop or stall background checking.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tower_resilience_healthcheck::{HealthCheckWrapper, HealthChecker, HealthStatus};

struct CountingChecker;

static CHECKS: AtomicUsize = AtomicUsize::new(0);

impl HealthChecker<String> for CountingChecker {
    async fn check(&self, _resource: &String) -> HealthStatus {
        CHECKS.fetch_add(1, Ordering::SeqCst);
        HealthStatus::Healthy
    }
}

#[tokio::test]
async fn zero_interval_still_runs_checks() {
    let wrapper = HealthCheckWrapper::builder()
        .with_context("backend".to_string(), "backend")
        .with_checker(CountingChecker)
        .with_interval(Duration::ZERO)
        .with_initial_delay(Duration::ZERO)
        .build();

    wrapper.start().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    wrapper.stop().await;

    assert_eq!(
        wrapper.get_status("backend").await,
        Some(HealthStatus::Healthy),
        "a zero interval must not stop checking"
    );
    assert!(CHECKS.load(Ordering::SeqCst) >= 2, "checks should repeat");
}

/// Panics for the resource named "bad" and reports every other one healthy.
struct PanickingChecker;

impl HealthChecker<String> for PanickingChecker {
    async fn check(&self, resource: &String) -> HealthStatus {
        if resource == "bad" {
            panic!("checker panicked");
        }
        HealthStatus::Healthy
    }
}

#[tokio::test]
async fn panicking_checker_marks_target_unhealthy_and_checking_continues() {
    let wrapper = HealthCheckWrapper::builder()
        .with_context("bad".to_string(), "bad")
        .with_context("good".to_string(), "good")
        .with_checker(PanickingChecker)
        .with_interval(Duration::from_millis(10))
        .with_initial_delay(Duration::ZERO)
        .build();

    wrapper.start().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    wrapper.stop().await;

    assert_eq!(
        wrapper.get_status("bad").await,
        Some(HealthStatus::Unhealthy),
        "a check that panics is a failed check"
    );
    assert_eq!(
        wrapper.get_status("good").await,
        Some(HealthStatus::Healthy)
    );

    let details = wrapper.get_health_details().await;
    let bad = details.iter().find(|detail| detail.name == "bad").unwrap();
    assert!(
        bad.consecutive_failures >= 3,
        "checking should carry on after a panic, saw {} failures",
        bad.consecutive_failures
    );
    assert!(bad.last_check_millis > 0);
}
