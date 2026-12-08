//! [`Router`]: twite's endpoints, with an escape hatch to axum.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::fmt;
use std::sync::Arc;

use axum::Extension;
use axum::extract::Request;
use axum::response::IntoResponse;
use axum::routing::Route;
use tokio::sync::Semaphore;
use tower::{Layer, Service, ServiceExt as _};

use crate::config::{Config, ConfigError, RouterConfig, ServerConfig};
use crate::endpoint::{self, Defaults, EndpointRoutes, IntoEndpoint, Limits, ServerLimits};
use crate::handler;
use crate::task::Tasks;

/// The endpoints of a twite service, and the application they make.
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
/// router converts into an axum one, the whole application, for
/// `axum::serve` or other tooling:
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
#[must_use]
pub struct Router<S = ()> {
    inner: axum::Router<S>,
    /// The paths of the endpoints, which enforce their own limits.
    endpoints: BTreeSet<String>,
    /// The paths of every route twite added, endpoints and the routes that
    /// come with them, to check the configuration's.
    paths: BTreeSet<String>,
    /// Whether the router has routes from an axum router, whose paths are
    /// not known.
    opaque: bool,
    /// The paths of the routes outside the application's limits: the health
    /// probes and metrics.
    unlimited: BTreeSet<String>,
    /// The application's settings, which only the outermost router has.
    app: AppSettings,
}

/// The settings of the application a router is the outermost router of: see
/// [`Router::tasks`], [`Router::limits`] and [`Router::config`].
#[derive(Clone, Default)]
pub(crate) struct AppSettings {
    pub(crate) tasks: Option<Tasks>,
    pub(crate) limits: Option<Limits>,
    pub(crate) config: Option<Arc<RouterConfig>>,
}

impl AppSettings {
    fn is_set(&self) -> bool {
        self.tasks.is_some() || self.limits.is_some() || self.config.is_some()
    }
}

impl<S> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    /// Creates a router with no endpoints.
    pub fn new() -> Self {
        Self {
            inner: axum::Router::new().fallback(handler::not_found),
            endpoints: BTreeSet::new(),
            paths: BTreeSet::new(),
            opaque: false,
            unlimited: BTreeSet::new(),
            app: AppSettings::default(),
        }
    }

    /// Sets the [`Tasks`] that [task endpoints](crate::task) run, kept in
    /// memory unless set. An application setting: see [`merge`](Self::merge).
    pub fn tasks(mut self, tasks: Tasks) -> Self {
        self.app.tasks = Some(tasks);
        self
    }

    /// Sets the application's [`Limits`]: the defaults of every endpoint, and
    /// a concurrency limit shared by them all. An endpoint's own limits, and
    /// the configuration's `[server]` and `[routes]` sections, take
    /// precedence. An application setting: see [`merge`](Self::merge).
    ///
    /// Without it, requests time out after 60 seconds, bodies are limited to
    /// 2 MiB, and there is no concurrency limit. Health probes and metrics are
    /// outside the concurrency limit.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.app.limits = Some(limits);
        self
    }

    /// Applies a [`Config`]'s `[server]` limits, which replace the defaults
    /// of 60 seconds and 2 MiB and set a concurrency limit, and its
    /// `[routes]` and `[batch]` settings, which override the ones in code; see
    /// [`config`](crate::config). An application setting: see
    /// [`merge`](Self::merge).
    ///
    /// Converting the router panics if `[routes]` names a path that has no
    /// endpoint.
    ///
    /// # Errors
    ///
    /// If one of the sections is invalid.
    pub fn config(mut self, config: &Config) -> Result<Self, ConfigError> {
        self.app.config = Some(Arc::new(RouterConfig::read(config)?));
        Ok(self)
    }

    /// Adds an endpoint, a handler function or an
    /// [`Endpoint`](crate::endpoint::Endpoint): it answers `POST` requests to
    /// `path`, within its limits, and brings the routes that come with it,
    /// such as a [task](crate::task)'s.
    ///
    /// # Panics
    ///
    /// As in axum, if `path` is invalid or already has an endpoint.
    pub fn route<E, M>(mut self, path: &str, endpoint: E) -> Self
    where
        E: IntoEndpoint<M, S>,
    {
        let EndpointRoutes {
            handler,
            limits,
            extra,
        } = endpoint.into_routes(path);
        let handler = endpoint::limits_layer(handler, limits);
        self.endpoints.insert(path.to_owned());
        self.paths.insert(path.to_owned());
        if let Some((paths, _)) = &extra {
            self.paths.extend(paths.iter().cloned());
        }
        self.map(|router| {
            let router = router.route(path, handler);
            match extra {
                Some((_, extra)) => router.merge(extra),
                None => router,
            }
        })
    }

    /// Adds the endpoints and the escape-hatch routes of another router,
    /// twite's or axum's. This router's handling of
    /// unknown paths is kept.
    ///
    /// # Panics
    ///
    /// As in axum, if both routers have a route at the same path; and if the
    /// other router has application settings, [`tasks`](Self::tasks),
    /// [`limits`](Self::limits) or [`config`](Self::config), which belong to
    /// the outermost router.
    pub fn merge(mut self, other: impl Into<Self>) -> Self {
        let other = other.into();
        assert!(
            !other.app.is_set(),
            "a merged router has application settings: set tasks, limits and config on the \
             outermost router"
        );
        self.endpoints.extend(other.endpoints);
        self.paths.extend(other.paths);
        self.unlimited.extend(other.unlimited);
        self.opaque |= other.opaque;
        let routes = other.inner.reset_fallback();
        self.map(|router| router.merge(routes))
    }

    /// Adds another router, twite's or axum's, under a path prefix.
    ///
    /// # Panics
    ///
    /// As in axum, if `path` is invalid or conflicts with another route; and,
    /// as [`merge`](Self::merge), if the other router has application
    /// settings.
    pub fn nest(mut self, path: &str, router: impl Into<Self>) -> Self {
        let nested = router.into();
        assert!(
            !nested.app.is_set(),
            "a nested router has application settings: set tasks, limits and config on the \
             outermost router"
        );
        self.unlimited.extend(
            nested
                .unlimited
                .iter()
                .map(|inner| nested_path(path, inner)),
        );
        self.endpoints.extend(
            nested
                .endpoints
                .iter()
                .map(|inner| nested_path(path, inner)),
        );
        self.paths
            .extend(nested.paths.iter().map(|inner| nested_path(path, inner)));
        self.opaque |= nested.opaque;
        let inner = nested.inner;
        self.map(|router| router.nest(path, inner))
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
            ..self
        }
    }

    /// Provides the state for the handlers, such as its models.
    pub fn with_state<S2>(self, state: S) -> Router<S2> {
        Router {
            inner: self.inner.with_state(state),
            endpoints: self.endpoints,
            paths: self.paths,
            opaque: self.opaque,
            unlimited: self.unlimited,
            app: self.app,
        }
    }

    /// Changes the axum router, then gives every route without its own
    /// fallback [`handler::method_not_allowed`] for the methods it does not
    /// accept. axum applies that only to the routes that exist when it is
    /// set, so it is set again after each change.
    fn map(self, change: impl FnOnce(axum::Router<S>) -> axum::Router<S>) -> Self {
        Self {
            inner: change(self.inner).method_not_allowed_fallback(handler::method_not_allowed),
            ..self
        }
    }
}

/// The path of a route at `inner` in a router nested at `prefix`, as axum
/// matches it.
fn nested_path(prefix: &str, inner: &str) -> String {
    if prefix.ends_with('/') {
        format!("{prefix}{}", inner.trim_start_matches('/'))
    } else if inner == "/" {
        prefix.to_owned()
    } else {
        format!("{prefix}{inner}")
    }
}

impl Router {
    /// Builds the application: the router's routes with the application's
    /// limits, [`Tasks`] and configuration.
    ///
    /// # Panics
    ///
    /// If the configuration has a `[routes."/path"]` section for a path that
    /// has no endpoint.
    fn build(self) -> axum::Router {
        let unknown = self.unknown_configured_routes();
        assert!(
            unknown.is_empty(),
            "invalid configuration: [routes] names paths that have no endpoint: {unknown:?}"
        );
        let (inner, endpoints, unlimited, app) = self.into_parts();
        let tasks = app.tasks.unwrap_or_default();

        // Endpoints enforce their own limits, with these where they set none;
        // the application enforces these on its other routes, and its
        // concurrency limit on all but the health probes and metrics.
        // The configuration's `[server]` settings replace the code's limits,
        // which replace the built-in defaults.
        let code = app.limits.unwrap_or_default();
        let server = app.config.as_ref().map(|config| &config.server);
        let defaults = Defaults {
            timeout: server
                .and_then(|server| server.timeout)
                .or(code.timeout)
                .unwrap_or(ServerConfig::DEFAULT_TIMEOUT),
            max_body_size: server
                .and_then(|server| server.max_body_size)
                .or(code.max_body_size)
                .unwrap_or(ServerConfig::DEFAULT_MAX_BODY_SIZE),
        };
        let concurrency = server
            .and_then(|server| server.max_concurrency)
            .or(code.max_concurrency)
            .map(|max| Arc::new(Semaphore::new(max.get())));
        let limits = Arc::new(ServerLimits {
            endpoints,
            unlimited,
            defaults,
            concurrency,
        });

        let router = inner
            .layer(axum::middleware::from_fn_with_state(
                limits,
                endpoint::enforce_defaults,
            ))
            .layer(Extension(tasks.clone()))
            .layer(Extension(defaults));
        // Batch endpoints and endpoint limits read their settings from it.
        let router = match app.config {
            Some(config) => router.layer(Extension(config)),
            None => router,
        };

        // Tasks send requests through the application to run tasks again, so
        // they hold it, weakly, as it holds them.
        let router = Arc::new(router);
        tasks.set_router(Arc::downgrade(&router));
        tasks.recover_in_background();
        axum::Router::new().fallback_service(tower::service_fn(move |request: Request| {
            (*router).clone().oneshot(request)
        }))
    }

    /// Whether `path` is a route of this router, or may be one of the routes
    /// from an axum router.
    pub(crate) fn may_have_route(&self, path: &str) -> bool {
        self.opaque || self.paths.contains(path)
    }

    /// The paths the configuration's `[routes]` names that have no route.
    pub(crate) fn unknown_configured_routes(&self) -> Vec<&str> {
        self.app.config.as_ref().map_or_else(Vec::new, |config| {
            config
                .routes
                .keys()
                .map(String::as_str)
                .filter(|path| !self.may_have_route(path))
                .collect()
        })
    }

    /// The router's parts: its routes, its endpoints' paths, the paths
    /// outside the application's limits, and its application settings.
    fn into_parts(
        self,
    ) -> (
        axum::Router,
        BTreeSet<String>,
        BTreeSet<String>,
        AppSettings,
    ) {
        (self.inner, self.endpoints, self.unlimited, self.app)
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

impl<S> fmt::Debug for Router<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Router")
            .field("inner", &self.inner)
            .field("endpoints", &self.endpoints)
            .field("unlimited", &self.unlimited)
            .finish_non_exhaustive()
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
            endpoints: BTreeSet::new(),
            paths: BTreeSet::new(),
            opaque: true,
            unlimited: BTreeSet::new(),
            app: AppSettings::default(),
        }
    }
}

impl<S> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    /// A router of routes at `paths` outside the application's limits, such
    /// as the health probes and `/metrics`.
    pub(crate) fn unlimited<'a>(
        inner: axum::Router<S>,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let paths: BTreeSet<String> = paths.into_iter().map(str::to_owned).collect();
        let mut router = Self::from(inner);
        router.opaque = false;
        router.paths.clone_from(&paths);
        router.unlimited = paths;
        router
    }
}

/// The whole application: the router's routes, its endpoints' limits, the
/// [`Tasks`] and its configuration, with the
/// application's limits on the routes that are not endpoints. Layers are only
/// the ones added to the router, such as
/// [`middleware::Layers`](crate::middleware::Layers).
///
/// # Panics
///
/// If the router's [`config`](Router::config) has a `[routes."/path"]`
/// section for a path that has no endpoint.
impl From<Router> for axum::Router {
    fn from(router: Router) -> Self {
        router.build()
    }
}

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

    #[test]
    fn nested_paths_join_as_axum_joins_them() {
        use super::nested_path;

        assert_eq!(nested_path("/api", "/echo"), "/api/echo");
        assert_eq!(nested_path("/api", "/"), "/api");
        assert_eq!(nested_path("/api/", "/echo"), "/api/echo");
        assert_eq!(nested_path("/api/", "/"), "/api/");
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

    /// The application a router converts into.
    mod application {
        use std::sync::Arc;
        use std::time::Duration;

        use axum::extract::State;
        use axum::http::{Method, StatusCode};
        use serde_json::Value;
        use tokio::sync::Notify;

        use crate::endpoint::Limits;
        use crate::health::{LIVEZ, NOT_LIVE, NOT_READY, Probes, READYZ};
        use crate::testing::{request, send, server};

        async fn echo(body: String) -> String {
            body
        }
        use crate::{Router, middleware};

        /// Calls the app: `POST` for endpoints, `GET` for the health checks.
        async fn call(app: &axum::Router, path: &str) -> (StatusCode, Value) {
            let method = if path == LIVEZ || path == READYZ {
                Method::GET
            } else {
                Method::POST
            };
            let reply = send(app, request(method, path, None)).await;
            (reply.status, reply.body)
        }

        fn routes() -> Router {
            Router::new()
                .route("/hello", || async { "hello" })
                .route("/slow", || async {
                    tokio::time::sleep(Duration::from_secs(120)).await;
                    "late"
                })
                .route("/panic", || async {
                    panic!("secret");
                    #[expect(unreachable_code, reason = "the handler needs a return type")]
                    ""
                })
        }

        #[tokio::test]
        async fn serves_endpoints_and_health_checks() {
            let app = axum::Router::from(routes().merge(Probes::new().routes()));

            assert_eq!(call(&app, "/hello").await.0, StatusCode::OK);
            assert_eq!(call(&app, LIVEZ).await.0, StatusCode::OK);
            assert_eq!(call(&app, READYZ).await.0, StatusCode::OK);
            assert_eq!(call(&app, "/nope").await.1["code"], "route_not_found");

            let without = axum::Router::from(routes());
            assert_eq!(call(&without, LIVEZ).await.0, StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn the_probes_watch_model_handles() {
            struct Embedder;

            let handle = crate::extract::ModelHandle::<Embedder>::pending();
            let probes = Probes::new()
                .readiness(handle.clone())
                .liveness(handle.clone());
            let app = axum::Router::from(Router::new().merge(probes.routes()));

            let (status, body) = call(&app, READYZ).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["code"], NOT_READY);
            assert!(
                body["message"].as_str().unwrap().contains("Embedder"),
                "{body}"
            );
            assert_eq!(call(&app, LIVEZ).await.0, StatusCode::OK);

            handle.set(Embedder).ok().unwrap();
            assert_eq!(call(&app, READYZ).await.0, StatusCode::OK);

            let failed = crate::extract::ModelHandle::load(async {
                Err::<Embedder, _>(twite_core::Error::internal("no weights"))
            });
            while !failed.is_failed() {
                tokio::task::yield_now().await;
            }
            let app =
                axum::Router::from(Router::new().merge(Probes::new().liveness(failed).routes()));
            let (status, body) = call(&app, LIVEZ).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["code"], NOT_LIVE);
        }

        #[tokio::test(start_paused = true)]
        async fn times_out_with_the_default_timeout_or_the_configured_one() {
            let (status, body) = call(&axum::Router::from(routes()), "/slow").await;
            assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(body["kind"], "timeout");

            let app = axum::Router::from(routes().config(&server("timeout = \"1s\"")).unwrap());
            let started = tokio::time::Instant::now();
            assert_eq!(call(&app, "/slow").await.0, StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(started.elapsed(), Duration::from_secs(1));
        }

        #[tokio::test]
        async fn the_usual_layers_answer_panics_with_internal_errors() {
            let app = axum::Router::from(routes().layer(middleware::Layers::new()));
            let (status, body) = call(&app, "/panic").await;

            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body["kind"], "internal");
            assert!(!body.to_string().contains("secret"));
        }

        #[tokio::test]
        async fn sheds_load_over_the_limit_across_endpoints_but_not_health_checks() {
            let release = Arc::new(Notify::new());
            let busy = Router::new()
                .route("/busy", |State(release): State<Arc<Notify>>| async move {
                    release.notified().await;
                    "done"
                })
                .route("/hello", || async { "hello" })
                .with_state(Arc::clone(&release))
                .merge(Probes::new().routes())
                .config(&server("max_concurrency = 1"))
                .unwrap();
            let app = axum::Router::from(busy);

            let first = tokio::spawn({
                let app = app.clone();
                async move { call(&app, "/busy").await.0 }
            });
            tokio::task::yield_now().await;

            // A different endpoint: the limit is shared, not per endpoint.
            let (status, body) = call(&app, "/hello").await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["kind"], "overloaded");
            assert_eq!(call(&app, LIVEZ).await.0, StatusCode::OK);

            release.notify_one();
            assert_eq!(first.await.unwrap(), StatusCode::OK);
            assert_eq!(call(&app, "/hello").await.0, StatusCode::OK);
        }

        #[tokio::test]
        async fn bodies_over_the_limit_are_rejected() {
            let echo =
                |crate::extract::Json(text): crate::extract::Json<String>| async move { text };
            let body = format!("\"{}\"", "a".repeat(100));

            let small = axum::Router::from(
                Router::new()
                    .route("/echo", echo)
                    .config(&server("max_body_size = 64"))
                    .unwrap(),
            );
            let reply = send(&small, request(Method::POST, "/echo", Some(&body))).await;
            assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(reply.body["kind"], "payload_too_large");

            let default = axum::Router::from(Router::new().route("/echo", echo));
            let reply = send(&default, request(Method::POST, "/echo", Some(&body))).await;
            assert_eq!(reply.status, StatusCode::OK);
        }

        #[tokio::test(start_paused = true)]
        async fn the_applications_limits_are_set_in_code() {
            let limits = Limits::new()
                .timeout(Duration::from_secs(5))
                .max_body_size(16);
            let app = axum::Router::from(routes().route("/echo", echo).limits(limits));

            let started = tokio::time::Instant::now();
            assert_eq!(call(&app, "/slow").await.0, StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(started.elapsed(), Duration::from_secs(5));
            let reply = send(&app, request(Method::POST, "/echo", Some(&"a".repeat(32)))).await;
            assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        }

        #[tokio::test(start_paused = true)]
        async fn the_configuration_replaces_the_codes_limits_one_by_one() {
            let limits = Limits::new()
                .timeout(Duration::from_secs(5))
                .max_body_size(16);
            // `[server]` sets the timeout only: the body size stays the code's.
            let app = axum::Router::from(
                routes()
                    .route("/echo", echo)
                    .limits(limits)
                    .config(&server("timeout = \"200s\""))
                    .unwrap(),
            );

            assert_eq!(call(&app, "/slow").await.0, StatusCode::OK);
            let reply = send(&app, request(Method::POST, "/echo", Some(&"a".repeat(32)))).await;
            assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        }

        #[tokio::test(start_paused = true)]
        async fn an_endpoints_own_limits_beat_the_applications() {
            use crate::endpoint::EndpointExt as _;

            async fn slow() -> &'static str {
                tokio::time::sleep(Duration::from_secs(120)).await;
                "late"
            }

            let app = axum::Router::from(
                Router::new()
                    .route("/slow", slow.timeout(Duration::from_secs(300)))
                    .route(
                        "/shared",
                        slow.limits(Limits::new().timeout(Duration::from_secs(1))),
                    )
                    .limits(Limits::new().timeout(Duration::from_secs(5))),
            );

            assert_eq!(call(&app, "/slow").await.0, StatusCode::OK);
            let started = tokio::time::Instant::now();
            assert_eq!(call(&app, "/shared").await.0, StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(started.elapsed(), Duration::from_secs(1));
        }

        #[test]
        #[should_panic(expected = "a merged router has application settings")]
        fn application_limits_belong_to_the_outermost_router() {
            let _ = Router::<()>::new().merge(Router::new().limits(Limits::new()));
        }

        #[test]
        #[should_panic(expected = "a merged router has application settings")]
        fn application_settings_belong_to_the_outermost_router() {
            let _ = Router::<()>::new().merge(Router::new().tasks(crate::task::Tasks::new()));
        }
    }
}
