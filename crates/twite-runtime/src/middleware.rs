//! Turns failures in middleware into an [`Error`].
//!
//! | Failure | Plug in |
//! |---|---|
//! | A middleware fails, such as a timeout or load shedding | [`handle_error`] with axum's `HandleErrorLayer` |
//! | A handler panics | [`handle_panic`] with tower-http's `CatchPanicLayer::custom` |
//!
//! [`Server`](crate::Server) installs both. They are public for plain axum
//! routers:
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
use tower::load_shed::error::Overloaded;
use tower::timeout::error::Elapsed;
use twite_core::Error;

/// Converts a middleware's error into an [`Error`]:
///
/// - a timeout from tower's `Timeout` becomes a
///   [`Timeout`](twite_core::ErrorKind::Timeout) error,
/// - an overload from tower's `LoadShed` becomes an
///   [`Overloaded`](twite_core::ErrorKind::Overloaded) error,
/// - an [`Error`] is kept as it is,
/// - anything else becomes an [`Internal`](twite_core::ErrorKind::Internal)
///   error.
pub async fn handle_error(error: BoxError) -> Error {
    from_box_error(error)
}

fn from_box_error(error: BoxError) -> Error {
    let error = match error.downcast::<Error>() {
        Ok(error) => return *error,
        Err(error) => error,
    };

    if error.is::<Elapsed>() {
        Error::timeout("The request did not finish in time.").with_source(error)
    } else if error.is::<Overloaded>() {
        Error::overloaded("The service is overloaded.").with_source(error)
    } else {
        Error::internal(error)
    }
}

/// Responds to a panic in a handler with an
/// [`Internal`](twite_core::ErrorKind::Internal) error. The panic message is
/// logged, never sent to the client.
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
