//! Listeners and custom strategies that misbehave must not lock up the detector.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;
use tower_resilience_outlier::OutlierDetector;
use tower_resilience_outlier::strategy::EjectionStrategy;

/// Runs `f` on another thread and fails the test if it does not finish.
fn run_with_deadline<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| panic!("{what} did not return: detector deadlocked"))
}

#[test]
fn ejection_listener_can_call_back_into_detector() {
    let handle: Arc<OnceLock<OutlierDetector>> = Arc::new(OnceLock::new());
    let seen = Arc::new(AtomicUsize::new(usize::MAX));

    let h = Arc::clone(&handle);
    let s = Arc::clone(&seen);
    let detector = OutlierDetector::new()
        .max_ejection_percent(100)
        .on_ejection(move |name, _| {
            let detector = h.get().unwrap();
            assert!(detector.is_ejected(name));
            s.store(detector.ejected_count(), Ordering::SeqCst);
        });
    detector.register("backend-1", 1);
    assert!(handle.set(detector.clone()).is_ok());

    let ejected = run_with_deadline("record_failure", move || {
        detector.record_failure("backend-1")
    });

    assert!(ejected);
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

#[test]
fn recovery_listener_can_call_back_into_detector() {
    let handle: Arc<OnceLock<OutlierDetector>> = Arc::new(OnceLock::new());
    let seen = Arc::new(AtomicUsize::new(usize::MAX));

    let h = Arc::clone(&handle);
    let s = Arc::clone(&seen);
    let detector = OutlierDetector::new()
        .max_ejection_percent(100)
        .base_ejection_duration(Duration::from_millis(10))
        .on_recovery(move |_, _| {
            s.store(h.get().unwrap().ejected_count(), Ordering::SeqCst);
        });
    detector.register("backend-1", 1);
    assert!(handle.set(detector.clone()).is_ok());

    assert!(detector.record_failure("backend-1"));
    std::thread::sleep(Duration::from_millis(30));

    let still_ejected = run_with_deadline("is_ejected", move || detector.is_ejected("backend-1"));

    assert!(!still_ejected);
    assert_eq!(seen.load(Ordering::SeqCst), 0);
}

/// Ejects on every failure, and panics while `panic` is set.
struct PanickyStrategy {
    panic: Arc<AtomicBool>,
}

impl EjectionStrategy for PanickyStrategy {
    fn record_success(&self) {}

    fn record_failure(&self) -> bool {
        if self.panic.load(Ordering::SeqCst) {
            panic!("strategy bug");
        }
        true
    }

    fn reset(&self) {}

    fn failure_count(&self) -> usize {
        1
    }
}

#[test]
fn panicking_strategy_does_not_poison_detector() {
    let panic = Arc::new(AtomicBool::new(true));
    let detector = OutlierDetector::new().max_ejection_percent(100);
    detector.register_with_strategy(
        "backend-1",
        Arc::new(PanickyStrategy {
            panic: Arc::clone(&panic),
        }),
    );
    detector.register("backend-2", 1);

    let result = catch_unwind(AssertUnwindSafe(|| detector.record_failure("backend-1")));
    assert!(result.is_err(), "the strategy panic reaches its caller");

    // Later callers, for this instance and others, are unaffected.
    assert_eq!(detector.ejected_count(), 0);
    assert_eq!(detector.instance_count(), 2);
    assert!(!detector.is_ejected("backend-1"));
    detector.record_success("backend-2");
    assert!(detector.record_failure("backend-2"));

    panic.store(false, Ordering::SeqCst);
    assert!(detector.record_failure("backend-1"));
    assert_eq!(detector.ejected_count(), 2);
}
