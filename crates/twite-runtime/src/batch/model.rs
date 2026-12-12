//! [`LatencyModel`]: how long a batch takes, learned from past batches.

use std::collections::VecDeque;
use std::time::Duration;

/// How many recent batches the model is fitted to.
const SAMPLES: usize = 50;

/// The smallest time per item the model assumes, so a batch never looks free.
const MIN_PER_ITEM: f64 = 1e-6;

/// Estimates how long a batch of `n` items takes as `per_item · n + overhead`,
/// fitted by least squares to the most recent batches.
#[derive(Debug, Clone)]
pub(super) struct LatencyModel {
    /// Seconds each item adds.
    per_item: f64,
    /// Seconds every batch takes regardless of size.
    overhead: f64,
    /// Recent batches.
    samples: VecDeque<Sample>,
    /// How many batches to ignore before recording. The first batch is
    /// usually slow (lazy initialization, caches), so it is not a sample.
    skip: usize,
}

impl LatencyModel {
    /// A model with no samples yet, with a prior based on `budget`.
    ///
    /// Until the first batches are recorded, it assumes each item takes two
    /// thirtieths of `budget` (at most 2 s) and every batch one thirtieth more
    /// (at most 1 s).
    pub(super) fn new(budget: Duration) -> Self {
        let budget = budget.as_secs_f64();
        Self {
            per_item: (budget * 2.0 / 30.0).min(2.0),
            overhead: (budget / 30.0).min(1.0),
            samples: VecDeque::with_capacity(SAMPLES),
            skip: 1,
        }
    }

    /// The estimated duration of a batch of `n` items.
    pub(super) fn estimate(&self, n: usize) -> Duration {
        let seconds = self.per_item * count(n) + self.overhead;
        Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)
    }

    /// Records that a batch of `n` items took `duration`, and refits.
    pub(super) fn record(&mut self, n: usize, duration: Duration) {
        if self.skip > 0 {
            self.skip -= 1;
            return;
        }
        if self.samples.len() == SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(Sample {
            size: count(n),
            seconds: duration.as_secs_f64(),
        });
        self.refit();
    }

    fn refit(&mut self) {
        let len = count(self.samples.len());
        let mean_size = self.samples.iter().map(|sample| sample.size).sum::<f64>() / len;
        let mean_seconds = self
            .samples
            .iter()
            .map(|sample| sample.seconds)
            .sum::<f64>()
            / len;
        let variance: f64 = self
            .samples
            .iter()
            .map(|sample| (sample.size - mean_size).powi(2))
            .sum();

        // With a single batch size there is no slope to fit: keep the time per
        // item and fit the overhead alone.
        if variance > 0.0 {
            let covariance: f64 = self
                .samples
                .iter()
                .map(|sample| (sample.size - mean_size) * (sample.seconds - mean_seconds))
                .sum();
            self.per_item = (covariance / variance).max(MIN_PER_ITEM);
        }
        self.overhead = (mean_seconds - self.per_item * mean_size).max(0.0);
    }
}

/// A recorded batch: how many items it had, and how long it took.
#[derive(Debug, Clone, Copy)]
struct Sample {
    size: f64,
    seconds: f64,
}

/// A count as `f64`. Batch sizes are far below where `f64` loses precision.
pub(super) fn count(n: usize) -> f64 {
    f64::from(u32::try_from(n).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::LatencyModel;

    fn close(actual: Duration, expected: Duration) -> bool {
        actual.abs_diff(expected) < Duration::from_micros(10)
    }

    #[test]
    fn learns_the_cost_per_item_and_the_overhead() {
        let mut model = LatencyModel::new(Duration::from_secs(1));
        // 10 ms overhead plus 2 ms per item; the first batch is skipped.
        model.record(1, Duration::from_secs(5));
        for n in [1, 2, 4, 8, 16] {
            model.record(n, Duration::from_millis(10 + 2 * n as u64));
        }

        assert!(close(model.estimate(1), Duration::from_millis(12)));
        assert!(close(model.estimate(32), Duration::from_millis(74)));
    }

    #[test]
    fn a_single_batch_size_fits_the_overhead_only() {
        let mut model = LatencyModel::new(Duration::from_millis(300));
        model.record(4, Duration::ZERO);
        model.record(4, Duration::from_millis(100));

        // The prior is 20 ms per item; the overhead absorbs the rest.
        assert!(close(model.estimate(4), Duration::from_millis(100)));
        assert!(close(model.estimate(5), Duration::from_millis(120)));
    }

    #[test]
    fn starts_from_a_prior_based_on_the_budget() {
        let model = LatencyModel::new(Duration::from_millis(300));

        assert!(close(model.estimate(1), Duration::from_millis(30)));
    }
}
