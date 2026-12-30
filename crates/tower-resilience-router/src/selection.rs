//! Selection strategies for weighted routing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Strategy for selecting which backend handles a request.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SelectionStrategy {
    /// Deterministic round-robin weighted selection (default).
    ///
    /// Uses smooth weighted round-robin to distribute requests in a
    /// predictable, repeatable pattern. With weights `[90, 10]`, every
    /// normalized cycle of 10 requests sends exactly 9 to the first backend
    /// and 1 to the second, with the canary request spread through the cycle
    /// instead of placed in a contiguous bucket.
    ///
    /// Each selection briefly locks and scans the shared backend scores. No
    /// backend or listener code runs while the lock is held.
    ///
    /// This is the recommended default for canary deployments because:
    /// - Behavior is predictable at any traffic volume
    /// - Easy to test and debug ("request N went to backend X")
    /// - No variance issues at low request rates
    #[default]
    Deterministic,

    /// Random weighted selection.
    ///
    /// Each request independently selects a backend with probability
    /// proportional to its weight. Over many requests the distribution
    /// converges to the configured weights, but short-term variance
    /// is possible -- especially at low traffic volumes.
    ///
    /// The generator starts from a fixed seed, so every router produces the
    /// same sequence of picks on every run.
    Random,
}

/// Selector that picks a backend index based on weights and strategy.
///
/// The progression state is reference-counted so every clone of a router
/// participates in the same selection sequence.
pub(crate) struct WeightedSelector {
    /// Individual weights used by smooth weighted round-robin.
    weights: Arc<[u32]>,
    /// Cumulative weights for binary search selection.
    cumulative_weights: Arc<[u64]>,
    /// Total weight across all backends.
    total_weight: u64,
    /// Shared progression for the configured strategy.
    progression: Arc<Progression>,
}

/// Mutable selection state shared by every selector clone.
enum Progression {
    /// Current scores for classic smooth weighted round-robin.
    Deterministic(Mutex<Vec<i128>>),
    /// State of a SplitMix64 generator. The sequence is fixed, so runs are
    /// reproducible.
    Random(AtomicU64),
}

/// SplitMix64 state increment (the 64-bit golden ratio).
const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

impl WeightedSelector {
    /// Creates a new selector from weights.
    pub(crate) fn new(weights: &[u32], strategy: SelectionStrategy) -> Self {
        assert!(!weights.is_empty(), "at least one backend is required");

        let mut cumulative_weights = Vec::with_capacity(weights.len());
        let mut cumulative = 0u64;
        for (index, &w) in weights.iter().enumerate() {
            assert!(
                w > 0,
                "backend {index} has weight 0; all weights must be positive"
            );
            cumulative = cumulative
                .checked_add(u64::from(w))
                .expect("sum of backend weights exceeds u64::MAX");
            cumulative_weights.push(cumulative);
        }

        let progression = match strategy {
            SelectionStrategy::Deterministic => {
                Progression::Deterministic(Mutex::new(vec![0; weights.len()]))
            }
            SelectionStrategy::Random => Progression::Random(AtomicU64::new(0)),
        };

        Self {
            total_weight: cumulative,
            weights: Arc::from(weights),
            cumulative_weights: Arc::from(cumulative_weights),
            progression: Arc::new(progression),
        }
    }

    /// Selects a backend index.
    pub(crate) fn select(&self) -> usize {
        match self.progression.as_ref() {
            Progression::Deterministic(current_weights) => self.select_smooth(current_weights),
            Progression::Random(state) => {
                // SplitMix64: fast, lock-free, no external dependency. The
                // state advances by a fixed step; the output function below
                // makes successive values independent of each other.
                let mut z = state
                    .fetch_add(SPLITMIX_GAMMA, Ordering::Relaxed)
                    .wrapping_add(SPLITMIX_GAMMA);
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                // Scale to `0..total_weight` using the high bits.
                let point = (u128::from(z) * u128::from(self.total_weight)) >> 64;
                self.bucket_for(point as u64)
            }
        }
    }

    /// Advances classic smooth weighted round-robin and returns the winner.
    fn select_smooth(&self, current_weights: &Mutex<Vec<i128>>) -> usize {
        // No user code runs while this lock is held. Recovering poison is safe:
        // all score updates below are infallible and maintain a zero-sum state.
        let mut current = current_weights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        for (&weight, score) in self.weights.iter().zip(current.iter_mut()) {
            *score += i128::from(weight);
        }

        let mut selected = 0;
        for index in 1..current.len() {
            if current[index] > current[selected] {
                selected = index;
            }
        }

        current[selected] -= i128::from(self.total_weight);
        selected
    }

    /// Maps a point in `0..total_weight` to its cumulative-weight bucket.
    fn bucket_for(&self, point: u64) -> usize {
        // Binary search for the bucket this point falls into
        match self.cumulative_weights.binary_search(&(point + 1)) {
            Ok(idx) => idx,
            Err(idx) => idx,
        }
    }
}

impl Clone for WeightedSelector {
    fn clone(&self) -> Self {
        Self {
            weights: Arc::clone(&self.weights),
            cumulative_weights: Arc::clone(&self.cumulative_weights),
            total_weight: self.total_weight,
            progression: Arc::clone(&self.progression),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_distributes_exactly() {
        let selector = WeightedSelector::new(&[90, 10], SelectionStrategy::Deterministic);

        let mut counts = [0u32; 2];
        for _ in 0..100 {
            let idx = selector.select();
            counts[idx] += 1;
        }

        assert_eq!(counts[0], 90);
        assert_eq!(counts[1], 10);
    }

    #[test]
    fn deterministic_repeats_cycle() {
        let selector = WeightedSelector::new(&[70, 30], SelectionStrategy::Deterministic);

        let first_cycle: Vec<usize> = (0..10).map(|_| selector.select()).collect();
        let second_cycle: Vec<usize> = (0..10).map(|_| selector.select()).collect();

        assert_eq!(first_cycle, second_cycle);
    }

    #[test]
    fn deterministic_spreads_small_weight_through_cycle() {
        let selector = WeightedSelector::new(&[9, 1], SelectionStrategy::Deterministic);

        let cycle: Vec<usize> = (0..10).map(|_| selector.select()).collect();

        assert_eq!(cycle, vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn clones_share_deterministic_progression() {
        let selector = WeightedSelector::new(&[3, 1], SelectionStrategy::Deterministic);

        let picks: Vec<usize> = (0..8).map(|_| selector.clone().select()).collect();

        assert_eq!(picks, vec![0, 0, 1, 0, 0, 0, 1, 0]);
    }

    #[test]
    fn clones_share_random_progression() {
        let selector = WeightedSelector::new(&[1, 1, 1, 1], SelectionStrategy::Random);
        let reference = WeightedSelector::new(&[1, 1, 1, 1], SelectionStrategy::Random);

        let picks: Vec<usize> = (0..32).map(|_| selector.clone().select()).collect();
        let expected: Vec<usize> = (0..32).map(|_| reference.select()).collect();

        // Clones continue one sequence instead of each restarting it.
        assert_eq!(picks, expected);
        assert!(picks.iter().any(|&pick| pick != picks[0]));
    }

    #[test]
    fn random_is_not_an_arithmetic_progression() {
        let selector = WeightedSelector::new(&[1, 1, 1, 1], SelectionStrategy::Random);

        let picks: Vec<usize> = (0..1_000).map(|_| selector.select()).collect();

        // A fixed step between picks never repeats a backend twice in a row.
        let repeats = picks.windows(2).filter(|pair| pair[0] == pair[1]).count();
        assert!(
            (150..=350).contains(&repeats),
            "expected ~250 immediate repeats, got {repeats}"
        );

        let mut counts = [0u32; 4];
        for &pick in &picks {
            counts[pick] += 1;
        }
        assert!(
            counts.iter().all(|count| (200..=300).contains(count)),
            "uneven distribution: {counts:?}"
        );
    }

    #[test]
    fn random_converges_to_weights() {
        let selector = WeightedSelector::new(&[80, 20], SelectionStrategy::Random);

        let mut counts = [0u32; 2];
        let total = 10_000;
        for _ in 0..total {
            let idx = selector.select();
            counts[idx] += 1;
        }

        // Allow 5% tolerance
        let ratio = f64::from(counts[0]) / f64::from(total);
        assert!(
            (0.75..=0.85).contains(&ratio),
            "expected ~80%, got {:.1}%",
            ratio * 100.0
        );
    }

    #[test]
    fn single_backend() {
        let selector = WeightedSelector::new(&[1], SelectionStrategy::Deterministic);

        for _ in 0..100 {
            assert_eq!(selector.select(), 0);
        }
    }

    #[test]
    fn three_backends() {
        let selector = WeightedSelector::new(&[50, 30, 20], SelectionStrategy::Deterministic);

        let mut counts = [0u32; 3];
        for _ in 0..100 {
            let idx = selector.select();
            counts[idx] += 1;
        }

        assert_eq!(counts[0], 50);
        assert_eq!(counts[1], 30);
        assert_eq!(counts[2], 20);
    }

    #[test]
    fn maximum_weights_do_not_overflow() {
        let selector = WeightedSelector::new(
            &[u32::MAX, u32::MAX, u32::MAX],
            SelectionStrategy::Deterministic,
        );

        let mut counts = [0u32; 3];
        for _ in 0..300 {
            counts[selector.select()] += 1;
        }

        assert_eq!(counts, [100, 100, 100]);
    }

    #[test]
    fn random_counter_wraps_without_invalid_selection() {
        let selector = WeightedSelector::new(&[3, 1], SelectionStrategy::Random);
        let Progression::Random(state) = selector.progression.as_ref() else {
            panic!("expected random progression");
        };
        state.store(u64::MAX, Ordering::Relaxed);

        assert!(selector.select() < 2);
        assert!(selector.select() < 2);
    }
}
