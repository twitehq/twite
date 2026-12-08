//! [`Batcher`] and [`BatchLayer`]: batching as a tower service.

use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tower::{Layer, Service};
use twite_core::{Error, Result};

use super::QUEUE_FULL;
use super::output::BatchOutput;
use super::response::{ResponseFuture, stopped};
use super::schedule::{Adaptive, Schedule, ScheduleExt as _};
use super::worker::{Item, Shared, Worker};

/// Creates a fresh schedule for each batcher a layer starts.
type MakeSchedule = Arc<dyn Fn() -> Box<dyn Schedule> + Send + Sync>;

/// Batch and queue size limits.
#[derive(Debug, Clone, Copy)]
struct Config {
    max_batch_size: usize,
    max_queue: usize,
}

impl Config {
    const DEFAULT: Self = Self {
        max_batch_size: 32,
        max_queue: 1024,
    };
}

/// A service that batches requests to an inner service.
///
/// It takes one input and returns its output, running inputs from concurrent
/// calls through the inner service, a `Service<Vec<In>>`, in batches. Create
/// it with a [`BatchLayer`]; for HTTP endpoints, [`batch`](super::batch)
/// does this for you.
///
/// Clones share one batcher, which stops once every clone is dropped, after
/// running the requests still waiting.
pub struct Batcher<In, Out> {
    /// Sends requests to the worker that owns the inner service.
    messages: mpsc::UnboundedSender<Item<In, Out>>,
    shared: Arc<Shared>,
}

impl<In, Out> Batcher<In, Out>
where
    In: Send + 'static,
    Out: Send + 'static,
{
    /// Spawns the worker for `service`.
    fn spawn<S>(service: S, schedule: Box<dyn Schedule>, config: Config, name: Arc<str>) -> Self
    where
        S: Service<Vec<In>> + Send + 'static,
        S::Response: BatchOutput<Item = Out> + Send + 'static,
        S::Error: Into<Error> + Send + 'static,
        S::Future: Send + 'static,
    {
        let (messages, receive) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared::new(config.max_queue, name));
        let worker = Worker::new(
            receive,
            service,
            schedule,
            config.max_batch_size,
            Arc::clone(&shared),
        );
        tokio::spawn(worker.run());

        Self { messages, shared }
    }
}

impl<In, Out> Service<In> for Batcher<In, Out>
where
    In: Send + 'static,
    Out: Send + 'static,
{
    type Error = Error;
    type Future = ResponseFuture<Out>;
    type Response = Out;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, input: In) -> Self::Future {
        if !self.shared.reserve() {
            return ResponseFuture::failed(self.shared.reject(
                "queue_full",
                QUEUE_FULL,
                "Too many requests are waiting.",
            ));
        }

        let (respond, response) = oneshot::channel();
        let item = Item {
            input,
            respond,
            enqueued: Instant::now(),
        };
        if self.messages.send(item).is_err() {
            self.shared.release(1);
            return ResponseFuture::failed(stopped());
        }
        ResponseFuture::waiting(response)
    }
}

impl<In, Out> Clone for Batcher<In, Out> {
    fn clone(&self) -> Self {
        Self {
            messages: self.messages.clone(),
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<In, Out> fmt::Debug for Batcher<In, Out> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Batcher")
            .field("shared", &self.shared)
            .finish_non_exhaustive()
    }
}

/// A [`Layer`] that turns a `Service<Vec<In>>` into a [`Batcher<In, Out>`].
///
/// Batches hold up to 32 requests and at most 1024 requests wait at once,
/// unless set otherwise. [`BatchLayer::default`] uses [`Adaptive`] with a
/// [warm-up](super::ScheduleExt::warm_up) of 3 batches.
///
/// ```
/// use std::convert::Infallible;
/// use std::time::Duration;
///
/// use tower::{ServiceBuilder, ServiceExt as _};
/// use twite_runtime::batch::{BatchLayer, Batcher, Fixed};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> twite_core::Result<()> {
/// let lengths: Batcher<String, usize> = ServiceBuilder::new()
///     .layer(
///         BatchLayer::new(Fixed::new(Duration::from_millis(5)))
///             .max_batch_size(16),
///     )
///     .service_fn(|texts: Vec<String>| async move {
///         Ok::<_, Infallible>(
///             texts.iter().map(String::len).collect::<Vec<_>>(),
///         )
///     });
///
/// assert_eq!(lengths.oneshot("twite".to_owned()).await?, 5);
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct BatchLayer<In, Out> {
    schedule: MakeSchedule,
    config: Config,
    name: Arc<str>,
    types: PhantomData<fn(In) -> Out>,
}

impl<In, Out> BatchLayer<In, Out> {
    /// A layer whose batchers follow `schedule`.
    pub fn new<S>(schedule: S) -> Self
    where
        S: Schedule + Clone + Sync,
    {
        Self {
            schedule: make_schedule(schedule),
            config: Config::DEFAULT,
            name: Arc::from("batch"),
            types: PhantomData,
        }
    }

    /// Replaces the [`Schedule`], keeping the other settings.
    pub fn schedule<S>(mut self, schedule: S) -> Self
    where
        S: Schedule + Clone + Sync,
    {
        self.schedule = make_schedule(schedule);
        self
    }

    /// Sets the largest number of requests in one batch.
    ///
    /// # Panics
    ///
    /// If `max_batch_size` is 0.
    pub fn max_batch_size(mut self, max_batch_size: usize) -> Self {
        assert!(max_batch_size > 0, "a batch must hold at least one request");
        self.config.max_batch_size = max_batch_size;
        self
    }

    /// Sets the batcher's name, its `batch` label in
    /// [metrics](crate::telemetry), `batch` by default.
    /// [`batch`](super::batch) endpoints use their route.
    pub fn name(mut self, name: impl Into<Arc<str>>) -> Self {
        self.name = name.into();
        self
    }

    /// Sets how many requests may wait at once. Requests over the limit are
    /// rejected at once with an
    /// [`Overloaded`](twite_core::ErrorKind::Overloaded) error and the code
    /// [`QUEUE_FULL`](super::QUEUE_FULL).
    ///
    /// # Panics
    ///
    /// If `max_queue` is 0.
    pub fn max_queue(mut self, max_queue: usize) -> Self {
        assert!(max_queue > 0, "the queue must hold at least one request");
        self.config.max_queue = max_queue;
        self
    }
}

impl<In, Out> BatchLayer<In, Out> {
    /// The same settings, for other input and output types.
    pub(super) fn cast<In2, Out2>(&self) -> BatchLayer<In2, Out2> {
        BatchLayer {
            schedule: Arc::clone(&self.schedule),
            config: self.config,
            name: Arc::clone(&self.name),
            types: PhantomData,
        }
    }
}

impl<In, Out> Default for BatchLayer<In, Out> {
    fn default() -> Self {
        Self::new(Adaptive::default().warm_up(3))
    }
}

/// Spawns the batcher's worker, so it must be called in a tokio runtime.
impl<S, In, Out> Layer<S> for BatchLayer<In, Out>
where
    S: Service<Vec<In>> + Send + 'static,
    S::Response: BatchOutput<Item = Out> + Send + 'static,
    S::Error: Into<Error> + Send + 'static,
    S::Future: Send + 'static,
    In: Send + 'static,
    Out: Send + 'static,
{
    type Service = Batcher<In, Out>;

    fn layer(&self, service: S) -> Self::Service {
        Batcher::spawn(
            service,
            (self.schedule)(),
            self.config,
            Arc::clone(&self.name),
        )
    }
}

impl<In, Out> Clone for BatchLayer<In, Out> {
    fn clone(&self) -> Self {
        self.cast()
    }
}

impl<In, Out> fmt::Debug for BatchLayer<In, Out> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchLayer")
            .field("max_batch_size", &self.config.max_batch_size)
            .field("max_queue", &self.config.max_queue)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Boxes `schedule`, cloning a fresh one for each batcher.
fn make_schedule<S>(schedule: S) -> MakeSchedule
where
    S: Schedule + Clone + Sync,
{
    Arc::new(move || Box::new(schedule.clone()))
}

#[cfg(test)]
mod tests {
    // Batching tests. They run on tokio's paused clock, so time advances only
    // when every task waits, and simulated batch durations are exact.

    use std::convert::Infallible;
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::task::JoinSet;
    use tokio::time::Instant;
    use tower::{Layer, Service, ServiceExt as _, service_fn};
    use twite_core::{Error, ErrorKind, Result};

    use crate::batch::test_support::{FullOnly, MS, Sizes};
    use crate::batch::{
        Adaptive, BatchLayer, Batcher, Decision, Fixed, LATENCY_EXCEEDED, QUEUE_FULL, QueueView,
        Schedule, ScheduleExt as _, blocking,
    };

    fn fixed(max_wait: Duration) -> BatchLayer<u32, u32> {
        BatchLayer::new(Fixed::new(max_wait))
    }

    /// An inner service that doubles its inputs, recording the size of every
    /// batch.
    fn doubler() -> (
        impl Service<Vec<u32>, Response = Vec<u32>, Error = Infallible, Future: Send> + Send + 'static,
        Sizes,
    ) {
        let sizes = Sizes::default();
        let service = service_fn({
            let sizes = Arc::clone(&sizes);
            move |inputs: Vec<u32>| {
                sizes.lock().unwrap().push(inputs.len());
                async move { Ok(inputs.into_iter().map(|n| n * 2).collect()) }
            }
        });
        (service, sizes)
    }

    /// Calls the service with every input at once, and returns the outputs in
    /// input order.
    async fn call_all<S, Out>(
        service: &S,
        inputs: impl IntoIterator<Item = u32>,
    ) -> Vec<Result<Out>>
    where
        S: Service<u32, Response = Out, Error = Error> + Clone + Send + 'static,
        S::Future: Send,
        Out: Send + 'static,
    {
        let mut calls = JoinSet::new();
        for (index, input) in inputs.into_iter().enumerate() {
            let service = service.clone();
            calls.spawn(async move { (index, service.oneshot(input).await) });
        }
        let mut results: Vec<_> = calls.join_all().await;
        results.sort_by_key(|(index, _)| *index);
        results.into_iter().map(|(_, result)| result).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_calls_share_a_batch() {
        let (inner, sizes) = doubler();
        let batcher = fixed(MS * 10).layer(inner);

        let results = call_all(&batcher, [1, 2, 3, 4, 5]).await;

        let outputs: Vec<u32> = results.into_iter().map(Result::unwrap).collect();
        assert_eq!(outputs, [2, 4, 6, 8, 10]);
        assert_eq!(*sizes.lock().unwrap(), [5]);
    }

    #[tokio::test(start_paused = true)]
    async fn batches_never_exceed_the_maximum_size() {
        let (inner, sizes) = doubler();
        let batcher = fixed(MS * 10).max_batch_size(4).layer(inner);

        let results = call_all(&batcher, 0..10).await;

        assert!(results.iter().all(Result::is_ok));
        assert_eq!(*sizes.lock().unwrap(), [4, 4, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn per_item_results_fail_only_their_request() {
        let batcher: Batcher<u32, Result<u32>> =
            BatchLayer::new(Fixed::new(MS * 10)).layer(service_fn(|inputs: Vec<u32>| async move {
                let results: Vec<Result<u32>> = inputs
                    .into_iter()
                    .map(|n| {
                        if n == 2 {
                            Err(Error::invalid_input("two"))
                        } else {
                            Ok(n)
                        }
                    })
                    .collect();
                Ok::<_, Infallible>(results)
            }));

        let results = call_all(&batcher, [1, 2, 3]).await;

        assert_eq!(*results[0].as_ref().unwrap().as_ref().unwrap(), 1);
        let error = results[1].as_ref().unwrap().as_ref().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert_eq!(*results[2].as_ref().unwrap().as_ref().unwrap(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn the_inner_services_error_fails_the_whole_batch() {
        let batcher = fixed(MS * 10).layer(service_fn(|_: Vec<u32>| async {
            Err::<Vec<u32>, _>(Error::unavailable("model unloaded"))
        }));

        let results = call_all(&batcher, [1, 2]).await;

        assert!(
            results
                .iter()
                .all(|r| r.as_ref().unwrap_err().kind() == ErrorKind::Unavailable)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_batch_is_internal_and_the_batcher_survives() {
        let batcher = fixed(MS * 10).layer(service_fn(|inputs: Vec<u32>| async move {
            assert!(!inputs.contains(&0), "zero");
            Ok::<_, Infallible>(inputs)
        }));

        let error = batcher.clone().oneshot(0).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Internal);
        assert_eq!(batcher.oneshot(7).await.unwrap(), 7);
    }

    #[tokio::test(start_paused = true)]
    async fn blocking_functions_run_on_their_own_thread() {
        let mut runs = 0;
        let batcher = fixed(MS * 10).layer(blocking(move |inputs: Vec<u32>| {
            runs += 1;
            assert!(!inputs.contains(&0), "zero");
            assert_eq!(std::thread::current().name(), Some("twite-blocking"));
            inputs.into_iter().map(|n| n + runs).collect::<Vec<_>>()
        }));

        assert_eq!(batcher.clone().oneshot(10).await.unwrap(), 11);
        assert_eq!(
            batcher.clone().oneshot(0).await.unwrap_err().kind(),
            ErrorKind::Internal
        );
        assert_eq!(batcher.oneshot(10).await.unwrap(), 13);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_rejects() {
        let (inner, _) = doubler();
        let batcher = fixed(Duration::from_secs(1)).max_queue(1).layer(inner);

        let waiting = tokio::spawn(batcher.clone().oneshot(1));
        tokio::task::yield_now().await;

        let error = batcher.oneshot(2).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Overloaded);
        assert_eq!(error.code(), QUEUE_FULL);
        // `Fixed` cannot estimate when to retry.
        assert!(error.retry_after().is_none());
        assert_eq!(waiting.await.unwrap().unwrap(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_requests_do_not_run() {
        let (inner, sizes) = doubler();
        let batcher = fixed(MS * 10).layer(inner);

        let cancelled = tokio::spawn(batcher.clone().oneshot(1));
        tokio::task::yield_now().await;
        cancelled.abort();

        assert_eq!(batcher.oneshot(2).await.unwrap(), 4);
        assert_eq!(*sizes.lock().unwrap(), [1]);
    }

    #[tokio::test(start_paused = true)]
    async fn adaptive_sheds_requests_that_cannot_finish_in_time() {
        // Every batch takes 80 ms; requests may take 100 ms.
        let batcher: Batcher<u32, u32> = BatchLayer::new(Adaptive::new(MS * 100).warm_up(2)).layer(
            service_fn(|inputs: Vec<u32>| async move {
                tokio::time::sleep(MS * 80).await;
                Ok::<_, Infallible>(inputs)
            }),
        );
        // The warm-up learns from real requests.
        for input in [0, 0] {
            batcher.clone().oneshot(input).await.unwrap();
        }

        let first = tokio::spawn(batcher.clone().oneshot(1));
        tokio::time::sleep(MS * 10).await;
        // These two wait 70 ms for the first batch; 70 + 80 > 100, so the
        // older gives way, and the last runs alone, still within its limit.
        let rest = call_all(&batcher, [2, 3]).await;

        assert_eq!(first.await.unwrap().unwrap(), 1);
        let shed: Vec<_> = rest.iter().filter_map(|r| r.as_ref().err()).collect();
        assert_eq!(shed.len(), 1);
        assert_eq!(shed[0].kind(), ErrorKind::Overloaded);
        assert_eq!(shed[0].code(), LATENCY_EXCEEDED);
        assert!(shed[0].retry_after().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn adaptive_batches_requests_that_arrive_together() {
        let (inner, sizes) = doubler();
        // No warm-up, so the adaptive schedule decides from the first batch.
        let batcher: Batcher<u32, u32> = BatchLayer::new(Adaptive::default()).layer(inner);

        let results = call_all(&batcher, 0..6).await;

        assert!(results.iter().all(Result::is_ok));
        let sizes = sizes.lock().unwrap();
        assert_eq!(sizes.iter().sum::<usize>(), 6);
        assert!(sizes.iter().any(|&size| size > 1), "{sizes:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_default_warm_up_batches_without_waiting() {
        let (inner, sizes) = doubler();
        let batcher: Batcher<u32, u32> = BatchLayer::default().layer(inner);

        let results = call_all(&batcher, 0..6).await;

        assert!(results.iter().all(Result::is_ok));
        // Warm-up batches of at most 1, 2 and 3 take all six requests.
        assert_eq!(*sizes.lock().unwrap(), [1, 2, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_schedule_does_not_stop_the_batcher() {
        /// Panics on every call.
        #[derive(Clone)]
        struct Broken;

        impl Schedule for Broken {
            fn decide(&mut self, _: &QueueView, _: Instant) -> Decision {
                panic!("broken decide");
            }

            fn record(&mut self, _: usize, _: Duration) {
                panic!("broken record");
            }

            fn estimate(&self, _: usize) -> Option<Duration> {
                panic!("broken estimate");
            }
        }

        let (inner, _) = doubler();
        let batcher: Batcher<u32, u32> = BatchLayer::new(Broken).layer(inner);

        let results = call_all(&batcher, [1, 2, 3]).await;
        assert_eq!(
            results.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
            [2, 4, 6]
        );
        assert_eq!(batcher.oneshot(5).await.unwrap(), 10);
    }

    #[tokio::test(start_paused = true)]
    async fn custom_schedules_decide() {
        let (inner, sizes) = doubler();
        let batcher: Batcher<u32, u32> = BatchLayer::new(FullOnly).max_batch_size(3).layer(inner);

        let results = call_all(&batcher, 0..6).await;

        assert!(results.iter().all(Result::is_ok));
        assert_eq!(*sizes.lock().unwrap(), [3, 3]);
    }
}
