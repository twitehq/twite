//! Middleware: the usual [`layers`], and middleware failures as errors.
//!
//! ```
//! use twite_runtime::{Router, middleware};
//!
//! let app: Router = Router::new()
//!     .route("/hello", || async { "hello" })
//!     .layer(middleware::layers());
//! ```
//!
//! | Failure | Plug in |
//! |---|---|
//! | A middleware fails, such as a timeout or load shedding | [`handle_error`] with axum's `HandleErrorLayer` |
//! | A handler panics | [`catch_panic`], or [`handle_panic`] with tower-http's `CatchPanicLayer::custom` |
//!
//! They work in plain axum routers too:
//!
//! ```
//! use std::time::Duration;
//!
//! use axum::error_handling::HandleErrorLayer;
//! use axum::routing::get;
//! use tower::ServiceBuilder;
//! use tower_http::catch_panic::CatchPanicLayer;
//! use twite_runtime::middleware;
//!
//! let app: axum::Router = axum::Router::new()
//!     .route("/", get(|| async { "hello" }))
//!     .layer(
//!         ServiceBuilder::new()
//!             .layer(CatchPanicLayer::custom(middleware::handle_panic))
//!             .layer(HandleErrorLayer::new(middleware::handle_error))
//!             .timeout(Duration::from_secs(60)),
//!     );
//! ```
//!
//! [`Error`]: twite_core::Error

use std::any::Any;

use axum::BoxError;
use axum::response::{IntoResponse, Response};
use tower::ServiceBuilder;
use tower::layer::util::{Identity, Stack};
use tower::load_shed::error::Overloaded;
use tower::timeout::error::Elapsed;
use twite_core::Error;

use crate::telemetry::TelemetryLayer;

/// Converts a middleware's error into an [`Error`]:
///
/// - a timeout from tower's `Timeout` becomes a
///   [`Timeout`](twite_core::ErrorKind::Timeout) error,
/// - an overload from tower's `LoadShed` becomes an
///   [`Overloaded`](twite_core::ErrorKind::Overloaded) error,
/// - an [`Error`] is kept as it is,
/// - anything else becomes an [`Internal`](twite_core::ErrorKind::Internal)
///   error.
#[expect(
    clippy::unused_async,
    reason = "axum's `HandleErrorLayer` takes an async function"
)]
pub async fn handle_error(error: BoxError) -> Error {
    from_box_error(error)
}

fn from_box_error(error: BoxError) -> Error {
    let error = match error.downcast::<Error>() {
        Ok(error) => return *error,
        Err(error) => error,
    };

    if error.is::<Elapsed>() {
        timed_out().with_source(error)
    } else if error.is::<Overloaded>() {
        overloaded().with_source(error)
    } else {
        Error::internal(error)
    }
}

/// The error for a request that did not finish in time.
pub(crate) fn timed_out() -> Error {
    Error::timeout("The request did not finish in time.")
}

/// The error for a request over a concurrency limit.
pub(crate) fn overloaded() -> Error {
    Error::overloaded("The service is overloaded.")
}

/// The usual layers of an application: telemetry and a panic handler.
///
/// [`TelemetryLayer`] wraps [`catch_panic`], so that panics are traced and
/// counted.
#[must_use]
pub fn layers() -> Layers {
    ServiceBuilder::new()
        .layer(TelemetryLayer::new())
        .layer(catch_panic())
        .into_inner()
}

/// The layers [`layers`] returns: telemetry around a panic handler.
pub type Layers = Stack<CatchPanicLayer, Stack<TelemetryLayer, Identity>>;

/// A layer that answers a panic in a handler with an error.
///
/// The error is [`Internal`](twite_core::ErrorKind::Internal); see
/// [`catch_panic`].
pub type CatchPanicLayer =
    tower_http::catch_panic::CatchPanicLayer<fn(Box<dyn Any + Send + 'static>) -> Response>;

/// A layer that answers a panic in a handler with an error.
///
/// The error is [`Internal`](twite_core::ErrorKind::Internal): [`handle_panic`]
/// in tower-http's `CatchPanicLayer`.
#[must_use]
pub fn catch_panic() -> CatchPanicLayer {
    tower_http::catch_panic::CatchPanicLayer::custom(handle_panic)
}

/// Answers a panic in a handler with an internal error.
///
/// The error is [`Internal`](twite_core::ErrorKind::Internal). The panic
/// message is logged, never sent to the client.
#[expect(
    clippy::needless_pass_by_value,
    reason = "tower-http's `ResponseForPanic` passes the payload by value"
)]
#[must_use]
pub fn handle_panic(panic: Box<dyn Any + Send + 'static>) -> Response {
    Error::from_panic(&*panic).into_response()
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use tower::load_shed::error::Overloaded;
    use tower::timeout::error::Elapsed;
    use twite_core::{Error, ErrorKind};

    use super::{from_box_error, handle_panic};

    #[test]
    fn box_errors_map_by_type() {
        assert_eq!(
            from_box_error(Box::new(Elapsed::new())).kind(),
            ErrorKind::Timeout
        );
        assert_eq!(
            from_box_error(Box::new(Overloaded::new())).kind(),
            ErrorKind::Overloaded,
        );
        assert_eq!(
            from_box_error("something else".into()).kind(),
            ErrorKind::Internal
        );

        let kept = from_box_error(Box::new(Error::forbidden("no").with_code("custom")));
        assert_eq!(kept.kind(), ErrorKind::Forbidden);
        assert_eq!(kept.code(), "custom");
    }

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
