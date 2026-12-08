//! [`CatchPanicLayer`]: panics in handlers answered with an error.

use std::any::Any;
use std::fmt;
use std::task::{Context, Poll};

use axum::http::Request;
use axum::response::{IntoResponse, Response};
use tower::{Layer, Service};
use twite_core::Error;

/// What answers a panic.
type Handler = fn(Box<dyn Any + Send + 'static>) -> Response;

/// A layer that answers a panic in a handler with an internal error.
///
/// The error is [`Internal`](twite_core::ErrorKind::Internal), in the same
/// format as every other error. The panic message is logged, never sent to
/// the client.
#[derive(Debug, Clone, Copy, Default)]
#[must_use]
pub struct CatchPanicLayer;

impl CatchPanicLayer {
    /// The layer.
    pub const fn new() -> Self {
        Self
    }
}

impl<S> Layer<S> for CatchPanicLayer {
    type Service = CatchPanic<S>;

    fn layer(&self, inner: S) -> CatchPanic<S> {
        let handler: Handler = handle_panic;
        CatchPanic {
            inner: tower_http::catch_panic::CatchPanicLayer::custom(handler).layer(inner),
        }
    }
}

/// The service of a [`CatchPanicLayer`], answering panics with an error.
pub struct CatchPanic<S> {
    inner: tower_http::catch_panic::CatchPanic<S, Handler>,
}

impl<S: Clone> Clone for CatchPanic<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<S> fmt::Debug for CatchPanic<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatchPanic").finish_non_exhaustive()
    }
}

impl<S, B> Service<Request<B>> for CatchPanic<S>
where
    tower_http::catch_panic::CatchPanic<S, Handler>: Service<Request<B>>,
{
    type Error = <tower_http::catch_panic::CatchPanic<S, Handler> as Service<Request<B>>>::Error;
    type Future = <tower_http::catch_panic::CatchPanic<S, Handler> as Service<Request<B>>>::Future;
    type Response =
        <tower_http::catch_panic::CatchPanic<S, Handler> as Service<Request<B>>>::Response;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        self.inner.call(request)
    }
}

/// Answers a panic with an internal error, logging its message.
#[expect(
    clippy::needless_pass_by_value,
    reason = "tower-http's `ResponseForPanic` passes the payload by value"
)]
fn handle_panic(panic: Box<dyn Any + Send + 'static>) -> Response {
    Error::from_panic(&*panic).into_response()
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::handle_panic;

    #[test]
    fn panics_are_internal_errors() {
        for payload in [
            Box::new("static str") as Box<dyn std::any::Any + Send>,
            Box::new(String::from("string")),
            Box::new(42),
        ] {
            let response = handle_panic(payload);
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        }
    }
}
