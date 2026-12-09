//! Handlers: endpoints, and the fallbacks for unrouted requests.
//!
//!
//! An endpoint's handler is an async function taking twite's
//! [extractors](crate::extract), the body last, and answering one of twite's
//! [replies](crate::response): a [`Handler`]. twite runs it as an axum handler,
//! so a twite router converts into an axum one.
//!
//! [`not_found`] and [`method_not_allowed`] answer requests no route handles
//! with an [`Error`]. [`Router`](crate::Router) installs both; they are public
//! for plain axum routers:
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

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;

use axum::extract::Request;
use axum::http::{Method, Uri};
use axum::response::{IntoResponse as _, Response};
use twite_core::Error;

use crate::extract::{FromRequest, FromRequestParts};
use crate::response::IntoResponse;
use crate::sealed::{SealedHandler, Spec};

/// An endpoint's handler: an async function of extractors and a reply.
///
/// It takes twite's extractors, at most one body and that one last.
///
/// Implemented for such functions of up to 16 arguments; `T` tells their
/// shapes apart and is inferred. Sealed.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an endpoint's handler",
    label = "a handler is an async function taking twite's extractors and answering a reply",
    note = "its arguments are twite's extractors, the body last, and its reply `Json`, `Text`, \
            `Binary`, `()`, a stream, or a `Result` of one with an `Error`"
)]
pub trait Handler<T, S>: Clone + Send + Sync + Sized + SealedHandler<T> + 'static {
    /// Answers `request`.
    #[doc(hidden)]
    fn call(self, request: Request, state: S) -> Pin<Box<dyn Future<Output = Response> + Send>>;

    /// Its spec: what its extractors read, what it answers, and the models
    /// it uses.
    #[doc(hidden)]
    fn describe(spec: &mut Spec<'_>);
}

/// A twite handler as an axum one.
pub(crate) struct AxumHandler<H, T> {
    handler: H,
    shape: PhantomData<fn() -> T>,
}

impl<H, T> AxumHandler<H, T> {
    pub(crate) fn new(handler: H) -> Self {
        Self {
            handler,
            shape: PhantomData,
        }
    }
}

impl<H: Clone, T> Clone for AxumHandler<H, T> {
    fn clone(&self) -> Self {
        Self::new(self.handler.clone())
    }
}

impl<H, T, S> axum::handler::Handler<T, S> for AxumHandler<H, T>
where
    H: Handler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    type Future = Pin<Box<dyn Future<Output = Response> + Send>>;

    fn call(self, request: Request, state: S) -> Self::Future {
        self.handler.call(request, state)
    }
}

/// The value of an extraction, or the response to its error.
macro_rules! extracted {
    ($extraction:expr) => {
        match $extraction.await {
            Ok(value) => value,
            Err(error) => return error.into_response(),
        }
    };
}

impl<F, Fut> SealedHandler<((),)> for F where F: FnOnce() -> Fut {}

impl<F, Fut, R, S> Handler<((),), S> for F
where
    F: FnOnce() -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
    R: IntoResponse,
    S: Send + Sync + 'static,
{
    fn call(self, _: Request, _: S) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        Box::pin(async move { self().await.into_response() })
    }

    fn describe(spec: &mut Spec<'_>) {
        R::describe(spec);
    }
}

/// Implements [`Handler`] for functions of head extractors `$parts`, then a
/// body `$body`.
macro_rules! handler {
    (; $body:ident) => {
        impl<F, Fut, M, $body> SealedHandler<(M, $body,)> for F where F: FnOnce($body) -> Fut {}

        #[expect(non_snake_case, reason = "the extractors are named by their types")]
        impl<F, Fut, R, M, S, $body> Handler<(M, $body,), S> for F
        where
            F: FnOnce($body) -> Fut + Clone + Send + Sync + 'static,
            Fut: Future<Output = R> + Send + 'static,
            R: IntoResponse,
            M: 'static,
            S: Send + Sync + 'static,
            $body: FromRequest<S, M> + 'static,
        {
            fn call(self, request: Request, state: S) -> Pin<Box<dyn Future<Output = Response> + Send>> {
                Box::pin(async move {
                    let $body = extracted!($body::from_request(request, &state));
                    self($body).await.into_response()
                })
            }

            fn describe(spec: &mut Spec<'_>) {
                R::describe(spec);
                $body::describe(spec);
            }
        }
    };
    ($($parts:ident),* ; $body:ident) => {
        impl<F, Fut, M, $($parts,)* $body> SealedHandler<(M, $($parts,)* $body,)> for F
        where
            F: FnOnce($($parts,)* $body) -> Fut,
        {
        }

        #[expect(non_snake_case, reason = "the extractors are named by their types")]
        impl<F, Fut, R, M, S, $($parts,)* $body> Handler<(M, $($parts,)* $body,), S> for F
        where
            F: FnOnce($($parts,)* $body) -> Fut + Clone + Send + Sync + 'static,
            Fut: Future<Output = R> + Send + 'static,
            R: IntoResponse,
            M: 'static,
            S: Send + Sync + 'static,
            $($parts: FromRequestParts<S> + 'static,)*
            $body: FromRequest<S, M> + 'static,
        {
            fn call(self, request: Request, state: S) -> Pin<Box<dyn Future<Output = Response> + Send>> {
                Box::pin(async move {
                    let (mut parts, body) = request.into_parts();
                    $(let $parts = extracted!($parts::from_request_parts(&mut parts, &state));)*
                    let request = Request::from_parts(parts, body);
                    let $body = extracted!($body::from_request(request, &state));
                    self($($parts,)* $body).await.into_response()
                })
            }

            fn describe(spec: &mut Spec<'_>) {
                R::describe(spec);
                $($parts::describe(spec);)*
                $body::describe(spec);
            }
        }
    };
}

handler!(; T1);
handler!(T1; T2);
handler!(T1, T2; T3);
handler!(T1, T2, T3; T4);
handler!(T1, T2, T3, T4; T5);
handler!(T1, T2, T3, T4, T5; T6);
handler!(T1, T2, T3, T4, T5, T6; T7);
handler!(T1, T2, T3, T4, T5, T6, T7; T8);
handler!(T1, T2, T3, T4, T5, T6, T7, T8; T9);
handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9; T10);
handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10; T11);
handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11; T12);
handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12; T13);
handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13; T14);
handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14; T15);
handler!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14, T15; T16);

/// The code of [`not_found`]'s errors, for paths that match no route.
///
/// It tells an unknown route apart from a handler's own
/// [`NotFound`](twite_core::ErrorKind::NotFound).
pub const ROUTE_NOT_FOUND: &str = "route_not_found";

/// Answers requests that match no route.
///
/// The answer is a [`NotFound`](twite_core::ErrorKind::NotFound) error with the
/// code [`ROUTE_NOT_FOUND`].
pub async fn not_found(method: Method, uri: Uri) -> Error {
    Error::not_found(format!("No route for {method} {}.", uri.path())).with_code(ROUTE_NOT_FOUND)
}

/// Answers requests with a method their route does not accept.
///
/// The answer is a
/// [`MethodNotAllowed`](twite_core::ErrorKind::MethodNotAllowed) error;
/// axum still adds the `Allow` header.
pub async fn method_not_allowed(method: Method, uri: Uri) -> Error {
    Error::method_not_allowed(format!("{} does not accept {method}.", uri.path()))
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
