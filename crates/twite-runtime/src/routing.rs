//! [`Router`]: twite's endpoints, with an escape hatch to axum.

use std::convert::Infallible;

use axum::extract::Request;
use axum::handler::Handler;
use axum::response::IntoResponse;
use axum::routing::{Route, post};
use tower::{Layer, Service};

use crate::handler;

/// The endpoints of a twite service.
///
/// An endpoint is a path and a handler that answers `POST` requests to it:
/// an `async fn` taking extractors, or a [`batch`](crate::batch::batch) or
/// task wrapping one. Other methods on that path get a
/// [`MethodNotAllowed`](twite_core::ErrorKind::MethodNotAllowed) error, and
/// paths with no endpoint a [`NotFound`](twite_core::ErrorKind::NotFound)
/// error.
///
/// ```
/// use std::sync::Arc;
///
/// use axum::Json;
/// use axum::extract::State;
/// use twite_runtime::Router;
///
/// struct Model;
///
/// async fn classify(
///     State(model): State<Arc<Model>>,
///     Json(text): Json<String>,
/// ) -> Json<bool> {
///     Json(text.contains('!'))
/// }
///
/// let app: Router = Router::new()
///     .route("/classify", classify)
///     .with_state(Arc::new(Model));
/// ```
///
/// # Escape hatch
///
/// Anything else axum can do, such as a `GET` route, a websocket or static
/// files, goes in an [`axum::Router`] merged or nested in; and a twite
/// router converts into an axum one, for `axum::serve` or other tooling:
///
/// ```
/// use axum::routing::get;
/// use twite_runtime::Router;
///
/// let admin: axum::Router =
///     axum::Router::new().route("/version", get(|| async { "1.0" }));
///
/// let app = Router::new()
///     .route("/echo", |body: String| async move { body })
///     .merge(admin);
///
/// let app: axum::Router = app.into();
/// ```
///
/// `route` takes handlers, not axum's method routers, so routing by method
/// goes through the escape hatch:
///
/// ```compile_fail,E0277
/// use axum::routing::get;
/// use twite_runtime::Router;
///
/// let app: Router = Router::new().route("/version", get(|| async { "1.0" }));
/// ```
#[derive(Debug)]
#[must_use]
pub struct Router<S = ()> {
    inner: axum::Router<S>,
}

impl<S> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    /// Creates a router with no endpoints.
    pub fn new() -> Self {
        Self {
            inner: axum::Router::new().fallback(handler::not_found),
        }
    }

    /// Adds an endpoint: `handler` answers `POST` requests to `path`.
    ///
    /// # Panics
    ///
    /// As in axum, if `path` is invalid or already has an endpoint.
    pub fn route<H, T>(self, path: &str, handler: H) -> Self
    where
        H: Handler<T, S>,
        T: Endpoint + 'static,
    {
        self.map(|router| router.route(path, post(handler)))
    }

    /// Adds the endpoints, and the escape-hatch routes, of another router,
    /// twite's or axum's. This router's handling of unknown paths is kept.
    ///
    /// # Panics
    ///
    /// As in axum, if both routers have a route at the same path.
    pub fn merge(self, other: impl Into<axum::Router<S>>) -> Self {
        let other = other.into().reset_fallback();
        self.map(|router| router.merge(other))
    }

    /// Adds another router, twite's or axum's, under a path prefix.
    ///
    /// # Panics
    ///
    /// As in axum, if `path` is invalid or conflicts with another route.
    pub fn nest(self, path: &str, router: impl Into<axum::Router<S>>) -> Self {
        let nested = router.into();
        self.map(|router| router.nest(path, nested))
    }

    /// Adds a tower layer around every endpoint, and around the errors for
    /// unknown paths and methods.
    pub fn layer<L>(self, layer: L) -> Self
    where
        L: Layer<Route> + Clone + Send + Sync + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
    {
        Self {
            inner: self.inner.layer(layer),
        }
    }

    /// Provides the state for the handlers, such as a model.
    pub fn with_state<S2>(self, state: S) -> Router<S2> {
        Router {
            inner: self.inner.with_state(state),
        }
    }

    /// Changes the axum router, then gives every route without its own
    /// fallback [`handler::method_not_allowed`] for the methods it does not
    /// accept. axum applies that only to the routes that exist when it is
    /// set, so it is set again after each change.
    fn map(self, change: impl FnOnce(axum::Router<S>) -> axum::Router<S>) -> Self {
        Self {
            inner: change(self.inner).method_not_allowed_fallback(handler::method_not_allowed),
        }
    }
}

impl<S> Default for Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

/// An axum router as a twite one: unknown paths get twite's
/// [`handler::not_found`], replacing the axum router's fallback.
impl<S> From<axum::Router<S>> for Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    fn from(router: axum::Router<S>) -> Self {
        Self {
            inner: router
                .fallback(handler::not_found)
                .method_not_allowed_fallback(handler::method_not_allowed),
        }
    }
}

impl<S> From<Router<S>> for axum::Router<S> {
    fn from(router: Router<S>) -> Self {
        router.inner
    }
}

/// The marker of a handler that can be an endpoint: a function taking
/// extractors, or a handler wrapping one. axum's method routers are handlers
/// too but are not endpoints; route by method with an [`axum::Router`] in
/// [`Router::merge`].
#[diagnostic::on_unimplemented(
    message = "this handler cannot be an endpoint",
    label = "an endpoint is a handler function, not a method router",
    note = "endpoints answer POST; for other methods, merge an `axum::Router` with `Router::merge`"
)]
pub trait Endpoint: sealed::Sealed {}

mod sealed {
    pub trait Sealed {}
}

impl sealed::Sealed for ((),) {}
impl Endpoint for ((),) {}

/// Implements [`Endpoint`] for the markers of axum's function handlers,
/// `(M, T1, …, Tn)` for 1 to 16 arguments.
macro_rules! endpoint_markers {
    ($($ty:ident),*) => {
        impl<M, $($ty,)*> sealed::Sealed for (M, $($ty,)*) {}
        impl<M, $($ty,)*> Endpoint for (M, $($ty,)*) {}
    };
}

endpoint_markers!(T1);
endpoint_markers!(T1, T2);
endpoint_markers!(T1, T2, T3);
endpoint_markers!(T1, T2, T3, T4);
endpoint_markers!(T1, T2, T3, T4, T5);
endpoint_markers!(T1, T2, T3, T4, T5, T6);
endpoint_markers!(T1, T2, T3, T4, T5, T6, T7);
endpoint_markers!(T1, T2, T3, T4, T5, T6, T7, T8);
endpoint_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9);
endpoint_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10);
endpoint_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11);
endpoint_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12);
endpoint_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13);
endpoint_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14);
endpoint_markers!(
    T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14, T15
);
endpoint_markers!(
    T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14, T15, T16
);

#[cfg(test)]
mod tests {
    use axum::extract::State;
    use axum::http::header::ALLOW;
    use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
    use axum::routing::get;
    use serde_json::Value;

    use super::Router;
    use crate::testing::{request, send};

    async fn call(
        router: impl Into<axum::Router>,
        method: Method,
        path: &str,
    ) -> (StatusCode, HeaderMap, Value) {
        let reply = send(&router.into(), request(method, path, None)).await;
        (reply.status, reply.headers, reply.body)
    }

    fn hello() -> Router {
        Router::new().route("/hello", || async { "hello" })
    }

    #[tokio::test]
    async fn endpoints_answer_post() {
        let (status, _, body) = call(hello(), Method::POST, "/hello").await;

        assert_eq!((status, body), (StatusCode::OK, Value::from("hello")));
    }

    #[tokio::test]
    async fn other_methods_and_paths_are_twite_errors() {
        let (status, headers, body) = call(hello(), Method::GET, "/hello").await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(body["kind"], "method_not_allowed");
        assert_eq!(headers[ALLOW], "POST");

        let (status, _, body) = call(hello(), Method::POST, "/nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "route_not_found");
    }

    #[tokio::test]
    async fn merged_axum_routes_keep_their_methods_and_twite_errors() {
        let admin: axum::Router = axum::Router::new()
            .route("/version", get(|| async { "1.0" }))
            .fallback(|| async { StatusCode::IM_A_TEAPOT });
        let app = || hello().merge(admin.clone());

        assert_eq!(call(app(), Method::GET, "/version").await.0, StatusCode::OK);
        assert_eq!(call(app(), Method::POST, "/hello").await.0, StatusCode::OK);
        // The axum router's fallback gives way to twite's.
        let (status, _, body) = call(app(), Method::GET, "/nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "route_not_found");
        let (status, _, body) = call(app(), Method::DELETE, "/version").await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(body["kind"], "method_not_allowed");
    }

    #[tokio::test]
    async fn twite_routers_merge_and_nest() {
        let other = Router::new().route("/other", || async { "other" });

        assert_eq!(
            call(hello().merge(other), Method::POST, "/other").await.0,
            StatusCode::OK
        );
        let nested = Router::new().nest("/api", hello());
        assert_eq!(
            call(nested, Method::POST, "/api/hello").await.0,
            StatusCode::OK
        );
        let (status, _, body) = call(
            Router::new().nest("/api", hello()),
            Method::POST,
            "/api/nope",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "route_not_found");
    }

    #[tokio::test]
    async fn axum_routers_convert_with_twite_errors() {
        let legacy = axum::Router::new()
            .route("/old", get(|| async { "old" }))
            .fallback(|| async { StatusCode::IM_A_TEAPOT });

        let (status, _, body) = call(Router::from(legacy), Method::GET, "/x").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "route_not_found");
    }

    #[tokio::test]
    async fn layers_wrap_endpoints_and_errors() {
        let router = hello().layer(tower::util::MapResponseLayer::new(
            |mut response: axum::response::Response| {
                response
                    .headers_mut()
                    .insert("x-layer", HeaderValue::from_static("yes"));
                response
            },
        ));

        for (method, path) in [
            (Method::POST, "/hello"),
            (Method::GET, "/hello"),
            (Method::POST, "/nope"),
        ] {
            let (_, headers, _) = call(router.inner.clone(), method, path).await;
            assert_eq!(headers["x-layer"], "yes", "{path}");
        }
    }

    #[tokio::test]
    async fn state_reaches_the_handlers() {
        let router: Router = Router::new()
            .route(
                "/name",
                |State(name): State<&'static str>| async move { name },
            )
            .with_state("twite");

        let (status, _, body) = call(router, Method::POST, "/name").await;
        assert_eq!((status, body), (StatusCode::OK, Value::from("twite")));
    }
}
