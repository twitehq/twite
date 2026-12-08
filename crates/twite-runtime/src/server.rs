//! [`Server`]: serves a [`Router`] with timeouts, a concurrency limit, health
//! checks and graceful shutdown.

use std::future::Future;
use std::io;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::error_handling::HandleErrorLayer;
use axum::http::StatusCode;
use axum::routing::get;
use tokio::net::{TcpListener, ToSocketAddrs};
use tower::ServiceBuilder;
use tower::limit::GlobalConcurrencyLimitLayer;
use tower::load_shed::LoadShedLayer;
use tower::timeout::TimeoutLayer;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use twite_config::{Config, ServerConfig};

use crate::task::{self, Tasks};
use crate::{Router, middleware, telemetry};

/// The path of the liveness check.
pub const LIVEZ: &str = "/livez";

/// The path of the readiness check.
pub const READYZ: &str = "/readyz";

/// The path metrics are served at, with
/// [`Server::prometheus`](Server::prometheus).
pub const METRICS: &str = "/metrics";

/// A signal that starts a graceful shutdown.
type Shutdown = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Serves a [`Router`] over HTTP.
///
/// On top of the router's own routes and layers, the server adds:
///
/// - a timeout for each request, 60 seconds unless set with
///   [`timeout`](Self::timeout), answered with a
///   [`Timeout`](twite_core::ErrorKind::Timeout) error;
/// - optionally, a limit on requests handled at once, set with
///   [`max_concurrency`](Self::max_concurrency); requests over it get an
///   [`Overloaded`](twite_core::ErrorKind::Overloaded) error;
/// - [`LIVEZ`] and [`READYZ`] health checks, outside the timeout and the limit;
/// - request ids, request spans and HTTP metrics; see [`telemetry`], and
///   [`prometheus`](Self::prometheus) to serve the metrics;
/// - the [task routes](crate::task), with in-memory [`Tasks`] unless set with
///   [`tasks`](Self::tasks); tasks still running at shutdown are
///   [interrupted](Tasks::interrupt);
/// - a handler for panics, answered with an
///   [`Internal`](twite_core::ErrorKind::Internal) error;
/// - graceful shutdown on Ctrl+C or `SIGTERM`, or on the signal set with
///   [`shutdown_signal`](Self::shutdown_signal).
///
/// ```no_run
/// use std::time::Duration;
///
/// use twite_runtime::{Router, Server};
///
/// # async fn run() -> std::io::Result<()> {
/// let app = Router::new().route("/hello", || async { "hello" });
///
/// Server::new(app)
///     .timeout(Duration::from_secs(30))
///     .max_concurrency(64)
///     .listen("0.0.0.0:3000")
///     .await
/// # }
/// ```
///
/// The router must not have its own routes at [`LIVEZ`] or [`READYZ`].
#[must_use]
pub struct Server {
    router: Router,
    address: String,
    config: Option<Arc<Config>>,
    timeout: Duration,
    max_concurrency: Option<usize>,
    tasks: Tasks,
    #[cfg(feature = "prometheus")]
    prometheus: Option<metrics_exporter_prometheus::PrometheusHandle>,
    shutdown: Option<Shutdown>,
}

impl Server {
    /// The timeout unless one is set with [`timeout`](Self::timeout).
    pub const DEFAULT_TIMEOUT: Duration = ServerConfig::DEFAULT_TIMEOUT;

    /// Creates a server for a router, Twite's or axum's.
    pub fn new(router: impl Into<Router>) -> Self {
        Self {
            router: router.into(),
            address: ServerConfig::DEFAULT_ADDRESS.to_owned(),
            config: None,
            timeout: Self::DEFAULT_TIMEOUT,
            max_concurrency: None,
            tasks: Tasks::new(),
            #[cfg(feature = "prometheus")]
            prometheus: None,
            shutdown: None,
        }
    }

    /// Sets how long a request may take before it is answered with a
    /// [`Timeout`](twite_core::ErrorKind::Timeout) error. The time counts until
    /// the response starts, so a streamed body may take longer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets how many requests may be handled at once, across all routes.
    /// Requests over the limit are answered at once with an
    /// [`Overloaded`](twite_core::ErrorKind::Overloaded) error, not queued.
    ///
    /// # Panics
    ///
    /// If `max_concurrency` is 0, which would reject every request.
    pub fn max_concurrency(mut self, max_concurrency: usize) -> Self {
        assert!(
            max_concurrency > 0,
            "at least one request must be allowed at once"
        );
        self.max_concurrency = Some(max_concurrency);
        self
    }

    /// Applies a [`Config`]: the server's address, timeout, concurrency limit
    /// and metrics, the [`Tasks`] limits, and the settings of batch
    /// endpoints, which override the ones in code.
    ///
    /// Settings changed on the server after this call override the
    /// configuration's, so code can pin a setting deliberately.
    pub fn config(mut self, config: Config) -> Self {
        self.address.clone_from(&config.server.address);
        self.timeout = config.server.timeout;
        self.max_concurrency = config.server.max_concurrency.map(NonZeroUsize::get);

        let mut tasks = Tasks::new()
            .max_request_size(config.tasks.max_request_size)
            .ttl(config.tasks.ttl);
        if let Some(max_running) = config.tasks.max_running {
            tasks = tasks.max_running(max_running.get());
        }
        self.tasks = tasks;

        if config.server.prometheus {
            #[cfg(feature = "prometheus")]
            {
                self = self.prometheus();
            }
            #[cfg(not(feature = "prometheus"))]
            tracing::warn!(
                "`server.prometheus` is set, but twite was built without the `prometheus` feature"
            );
        }

        self.config = Some(Arc::new(config));
        self
    }

    /// Sets the [`Tasks`] behind the [task endpoints](crate::task), such as
    /// `Tasks::new().max_running(4)`.
    pub fn tasks(mut self, tasks: Tasks) -> Self {
        self.tasks = tasks;
        self
    }

    /// Installs a Prometheus recorder for the [metrics](telemetry) twite
    /// records, and serves them at [`METRICS`], outside the timeout and the
    /// concurrency limit.
    ///
    /// Only one recorder can be installed in a process: if the application
    /// already installed one, metrics go there and `/metrics` is not served.
    #[cfg(feature = "prometheus")]
    #[cfg_attr(docsrs, doc(cfg(feature = "prometheus")))]
    pub fn prometheus(mut self) -> Self {
        match telemetry::install_prometheus() {
            Ok(handle) => self.prometheus = Some(handle),
            Err(error) => {
                tracing::warn!(%error, "not serving /metrics: a metrics recorder is already installed");
            }
        }
        self
    }

    /// Sets the signal that starts a graceful shutdown, replacing Ctrl+C and
    /// `SIGTERM`. Once it completes, the server stops accepting connections
    /// and returns when the requests in progress are done.
    pub fn shutdown_signal(mut self, signal: impl Future<Output = ()> + Send + 'static) -> Self {
        self.shutdown = Some(Box::pin(signal));
        self
    }

    /// Binds to the configured address, `0.0.0.0:3000` unless set with
    /// [`config`](Self::config), and serves until shut down.
    ///
    /// # Errors
    ///
    /// If binding fails or the server stops with an I/O error.
    pub async fn run(self) -> io::Result<()> {
        let address = self.address.clone();
        self.listen(address).await
    }

    /// Binds to `addr` and serves until shut down.
    ///
    /// # Errors
    ///
    /// If binding fails or the server stops with an I/O error.
    pub async fn listen(self, addr: impl ToSocketAddrs) -> io::Result<()> {
        self.serve(TcpListener::bind(addr).await?).await
    }

    /// Serves on a bound listener until shut down.
    ///
    /// # Errors
    ///
    /// If the server stops with an I/O error.
    pub async fn serve(mut self, listener: TcpListener) -> io::Result<()> {
        let shutdown = self
            .shutdown
            .take()
            .unwrap_or_else(|| Box::pin(default_shutdown()));
        tracing::info!(addr = %listener.local_addr()?, "listening");

        let tasks = self.tasks.clone();
        // The Prometheus recorder needs regular upkeep to keep its histograms
        // bounded.
        #[cfg(feature = "prometheus")]
        let upkeep = self.prometheus.clone().map(|handle| {
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(5));
                loop {
                    interval.tick().await;
                    handle.run_upkeep();
                }
            })
        });

        let served = axum::serve(listener, self.into_router())
            .with_graceful_shutdown(shutdown)
            .await;

        #[cfg(feature = "prometheus")]
        if let Some(upkeep) = upkeep {
            upkeep.abort();
        }
        tasks.interrupt();
        served?;
        tracing::info!("stopped");
        Ok(())
    }

    /// The router the server serves: the given router with the server's
    /// layers and health checks. Use it to serve with `axum::serve` or to test
    /// the whole application.
    pub fn into_router(self) -> axum::Router {
        let limits = ServiceBuilder::new()
            .layer(HandleErrorLayer::new(middleware::handle_error))
            .option_layer(self.max_concurrency.map(|max| {
                ServiceBuilder::new()
                    .layer(LoadShedLayer::new())
                    // `Router::layer` gives each route its own copy of a layer;
                    // the global limit shares one count between them.
                    .layer(GlobalConcurrencyLimitLayer::new(max))
                    .into_inner()
            }))
            .layer(TimeoutLayer::new(self.timeout));

        let health = axum::Router::new()
            .route(LIVEZ, get(|| async { StatusCode::OK }))
            .route(READYZ, get(|| async { StatusCode::OK }));
        #[cfg(feature = "prometheus")]
        let health = match self.prometheus {
            Some(handle) => health.route(METRICS, metrics_endpoint(handle)),
            None => health,
        };

        // The last layer added is the outermost: request ids are set first,
        // then the span starts, then metrics, then panics become responses
        // the span and metrics still see.
        let router = self
            .router
            .layer(limits)
            .merge(health)
            .merge(task::routes())
            .layer(CatchPanicLayer::custom(middleware::handle_panic))
            .layer(axum::middleware::from_fn(telemetry::record_http_metrics))
            .layer(telemetry::trace_layer())
            .layer(PropagateRequestIdLayer::x_request_id())
            .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
            .layer(Extension(self.tasks));
        // Batch endpoints read their settings from it.
        match self.config {
            Some(config) => router.layer(Extension(config)).into(),
            None => router.into(),
        }
    }
}

/// Serves the Prometheus rendering of the metrics.
#[cfg(feature = "prometheus")]
pub(crate) fn metrics_endpoint(
    handle: metrics_exporter_prometheus::PrometheusHandle,
) -> axum::routing::MethodRouter {
    get(move || {
        let body = handle.render();
        async move {
            (
                [(
                    axum::http::header::CONTENT_TYPE,
                    "text/plain; version=0.0.4",
                )],
                body,
            )
        }
    })
}

/// Completes on Ctrl+C or, on Unix, `SIGTERM`.
async fn default_shutdown() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::State;
    use axum::http::{Method, StatusCode};
    use serde_json::Value;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Notify;
    use twite_config::Config;

    use super::{LIVEZ, READYZ, Server};
    use crate::Router;
    use crate::testing::{request, send};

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

    fn app() -> Router {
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
        let app = Server::new(app()).into_router();

        assert_eq!(call(&app, "/hello").await.0, StatusCode::OK);
        assert_eq!(call(&app, LIVEZ).await.0, StatusCode::OK);
        assert_eq!(call(&app, READYZ).await.0, StatusCode::OK);
        assert_eq!(call(&app, "/nope").await.1["code"], "route_not_found");
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_with_the_default_timeout() {
        let app = Server::new(app()).into_router();

        let (status, body) = call(&app, "/slow").await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(body["kind"], "timeout");
    }

    #[tokio::test]
    async fn panics_are_internal_errors() {
        let (status, body) = call(&Server::new(app()).into_router(), "/panic").await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["kind"], "internal");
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
            .with_state(Arc::clone(&release));
        let app = Server::new(busy).max_concurrency(1).into_router();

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
    async fn serves_over_tcp_and_shuts_down_gracefully() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(
            Server::new(app())
                .shutdown_signal(async {
                    stopped.await.ok();
                })
                .serve(listener),
        );

        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                b"POST /hello HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("hello"), "{response}");

        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_server_applies_its_configuration() {
        let app = Server::new(Router::new().route("/slow", || async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            "late"
        }))
        .config(Config::from_toml("[server]\ntimeout = \"1s\"").unwrap())
        .into_router();

        let reply = send(&app, request(Method::POST, "/slow", None)).await;
        assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test]
    async fn run_listens_on_the_configured_address() {
        let server = Server::new(Router::new())
            .config(Config::from_toml("[server]\naddress = \"127.0.0.1:0\"").unwrap())
            .shutdown_signal(async {});

        server.run().await.unwrap();
    }

    #[test]
    #[should_panic(expected = "at least one request")]
    fn a_zero_concurrency_limit_is_rejected() {
        let _ = Server::new(Router::new()).max_concurrency(0);
    }
}
