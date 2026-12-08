//! [`Schedule`]: when a batch runs, with [`Adaptive`] and [`Fixed`].

use std::fmt;
use std::time::Duration;

use tokio::time::Instant;

use super::model::LatencyModel;

/// Decides when a batch runs, from the state of its queue.
///
/// The batcher asks the schedule what to do whenever its queue changes or a
/// time the schedule asked for is reached. Whatever the schedule decides, the
/// batcher keeps batches within the maximum size, removes cancelled requests
/// and rejects requests over the queue limit.
///
/// [`Adaptive`] and [`Fixed`] cover most needs. A custom schedule implements
/// [`decide`](Self::decide), and optionally learns from
/// [`record`](Self::record) and estimates `Retry-After` with
/// [`estimate`](Self::estimate):
///
/// ```
/// use tokio::time::Instant;
/// use twite_runtime::batch::{Decision, QueueView, Schedule};
///
/// /// Runs only full batches.
/// #[derive(Debug, Clone)]
/// struct FullOnly;
///
/// impl Schedule for FullOnly {
///     fn decide(&mut self, queue: &QueueView, _now: Instant) -> Decision {
///         if queue.len >= queue.max_batch_size {
///             Decision::Run(queue.max_batch_size)
///         } else {
///             Decision::Wait
///         }
///     }
/// }
/// ```
pub trait Schedule: Send + 'static {
    /// What to do with the requests waiting, now.
    fn decide(&mut self, queue: &QueueView, now: Instant) -> Decision;

    /// Called after every batch with its size and how long it took.
    fn record(&mut self, size: usize, duration: Duration) {
        let _ = (size, duration);
    }

    /// The estimated duration of a batch of `size`, used to tell rejected
    /// clients when to retry. `None` when the schedule cannot tell.
    fn estimate(&self, size: usize) -> Option<Duration> {
        let _ = size;
        None
    }
}

/// Adapters for any [`Schedule`], such as a warm-up.
pub trait ScheduleExt: Schedule {
    /// Runs the first `batches` batches as soon as requests wait, before
    /// following this schedule; see [`WarmUp`].
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// use twite_runtime::batch::{Adaptive, ScheduleExt as _};
    ///
    /// let schedule = Adaptive::new(Duration::from_millis(50)).warm_up(3);
    /// ```
    fn warm_up(self, batches: usize) -> WarmUp<Self>
    where
        Self: Sized,
    {
        WarmUp {
            inner: self,
            remaining: batches,
            next_size: 1,
        }
    }
}

impl<S: Schedule + ?Sized> ScheduleExt for S {}

/// A [`Schedule`] whose first batches run at once, while the model warms up.
///
/// The first batches run as soon as requests wait, before the inner schedule
/// takes over. Create it with [`ScheduleExt::warm_up`].
///
/// The first batches after starting are often slow, while a model
/// initializes, and a schedule that learns from batches, such as
/// [`Adaptive`], knows little yet. During the warm-up batches never wait for
/// more requests and no request is rejected for latency; they hold at most
/// 1, 2, 3, … requests, so the inner schedule sees batches of several sizes.
/// Every batch, warm-up or not, is passed on to the inner schedule's
/// [`record`](Schedule::record).
#[derive(Debug, Clone)]
pub struct WarmUp<S> {
    inner: S,
    /// Warm-up batches left to run.
    remaining: usize,
    /// The largest size of the next warm-up batch.
    next_size: usize,
}

impl<S> WarmUp<S> {
    /// The schedule followed after the warm-up.
    pub fn inner(&self) -> &S {
        &self.inner
    }

    /// Whether the warm-up is over.
    pub fn is_done(&self) -> bool {
        self.remaining == 0
    }
}

impl<S: Schedule> Schedule for WarmUp<S> {
    fn decide(&mut self, queue: &QueueView, now: Instant) -> Decision {
        if self.remaining == 0 {
            return self.inner.decide(queue, now);
        }
        Decision::Run(queue.len.min(self.next_size).min(queue.max_batch_size))
    }

    fn record(&mut self, size: usize, duration: Duration) {
        self.inner.record(size, duration);
        if self.remaining > 0 {
            self.remaining -= 1;
            self.next_size += 1;
        }
    }

    fn estimate(&self, size: usize) -> Option<Duration> {
        self.inner.estimate(size)
    }
}

/// The requests waiting, as a [`Schedule`] sees them.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct QueueView {
    /// How many requests are waiting. Never 0.
    pub len: usize,
    /// The largest batch the batcher runs.
    pub max_batch_size: usize,
    /// When the oldest request arrived.
    pub oldest: Instant,
    /// When the newest request arrived.
    pub newest: Instant,
    /// The average time between arrivals, once two requests have arrived.
    pub mean_gap: Option<Duration>,
}

/// What a [`Schedule`] decides for a queue: run a batch now, or wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Decision {
    /// Run a batch of this many of the oldest requests now. It is kept
    /// between 1 and the maximum batch size.
    Run(usize),
    /// Reject the oldest request with an
    /// [`Overloaded`](twite_core::ErrorKind::Overloaded) error, then decide
    /// again.
    Shed,
    /// Wait until this time or the next request, whichever comes first, then
    /// decide again.
    WaitUntil(Instant),
    /// Wait for the next request, then decide again.
    Wait,
}

/// A schedule that runs a batch once full, or after `max_wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fixed {
    max_wait: Duration,
}

impl Fixed {
    /// A schedule that waits at most `max_wait` for a batch to fill.
    #[must_use]
    pub const fn new(max_wait: Duration) -> Self {
        Self { max_wait }
    }
}

impl Schedule for Fixed {
    fn decide(&mut self, queue: &QueueView, now: Instant) -> Decision {
        if queue.len >= queue.max_batch_size {
            return Decision::Run(queue.max_batch_size);
        }
        let deadline = queue.oldest + self.max_wait;
        if now >= deadline {
            Decision::Run(queue.len)
        } else {
            Decision::WaitUntil(deadline)
        }
    }
}

/// A schedule that learns batch latency to keep requests within a target.
///
/// It learns how long a batch of `n` takes, and runs a batch when waiting
/// longer would make its oldest request miss `max_latency`.
///
/// A batch waits for more requests only while more are expected and its
/// oldest request can still finish in time. When the oldest request cannot
/// afford a full batch, a smaller one runs; when it cannot finish in time even
/// alone, it is rejected with an
/// [`Overloaded`](twite_core::ErrorKind::Overloaded) error and the code
/// [`LATENCY_EXCEEDED`](super::LATENCY_EXCEEDED).
///
/// It estimates a batch of `n` to take `a · n + b`, fitted to the most recent
/// batches. Until it has seen a few, it estimates from `max_latency`, so it is
/// usually wrapped in a [warm-up](ScheduleExt::warm_up) that runs the first
/// batches without waiting or rejecting.
#[derive(Clone)]
pub struct Adaptive {
    max_latency: Duration,
    model: LatencyModel,
}

impl Adaptive {
    /// The maximum latency of [`Adaptive::default`].
    pub const DEFAULT_MAX_LATENCY: Duration = Duration::from_secs(1);

    /// A schedule that keeps requests within `max_latency`.
    #[must_use]
    pub fn new(max_latency: Duration) -> Self {
        Self {
            max_latency,
            model: LatencyModel::new(max_latency),
        }
    }
}

impl Default for Adaptive {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_LATENCY)
    }
}

impl fmt::Debug for Adaptive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Adaptive")
            .field("max_latency", &self.max_latency)
            .finish_non_exhaustive()
    }
}

impl Schedule for Adaptive {
    fn decide(&mut self, queue: &QueueView, now: Instant) -> Decision {
        let waited = now.saturating_duration_since(queue.oldest);
        let fits = |n: usize| waited.saturating_add(self.model.estimate(n)) < self.max_latency;
        let available = queue.len.min(queue.max_batch_size);

        // The largest batch with which the oldest request still finishes in
        // time.
        let Some(size) = (1..=available).rev().find(|&n| fits(n)) else {
            // Not even alone. A lone request still runs until it is past the
            // limit; with others waiting, it gives way to them.
            return if queue.len > 1 || waited >= self.max_latency {
                Decision::Shed
            } else {
                Decision::Run(1)
            };
        };
        if size < available || queue.len >= queue.max_batch_size || !fits(available + 1) {
            return Decision::Run(size);
        }

        // Everything waiting fits, with room for one more. Wait for it if one
        // is expected before the last moment a batch with it could start.
        let latest_start = queue.oldest
            + self
                .max_latency
                .saturating_sub(self.model.estimate(available + 1));
        match queue.mean_gap {
            Some(gap) => {
                let expected = queue.newest + gap;
                // Arrivals overdue by more than a gap have likely stopped.
                if expected < latest_start && now < expected + gap {
                    Decision::WaitUntil(latest_start.min(expected + gap))
                } else {
                    Decision::Run(available)
                }
            }
            None => Decision::Run(available),
        }
    }

    fn record(&mut self, size: usize, duration: Duration) {
        self.model.record(size, duration);
    }

    fn estimate(&self, size: usize) -> Option<Duration> {
        Some(self.model.estimate(size))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::{Adaptive, Decision, Fixed, QueueView, Schedule, ScheduleExt as _};

    const MS: Duration = Duration::from_millis(1);

    /// An adaptive schedule whose batches of `n` take `10 + n` ms.
    fn adaptive(max_latency: Duration) -> Adaptive {
        let mut schedule = Adaptive::new(max_latency);
        schedule.record(1, Duration::ZERO);
        schedule.record(1, MS * 11);
        schedule.record(10, MS * 20);
        schedule
    }

    fn queue(
        start: Instant,
        len: usize,
        oldest_ms: u32,
        newest_ms: u32,
        gap_ms: Option<u32>,
    ) -> QueueView {
        QueueView {
            len,
            max_batch_size: 32,
            oldest: start + MS * oldest_ms,
            newest: start + MS * newest_ms,
            mean_gap: gap_ms.map(|gap| MS * gap),
        }
    }

    #[test]
    fn fixed_runs_when_full_or_after_max_wait() {
        let start = Instant::now();
        let mut fixed = Fixed::new(MS * 10);
        let small = |len| QueueView {
            max_batch_size: 4,
            ..queue(start, len, 0, 1, None)
        };

        assert_eq!(fixed.decide(&small(5), start + MS), Decision::Run(4));
        assert_eq!(
            fixed.decide(&small(2), start + MS),
            Decision::WaitUntil(start + MS * 10)
        );
        assert_eq!(fixed.decide(&small(2), start + MS * 10), Decision::Run(2));
    }

    #[test]
    fn adaptive_waits_for_expected_arrivals() {
        let start = Instant::now();
        let decision = adaptive(MS * 100).decide(&queue(start, 3, 0, 10, Some(5)), start + MS * 11);

        assert_eq!(decision, Decision::WaitUntil(start + MS * 20));
    }

    #[test]
    fn adaptive_runs_when_no_arrival_is_expected() {
        let start = Instant::now();
        let mut schedule = adaptive(MS * 100);

        // No arrival rate yet.
        assert_eq!(
            schedule.decide(&queue(start, 3, 0, 10, None), start + MS * 11),
            Decision::Run(3)
        );
        // The next request is expected too late.
        assert_eq!(
            schedule.decide(&queue(start, 3, 0, 10, Some(500)), start + MS * 11),
            Decision::Run(3)
        );
        // Arrivals are overdue: they stopped.
        assert_eq!(
            schedule.decide(&queue(start, 3, 0, 10, Some(5)), start + MS * 20),
            Decision::Run(3)
        );
    }

    #[test]
    fn adaptive_runs_full_batches_at_once() {
        let start = Instant::now();
        let decision =
            adaptive(MS * 100).decide(&queue(start, 40, 0, 10, Some(1)), start + MS * 11);

        assert_eq!(decision, Decision::Run(32));
    }

    #[test]
    fn adaptive_shrinks_the_batch_to_meet_the_oldest_deadline() {
        let start = Instant::now();
        // Waited 80 ms: only batches up to 9 (10 + 9 = 19 ms) finish in time.
        let decision =
            adaptive(MS * 100).decide(&queue(start, 20, 0, 70, Some(1)), start + MS * 80);

        assert_eq!(decision, Decision::Run(9));
    }

    #[test]
    fn adaptive_sheds_requests_that_cannot_finish_in_time() {
        let start = Instant::now();
        let mut schedule = adaptive(MS * 100);

        // Waited 95 ms: even a batch of 1 (11 ms) is too late.
        assert_eq!(
            schedule.decide(&queue(start, 2, 0, 90, None), start + MS * 95),
            Decision::Shed
        );
        // Alone and not yet past the limit, it still runs.
        assert_eq!(
            schedule.decide(&queue(start, 1, 0, 0, None), start + MS * 95),
            Decision::Run(1)
        );
        // Alone and past the limit, it is shed.
        assert_eq!(
            schedule.decide(&queue(start, 1, 0, 0, None), start + MS * 100),
            Decision::Shed
        );
    }

    #[test]
    fn warm_up_ramps_batch_sizes_then_hands_over() {
        let start = Instant::now();
        // A schedule that would only ever wait.
        let mut schedule = Fixed::new(Duration::from_secs(60)).warm_up(3);
        let waiting = queue(start, 10, 0, 1, Some(1));

        for size in 1..=3 {
            assert_eq!(schedule.decide(&waiting, start + MS), Decision::Run(size));
            schedule.record(size, MS);
        }
        assert!(schedule.is_done());
        assert_eq!(
            schedule.decide(&waiting, start + MS),
            Decision::WaitUntil(start + Duration::from_secs(60)),
        );
    }

    #[test]
    fn warm_up_never_sheds_and_feeds_the_inner_schedule() {
        let start = Instant::now();
        let mut schedule = Adaptive::new(MS * 100).warm_up(2);

        // Long past any deadline: the inner schedule would shed.
        let late = queue(start, 5, 0, 0, None);
        assert_eq!(schedule.decide(&late, start + MS * 500), Decision::Run(1));
        schedule.record(1, MS * 5);
        schedule.record(2, MS * 30);

        assert!(schedule.is_done());
        assert_eq!(schedule.decide(&late, start + MS * 500), Decision::Shed);
        // The inner model learned from the second batch (it skips the first,
        // usually slow one): with one sample, it fits that sample exactly.
        let estimate = schedule.inner().estimate(2).unwrap();
        assert!(
            estimate.abs_diff(MS * 30) < Duration::from_micros(10),
            "{estimate:?}"
        );
    }

    #[test]
    fn adaptive_estimates_from_its_model() {
        assert_eq!(adaptive(MS * 100).estimate(5), Some(MS * 15));
        assert_eq!(Fixed::new(MS).estimate(5), None);
    }
}
