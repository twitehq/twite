//! [`ResponseFuture`]: the future of a [`Batcher`](super::Batcher) call.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::sync::oneshot;
use twite_core::{Error, Result};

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
    /// A future that waits for the worker's answer on `response`.
    pub(super) fn waiting(response: oneshot::Receiver<Result<Out>>) -> Self {
        Self {
            state: State::Waiting(response),
        }
    }

    /// A future that fails at once with `error`.
    pub(super) fn failed(error: Error) -> Self {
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
pub(super) fn stopped() -> Error {
    Error::unavailable("The batcher has stopped.")
}
