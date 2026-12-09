//! Enforcing an endpoint's limits: its own, the configuration's for its
//! route, and the application's.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, MatchedPath, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use http_body_util::LengthLimitError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower::{Layer as _, ServiceExt as _};
use twite_core::Error;

use crate::config::{RouteConfig, RouterConfig, ServerConfig};
use crate::{middleware, telemetry};

/// A kibibyte, 1024 bytes, for sizes such as `512 * KIB`.
pub const KIB: usize = 1 << 10;
/// A mebibyte, 1024 KiB, for sizes such as `100 * MIB`.
pub const MIB: usize = 1 << 20;
/// A gibibyte, 1024 MiB, for sizes such as `2 * GIB`.
pub const GIB: usize = 1 << 30;

/// A timeout, a body size limit and a concurrency limit, each optional.
///
/// An endpoint's limits apply to it alone, and the outermost router's, set
/// with [`Router::limits`](crate::Router::limits), to the whole application.
/// Limits left unset keep the ones around them:
///
/// ```
/// use std::time::Duration;
///
/// use twite_runtime::Router;
/// use twite_runtime::endpoint::{EndpointExt as _, Limits, MIB};
///
/// async fn transcribe(audio: axum::body::Bytes) -> String {
///     audio.len().to_string()
/// }
///
/// let app: Router = Router::new()
///     .route("/transcribe", transcribe.max_body_size(100 * MIB))
///     .limits(
///         Limits::new()
///             .timeout(Duration::from_secs(30))
///             .max_concurrency(256),
///     );
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[must_use]
pub struct Limits {
    pub(crate) timeout: Option<Duration>,
    pub(crate) max_body_size: Option<usize>,
    pub(crate) max_concurrency: Option<NonZeroUsize>,
}

impl Limits {
    /// No limits: each keeps the one around it.
    pub const fn new() -> Self {
        Self {
            timeout: None,
            max_body_size: None,
            max_concurrency: None,
        }
    }

    /// Sets how long a request may take before it is answered with a
    /// [`Timeout`](twite_core::ErrorKind::Timeout) error. The time counts until
    /// the response starts, so a streamed body may take longer.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets the largest request body accepted, in bytes.
    pub const fn max_body_size(mut self, bytes: usize) -> Self {
        self.max_body_size = Some(bytes);
        self
    }

    /// Sets how many requests may be handled at once: by the endpoint, or by
    /// the whole application. Requests over the limit are answered at once
    /// with an [`Overloaded`](twite_core::ErrorKind::Overloaded) error, not
    /// queued.
    ///
    /// # Panics
    ///
    /// If `max_concurrency` is 0, which would reject every request.
    pub const fn max_concurrency(mut self, max_concurrency: usize) -> Self {
        let Some(max_concurrency) = NonZeroUsize::new(max_concurrency) else {
            panic!("at least one request must be allowed at once");
        };
        self.max_concurrency = Some(max_concurrency);
        self
    }

    /// These limits, with `inner`'s where these set none.
    pub(crate) fn over(self, inner: Self) -> Self {
        Self {
            timeout: self.timeout.or(inner.timeout),
            max_body_size: self.max_body_size.or(inner.max_body_size),
            max_concurrency: self.max_concurrency.or(inner.max_concurrency),
        }
    }

    /// The limits a `[routes."/path"]` section sets.
    fn from_route(config: &RouteConfig) -> Self {
        Self {
            timeout: config.timeout,
            max_body_size: config.max_body_size,
            max_concurrency: config.max_concurrency,
        }
    }

    /// The limits the `[server]` section sets.
    pub(crate) fn from_server(config: &ServerConfig) -> Self {
        Self {
            timeout: config.timeout,
            max_body_size: config.max_body_size,
            max_concurrency: config.max_concurrency,
        }
    }
}

/// The application's limits, in the request's extensions: endpoints apply them
/// where they set none.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Defaults {
    pub(crate) timeout: Duration,
    pub(crate) max_body_size: usize,
}

/// The timeout an endpoint sets itself, in code or in the configuration, in
/// the request's extensions: [tasks](crate::task) apply it to their run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RouteTimeout(pub(crate) Duration);

/// One endpoint's limits, as [`enforce`] applies them.
#[derive(Debug)]
struct EndpointLimits {
    limits: Limits,
    /// One permit per request the endpoint may handle at once, made on the
    /// first request, once the configuration is known.
    concurrency: OnceLock<Option<Arc<Semaphore>>>,
}

/// Wraps an endpoint's handler in its limits.
pub(crate) fn apply<S>(handler: MethodRouter<S>, limits: Limits) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    let limits = Arc::new(EndpointLimits {
        limits,
        concurrency: OnceLock::new(),
    });
    handler.layer(axum::middleware::from_fn_with_state(limits, enforce))
}

/// Enforces an endpoint's limits: the configuration's for its route, then
/// its own, then the application's.
async fn enforce(
    State(endpoint): State<Arc<EndpointLimits>>,
    mut request: Request,
    next: Next,
) -> Response {
    let limits = request
        .extensions()
        .get::<Arc<RouterConfig>>()
        .zip(request.extensions().get::<MatchedPath>())
        .and_then(|(config, route)| config.routes.get(route.as_str()))
        .map(Limits::from_route)
        .unwrap_or_default()
        .over(endpoint.limits);
    let defaults = request.extensions().get::<Defaults>().copied();
    if let Some(timeout) = limits.timeout {
        request.extensions_mut().insert(RouteTimeout(timeout));
    }

    let semaphore = endpoint.concurrency.get_or_init(|| {
        limits
            .max_concurrency
            .map(|max| Arc::new(Semaphore::new(max.get())))
    });
    let _permit = match acquire(semaphore.as_ref()) {
        Ok(permit) => permit,
        Err(overloaded) => return overloaded.into_response(),
    };

    let timeout = limits.timeout.or(defaults.map(|defaults| defaults.timeout));
    let max_body_size = limits
        .max_body_size
        .or(defaults.map(|defaults| defaults.max_body_size));
    run(request, next, timeout, max_body_size).await
}

/// The application's limits: its endpoints, which enforce their own, its
/// defaults for its other routes, and its concurrency limit.
#[derive(Debug)]
pub(crate) struct ServerLimits {
    pub(crate) endpoints: BTreeSet<String>,
    /// The routes outside the application's limits for `GET` and `HEAD`:
    /// the health probes, metrics, and API document. Another method at one of
    /// their paths, such as an endpoint's `POST`, is within the limits.
    pub(crate) unlimited: BTreeSet<String>,
    pub(crate) defaults: Defaults,
    /// One permit per request the application may handle at once.
    pub(crate) concurrency: Option<Arc<Semaphore>>,
}

/// Enforces the application's limits: its concurrency limit on every route
/// but the health probes and metrics, and its defaults on the routes that
/// are not endpoints, such as an axum router's and the task routes.
pub(crate) async fn enforce_defaults(
    State(server): State<Arc<ServerLimits>>,
    request: Request,
    next: Next,
) -> Response {
    let route = telemetry::route(request.extensions().get::<MatchedPath>());
    let reads = matches!(*request.method(), Method::GET | Method::HEAD);
    let (unlimited, endpoint) = (
        reads && server.unlimited.contains(route),
        server.endpoints.contains(route),
    );
    if unlimited {
        return next.run(request).await;
    }
    let _permit = match acquire(server.concurrency.as_ref()) {
        Ok(permit) => permit,
        Err(overloaded) => return overloaded.into_response(),
    };
    if endpoint {
        return next.run(request).await;
    }
    let Defaults {
        timeout,
        max_body_size,
    } = server.defaults;
    run(request, next, Some(timeout), Some(max_body_size)).await
}

/// A permit from `semaphore`, if there is a limit, or an
/// [`Overloaded`](twite_core::ErrorKind::Overloaded) error if none is left.
fn acquire(semaphore: Option<&Arc<Semaphore>>) -> Result<Option<OwnedSemaphorePermit>, Error> {
    semaphore
        .map(|semaphore| {
            Arc::clone(semaphore)
                .try_acquire_owned()
                .map_err(|error| middleware::overloaded().with_source(error))
        })
        .transpose()
}

/// Runs the rest of the request within a timeout and a body size limit.
async fn run(
    request: Request,
    next: Next,
    timeout: Option<Duration>,
    max_body_size: Option<usize>,
) -> Response {
    let response = async move {
        match max_body_size {
            // A `DefaultBodyLimit` layer inside this one, such as the
            // handler's own, still takes precedence.
            Some(max) => {
                let Ok(response) = DefaultBodyLimit::max(max)
                    .layer(next)
                    .oneshot(request)
                    .await;
                response
            }
            None => next.run(request).await,
        }
    };
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, response)
            .await
            .unwrap_or_else(|elapsed| middleware::timed_out().with_source(elapsed).into_response()),
        None => response.await,
    }
}

/// Whether an error reading a body is that it is over its size limit.
pub(crate) fn is_too_large(error: &axum::Error) -> bool {
    std::iter::successors(std::error::Error::source(error), |error| error.source())
        .any(<dyn std::error::Error>::is::<LengthLimitError>)
}

/// An error reading a request body whose size is limited: too large, or
/// failed.
pub(crate) fn body_error(error: axum::Error) -> Error {
    if is_too_large(&error) {
        Error::payload_too_large("The request body is too large.").with_source(error)
    } else {
        Error::invalid_input("The request body could not be read.").with_source(error)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::State;
    use axum::http::StatusCode;
    use tokio::sync::Notify;

    use super::Limits;
    use crate::Router;
    use crate::config::Config;
    use crate::endpoint::{EndpointExt as _, IntoEndpoint, KIB};
    use crate::testing::{get, post, server};

    const SLOW: Duration = Duration::from_secs(90);

    async fn echo(body: String) -> String {
        body
    }

    async fn slow() -> &'static str {
        tokio::time::sleep(SLOW).await;
        "done"
    }

    /// `endpoint` at `/echo`, and [`echo`] at `/other` and `/third`.
    fn routes<T>(endpoint: impl IntoEndpoint<T, ()>) -> Router {
        Router::new()
            .route("/echo", endpoint)
            .route("/other", echo)
            .route("/third", echo)
    }

    #[tokio::test(start_paused = true)]
    async fn an_endpoint_replaces_the_servers_timeout() {
        let app = axum::Router::from(Router::new().route("/slow", slow.timeout(SLOW * 2)));
        assert_eq!(post(&app, "/slow", "").await.status, StatusCode::OK);

        let app = axum::Router::from(
            Router::new()
                .route("/slow", slow.timeout(SLOW / 2))
                .config(&server("timeout = 180"))
                .unwrap(),
        );
        let reply = post(&app, "/slow", "").await;
        assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(reply.body["kind"], "timeout");
    }

    #[tokio::test(start_paused = true)]
    async fn an_endpoints_own_limits_beat_the_applications() {
        let app = axum::Router::from(
            Router::new()
                .route("/slow", slow.timeout(SLOW * 2))
                .route(
                    "/shared",
                    slow.limits(Limits::new().timeout(Duration::from_secs(1))),
                )
                .limits(Limits::new().timeout(Duration::from_secs(5))),
        );

        assert_eq!(post(&app, "/slow", "").await.status, StatusCode::OK);
        let started = tokio::time::Instant::now();
        let reply = post(&app, "/shared", "").await;
        assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn an_endpoint_replaces_the_servers_body_size_limit() {
        let app = axum::Router::from(
            routes(echo.max_body_size(128))
                .config(&server("max_body_size = 16"))
                .unwrap(),
        );
        let body = "a".repeat(100);

        assert_eq!(post(&app, "/echo", &body).await.status, StatusCode::OK);
        let reply = post(&app, "/other", &body).await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        let reply = post(&app, "/echo", &"a".repeat(200)).await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn limits_chain_and_wrap_batches_and_tasks() {
        use crate::batch::{Batch, Fixed, batch};
        use crate::task::task;

        async fn lengths(Batch(texts): Batch<String>) -> Batch<String> {
            texts.iter().map(|text| text.len().to_string()).collect()
        }

        let router = Router::new()
            .route(
                "/echo",
                echo.timeout(SLOW).max_body_size(KIB).max_concurrency(2),
            )
            .route(
                "/lengths",
                batch(lengths)
                    .schedule(Fixed::new(Duration::from_millis(1)))
                    .max_body_size(4),
            )
            .route("/task", task(echo).max_body_size(4));
        let app = axum::Router::from(router.config(&server("max_body_size = 16")).unwrap());
        let body = "a".repeat(100);

        assert_eq!(post(&app, "/echo", &body).await.status, StatusCode::OK);
        assert_eq!(post(&app, "/lengths", "abc").await.body, 3);
        let reply = post(&app, "/lengths", "abcde").await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        let reply = post(&app, "/task", "abcde").await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn an_endpoints_concurrency_limit_is_its_own() {
        async fn busy(State(release): State<Arc<Notify>>) -> &'static str {
            release.notified().await;
            "done"
        }

        let release = Arc::new(Notify::new());
        let router = Router::new()
            .route("/busy", busy.max_concurrency(1))
            .route("/hello", || async { "hello" })
            .with_state(Arc::clone(&release));
        let app = axum::Router::from(router);

        let first = tokio::spawn({
            let app = app.clone();
            async move { post(&app, "/busy", "").await.status }
        });
        tokio::task::yield_now().await;

        let reply = post(&app, "/busy", "").await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["kind"], "overloaded");
        assert_eq!(post(&app, "/hello", "").await.status, StatusCode::OK);

        release.notify_one();
        assert_eq!(first.await.unwrap(), StatusCode::OK);
        // The permit is back: with a notification stored, this one finishes.
        release.notify_one();
        assert_eq!(post(&app, "/busy", "").await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_configuration_takes_precedence_over_the_code() {
        let config = Config::from_toml(
            r#"
            [server]
            max_body_size = 16
            [routes."/echo"]
            max_body_size = "1 KiB"
            [routes."/other"]
            max_body_size = 128
            "#,
        )
        .unwrap();
        let app = axum::Router::from(routes(echo.max_body_size(8)).config(&config).unwrap());

        let reply = post(&app, "/echo", &"a".repeat(512)).await;
        assert_eq!(reply.status, StatusCode::OK);
        let reply = post(&app, "/other", &"a".repeat(100)).await;
        assert_eq!(reply.status, StatusCode::OK);
        let reply = post(&app, "/third", &"a".repeat(100)).await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn limits_move_with_a_nested_router() {
        let api = routes(echo.max_body_size(128));
        let app = axum::Router::from(
            Router::new()
                .nest("/api", api)
                .config(&server("max_body_size = 16"))
                .unwrap(),
        );
        let body = "a".repeat(100);

        assert_eq!(post(&app, "/api/echo", &body).await.status, StatusCode::OK);
        let reply = post(&app, "/api/other", &body).await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn an_endpoints_own_body_limit_layer_takes_precedence() {
        use axum::extract::DefaultBodyLimit;
        use axum::handler::Handler as _;

        let endpoint = echo.layer(DefaultBodyLimit::max(128)).max_body_size(8);
        let app = axum::Router::from(routes(endpoint));

        let reply = post(&app, "/echo", &"a".repeat(100)).await;
        assert_eq!(reply.status, StatusCode::OK);
    }

    #[test]
    #[should_panic(expected = "[routes] names paths that have no endpoint: [\"/echoo\"]")]
    fn configured_routes_with_no_endpoint_panic() {
        let config = Config::from_toml("[routes.\"/echoo\"]\ntimeout = \"1s\"").unwrap();
        let _ = axum::Router::from(routes(echo).config(&config).unwrap());
    }

    #[test]
    fn paths_in_axum_routers_cannot_be_checked() {
        let admin: axum::Router =
            axum::Router::new().route("/version", axum::routing::get(|| async { "1.0" }));
        let config = Config::from_toml("[routes.\"/version\"]\ntimeout = \"1s\"").unwrap();
        let _ = axum::Router::from(routes(echo).merge(admin).config(&config).unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_converted_router_keeps_its_endpoints_limits() {
        let app: axum::Router = Router::new()
            .route("/echo", echo.max_body_size(4))
            .route("/slow", slow.timeout(SLOW / 2))
            .into();

        let reply = post(&app, "/echo", "too long").await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        let reply = post(&app, "/slow", "").await;
        assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn axum_routes_get_the_servers_limits() {
        let admin: axum::Router = axum::Router::new().route(
            "/admin",
            axum::routing::get(|| async {
                tokio::time::sleep(SLOW).await;
                "done"
            }),
        );
        let app = axum::Router::from(
            routes(echo)
                .merge(admin)
                .config(&server("timeout = 45"))
                .unwrap(),
        );

        let reply = get(&app, "/admin").await;
        assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_takes_its_endpoints_limits() {
        use crate::task::task;

        let app = axum::Router::from(Router::new().route("/slow", task(slow.timeout(SLOW / 2))));
        let task = post(&app, "/slow", "").await.headers["location"]
            .to_str()
            .unwrap()
            .to_owned();
        tokio::time::sleep(SLOW).await;

        let reply = get(&app, &task).await;
        assert_eq!(reply.body["status"], "failed");
    }

    #[test]
    #[should_panic(expected = "at least one request must be allowed at once")]
    fn a_zero_concurrency_limit_is_rejected() {
        let _ = echo.max_concurrency(0);
    }
}
