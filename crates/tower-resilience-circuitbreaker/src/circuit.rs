use crate::config::{CircuitBreakerConfig, FailureModel, SlidingWindowType};
use crate::events::CircuitBreakerEvent;
#[cfg(feature = "metrics")]
use metrics::{counter, gauge, histogram};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

/// Represents the state of the circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum CircuitState {
    /// The circuit is closed and calls are allowed.
    Closed = 0,
    /// The circuit is open and calls are rejected.
    Open = 1,
    /// The circuit is half-open and a limited number of calls are allowed.
    HalfOpen = 2,
}

/// Snapshot of circuit breaker metrics for observability.
///
/// This struct provides a point-in-time view of the circuit breaker's internal state
/// without requiring async access. All fields represent a consistent snapshot taken
/// when the metrics were retrieved.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct CircuitMetrics {
    /// Current state of the circuit breaker.
    pub state: CircuitState,
    /// Total number of recorded calls in the sliding window.
    pub total_calls: usize,
    /// Number of failed calls in the sliding window.
    pub failure_count: usize,
    /// Number of successful calls in the sliding window.
    pub success_count: usize,
    /// Number of slow calls in the sliding window.
    pub slow_call_count: usize,
    /// Current failure rate (0.0 to 1.0).
    pub failure_rate: f64,
    /// Current slow call rate (0.0 to 1.0).
    pub slow_call_rate: f64,
    /// Time since the last state transition.
    pub time_since_state_change: std::time::Duration,
}

impl CircuitState {
    pub(crate) fn from_u8(value: u8) -> Self {
        match value {
            0 => CircuitState::Closed,
            1 => CircuitState::Open,
            2 => CircuitState::HalfOpen,
            _ => CircuitState::Closed, // Default to Closed for safety
        }
    }
}

/// Outcome of an admission attempt made by [`Circuit::try_acquire`].
pub(crate) enum Admission {
    /// The call is rejected. No probe reservation was made.
    Rejected,
    /// The call is admitted.
    ///
    /// `permit` is `Some` for a `HalfOpen` admission: the caller must call
    /// `.forget()` on the permit once the call's result has been recorded
    /// (permanently consuming the reservation for this half-open cycle), or
    /// simply drop it if the call is cancelled before completing (returning
    /// the reservation to the pool without recording a result). `None` is a
    /// `Closed` admission, which does not consume half-open capacity.
    ///
    /// `generation` identifies the state the call was admitted under and
    /// must be passed back to [`Circuit::record_outcome`].
    Admitted {
        permit: Option<OwnedSemaphorePermit>,
        generation: u64,
    },
}

/// Number of buckets a time-based sliding window is divided into.
const TIME_WINDOW_BUCKETS: u32 = 100;

/// Calls recorded during one slice of the time-based sliding window.
#[derive(Debug, Clone)]
struct TimeBucket {
    start: Instant,
    total: usize,
    failures: usize,
    slow: usize,
}

/// Time-based sliding window, aggregated into buckets.
///
/// The window is split into [`TIME_WINDOW_BUCKETS`] slices and calls are
/// counted per slice, so memory is bounded by the number of buckets and
/// recording a call does not depend on how many calls the window holds. A
/// call leaves the window together with its bucket, between one window and
/// one window plus one bucket width after it was recorded.
#[derive(Debug, Default)]
struct TimeWindow {
    buckets: VecDeque<TimeBucket>,
    total: usize,
    failures: usize,
    slow: usize,
}

impl TimeWindow {
    fn bucket_width(window: Duration) -> Duration {
        window / TIME_WINDOW_BUCKETS
    }

    /// Drops the buckets whose calls are all older than `window`.
    fn evict(&mut self, now: Instant, window: Duration) {
        let max_age = window.saturating_add(Self::bucket_width(window));
        while let Some(bucket) = self.buckets.front() {
            if now.duration_since(bucket.start) <= max_age {
                break;
            }
            self.total -= bucket.total;
            self.failures -= bucket.failures;
            self.slow -= bucket.slow;
            self.buckets.pop_front();
        }
    }

    fn record(&mut self, now: Instant, window: Duration, is_failure: bool, is_slow: bool) {
        self.evict(now, window);

        let width = Self::bucket_width(window);
        let reuse_newest = self.buckets.back().is_some_and(|bucket| {
            let age = now.duration_since(bucket.start);
            age < width || age.is_zero()
        });
        if !reuse_newest {
            self.buckets.push_back(TimeBucket {
                start: now,
                total: 0,
                failures: 0,
                slow: 0,
            });
        }
        if let Some(bucket) = self.buckets.back_mut() {
            bucket.total += 1;
            bucket.failures += usize::from(is_failure);
            bucket.slow += usize::from(is_slow);
        }

        self.total += 1;
        self.failures += usize::from(is_failure);
        self.slow += usize::from(is_slow);
    }

    /// Returns `(total, failures, successes, slow)`.
    fn stats(&self) -> (usize, usize, usize, usize) {
        (
            self.total,
            self.failures,
            self.total - self.failures,
            self.slow,
        )
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Outcome of one call in the count-based sliding window.
#[derive(Debug, Clone, Copy)]
struct CountOutcome {
    is_failure: bool,
    is_slow: bool,
}

pub(crate) struct Circuit {
    state: CircuitState,
    state_atomic: std::sync::Arc<AtomicU8>,
    last_state_change: std::time::Instant,
    // Incremented on every state transition. A result is only counted when
    // its call was admitted under the current generation.
    generation: u64,
    // Count-based window tracking: the outcomes of the last
    // `sliding_window_size` calls, oldest first, and their totals.
    count_window: VecDeque<CountOutcome>,
    failure_count: usize,
    success_count: usize,
    total_count: usize,
    slow_call_count: usize,
    // Successful probes since the circuit entered `HalfOpen`.
    half_open_successes: usize,
    // Time-based window tracking
    time_window: TimeWindow,
    // FailureModel::ConsecutiveFailures tracking. Resets to 0 on every
    // success and on every state transition to Closed/HalfOpen.
    consecutive_failures: usize,
    // Half-open probe admission for the *current* half-open cycle. Reset to
    // a fresh `Semaphore` (a new `Arc`, not a resized existing one) every
    // time the circuit transitions into `HalfOpen`. A fresh `Arc` per cycle
    // means a permit released late by a probe admitted under a previous
    // cycle (e.g. cancelled well after the circuit moved on) drops into the
    // old, orphaned semaphore instance and can never leak capacity into the
    // current cycle.
    half_open_permits: Arc<Semaphore>,
    // Notified on every state transition so backpressure waiters re-check
    // the circuit instead of sleeping out their timer.
    transitions: watch::Sender<()>,
}

impl Default for Circuit {
    fn default() -> Self {
        Self::new_with_atomic(std::sync::Arc::new(AtomicU8::new(
            CircuitState::Closed as u8,
        )))
    }
}

impl Circuit {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn new_with_atomic(state_atomic: std::sync::Arc<AtomicU8>) -> Self {
        Self {
            state: CircuitState::Closed,
            state_atomic,
            last_state_change: std::time::Instant::now(),
            generation: 0,
            count_window: VecDeque::new(),
            failure_count: 0,
            success_count: 0,
            total_count: 0,
            slow_call_count: 0,
            half_open_successes: 0,
            time_window: TimeWindow::default(),
            consecutive_failures: 0,
            // No half-open cycle is active yet; `transition_to` allocates
            // the real semaphore the first time the circuit enters
            // `HalfOpen`.
            half_open_permits: Arc::new(Semaphore::new(0)),
            transitions: watch::channel(()).0,
        }
    }

    /// Returns a receiver that is notified on the next state transition.
    pub(crate) fn subscribe_transitions(&self) -> watch::Receiver<()> {
        self.transitions.subscribe()
    }

    pub fn state(&self) -> CircuitState {
        self.state
    }

    /// Returns a snapshot of the current circuit breaker metrics.
    ///
    /// This method provides a consistent view of all metrics at a point in time.
    /// For time-based windows, it includes all records within the current window.
    pub fn metrics<C>(&self, config: &CircuitBreakerConfig<C>) -> CircuitMetrics {
        let (total_calls, failure_count, success_count, slow_call_count) =
            match config.sliding_window_type {
                SlidingWindowType::CountBased => (
                    self.total_count,
                    self.failure_count,
                    self.success_count,
                    self.slow_call_count,
                ),
                SlidingWindowType::TimeBased => self.time_window.stats(),
            };

        let failure_rate = if total_calls > 0 {
            failure_count as f64 / total_calls as f64
        } else {
            0.0
        };

        let slow_call_rate = if total_calls > 0 {
            slow_call_count as f64 / total_calls as f64
        } else {
            0.0
        };

        CircuitMetrics {
            state: self.state,
            total_calls,
            failure_count,
            success_count,
            slow_call_count,
            failure_rate,
            slow_call_rate,
            time_since_state_change: self.last_state_change.elapsed(),
        }
    }

    /// Add an outcome to the count-based window, evicting the oldest
    /// outcomes so the window never holds more than `window_size` calls.
    fn push_count_outcome(&mut self, window_size: usize, outcome: CountOutcome) {
        while self.count_window.len() >= window_size.max(1) {
            let Some(evicted) = self.count_window.pop_front() else {
                break;
            };
            self.total_count -= 1;
            if evicted.is_failure {
                self.failure_count -= 1;
            } else {
                self.success_count -= 1;
            }
            if evicted.is_slow {
                self.slow_call_count -= 1;
            }
        }

        self.count_window.push_back(outcome);
        self.total_count += 1;
        if outcome.is_failure {
            self.failure_count += 1;
        } else {
            self.success_count += 1;
        }
        if outcome.is_slow {
            self.slow_call_count += 1;
        }
    }

    /// Records the result of a call admitted under `generation`.
    ///
    /// A result whose generation is no longer current is stale: the circuit
    /// changed state while the call was in flight. Its events and call
    /// metrics are still emitted, but it is not added to the window and
    /// cannot cause a state transition.
    pub(crate) fn record_outcome<C>(
        &mut self,
        config: &CircuitBreakerConfig<C>,
        generation: u64,
        is_failure: bool,
        duration: std::time::Duration,
    ) {
        let current = generation == self.generation;
        if is_failure {
            self.record_failure_as(config, duration, current);
        } else {
            self.record_success_as(config, duration, current);
        }
    }

    /// Records a success admitted under the current state.
    #[cfg(test)]
    pub fn record_success<C>(
        &mut self,
        config: &CircuitBreakerConfig<C>,
        duration: std::time::Duration,
    ) {
        self.record_success_as(config, duration, true);
    }

    /// Records a failure admitted under the current state.
    #[cfg(test)]
    pub fn record_failure<C>(
        &mut self,
        config: &CircuitBreakerConfig<C>,
        duration: std::time::Duration,
    ) {
        self.record_failure_as(config, duration, true);
    }

    fn record_success_as<C>(
        &mut self,
        config: &CircuitBreakerConfig<C>,
        duration: std::time::Duration,
        current: bool,
    ) {
        let is_slow = config
            .slow_call_duration_threshold
            .map(|threshold| duration >= threshold)
            .unwrap_or(false);

        if current {
            self.count_success(config, is_slow);
        }

        // Emit slow call event if needed
        if is_slow {
            config
                .event_listeners
                .emit(&CircuitBreakerEvent::SlowCallDetected {
                    pattern_name: config.name.clone(),
                    timestamp: Instant::now(),
                    duration,
                    state: self.state,
                });

            #[cfg(feature = "metrics")]
            counter!("circuitbreaker_slow_calls_total", "circuitbreaker" => config.name.clone())
                .increment(1);
        }

        // Emit success event
        config
            .event_listeners
            .emit(&CircuitBreakerEvent::SuccessRecorded {
                pattern_name: config.name.clone(),
                timestamp: Instant::now(),
                state: self.state,
            });

        #[cfg(feature = "metrics")]
        {
            counter!("circuitbreaker_calls_total", "circuitbreaker" => config.name.clone(), "outcome" => "success").increment(1);
            histogram!("circuitbreaker_call_duration_seconds", "circuitbreaker" => config.name.clone())
                .record(duration.as_secs_f64());
        }

        // Manual/external-only mode: the counters, events, and metrics above
        // are still recorded for observability, but the circuit never trips
        // or recovers based on the outcome. State only changes via an
        // explicit force_open/force_closed/reset call.
        if current && !config.manual_mode {
            match self.state {
                CircuitState::HalfOpen => {
                    // Probe outcomes count from the start of the half-open
                    // cycle whatever their age, so a time-based window
                    // shorter than the gap between probes cannot keep the
                    // circuit half-open.
                    if self.half_open_successes >= config.permitted_calls_in_half_open {
                        self.transition_to(CircuitState::Closed, config);
                    }
                }
                _ => {
                    self.evaluate_window(config);
                }
            }
        }
    }

    fn record_failure_as<C>(
        &mut self,
        config: &CircuitBreakerConfig<C>,
        duration: std::time::Duration,
        current: bool,
    ) {
        let is_slow = config
            .slow_call_duration_threshold
            .map(|threshold| duration >= threshold)
            .unwrap_or(false);

        if current {
            self.count_failure(config, is_slow);
        }

        // Emit slow call event if needed
        if is_slow {
            config
                .event_listeners
                .emit(&CircuitBreakerEvent::SlowCallDetected {
                    pattern_name: config.name.clone(),
                    timestamp: Instant::now(),
                    duration,
                    state: self.state,
                });

            #[cfg(feature = "metrics")]
            counter!("circuitbreaker_slow_calls_total", "circuitbreaker" => config.name.clone())
                .increment(1);
        }

        // Emit failure event
        config
            .event_listeners
            .emit(&CircuitBreakerEvent::FailureRecorded {
                pattern_name: config.name.clone(),
                timestamp: Instant::now(),
                state: self.state,
            });

        #[cfg(feature = "metrics")]
        {
            counter!("circuitbreaker_calls_total", "circuitbreaker" => config.name.clone(), "outcome" => "failure").increment(1);
            histogram!("circuitbreaker_call_duration_seconds", "circuitbreaker" => config.name.clone())
                .record(duration.as_secs_f64());
        }

        // See the identical guard in `record_success_as` -- manual/external-only
        // mode never trips or recovers based on inner-service results.
        if current && !config.manual_mode {
            match self.state {
                CircuitState::HalfOpen => {
                    self.transition_to(CircuitState::Open, config);
                }
                _ => {
                    self.evaluate_window(config);
                }
            }
        }
    }

    /// Adds a success to the window and the half-open probe count.
    fn count_success<C>(&mut self, config: &CircuitBreakerConfig<C>, is_slow: bool) {
        // A success resets the consecutive-failure counter regardless of the
        // configured FailureModel; see ConsecutiveFailures.
        self.consecutive_failures = 0;

        if self.state == CircuitState::HalfOpen {
            self.half_open_successes += 1;
        }

        self.push_outcome(config, false, is_slow);
    }

    /// Adds a failure to the window.
    fn count_failure<C>(&mut self, config: &CircuitBreakerConfig<C>, is_slow: bool) {
        // Track consecutive failures for FailureModel::ConsecutiveFailures.
        // Maintained regardless of the active model so switching models via
        // observability or live config is consistent.
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);

        self.push_outcome(config, true, is_slow);
    }

    /// Adds an outcome to the configured sliding window.
    fn push_outcome<C>(
        &mut self,
        config: &CircuitBreakerConfig<C>,
        is_failure: bool,
        is_slow: bool,
    ) {
        match config.sliding_window_type {
            SlidingWindowType::CountBased => {
                self.push_count_outcome(
                    config.sliding_window_size,
                    CountOutcome {
                        is_failure,
                        is_slow,
                    },
                );
            }
            SlidingWindowType::TimeBased => {
                if let Some(window_duration) = config.sliding_window_duration {
                    self.time_window
                        .record(Instant::now(), window_duration, is_failure, is_slow);
                }
            }
        }
    }

    pub fn try_acquire<C>(&mut self, config: &CircuitBreakerConfig<C>) -> Admission {
        match self.state {
            CircuitState::Closed => {
                config
                    .event_listeners
                    .emit(&CircuitBreakerEvent::CallPermitted {
                        pattern_name: config.name.clone(),
                        timestamp: Instant::now(),
                        state: self.state,
                    });
                Admission::Admitted {
                    permit: None,
                    generation: self.generation,
                }
            }
            CircuitState::Open => {
                // In manual mode the `wait_duration_in_open` recovery timer
                // is disabled: the circuit stays open (rejecting) until
                // something explicitly closes or resets it.
                if !config.manual_mode
                    && self.last_state_change.elapsed() >= config.wait_duration_in_open
                {
                    self.transition_to(CircuitState::HalfOpen, config);
                    // `transition_to` just allocated a fresh half-open
                    // semaphore; evaluate admission again against the new
                    // state so the very first probe of the cycle goes
                    // through the same reservation path as every other one.
                    self.try_acquire(config)
                } else {
                    self.record_rejection(config);
                    Admission::Rejected
                }
            }
            CircuitState::HalfOpen => {
                // Reserve a slot atomically. Unlike the old
                // `success_count + failure_count < permitted` check, this
                // counts admissions the instant they are granted, not the
                // instant they complete -- so concurrent clones racing this
                // call cannot all observe spare capacity before any of them
                // finishes.
                match Arc::clone(&self.half_open_permits).try_acquire_owned() {
                    Ok(permit) => {
                        config
                            .event_listeners
                            .emit(&CircuitBreakerEvent::CallPermitted {
                                pattern_name: config.name.clone(),
                                timestamp: Instant::now(),
                                state: self.state,
                            });
                        Admission::Admitted {
                            permit: Some(permit),
                            generation: self.generation,
                        }
                    }
                    Err(_) => {
                        self.record_rejection(config);
                        Admission::Rejected
                    }
                }
            }
        }
    }

    pub(crate) fn record_rejection<C>(&self, config: &CircuitBreakerConfig<C>) {
        config
            .event_listeners
            .emit(&CircuitBreakerEvent::CallRejected {
                pattern_name: config.name.clone(),
                timestamp: Instant::now(),
            });
    }

    /// Read-only check of whether a call would be permitted.
    ///
    /// Returns `Ok(())` if a call would likely succeed, or `Err(duration)` with
    /// the suggested wait time before retrying.
    ///
    /// Unlike `try_acquire`, this does not mutate state or emit events.
    pub fn check_permitted<C>(&self, config: &CircuitBreakerConfig<C>) -> Result<(), Duration> {
        match self.state {
            CircuitState::Closed => Ok(()),
            CircuitState::Open => {
                if config.manual_mode {
                    // The recovery timer is disabled in manual mode; report
                    // the configured wait as a heartbeat interval for
                    // backpressure callers, but the circuit will not open up
                    // on its own no matter how long they wait.
                    return Err(config.wait_duration_in_open);
                }
                let elapsed = self.last_state_change.elapsed();
                if elapsed >= config.wait_duration_in_open {
                    // Wait has elapsed; try_acquire will transition to HalfOpen
                    Ok(())
                } else {
                    Err(config.wait_duration_in_open - elapsed)
                }
            }
            CircuitState::HalfOpen => {
                if self.half_open_permits.available_permits() > 0 {
                    Ok(())
                } else {
                    // Half-open batch is fully reserved. A slot can free up
                    // at any time -- whenever an admitted-but-incomplete
                    // probe is cancelled -- so this is not tied to the
                    // open-circuit cooldown timer. Use a short, bounded
                    // retry instead, the same pattern `poll_circuit_gate`
                    // already uses for mutex contention, so `poll_ready`
                    // stays responsive without busy-spinning.
                    Err(Duration::from_millis(1))
                }
            }
        }
    }

    pub fn force_open<C>(&mut self, config: &CircuitBreakerConfig<C>) {
        self.transition_to(CircuitState::Open, config);
    }

    pub fn force_closed<C>(&mut self, config: &CircuitBreakerConfig<C>) {
        self.transition_to(CircuitState::Closed, config);
    }

    pub fn reset<C>(&mut self, config: &CircuitBreakerConfig<C>) {
        self.transition_to(CircuitState::Closed, config);
    }

    fn transition_to<C>(&mut self, state: CircuitState, config: &CircuitBreakerConfig<C>) {
        if self.state == state {
            return;
        }

        let from_state = self.state;

        // Emit event
        config
            .event_listeners
            .emit(&CircuitBreakerEvent::StateTransition {
                pattern_name: config.name.clone(),
                timestamp: Instant::now(),
                from_state,
                to_state: state,
            });

        #[cfg(feature = "tracing")]
        tracing::info!(from = ?from_state, to = ?state, "Circuit state transition");

        #[cfg(feature = "metrics")]
        {
            counter!(
                "circuitbreaker_transitions_total",
                "circuitbreaker" => config.name.clone(),
                "from" => match from_state {
                    CircuitState::Closed => "Closed",
                    CircuitState::Open => "Open",
                    CircuitState::HalfOpen => "HalfOpen",
                },
                "to" => match state {
                    CircuitState::Closed => "Closed",
                    CircuitState::Open => "Open",
                    CircuitState::HalfOpen => "HalfOpen",
                }
            )
            .increment(1);

            // Clear the gauge of the state being left so exactly one state
            // reads 1 at a time.
            for (gauge_state, value) in [(from_state, 0.0), (state, 1.0)] {
                gauge!("circuitbreaker_state", "circuitbreaker" => config.name.clone(), "state" => match gauge_state {
                    CircuitState::Closed => "Closed",
                    CircuitState::Open => "Open",
                    CircuitState::HalfOpen => "HalfOpen",
                })
                .set(value);
            }
        }

        self.state = state;
        self.generation = self.generation.wrapping_add(1);
        self.state_atomic.store(state as u8, Ordering::Release);
        self.last_state_change = std::time::Instant::now();
        self.success_count = 0;
        self.failure_count = 0;
        self.total_count = 0;
        self.slow_call_count = 0;
        self.count_window.clear();
        self.half_open_successes = 0;
        self.time_window.clear();
        self.consecutive_failures = 0;

        if state == CircuitState::HalfOpen {
            // Start this half-open cycle with a full, fresh batch of trial
            // slots. See the `half_open_permits` field doc for why this
            // must be a new `Arc<Semaphore>` rather than a resized existing
            // one.
            self.half_open_permits = Arc::new(Semaphore::new(config.permitted_calls_in_half_open));
        }

        self.transitions.send_replace(());
    }

    fn evaluate_window<C>(&mut self, config: &CircuitBreakerConfig<C>) {
        let (total_count, failure_count, _success_count, slow_call_count) =
            match config.sliding_window_type {
                SlidingWindowType::CountBased => (
                    self.total_count,
                    self.failure_count,
                    self.success_count,
                    self.slow_call_count,
                ),
                SlidingWindowType::TimeBased => {
                    if let Some(window_duration) = config.sliding_window_duration {
                        self.time_window.evict(Instant::now(), window_duration);
                    }
                    self.time_window.stats()
                }
            };

        // Slow-call detection runs in both failure models -- a circuit that
        // is healthy by error rate but degraded by latency should still open.
        // Sliding-window gating still applies to the slow-call evaluation.
        let slow_should_open = config.slow_call_duration_threshold.is_some()
            && total_count >= config.minimum_number_of_calls
            && !(config.sliding_window_type == SlidingWindowType::CountBased
                && total_count < config.sliding_window_size)
            && {
                let slow_call_rate = slow_call_count as f64 / total_count as f64;
                slow_call_rate >= config.slow_call_rate_threshold
            };

        let failure_should_open = match config.failure_model {
            FailureModel::SlidingWindow => {
                // Don't evaluate until minimum calls threshold is met
                if total_count < config.minimum_number_of_calls {
                    false
                } else if config.sliding_window_type == SlidingWindowType::CountBased
                    && total_count < config.sliding_window_size
                {
                    // For count-based window, also wait until window is full
                    false
                } else {
                    let failure_rate = failure_count as f64 / total_count as f64;
                    failure_rate >= config.failure_rate_threshold
                }
            }
            FailureModel::ConsecutiveFailures { k } => self.consecutive_failures >= k,
        };

        if failure_should_open || slow_should_open {
            self.transition_to(CircuitState::Open, config);
        }
        // Don't transition to closed if we're in HalfOpen - that happens via record_success
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classifier::DefaultClassifier;
    use tower_resilience_core::EventListeners;

    fn time_based_config(manual_mode: bool) -> CircuitBreakerConfig<DefaultClassifier> {
        CircuitBreakerConfig {
            failure_rate_threshold: 0.5,
            sliding_window_type: SlidingWindowType::TimeBased,
            sliding_window_size: 100,
            sliding_window_duration: Some(Duration::from_secs(60)),
            wait_duration_in_open: Duration::from_secs(1),
            permitted_calls_in_half_open: 1,
            failure_classifier: DefaultClassifier,
            minimum_number_of_calls: 10,
            slow_call_duration_threshold: None,
            slow_call_rate_threshold: 1.0,
            failure_model: FailureModel::SlidingWindow,
            event_listeners: EventListeners::new(),
            name: "test".into(),
            backpressure: false,
            manual_mode,
        }
    }

    /// Best of three timings of recording 10,000 calls into a 60 s window
    /// that already holds `prefill` records.
    fn time_to_record_with_prefill(prefill: usize) -> Duration {
        // Manual mode skips window evaluation, which keeps the prefill cheap
        // whatever the window implementation costs.
        let prefill_config = time_based_config(true);
        let config = time_based_config(false);
        let call = Duration::from_millis(1);

        let mut best = Duration::MAX;
        for _ in 0..3 {
            let mut circuit = Circuit::new();
            for _ in 0..prefill {
                circuit.record_success(&prefill_config, call);
            }
            let start = Instant::now();
            for _ in 0..10_000 {
                circuit.record_success(&config, call);
            }
            best = best.min(start.elapsed());
            assert_eq!(circuit.metrics(&config).total_calls, prefill + 10_000);
            let buckets = circuit.time_window.buckets.len();
            assert!(
                buckets <= TIME_WINDOW_BUCKETS as usize + 2,
                "window memory grows with the number of records: {buckets} buckets"
            );
        }
        best
    }

    #[test]
    fn time_window_cost_does_not_grow_with_records() {
        let small = time_to_record_with_prefill(1_000);
        let large = time_to_record_with_prefill(200_000);
        assert!(
            large <= small * 5,
            "recording 10,000 calls took {large:?} with 200,000 records in the window \
             and {small:?} with 1,000"
        );
    }
}

#[cfg(test)]
mod time_window_tests {
    use super::*;

    #[test]
    fn calls_leave_the_window_once_older_than_the_window() {
        let window = Duration::from_secs(10);
        let start = Instant::now();
        let mut time_window = TimeWindow::default();

        time_window.record(start, window, true, true);
        time_window.record(start + Duration::from_secs(5), window, false, false);
        assert_eq!(time_window.stats(), (2, 1, 1, 1));

        // Still inside the window.
        time_window.evict(start + Duration::from_secs(10), window);
        assert_eq!(time_window.stats(), (2, 1, 1, 1));

        // The first call is older than the window plus one bucket.
        time_window.evict(start + Duration::from_millis(10_101), window);
        assert_eq!(time_window.stats(), (1, 0, 1, 0));

        time_window.evict(start + Duration::from_secs(16), window);
        assert_eq!(time_window.stats(), (0, 0, 0, 0));
        assert!(time_window.buckets.is_empty());
    }

    #[test]
    fn bucket_count_is_bounded_by_the_window() {
        let window = Duration::from_secs(1);
        let start = Instant::now();
        let mut time_window = TimeWindow::default();

        for step in 0..100_000u64 {
            let now = start + Duration::from_micros(step * 100);
            time_window.record(now, window, step % 2 == 0, false);
            assert!(time_window.buckets.len() <= TIME_WINDOW_BUCKETS as usize + 2);
        }
        // 10 s of calls at 10,000 per second: about one window is retained.
        assert!(time_window.total >= 10_000 && time_window.total <= 10_200);
    }
}
