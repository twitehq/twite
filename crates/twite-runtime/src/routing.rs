//! [`Router`]: twite's endpoints, with an escape hatch to axum.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::fmt;
use std::sync::{Arc, OnceLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::Request;
use axum::response::IntoResponse;
use axum::routing::Route;
use tokio::sync::Semaphore;
use tower::{Layer, Service, ServiceExt as _};

use crate::config::{ConfigError, LoadedConfig, RouterConfig, ServerConfig};
use crate::endpoint::{self, Defaults, EndpointRoutes, IntoEndpoint, Limits, ServerLimits};
use crate::handler;
use crate::health::{ModelChecks, Probes};
use crate::model::{self, Load, ModelId, Models, Registration};
use crate::openapi::{self, Documented, OpenApi};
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
/// use twite_runtime::Router;
/// use twite_runtime::extract::{Json, State};
///
/// #[derive(Clone)]
/// struct Settings {
///     marker: char,
/// }
///
/// async fn classify(
///     State(settings): State<Settings>,
///     Json(text): Json<String>,
/// ) -> Json<bool> {
///     Json(text.contains(settings.marker))
/// }
///
/// let app: Router = Router::new()
///     .route("/classify", classify)
///     .with_state(Settings { marker: '!' });
/// ```
///
/// Models are registered with [`model`](Self::model), not put in the state.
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
/// use twite_runtime::extract::Text;
///
/// let admin: axum::Router =
///     axum::Router::new().route("/version", get(|| async { "1.0" }));
///
/// let app = Router::new()
///     .route("/echo", |body: Text| async move { body })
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
    /// Whether the router has routes from an axum router, whose paths are
    /// not known.
    opaque: bool,
    /// The paths of the routes outside the application's limits: the health
    /// probes and metrics.
    unlimited: BTreeSet<String>,
    /// The operations of the endpoints and their routes, for the OpenAPI
    /// document.
    operations: Vec<Documented>,
    /// The models the endpoints use, which the application must register.
    used_models: Vec<Used>,
    /// The application's settings, which only the outermost router has.
    app: AppSettings,
}

/// The settings of the application a router is the outermost router of: see
/// [`Router::tasks`], [`Router::limits`], [`Router::config`] and
/// [`Router::openapi`].
#[derive(Clone)]
pub(crate) struct AppSettings {
    pub(crate) tasks: Option<Tasks>,
    pub(crate) limits: Option<Limits>,
    pub(crate) config: Option<Arc<RouterConfig>>,
    /// The configuration itself, which the models load from.
    pub(crate) source: Option<LoadedConfig>,
    /// The document's settings, and where its routes read it once it is
    /// built.
    pub(crate) openapi: Option<(OpenApi, Arc<OnceLock<Bytes>>)>,
    /// The registered models, started when the application is built.
    pub(crate) registrations: Vec<Registration>,
    /// Where the health probes read the models' checks, if served.
    pub(crate) health: Option<ModelChecks>,
    /// The application's models, which building it sets up.
    pub(crate) models: Models,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            tasks: None,
            limits: None,
            config: None,
            source: None,
            openapi: None,
            registrations: Vec::new(),
            health: None,
            models: Models::pending(),
        }
    }
}

impl AppSettings {
    fn is_set(&self) -> bool {
        self.tasks.is_some()
            || self.limits.is_some()
            || self.config.is_some()
            || self.openapi.is_some()
            || !self.registrations.is_empty()
            || self.health.is_some()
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
            opaque: false,
            unlimited: BTreeSet::new(),
            operations: Vec::new(),
            used_models: Vec::new(),
            app: AppSettings::default(),
        }
    }

    /// Registers the model `M`, which handlers reach with
    /// [`Model<M>`](crate::extract::Model): it loads and warms up in the
    /// background when the application is built, from the
    /// [configuration](Self::config); see [models](crate::model). An
    /// application setting: see [`merge`](Self::merge).
    ///
    /// # Panics
    ///
    /// If a model of the same [name](crate::model::ModelConfig::NAME) is
    /// already registered.
    pub fn model<M: Load>(mut self) -> Self {
        let registration = Registration::of::<M>();
        assert!(
            !self
                .app
                .registrations
                .iter()
                .any(|registered| registered.model.name == registration.model.name),
            "a model named `{}` is already registered",
            registration.model.name
        );
        self.app.registrations.push(registration);
        self
    }

    /// Serves the health [`Probes`], which watch every registered model too.
    /// An application setting: see [`merge`](Self::merge).
    ///
    /// Their routes are added now, so layers added after, such as
    /// authentication, apply to them. Like the OpenAPI document and metrics,
    /// they are outside the application's limits.
    ///
    /// # Panics
    ///
    /// If the router already serves probes.
    pub fn health(mut self, probes: Probes) -> Self {
        assert!(
            self.app.health.is_none(),
            "the router already serves health probes"
        );
        let checks = ModelChecks::default();
        self.unlimited.extend(probes.paths().map(str::to_owned));
        let routes = probes.routes(&checks);
        self.app.health = Some(checks);
        self.map(|router| router.merge(routes))
    }

    /// The application's [`Models`], to reload them from code outside of
    /// it, such as a task watching for new weights. Handlers take them as an
    /// extractor. Models are registered with [`model`](Self::model).
    ///
    /// They are this router's, the outermost one, which has the
    /// application's settings, once the application is built.
    #[must_use]
    pub fn models(&self) -> Models {
        self.app.models.clone()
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

    /// Applies a [`LoadedConfig`]'s `[server]` limits, which replace the
    /// defaults of 60 seconds and 2 MiB and set a concurrency limit, and
    /// its `[routes]` and `[batch]` settings, which override the ones in
    /// code; see [`config`](crate::config). An application setting: see
    /// [`merge`](Self::merge).
    ///
    /// The registered [models](crate::model) read their settings from its
    /// `[models.<name>]` sections when the application is built. Converting
    /// the router panics if `[routes]` names a path that has no endpoint, if
    /// `[models]` names a model that is not registered, or if a model's
    /// settings do not read.
    ///
    /// # Errors
    ///
    /// If one of the sections is invalid.
    pub fn config(mut self, config: &LoadedConfig) -> Result<Self, ConfigError> {
        self.app.config = Some(Arc::new(RouterConfig::read(config)?));
        self.app.source = Some(config.clone());
        Ok(self)
    }

    /// Serves the application's [OpenAPI document](crate::openapi), of its
    /// endpoints and their routes, at `/openapi.json`. An application
    /// setting: see [`merge`](Self::merge).
    ///
    /// Its routes are added now, so layers added after, such as
    /// authentication, apply to them; the document is made when the
    /// application is built, of every endpoint by then. Like the health probes
    /// and metrics, they are outside the application's limits.
    ///
    /// # Panics
    ///
    /// If the router already has one. Building the application panics if
    /// two of its routes have one path in the document, which can show only
    /// one: such as `/a/{*rest}` and `/a/{rest}`.
    pub fn openapi(mut self, openapi: OpenApi) -> Self {
        assert!(
            self.app.openapi.is_none(),
            "the router already has an OpenAPI document"
        );
        let document = Arc::new(OnceLock::new());
        let routes = openapi.routes(Arc::clone(&document));
        self.unlimited.extend(openapi.paths().map(str::to_owned));
        self.app.openapi = Some((openapi, document));
        self.map(|router| router.merge(routes))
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
            operation,
            extra,
            extra_operations,
            uses,
            task,
        } = endpoint.into_routes(path);
        self.used_models.extend(uses.into_iter().map(|model| Used {
            path: path.to_owned(),
            model,
            task,
        }));
        let handler = endpoint::limits_layer(handler, limits);
        self.endpoints.insert(path.to_owned());
        self.operations.push(operation.map(openapi::limit_errors));
        self.operations.extend(
            extra_operations
                .into_iter()
                .map(|operation| operation.map(openapi::busy_errors)),
        );
        self.map(|router| {
            let router = router.route(path, handler);
            match extra {
                Some(extra) => router.merge(extra),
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
    /// [`limits`](Self::limits), [`config`](Self::config) or
    /// [`openapi`](Self::openapi), which belong to the outermost router.
    pub fn merge(mut self, other: impl Into<Self>) -> Self {
        let other = other.into();
        assert!(
            !other.app.is_set(),
            "a merged router has application settings: set tasks, limits, config, openapi, models \
             and health on the outermost router"
        );
        self.endpoints.extend(other.endpoints);
        self.operations.extend(other.operations);
        self.used_models.extend(other.used_models);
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
            "a nested router has application settings: set tasks, limits, config, openapi, models \
             and health on the outermost router"
        );
        self.operations.extend(
            nested
                .operations
                .into_iter()
                .map(|operation| operation.nest(path)),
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
        self.used_models
            .extend(nested.used_models.into_iter().map(|used| Used {
                path: nested_path(path, &used.path),
                ..used
            }));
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

    /// Provides the state for the handlers, such as settings or clients.
    pub fn with_state<S2>(self, state: S) -> Router<S2> {
        Router {
            inner: self.inner.with_state(state),
            endpoints: self.endpoints,
            opaque: self.opaque,
            unlimited: self.unlimited,
            operations: self.operations,
            used_models: self.used_models,
            app: self.app,
        }
    }

    /// A router of routes at `paths` outside the application's limits, such
    /// as `/metrics`.
    #[cfg(feature = "prometheus")]
    pub(crate) fn unlimited<'a>(
        inner: axum::Router<S>,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut router = Self::from(inner);
        router.opaque = false;
        router.unlimited = paths.into_iter().map(str::to_owned).collect();
        router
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
pub(crate) fn nested_path(prefix: &str, inner: &str) -> String {
    if prefix.ends_with('/') {
        format!("{prefix}{}", inner.trim_start_matches('/'))
    } else if inner == "/" {
        prefix.to_owned()
    } else {
        format!("{prefix}{inner}")
    }
}

/// A model an endpoint uses.
struct Used {
    /// The endpoint's path.
    path: String,
    model: ModelId,
    /// Whether the endpoint runs tasks, which take the model's instance.
    task: bool,
}

impl Router {
    /// Builds the application: the router's routes with the application's
    /// limits, [`Tasks`] and configuration.
    ///
    /// # Panics
    ///
    /// As the conversion into an axum router.
    fn build(self) -> axum::Router {
        let Self {
            inner,
            endpoints,
            opaque,
            unlimited,
            operations,
            used_models,
            app,
        } = self;
        let mut unregistered: Vec<String> = used_models
            .iter()
            .filter(|used| {
                !app.registrations
                    .iter()
                    .any(|registered| registered.model == used.model)
            })
            .map(|used| format!("`{}` uses `{}`", used.path, used.model.name))
            .collect();
        // A handler may use a model twice, as a batch function and its
        // input can.
        unregistered.dedup();
        assert!(
            unregistered.is_empty(),
            "models no `Router::model` registers: {}",
            unregistered.join(", ")
        );
        // Only endpoints read their `[routes]` settings; an axum router's
        // paths are not known, so they cannot be checked.
        if let Some(config) = app.config.as_ref().filter(|_| !opaque) {
            let unknown: Vec<&str> = config
                .routes
                .keys()
                .map(String::as_str)
                .filter(|path| !endpoints.contains(*path))
                .collect();
            assert!(
                unknown.is_empty(),
                "invalid configuration: [routes] names paths that have no endpoint: {unknown:?}"
            );
        }
        // Endpoints enforce their own limits, with these where they set none;
        // the application enforces these on its other routes, and its
        // concurrency limit on all but the health probes and metrics.
        // The configuration's `[server]` settings replace the code's limits,
        // which replace the built-in defaults.
        let limits = app
            .config
            .as_ref()
            .map(|config| Limits::from_server(&config.server))
            .unwrap_or_default()
            .over(app.limits.unwrap_or_default());
        let defaults = Defaults {
            timeout: limits.timeout.unwrap_or(ServerConfig::DEFAULT_TIMEOUT),
            max_body_size: limits
                .max_body_size
                .unwrap_or(ServerConfig::DEFAULT_MAX_BODY_SIZE),
        };
        let concurrency = limits
            .max_concurrency
            .map(|max| Arc::new(Semaphore::new(max.get())));

        if app.openapi.is_some() {
            openapi::check_paths(&operations);
        }
        // Last, as nothing after can fail: the models start, and the
        // document and the probes' checks are set.
        let tasks = app.tasks.unwrap_or_default();
        let (registry, checks) =
            model::start_all(&app.registrations, &app.source.unwrap_or_default());
        let registry = registry
            .drain_within(defaults.timeout)
            // Only task endpoints': one whose path differs by a trailing `/`
            // shares its key, but not its tasks.
            .with_routes(
                used_models
                    .iter()
                    .filter(|used| used.task)
                    .map(|used| (used.path.as_str(), used.model)),
            );
        app.models.set(&registry);
        if let Some(health) = &app.health {
            // Set only here, once: the router is built once.
            let _ = health.set(checks);
        }
        if let Some((openapi, document)) = &app.openapi {
            // Set only here, once: the router is built once.
            let _ = document.set(openapi.finish(operations));
        }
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
            .layer(Extension(registry))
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
            opaque: true,
            unlimited: BTreeSet::new(),
            operations: Vec::new(),
            used_models: Vec::new(),
            app: AppSettings::default(),
        }
    }
}

/// The whole application: the router's routes, its endpoints' limits, the
/// [`Tasks`] and its configuration, with the
/// application's limits on the routes that are not endpoints. Layers are only
/// the ones added to the router, such as
/// [`middleware::Layers`](crate::middleware::Layers).
///
/// It starts loading the registered [models](crate::model).
///
/// # Panics
///
/// If the router's [`config`](Router::config) has a `[routes."/path"]`
/// section for a path that has no endpoint; if an endpoint uses a model no
/// [`model`](Router::model) registers; and outside a tokio runtime if it
/// registers models.
impl From<Router> for axum::Router {
    fn from(router: Router) -> Self {
        router.build()
    }
}

#[cfg(test)]
mod tests {
    use axum::http::header::ALLOW;
    use axum::http::{HeaderValue, Method, StatusCode};
    use axum::routing::get;
    use serde_json::Value;

    use super::Router;
    use crate::extract::{State, Text};
    use crate::testing::{self, post, request, send};

    fn hello() -> axum::Router {
        Router::new()
            .route("/hello", || async { Text::from("hello") })
            .into()
    }

    #[tokio::test]
    async fn endpoints_answer_post() {
        let reply = post(&hello(), "/hello", "").await;

        assert_eq!(
            (reply.status, reply.body),
            (StatusCode::OK, Value::from("hello"))
        );
    }

    #[tokio::test]
    async fn other_methods_and_paths_are_twite_errors() {
        let reply = testing::get(&hello(), "/hello").await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(reply.body["kind"], "method_not_allowed");
        assert_eq!(reply.headers[ALLOW], "POST");

        let reply = post(&hello(), "/nope", "").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(reply.body["code"], "route_not_found");
    }

    #[tokio::test]
    async fn merged_axum_routes_keep_their_methods_and_twite_errors() {
        let admin: axum::Router = axum::Router::new()
            .route("/version", get(|| async { "1.0" }))
            .fallback(|| async { StatusCode::IM_A_TEAPOT });
        let app = axum::Router::from(
            Router::new()
                .route("/hello", || async { Text::from("hello") })
                .merge(admin),
        );

        assert_eq!(testing::get(&app, "/version").await.status, StatusCode::OK);
        assert_eq!(post(&app, "/hello", "").await.status, StatusCode::OK);
        // The axum router's fallback gives way to twite's.
        let reply = testing::get(&app, "/nope").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(reply.body["code"], "route_not_found");
        let reply = send(&app, request(Method::DELETE, "/version", None)).await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(reply.body["kind"], "method_not_allowed");
    }

    #[tokio::test]
    async fn twite_routers_merge_and_nest() {
        let hello = || Router::new().route("/hello", || async { Text::from("hello") });
        let other = Router::new().route("/other", || async { Text::from("other") });
        let merged = axum::Router::from(hello().merge(other));
        let nested = axum::Router::from(Router::new().nest("/api", hello()));

        assert_eq!(post(&merged, "/other", "").await.status, StatusCode::OK);
        assert_eq!(post(&nested, "/api/hello", "").await.status, StatusCode::OK);
        let reply = post(&nested, "/api/nope", "").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(reply.body["code"], "route_not_found");
    }

    #[tokio::test]
    async fn axum_routers_convert_with_twite_errors() {
        let legacy = axum::Router::new()
            .route("/old", get(|| async { "old" }))
            .fallback(|| async { StatusCode::IM_A_TEAPOT });
        let app = axum::Router::from(Router::from(legacy));

        let reply = testing::get(&app, "/x").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(reply.body["code"], "route_not_found");
    }

    #[tokio::test]
    async fn layers_wrap_endpoints_and_errors() {
        let router = Router::new()
            .route("/hello", || async { Text::from("hello") })
            .layer(tower::util::MapResponseLayer::new(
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
            let reply = send(&router.inner, request(method, path, None)).await;
            assert_eq!(reply.headers["x-layer"], "yes", "{path}");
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
            .route("/name", |State(name): State<&'static str>| async move {
                Text::from(name)
            })
            .with_state("twite");

        let reply = post(&router.into(), "/name", "").await;
        assert_eq!(
            (reply.status, reply.body),
            (StatusCode::OK, Value::from("twite"))
        );
    }

    /// The application a router converts into.
    mod application {
        use std::sync::Arc;
        use std::time::Duration;

        use axum::http::StatusCode;
        use tokio::sync::Notify;

        use crate::config::LoadedConfig;
        use crate::endpoint::Limits;
        use crate::extract::{State, Text};
        use crate::health::{LIVEZ, Probes, READYZ};
        use crate::testing::{get, post, server};
        use crate::{Router, middleware};

        async fn echo(body: Text) -> Text {
            body
        }

        fn routes() -> Router {
            Router::new()
                .route("/hello", || async { Text::from("hello") })
                .route("/echo", echo)
                .route("/slow", || async {
                    tokio::time::sleep(Duration::from_secs(120)).await;
                    Text::from("late")
                })
                .route("/panic", || async {
                    panic!("secret");
                    #[expect(unreachable_code, reason = "the handler needs a return type")]
                    Text::default()
                })
        }

        #[tokio::test]
        async fn serves_endpoints_and_health_checks() {
            let app = axum::Router::from(routes().health(Probes::new()));

            assert_eq!(post(&app, "/hello", "").await.status, StatusCode::OK);
            assert_eq!(get(&app, LIVEZ).await.status, StatusCode::OK);
            assert_eq!(get(&app, READYZ).await.status, StatusCode::OK);
            assert_eq!(
                post(&app, "/nope", "").await.body["code"],
                "route_not_found"
            );

            let without = axum::Router::from(routes());
            assert_eq!(get(&without, LIVEZ).await.status, StatusCode::NOT_FOUND);
        }

        #[tokio::test(start_paused = true)]
        async fn times_out_with_the_default_timeout_or_the_configured_one() {
            let reply = post(&axum::Router::from(routes()), "/slow", "").await;
            assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(reply.body["kind"], "timeout");

            let app = axum::Router::from(routes().config(&server("timeout = \"1s\"")).unwrap());
            let started = tokio::time::Instant::now();
            let reply = post(&app, "/slow", "").await;
            assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(started.elapsed(), Duration::from_secs(1));
        }

        #[tokio::test]
        async fn the_usual_layers_answer_panics_with_internal_errors() {
            let app = axum::Router::from(routes().layer(middleware::Layers::new()));
            let reply = post(&app, "/panic", "").await;

            assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(reply.body["kind"], "internal");
            assert!(!reply.body.to_string().contains("secret"));
        }

        #[tokio::test]
        async fn sheds_load_over_the_limit_across_endpoints_but_not_health_checks() {
            let release = Arc::new(Notify::new());
            let busy = Router::new()
                .route("/busy", |State(release): State<Arc<Notify>>| async move {
                    release.notified().await;
                    Text::from("done")
                })
                .route("/hello", || async { Text::from("hello") })
                .with_state(Arc::clone(&release))
                .health(Probes::new())
                .config(&server("max_concurrency = 1"))
                .unwrap();
            let app = axum::Router::from(busy);

            let first = tokio::spawn({
                let app = app.clone();
                async move { post(&app, "/busy", "").await.status }
            });
            tokio::task::yield_now().await;

            // A different endpoint: the limit is shared, not per endpoint.
            let reply = post(&app, "/hello", "").await;
            assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(reply.body["kind"], "overloaded");
            assert_eq!(get(&app, LIVEZ).await.status, StatusCode::OK);

            release.notify_one();
            assert_eq!(first.await.unwrap(), StatusCode::OK);
            assert_eq!(post(&app, "/hello", "").await.status, StatusCode::OK);
        }

        #[tokio::test(start_paused = true)]
        async fn the_applications_limits_are_set_in_code() {
            let limits = Limits::new()
                .timeout(Duration::from_secs(5))
                .max_body_size(16);
            let app = axum::Router::from(routes().limits(limits));

            let started = tokio::time::Instant::now();
            let reply = post(&app, "/slow", "").await;
            assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(started.elapsed(), Duration::from_secs(5));
            let reply = post(&app, "/echo", &"a".repeat(32)).await;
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
                    .limits(limits)
                    .config(&server("timeout = \"200s\""))
                    .unwrap(),
            );

            assert_eq!(post(&app, "/slow", "").await.status, StatusCode::OK);
            let reply = post(&app, "/echo", &"a".repeat(32)).await;
            assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        }

        #[test]
        #[should_panic(expected = "[routes] names paths that have no endpoint: [\"/livez\"]")]
        fn configured_routes_must_be_endpoints() {
            let config = LoadedConfig::from_toml("[routes.\"/livez\"]\ntimeout = \"1s\"").unwrap();
            let router = routes().health(Probes::new());
            let _ = axum::Router::from(router.config(&config).unwrap());
        }

        #[test]
        #[should_panic(expected = "a merged router has application settings")]
        fn a_merged_router_has_no_application_settings() {
            let _ = Router::<()>::new().merge(Router::new().limits(Limits::new()));
        }

        #[test]
        #[should_panic(expected = "a nested router has application settings")]
        fn a_nested_router_has_no_application_settings() {
            let _ =
                Router::<()>::new().nest("/api", Router::new().tasks(crate::task::Tasks::new()));
        }
    }
}
