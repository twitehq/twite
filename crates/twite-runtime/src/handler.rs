//! Handlers that answer requests no route handles with an [`Error`].
//!
//! [`Router`](crate::Router) installs both. They are public for plain axum
//! routers:
//!
//! ```
//! use axum::routing::get;
//! use twite_runtime::handler;
//!
//! let app: axum::Router = axum::Router::new()
//!     .route("/", get(|| async { "hello" }))
//!     .fallback(handler::not_found)
//!     .method_not_allowed_fallback(handler::method_not_allowed);
//! ```

use axum::http::{Method, Uri};
use twite_core::{Error, ErrorKind};

/// The code of [`not_found`]'s errors, for paths that match no route.
///
/// It tells an unknown route apart from a handler's own
/// [`NotFound`](ErrorKind::NotFound).
pub const ROUTE_NOT_FOUND: &str = "route_not_found";

/// Answers requests that match no route.
///
/// The answer is a [`NotFound`](ErrorKind::NotFound) error with the code
/// [`ROUTE_NOT_FOUND`].
pub async fn not_found(method: Method, uri: Uri) -> Error {
    Error::not_found(format!("No route for {method} {}.", uri.path())).with_code(ROUTE_NOT_FOUND)
}

/// Answers requests with a method their route does not accept.
///
/// The answer is a [`MethodNotAllowed`](ErrorKind::MethodNotAllowed) error;
/// axum still adds the `Allow` header.
pub async fn method_not_allowed(method: Method, uri: Uri) -> Error {
    Error::new(
        ErrorKind::MethodNotAllowed,
        format!("{} does not accept {method}.", uri.path()),
    )
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, Uri};
    use twite_core::ErrorKind;

    use super::{ROUTE_NOT_FOUND, method_not_allowed, not_found};

    #[tokio::test]
    async fn not_found_names_the_route() {
        let error = not_found(Method::GET, Uri::from_static("/nope?x=1")).await;

        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert_eq!(error.code(), ROUTE_NOT_FOUND);
        assert_eq!(error.message(), "No route for GET /nope.");
    }

    #[tokio::test]
    async fn method_not_allowed_names_the_method() {
        let error = method_not_allowed(Method::DELETE, Uri::from_static("/hello")).await;

        assert_eq!(error.kind(), ErrorKind::MethodNotAllowed);
        assert_eq!(error.message(), "/hello does not accept DELETE.");
    }
}
