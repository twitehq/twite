//! [`Handle`]: sends requests to a batch worker, and the [`ResponseFuture`]
//! of a [`Batcher`](super::Batcher) call.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tower::Service;
use twite_core::{Error, Result};

use super::QUEUE_FULL;
use super::output::BatchOutput;
use super::schedule::Schedule;
use super::worker::{Item, Shared, Worker};

/// Batch and queue size limits.
#[derive(Debug, Clone, Copy)]
pub(super) struct Config {
    pub(super) max_batch_size: usize,
    pub(super) max_queue: usize,
}

impl Config {
    pub(super) const DEFAULT: Self = Self {
        max_batch_size: 32,
        max_queue: 1024,
    };
}

/// Sends requests to a worker that owns the inner service.
pub(super) struct Handle<In, Out> {
    messages: mpsc::UnboundedSender<Item<In, Out>>,
    shared: Arc<Shared>,
    max_batch_size: usize,
}

impl<In, Out> Handle<In, Out>
where
    In: Send + 'static,
    Out: Send + 'static,
{
    /// Spawns the worker for `service`.
    pub(super) fn spawn<S>(
        service: S,
        schedule: Box<dyn Schedule>,
        config: Config,
        name: Arc<str>,
    ) -> Self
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

        Self {
            messages,
            shared,
            max_batch_size: config.max_batch_size,
        }
    }

    pub(super) fn call(&self, input: In) -> ResponseFuture<Out> {
        if !self.shared.reserve() {
            self.shared.count_rejected("queue_full");
            let mut error =
                Error::overloaded("Too many requests are waiting.").with_code(QUEUE_FULL);
            if let Some(retry_after) = self.shared.drain_estimate() {
                error = error.with_retry_after(retry_after);
            }
            return ResponseFuture::failed(error);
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
        ResponseFuture {
            state: State::Waiting(response),
        }
    }
}

impl<In, Out> Clone for Handle<In, Out> {
    fn clone(&self) -> Self {
        Self {
            messages: self.messages.clone(),
            shared: Arc::clone(&self.shared),
            max_batch_size: self.max_batch_size,
        }
    }
}

impl<In, Out> fmt::Debug for Handle<In, Out> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Handle")
            .field("max_batch_size", &self.max_batch_size)
            .field("shared", &self.shared)
            .finish_non_exhaustive()
    }
}

/// The future of a call to a [`Batcher`](super::Batcher).
///
/// It gives the output for one input, once its batch has run.
#[must_use = "futures do nothing unless polled"]
pub struct ResponseFuture<Out> {
    state: State<Out>,
}

enum State<Out> {
    Waiting(oneshot::Receiver<Result<Out>>),
    Failed(Option<Error>),
}

impl<Out> ResponseFuture<Out> {
    fn failed(error: Error) -> Self {
        Self {
            state: State::Failed(Some(error)),
        }
    }
}

impl<Out> Future for ResponseFuture<Out> {
    type Output = Result<Out>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match &mut self.state {
            State::Waiting(response) => Pin::new(response)
                .poll(cx)
                .map(|result| result.unwrap_or_else(|_| Err(stopped()))),
            State::Failed(error) => Poll::Ready(Err(error
                .take()
                .expect("`ResponseFuture` polled after completion"))),
        }
    }
}

impl<Out> fmt::Debug for ResponseFuture<Out> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseFuture").finish_non_exhaustive()
    }
}

/// The error for requests to a batcher that has stopped.
fn stopped() -> Error {
    Error::unavailable("The batcher has stopped.")
}
