//! Batching: requests that arrive one by one, run through a model in batches.
//!
//! Models, on GPUs especially, process a batch of inputs in little more time
//! than a single one. A batch function takes the inputs of many requests at
//! once, and [`batch`] turns it into an endpoint that takes one request at a
//! time:
//!
//! ```
//! use std::sync::Arc;
//!
//! use axum::Json;
//! use axum::extract::State;
//! use twite_runtime::Router;
//! use twite_runtime::batch::{Batch, batch};
//!
//! struct Model;
//!
//! async fn lengths(
//!     State(model): State<Arc<Model>>,
//!     Batch(texts): Batch<Json<String>>,
//! ) -> Batch<Json<usize>> {
//!     texts.iter().map(|Json(text)| Json(text.len())).collect()
//! }
//!
//! let app: Router = Router::new()
//!     .route("/lengths", batch(lengths))
//!     .with_state(Arc::new(Model));
//! ```
//!
//! Each request is extracted with its own extractor (here `Json<String>`),
//! waits for a batch, and gets its own response. Blocking model code goes
//! through [`batch_blocking`], which runs batches on a thread of their own.
//!
//! Outside HTTP, [`BatchLayer`] turns any `Service<Vec<In>>` into a
//! [`Batcher`], a `Service<In>`.
//!
//! # Scheduling
//!
//! A [`Schedule`] decides when a batch runs:
//!
//! - [`Adaptive`], the default, learns how long batches take and waits for more
//!   requests only while its oldest request can still finish within a maximum
//!   latency, rejecting requests that cannot.
//! - [`Fixed`] runs a batch when it is full or when its oldest request has
//!   waited a fixed time.
//! - Anything else implements [`Schedule`].
//!
//! [`ScheduleExt::warm_up`] wraps any of them so the first batches run as soon
//! as requests wait, while the model initializes and the schedule learns; the
//! default is [`Adaptive`] with a warm-up of 3 batches.
//!
//! One batch runs at a time. Requests arriving meanwhile wait for the next.
//!
//! # Errors
//!
//! An error returned for the whole batch reaches every request in it; see
//! [`BatchOutput`]. Besides those, a request fails with:
//!
//! - [`Overloaded`](twite_core::ErrorKind::Overloaded) and the code
//!   [`QUEUE_FULL`] when too many requests are waiting,
//! - [`Overloaded`](twite_core::ErrorKind::Overloaded) and the code
//!   [`LATENCY_EXCEEDED`] when the schedule gives up on it, such as when it
//!   cannot finish within [`Adaptive`]'s maximum latency,
//! - [`Internal`](twite_core::ErrorKind::Internal) when the batch function
//!   panics; the batcher keeps running.
//!
//! Overload errors carry a `Retry-After` when the schedule can estimate one.
//!
//! A request whose caller stops waiting, such as when a client disconnects,
//! is removed from the queue before its batch runs.

mod blocking;
mod endpoint;
mod items;
mod layer;
mod model;
mod output;
mod response;
mod schedule;
mod worker;

pub use self::blocking::{Blocking, blocking};
pub use self::endpoint::{BatchEndpoint, BatchFn, Batched, BlockingFn, batch, batch_blocking};
pub use self::items::Batch;
pub use self::layer::{BatchLayer, Batcher};
pub use self::output::BatchOutput;
pub use self::response::ResponseFuture;
pub use self::schedule::{Adaptive, Decision, Fixed, QueueView, Schedule, ScheduleExt, WarmUp};

/// The code of errors for requests rejected because too many are waiting.
pub const QUEUE_FULL: &str = "batch_queue_full";

/// The code of errors for requests a schedule gives up on.
///
/// Such as those that cannot finish within [`Adaptive`]'s maximum latency.
pub const LATENCY_EXCEEDED: &str = "batch_latency_exceeded";

/// Helpers shared by the batching tests.
#[cfg(test)]
pub(super) mod test_support {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::time::Instant;

    use super::{Decision, QueueView, Schedule};

    /// A millisecond, to write durations as `MS * n`.
    pub(super) const MS: Duration = Duration::from_millis(1);

    /// The size of every batch run, in order.
    pub(super) type Sizes = Arc<Mutex<Vec<usize>>>;

    /// A schedule that runs only full batches.
    #[derive(Clone)]
    pub(super) struct FullOnly;

    impl Schedule for FullOnly {
        fn decide(&mut self, queue: &QueueView, _: Instant) -> Decision {
            if queue.len >= queue.max_batch_size {
                Decision::Run(queue.max_batch_size)
            } else {
                Decision::Wait
            }
        }
    }
}
