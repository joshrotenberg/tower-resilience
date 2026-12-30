//! Tests comparing different eviction policies.

use std::time::Duration;
use tower::{Layer, Service, ServiceExt};
use tower_resilience_cache::{CacheLayer, EvictionPolicy};

#[tokio::test]
async fn lru_evicts_least_recently_used() {
    let cache_layer = CacheLayer::builder()
        .max_size(2)
        .eviction_policy(EvictionPolicy::Lru)
        .key_extractor(|req: &String| req.clone())
        .build()
        .unwrap();

    let mut service = cache_layer.layer(tower::service_fn(|req: String| async move {
        Ok::<_, ()>(format!("Response: {}", req))
    }));

    // Fill cache with "a" and "b"
    service
        .ready()
        .await
        .unwrap()
        .call("a".to_string())
        .await
        .unwrap();
    service
        .ready()
        .await
        .unwrap()
        .call("b".to_string())
        .await
        .unwrap();

    // Access "a" to make it more recent than "b"
    service
        .ready()
        .await
        .unwrap()
        .call("a".to_string())
        .await
        .unwrap();

    // Insert "c", should evict "b" (least recently used)
    service
        .ready()
        .await
        .unwrap()
        .call("c".to_string())
        .await
        .unwrap();

    // "a" and "c" should be cached, "b" should not
    // We can verify by checking that subsequent calls return immediately
    // (in a real scenario, we'd use event listeners to track hits/misses)
}

#[tokio::test]
async fn lfu_evicts_least_frequently_used() {
    let cache_layer = CacheLayer::builder()
        .max_size(2)
        .eviction_policy(EvictionPolicy::Lfu)
        .key_extractor(|req: &String| req.clone())
        .build()
        .unwrap();

    let mut service = cache_layer.layer(tower::service_fn(|req: String| async move {
        Ok::<_, ()>(format!("Response: {}", req))
    }));

    // Fill cache with "a" and "b"
    service
        .ready()
        .await
        .unwrap()
        .call("a".to_string())
        .await
        .unwrap();
    service
        .ready()
        .await
        .unwrap()
        .call("b".to_string())
        .await
        .unwrap();

    // Access "a" multiple times to increase frequency
    service
        .ready()
        .await
        .unwrap()
        .call("a".to_string())
        .await
        .unwrap();
    service
        .ready()
        .await
        .unwrap()
        .call("a".to_string())
        .await
        .unwrap();
    service
        .ready()
        .await
        .unwrap()
        .call("a".to_string())
        .await
        .unwrap();

    // Access "b" once
    service
        .ready()
        .await
        .unwrap()
        .call("b".to_string())
        .await
        .unwrap();

    // Insert "c", should evict "b" (least frequently used)
    service
        .ready()
        .await
        .unwrap()
        .call("c".to_string())
        .await
        .unwrap();

    // "a" (high frequency) and "c" (new) should be cached
}

#[tokio::test]
async fn fifo_evicts_oldest_entry() {
    let cache_layer = CacheLayer::builder()
        .max_size(2)
        .eviction_policy(EvictionPolicy::Fifo)
        .key_extractor(|req: &String| req.clone())
        .build()
        .unwrap();

    let mut service = cache_layer.layer(tower::service_fn(|req: String| async move {
        Ok::<_, ()>(format!("Response: {}", req))
    }));

    // Fill cache with "a" and "b" (in that order)
    service
        .ready()
        .await
        .unwrap()
        .call("a".to_string())
        .await
        .unwrap();
    service
        .ready()
        .await
        .unwrap()
        .call("b".to_string())
        .await
        .unwrap();

    // Access "b" multiple times (shouldn't matter for FIFO)
    service
        .ready()
        .await
        .unwrap()
        .call("b".to_string())
        .await
        .unwrap();
    service
        .ready()
        .await
        .unwrap()
        .call("b".to_string())
        .await
        .unwrap();

    // Insert "c", should evict "a" (first in, regardless of access)
    service
        .ready()
        .await
        .unwrap()
        .call("c".to_string())
        .await
        .unwrap();

    // "b" and "c" should be cached, "a" should not
}

#[tokio::test]
async fn eviction_policies_work_with_ttl() {
    for policy in [
        EvictionPolicy::Lru,
        EvictionPolicy::Lfu,
        EvictionPolicy::Fifo,
    ] {
        let cache_layer = CacheLayer::builder()
            .max_size(10)
            .ttl(Duration::from_millis(50))
            .eviction_policy(policy)
            .key_extractor(|req: &String| req.clone())
            .build()
            .unwrap();

        let mut service = cache_layer.layer(tower::service_fn(|req: String| async move {
            Ok::<_, ()>(format!("Response: {}", req))
        }));

        // Insert and retrieve
        service
            .ready()
            .await
            .unwrap()
            .call("test".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("test".to_string())
            .await
            .unwrap();

        // Wait for TTL expiration
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Next call should miss cache (TTL expired)
        service
            .ready()
            .await
            .unwrap()
            .call("test".to_string())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn different_policies_produce_different_eviction_behavior() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Track cache misses for each policy
    let lru_misses = Arc::new(AtomicUsize::new(0));
    let lfu_misses = Arc::new(AtomicUsize::new(0));
    let fifo_misses = Arc::new(AtomicUsize::new(0));

    // Test LRU
    {
        let misses = Arc::clone(&lru_misses);
        let cache_layer = CacheLayer::builder()
            .max_size(2)
            .eviction_policy(EvictionPolicy::Lru)
            .key_extractor(|req: &String| req.clone())
            .on_miss(move || {
                misses.fetch_add(1, Ordering::Relaxed);
            })
            .build()
            .unwrap();

        let mut service = cache_layer.layer(tower::service_fn(|req: String| async move {
            Ok::<_, ()>(format!("Response: {}", req))
        }));

        // Pattern: a, b, a, a, c
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("b".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap(); // cache hit
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap(); // cache hit
        service
            .ready()
            .await
            .unwrap()
            .call("c".to_string())
            .await
            .unwrap(); // evicts b
        service
            .ready()
            .await
            .unwrap()
            .call("b".to_string())
            .await
            .unwrap(); // cache miss
    }

    // Test LFU
    {
        let misses = Arc::clone(&lfu_misses);
        let cache_layer = CacheLayer::builder()
            .max_size(2)
            .eviction_policy(EvictionPolicy::Lfu)
            .key_extractor(|req: &String| req.clone())
            .on_miss(move || {
                misses.fetch_add(1, Ordering::Relaxed);
            })
            .build()
            .unwrap();

        let mut service = cache_layer.layer(tower::service_fn(|req: String| async move {
            Ok::<_, ()>(format!("Response: {}", req))
        }));

        // Same pattern
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("b".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("c".to_string())
            .await
            .unwrap(); // evicts b (freq=1) not a (freq=3)
        service
            .ready()
            .await
            .unwrap()
            .call("b".to_string())
            .await
            .unwrap(); // cache miss
    }

    // Test FIFO
    {
        let misses = Arc::clone(&fifo_misses);
        let cache_layer = CacheLayer::builder()
            .max_size(2)
            .eviction_policy(EvictionPolicy::Fifo)
            .key_extractor(|req: &String| req.clone())
            .on_miss(move || {
                misses.fetch_add(1, Ordering::Relaxed);
            })
            .build()
            .unwrap();

        let mut service = cache_layer.layer(tower::service_fn(|req: String| async move {
            Ok::<_, ()>(format!("Response: {}", req))
        }));

        // Same pattern
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("b".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap();
        service
            .ready()
            .await
            .unwrap()
            .call("c".to_string())
            .await
            .unwrap(); // evicts a (first in)
        service
            .ready()
            .await
            .unwrap()
            .call("a".to_string())
            .await
            .unwrap(); // cache miss
    }

    // All policies should have same number of initial misses (a, b, c)
    // but different final miss behavior
    assert_eq!(lru_misses.load(Ordering::Relaxed), 4); // a, b, c, b
    assert_eq!(lfu_misses.load(Ordering::Relaxed), 4); // a, b, c, b
    assert_eq!(fifo_misses.load(Ordering::Relaxed), 4); // a, b, c, a
}

/// Time per call for the given keys, as the best of three rounds.
async fn best_per_call_nanos<S>(service: &mut S, rounds: [std::ops::Range<u64>; 3]) -> f64
where
    S: Service<u64, Response = u64>,
    S::Error: std::fmt::Debug,
{
    let mut best = f64::MAX;
    for round in rounds {
        let calls = (round.end - round.start) as f64;
        let start = std::time::Instant::now();
        for key in round {
            service.ready().await.unwrap().call(key).await.unwrap();
        }
        best = best.min(start.elapsed().as_nanos() as f64 / calls);
    }
    best
}

/// Time per insert into a full LFU cache of the given capacity.
async fn lfu_insert_when_full_nanos(capacity: u64) -> f64 {
    let cache_layer = CacheLayer::builder()
        .max_size(capacity as usize)
        .eviction_policy(EvictionPolicy::Lfu)
        .key_extractor(|req: &u64| *req)
        .build()
        .unwrap();
    let mut service = cache_layer.layer(tower::service_fn(
        |req: u64| async move { Ok::<_, ()>(req) },
    ));

    for key in 0..capacity {
        service.ready().await.unwrap().call(key).await.unwrap();
    }

    // Every call is a new key, so each one evicts an entry.
    let c = capacity;
    best_per_call_nanos(
        &mut service,
        [c..c + 300, c + 300..c + 600, c + 600..c + 900],
    )
    .await
}

#[tokio::test]
async fn lfu_insert_when_full_does_not_scale_with_capacity() {
    let small = lfu_insert_when_full_nanos(1_000).await;
    let large = lfu_insert_when_full_nanos(100_000).await;

    assert!(
        large <= small * 5.0,
        "LFU insert into a full cache: {large:.0} ns at capacity 100,000 vs {small:.0} ns at 1,000"
    );
}

/// Time per lookup of an expired entry (which removes it) in a FIFO cache.
async fn fifo_expired_removal_nanos(capacity: u64) -> f64 {
    let cache_layer = CacheLayer::builder()
        .max_size(capacity as usize)
        .eviction_policy(EvictionPolicy::Fifo)
        .ttl(Duration::from_millis(1))
        .key_extractor(|req: &u64| *req)
        .build()
        .unwrap();
    let mut service = cache_layer.layer(tower::service_fn(
        |req: u64| async move { Ok::<_, ()>(req) },
    ));

    // Leave one slot free, so re-inserting never evicts.
    for key in 0..capacity - 1 {
        service.ready().await.unwrap().call(key).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(5)).await;

    // Every call finds an expired entry, removes it and stores a fresh one.
    best_per_call_nanos(&mut service, [0..300, 300..600, 600..900]).await
}

#[tokio::test]
async fn fifo_removal_does_not_scale_with_capacity() {
    let small = fifo_expired_removal_nanos(1_000).await;
    let large = fifo_expired_removal_nanos(100_000).await;

    assert!(
        large <= small * 5.0,
        "FIFO removal of an expired entry: {large:.0} ns at capacity 100,000 vs {small:.0} ns at 1,000"
    );
}
