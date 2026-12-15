//! The task that collects requests into batches and runs them.

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use metrics::{counter, histogram};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tower::{Service, ServiceExt as _};
use twite_core::{Error, Result};

use super::LATENCY_EXCEEDED;
use super::model::count;
use super::output::{self, BatchOutput};
use super::schedule::{Decision, QueueView, Schedule};
use crate::abort::AbortOnDrop;
use crate::telemetry;

/// A request waiting for its batch.
pub(super) struct Item<In, Out> {
    pub(super) input: In,
    pub(super) respond: oneshot::Sender<Result<Out>>,
    pub(super) enqueued: Instant,
}

/// State shared between the handles and the worker.
#[derive(Debug)]
pub(super) struct Shared {
    /// Requests sent and not yet run, shed or cancelled.
    queued: AtomicUsize,
    max_queue: usize,
    /// The estimated time to run everything queued, in microseconds, or
    /// `u64::MAX` when the schedule cannot estimate it.
    drain_estimate: AtomicU64,
    /// The batcher's name, its `batch` label in metrics.
    name: Arc<str>,
}

impl Shared {
    pub(super) fn new(max_queue: usize, name: Arc<str>) -> Self {
        Self {
            queued: AtomicUsize::new(0),
            max_queue,
            drain_estimate: AtomicU64::new(u64::MAX),
            name,
        }
    }

    /// The overload error for a rejected request, with a `Retry-After` when
    /// the schedule can estimate one, counted in
    /// [`BATCH_REJECTED`](telemetry::BATCH_REJECTED) under `reason`.
    pub(super) fn reject(
        &self,
        reason: &'static str,
        code: &'static str,
        message: &'static str,
    ) -> Error {
        counter!(telemetry::BATCH_REJECTED, "batch" => Arc::clone(&self.name), "reason" => reason)
            .increment(1);
        let error = Error::overloaded(message).with_code(code);
        match self.drain_estimate() {
            Some(retry_after) => error.with_retry_after(retry_after),
            None => error,
        }
    }

    /// Reserves a place in the queue, or returns `false` if it is full.
    pub(super) fn reserve(&self) -> bool {
        self.queued
            .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                (queued < self.max_queue).then_some(queued + 1)
            })
            .is_ok()
    }

    /// Gives back places in the queue.
    pub(super) fn release(&self, count: usize) {
        self.queued.fetch_sub(count, Ordering::AcqRel);
    }

    /// The estimated time until the queue is empty, for `Retry-After`.
    pub(super) fn drain_estimate(&self) -> Option<Duration> {
        match self.drain_estimate.load(Ordering::Relaxed) {
            u64::MAX => None,
            micros => Some(Duration::from_micros(micros)),
        }
    }
}

/// The average time between arrivals, as an exponential moving average.
#[derive(Debug, Default)]
struct Arrivals {
    last: Option<Instant>,
    mean_gap: Option<Duration>,
}

impl Arrivals {
    fn observe(&mut self, at: Instant) {
        if let Some(last) = self.last {
            let gap = at.saturating_duration_since(last);
            self.mean_gap = Some(match self.mean_gap {
                Some(mean) => mean.mul_f64(0.8) + gap.mul_f64(0.2),
                None => gap,
            });
        }
        self.last = Some(self.last.map_or(at, |last| last.max(at)));
    }
}

/// Collects requests into batches and runs them through the inner service,
/// one batch at a time.
pub(super) struct Worker<S, In, Out> {
    messages: mpsc::UnboundedReceiver<Item<In, Out>>,
    queue: VecDeque<Item<In, Out>>,
    service: S,
    schedule: Box<dyn Schedule>,
    max_batch_size: usize,
    arrivals: Arrivals,
    shared: Arc<Shared>,
    /// Every handle is gone: run what is left, then stop.
    closed: bool,
}

impl<S, In, Out> Worker<S, In, Out>
where
    S: Service<Vec<In>> + Send + 'static,
    S::Response: BatchOutput<Item = Out> + Send + 'static,
    S::Error: Into<Error> + Send + 'static,
    S::Future: Send + 'static,
    In: Send + 'static,
    Out: Send + 'static,
{
    pub(super) fn new(
        messages: mpsc::UnboundedReceiver<Item<In, Out>>,
        service: S,
        schedule: Box<dyn Schedule>,
        max_batch_size: usize,
        shared: Arc<Shared>,
    ) -> Self {
        Self {
            messages,
            queue: VecDeque::new(),
            service,
            schedule,
            max_batch_size,
            arrivals: Arrivals::default(),
            shared,
            closed: false,
        }
    }

    pub(super) async fn run(mut self) {
        loop {
            if self.queue.is_empty() {
                if self.closed {
                    break;
                }
                let item = self.messages.recv().await;
                self.receive(item);
            }
            while let Ok(item) = self.messages.try_recv() {
                self.accept(item);
            }
            self.drop_cancelled();
            let (Some(oldest), Some(newest)) = (self.queue.front(), self.queue.back()) else {
                continue;
            };
            let view = QueueView {
                len: self.queue.len(),
                max_batch_size: self.max_batch_size,
                oldest: oldest.enqueued,
                newest: newest.enqueued,
                mean_gap: self.arrivals.mean_gap,
            };
            self.publish_drain_estimate();

            match self.decide(&view) {
                Decision::Run(size) => self.run_batch(size.max(1)).await,
                Decision::Shed => self.shed_oldest(),
                // Nothing more is coming once every handle is gone.
                Decision::WaitUntil(_) | Decision::Wait if self.closed => {
                    self.run_batch(self.max_batch_size).await;
                }
                Decision::WaitUntil(deadline) => {
                    tokio::select! {
                        item = self.messages.recv() => self.receive(item),
                        () = tokio::time::sleep_until(deadline) => {}
                    }
                }
                Decision::Wait => {
                    let item = self.messages.recv().await;
                    self.receive(item);
                }
            }
        }
    }

    fn receive(&mut self, item: Option<Item<In, Out>>) {
        match item {
            Some(item) => self.accept(item),
            None => self.closed = true,
        }
    }

    fn accept(&mut self, item: Item<In, Out>) {
        self.arrivals.observe(item.enqueued);
        self.queue.push_back(item);
    }

    /// Removes requests whose caller stopped waiting, so no batch runs them.
    fn drop_cancelled(&mut self) {
        let before = self.queue.len();
        self.queue.retain(|item| !item.respond.is_closed());
        self.shared.release(before - self.queue.len());
    }

    async fn run_batch(&mut self, size: usize) {
        let size = size.min(self.queue.len()).min(self.max_batch_size);
        let started = Instant::now();
        let queue_duration =
            histogram!(telemetry::BATCH_QUEUE_DURATION, "batch" => Arc::clone(&self.shared.name));
        let (inputs, mut waiting): (Vec<_>, Vec<_>) = self
            .queue
            .drain(..size)
            .map(|item| {
                queue_duration.record(started.duration_since(item.enqueued).as_secs_f64());
                (item.input, item.respond)
            })
            .unzip();
        self.shared.release(size);

        // Stopped once no caller waits any more, such as when they all ran
        // out of time while the batch waited for its model: their results
        // would go nowhere.
        let results = if waiting.is_empty() {
            self.execute(inputs).await
        } else {
            let abandoned =
                futures_util::future::join_all(waiting.iter_mut().map(oneshot::Sender::closed));
            tokio::select! {
                results = self.execute(inputs) => results,
                _ = abandoned => {
                    tracing::debug!(batch = %self.shared.name, size, "batch stopped: no caller waits");
                    return;
                }
            }
        };
        let duration = started.elapsed();
        self.record(size, duration);
        let batch = &self.shared.name;
        histogram!(telemetry::BATCH_SIZE, "batch" => Arc::clone(batch)).record(count(size));
        histogram!(telemetry::BATCH_DURATION, "batch" => Arc::clone(batch))
            .record(duration.as_secs_f64());

        for (respond, result) in waiting.into_iter().zip(results) {
            // The caller may have stopped waiting while the batch ran.
            respond.send(result).ok();
        }
    }

    /// Runs one batch through the inner service, as a task of its own so a
    /// panic in it fails only this batch.
    async fn execute(&mut self, inputs: Vec<In>) -> Vec<Result<Out>> {
        let len = inputs.len();
        let service = match self.service.ready().await {
            Ok(service) => service,
            Err(error) => return output::replicate(error.into(), len),
        };
        let call = match std::panic::catch_unwind(AssertUnwindSafe(|| service.call(inputs))) {
            Ok(call) => call,
            Err(panic) => return panicked(len, &*panic),
        };

        // Stopped with this, when no caller waits any more.
        match AbortOnDrop(tokio::spawn(call)).await {
            Ok(Ok(outputs)) => outputs.into_results(len),
            Ok(Err(error)) => output::replicate(error.into(), len),
            Err(error) if error.is_panic() => panicked(len, &*error.into_panic()),
            Err(error) => output::internal(len, format!("batch task failed: {error}")),
        }
    }

    fn shed_oldest(&mut self) {
        if let Some(item) = self.queue.pop_front() {
            self.shared.release(1);
            let error = self.shared.reject(
                "latency_exceeded",
                LATENCY_EXCEEDED,
                "The request could not be processed in time.",
            );
            item.respond.send(Err(error)).ok();
        }
    }

    /// Asks the schedule what to do. A schedule that panics runs what is
    /// waiting, so the endpoint keeps serving.
    fn decide(&mut self, view: &QueueView) -> Decision {
        let schedule = &mut self.schedule;
        std::panic::catch_unwind(AssertUnwindSafe(|| schedule.decide(view, Instant::now())))
            .unwrap_or_else(|panic| {
                self.schedule_panicked("decide", &*panic);
                Decision::Run(view.len.min(self.max_batch_size))
            })
    }

    /// Tells the schedule how a batch went, ignoring a panic.
    fn record(&mut self, size: usize, duration: Duration) {
        let schedule = &mut self.schedule;
        if let Err(panic) =
            std::panic::catch_unwind(AssertUnwindSafe(|| schedule.record(size, duration)))
        {
            self.schedule_panicked("record", &*panic);
        }
    }

    /// The schedule's estimate for a batch of `size`, or none if it panics.
    fn estimate(&self, size: usize) -> Option<Duration> {
        std::panic::catch_unwind(AssertUnwindSafe(|| self.schedule.estimate(size))).unwrap_or_else(
            |panic| {
                self.schedule_panicked("estimate", &*panic);
                None
            },
        )
    }

    fn schedule_panicked(&self, method: &str, panic: &(dyn std::any::Any + Send)) {
        let error = Error::from_panic(panic);
        tracing::error!(
            batch = %self.shared.name,
            method,
            error = &error as &dyn std::error::Error,
            "batch schedule panicked"
        );
    }

    fn publish_drain_estimate(&self) {
        let batches = self.queue.len().div_ceil(self.max_batch_size);
        let micros = self
            .estimate(self.queue.len().min(self.max_batch_size))
            .map_or(u64::MAX, |per_batch| {
                let total = per_batch.saturating_mul(u32::try_from(batches).unwrap_or(u32::MAX));
                u64::try_from(total.as_micros()).unwrap_or(u64::MAX - 1)
            });
        self.shared.drain_estimate.store(micros, Ordering::Relaxed);
    }
}

/// An [`Internal`](twite_core::ErrorKind::Internal) error for every request
/// of a batch whose service panicked.
fn panicked<Out>(len: usize, panic: &(dyn std::any::Any + Send)) -> Vec<Result<Out>> {
    output::replicate(Error::from_panic(panic), len)
}
