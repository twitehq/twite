//! Middleware: the usual [`Layers`], and middleware failures as errors.
//!
//! ```
//! use twite_runtime::Router;
//! use twite_runtime::extract::Text;
//! use twite_runtime::middleware::Layers;
//!
//! let app: Router = Router::new()
//!     .route("/hello", || async { Text::from("hello") })
//!     .layer(Layers::new());
//! ```
//!
//! | Failure | Plug in |
//! |---|---|
//! | A middleware fails, such as a timeout or load shedding | [`handle_error`] with axum's `HandleErrorLayer` |
//! | A handler panics | [`CatchPanicLayer`] |
//!
//! They work in plain axum routers too:
//!
//! ```
//! use std::time::Duration;
//!
//! use axum::error_handling::HandleErrorLayer;
//! use axum::routing::get;
//! use tower::ServiceBuilder;
//! use twite_runtime::middleware::{self, CatchPanicLayer};
//!
//! let app: axum::Router = axum::Router::new()
//!     .route("/", get(|| async { "hello" }))
//!     .layer(
//!         ServiceBuilder::new()
//!             .layer(CatchPanicLayer::new())
//!             .layer(HandleErrorLayer::new(middleware::handle_error))
//!             .timeout(Duration::from_secs(60)),
//!     );
//! ```
//!
//! [`Error`]: twite_core::Error

mod layers;
mod panic;

use axum::BoxError;
use tower::load_shed::error::Overloaded;
use tower::timeout::error::Elapsed;
use twite_core::Error;

pub use self::layers::Layers;
pub use self::panic::{CatchPanic, CatchPanicLayer};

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

#[cfg(test)]
mod tests {
    use tower::load_shed::error::Overloaded;
    use tower::timeout::error::Elapsed;
    use twite_core::{Error, ErrorKind};

    use super::from_box_error;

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
}
