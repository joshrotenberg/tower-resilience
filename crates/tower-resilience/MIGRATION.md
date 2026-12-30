# Migrating from 0.14 to 0.15

Version 0.15 is a pre-1.0 minor release. It fixes faults in most layers, and a
few of those fixes change what existing code observes. One is a source break.

## Source break: `Cache` needs a `Clone` inner service

`impl Service for Cache<S, ..>` now requires `S: Clone`. On a cache hit the
inner service was polled ready but is never called, and the only way to give
back what readiness reserved (a concurrency permit, a rate-limit token) is to
replace the readied service with a fresh clone.

Most stacks already satisfy the bound. If the inner service is not `Clone`
(for example `tower::util::BoxService`), wrap it in
`tower::util::BoxCloneService` or `tower::buffer::Buffer`.

## Configuration that is now rejected

| Crate | Configuration | Error from `build()` / `new()` |
| --- | --- | --- |
| `circuitbreaker` | `permitted_calls_in_half_open(0)` | `CircuitBreakerConfigError::ZeroPermittedCallsInHalfOpen` |
| `adaptive` | `min_limit(0)` on `Aimd` | `AimdConfigError::ZeroMinLimit` |
| `adaptive` | `min_limit(0)` on `Vegas` | `VegasConfigError::ZeroMinLimit` |
| `adaptive` | `min_limit(0)` on `Gradient2` | `Gradient2ConfigError::ZeroMinLimit` |

All four enums are `#[non_exhaustive]`, so the new variants do not break
existing matches. `core::aimd::AimdController` still accepts a minimum of
zero, which the retry budget uses.

## Behaviour changes

| Crate | Before | 0.15 |
| --- | --- | --- |
| `circuitbreaker` | A count-based window counted every call since the last state change | Rates cover the last `sliding_window_size` calls only, so a breaker with a long healthy history opens as soon as the recent window crosses the threshold |
| `circuitbreaker` | A time-based breaker could stay half-open when probes were spread over more than the window | Half-open counts successful probes since it began |
| `circuitbreaker` | A call that finished after a state change could close or re-open the circuit | Such a result still emits events and call metrics, but is not counted in the window and cannot cause a transition |
| `circuitbreaker` | Backpressure waiters woke only after `wait_duration_in_open` | They wake on every transition, including `force_closed()` and `reset()` |
| `circuitbreaker` | A time-based window dropped each call at its exact age | The window is 100 buckets; a call can count for up to 1% of the window longer, never shorter |
| `circuitbreaker`, `reconnect` | State gauges stayed at 1 for every state seen | The gauge for the state being left is set to 0 |
| `outlier` | Ejection time doubled without limit | Capped at 300 s by default (or at `base_ejection_duration` if that is longer). Set `max_ejection_duration` to choose another cap |
| `outlier` | `poll_ready` on an ejected instance woke itself in a loop | It waits on a Tokio timer, so backpressure mode needs a Tokio runtime with the time driver. The crate now depends on `tokio` (`time`) |
| `outlier` | Listeners ran under the detector lock | They run after the lock is released, so listeners for different events may run concurrently |
| `hedge` | In latency mode a hedge was still sent after the primary had failed | No further hedge is sent; with none in flight the error is returned at once. `HedgeEvent::AllFailed.attempts` reports the attempts made |
| `adaptive` | AIMD raised the limit on every fast success | Under the adaptive service it raises the limit only when at least half of it is in flight |
| `adaptive` | Vegas kept the lowest latency ever seen as its baseline | The baseline follows the last 500 to 1,000 samples; zero-latency samples are ignored |
| `ratelimiter` | In backpressure mode a service dropped after `Ready` and before `call` consumed a permit | `poll_ready` reserves the permit, `call` spends it, and dropping the service returns it |
| `ratelimiter` | A very large `refresh_period` panicked | The wait saturates and the call is rate limited |
| `timelimiter` | In non-cancelling mode a panic in the inner call was reported as a timeout | The panic is resumed in the caller |
| `healthcheck` | A zero interval stopped checking; a panicking checker left a stale status | An interval under 1 ms is treated as 1 ms; a panic counts as a failed check |
| `router` | `Random` picked routes in a fixed alternating pattern | Picks are independent. The sequence is still the same on every run |
| `cache` | LFU evicted an arbitrary entry among those with the same access count | It evicts the oldest inserted of them |

# Migrating from 0.12 to 0.13

Version 0.13 is a pre-1.0 minor release with intentional source-breaking
changes. Release tooling may describe a `0.12 -> 0.13` bump as API compatible
because that version increment is allowed to contain breaking changes; it does
not mean existing 0.12 source code will compile unchanged.

The central migration rule is: configuration that could previously create an
invalid runtime value is now validated at construction time. Handle the new
typed `Result` where the layer, algorithm, budget, or backoff is built.

## Fallible construction

The following APIs now return `Result`:

| Crate | APIs | Error type |
| --- | --- | --- |
| `core` | `AimdController::new` | `AimdConfigError` |
| `adaptive` | `Aimd::new`, `AimdBuilder::build` | `AimdConfigError` |
| `adaptive` | `Vegas::new`, `VegasBuilder::build` | `VegasConfigError` |
| `bulkhead` | `BulkheadConfigBuilder::{build, build_with_handle}` | `BulkheadConfigError` |
| `circuitbreaker` | `CircuitBreakerConfigBuilder::{build, build_with_handle}` | `CircuitBreakerConfigError` |
| `ratelimiter` | `RateLimiterConfigBuilder::{build, build_with_handle}` | `RateLimiterConfigError` |
| `outlier` | `OutlierDetectionConfigBuilder::build` | `OutlierDetectionConfigError` |
| `retry` | `ExponentialBackoff::multiplier`, `ExponentialRandomBackoff::{new, multiplier}` | `BackoffConfigError` |
| `retry` | `TokenBucketBuilder::build`, `AimdBudgetBuilder::build`, `TokenBucketBudget::new`, `AimdBudget::new` | `RetryBudgetConfigError` |
| `reconnect` | `ReconnectPolicy::exponential_random` | `BackoffConfigError` |

### Propagate configuration errors

For configuration loaded at runtime, prefer returning the typed error or using
`?` to compose it into an application configuration error:

```rust
# #[cfg(all(feature = "bulkhead", feature = "circuitbreaker", feature = "ratelimiter"))]
# {
use std::error::Error;
use tower_resilience::bulkhead::BulkheadLayer;
use tower_resilience::circuitbreaker::CircuitBreakerLayer;
use tower_resilience::core::aimd::{AimdConfig, AimdController};
use tower_resilience::ratelimiter::RateLimiterLayer;

fn build_layers() -> Result<(), Box<dyn Error>> {
    let _controller = AimdController::new(AimdConfig::default())?;
    let _bulkhead = BulkheadLayer::builder()
        .max_concurrent_calls(32)
        .build()?;

    let _circuit_breaker = CircuitBreakerLayer::builder()
        .failure_rate_threshold(0.5)
        .build()?;

    let _rate_limiter = RateLimiterLayer::per_second(100).build()?;
    Ok(())
}
# build_layers().unwrap();
# }
```

For a hard-coded preset or static configuration, `expect` is reasonable when
the message explains the invariant:

```rust
# #[cfg(feature = "adaptive")]
# {
use tower_resilience::adaptive::Aimd;

let algorithm = Aimd::builder()
    .build()
    .expect("the default AIMD configuration is valid");
# let _ = algorithm;
# }
```

### Shared handles

In 0.12, callers could access the layer directly from the returned tuple:

```rust,ignore
let circuit_layer = CircuitBreakerLayer::builder().build_with_handle().0;
```

In 0.13, tuple access must happen after handling the result:

```rust
# #[cfg(all(feature = "bulkhead", feature = "circuitbreaker"))]
# {
use std::error::Error;
use tower_resilience::bulkhead::BulkheadLayer;
use tower_resilience::circuitbreaker::CircuitBreakerLayer;

fn shared_layers() -> Result<(), Box<dyn Error>> {
    let (_circuit_layer, circuit_handle) = CircuitBreakerLayer::builder()
        .build_with_handle()?;
    let (_bulkhead_layer, bulkhead_handle) = BulkheadLayer::builder()
        .max_concurrent_calls(100)
        .build_with_handle()?;

    // Retain the handles when state must be shared or inspected externally.
    let _ = (circuit_handle, bulkhead_handle);
    Ok(())
}
# shared_layers().unwrap();
# }
```

This is the migration shape for integrations such as GovCraft/Acton that
previously called `build_with_handle().0`: change the surrounding helper to
return `Result<Option<Layer>, ConfigError>` (or an application error), then use
`build_with_handle()?.0`.

Integrations such as RMQTT that previously returned `builder.build()` directly
must likewise update their helper's return type:

```rust,ignore
// 0.12
fn circuit_breaker_layer() -> CircuitBreakerLayer {
    CircuitBreakerLayer::builder().build()
}
```

```rust
# #[cfg(feature = "circuitbreaker")]
# {
use tower_resilience::circuitbreaker::{
    CircuitBreakerConfigError, CircuitBreakerLayer,
};

// 0.13
fn circuit_breaker_layer(
) -> Result<CircuitBreakerLayer, CircuitBreakerConfigError> {
    CircuitBreakerLayer::builder().build()
}
# circuit_breaker_layer().unwrap();
# }
```

Alternatively, use `expect` only when an earlier validation step makes invalid
configuration impossible.

### Backoff and retry budgets

Backoff modifiers now validate floating-point inputs immediately:

```rust
# #[cfg(all(feature = "retry", feature = "reconnect"))]
# {
use std::error::Error;
use std::time::Duration;
use tower_resilience::reconnect::ReconnectPolicy;
use tower_resilience::retry::{ExponentialBackoff, RetryBudgetBuilder};

fn retry_configuration() -> Result<(), Box<dyn Error>> {
    let _backoff = ExponentialBackoff::new(Duration::from_millis(100))
        .multiplier(2.0)?;
    let _reconnect = ReconnectPolicy::exponential_random(
        Duration::from_millis(100),
        Duration::from_secs(10),
        0.25,
    )?;
    let _budget = RetryBudgetBuilder::new()
        .token_bucket()
        .tokens_per_second(10.0)
        .max_tokens(100)
        .build()?;
    Ok(())
}
# retry_configuration().unwrap();
# }
```

## Outlier future type

`OutlierDetectionService::Future` is now the named
`OutlierDetectionFuture<F, C>` instead of a boxed future. Normal `.await`
callers do not need to change. Code that names the associated future type or
requires a boxed future must update the type or box it at that boundary. The
new future removes one heap allocation per call and removes the previous
`Send + 'static` bounds from the service implementation.

`OutlierDetectionConfigBuilder::build` also returns
`Result<_, OutlierDetectionConfigError>` and rejects a missing detector during
construction.

## Bulkhead errors

`BulkheadError` adds `Closed` and `NotReady`. Code that exhaustively matches
the enum must handle both variants. They distinguish a permanently closed
semaphore from calling a backpressure service without first obtaining a
readiness reservation.

## Generic error wrappers and `Error::source`

Generic middleware errors now implement `std::error::Error` for any inner type
that implements `Debug + Display`. This allows Tower's
`Box<dyn Error + Send + Sync>` (`BoxError`) to compose directly through the
middleware stack.

As part of that change, generic application/inner errors are no longer returned
from `std::error::Error::source`. Typed access is unchanged: match the wrapper
variant or use its `inner`, `into_inner`, `application_error`, `primary_error`,
or `fallback_error` accessor as appropriate. Code that walked `source()` to
recover an application error should migrate to those typed APIs.

The new generic Tower backup-service fallback is additive, and the second error
parameter on `FallbackError<PrimaryError, BackupError = PrimaryError>` is
defaulted. See the fallback crate's migration module for its readiness,
request-cloning, and error-selection behavior.

## Time limiter preset rename

`TimeLimiterLayer::streaming()` is deprecated. Use
`TimeLimiterLayer::detached()` for the same preset. The new name makes the
actual boundary explicit: the timeout covers the `Service::call` future, not
readiness or later response-body frames.

## Retry-budget unwind safety

`TokenBucketBudget` no longer automatically implements `UnwindSafe` or
`RefUnwindSafe` after its accounting moved to a clock-backed synchronized
state. Most async applications are unaffected. Code with explicit unwind-safety
bounds must remove that bound, introduce an application-owned wrapper, or use
`AssertUnwindSafe` only after reviewing its own panic invariants.
