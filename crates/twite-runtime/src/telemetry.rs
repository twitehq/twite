//! Telemetry: request ids, tracing spans and metrics for every request.
//!
//! [`TelemetryLayer`] adds all of it to a router:
//!
//! - **Request ids**: every response carries an `x-request-id` header, the
//!   client's own or a new UUID.
//! - **Request spans**: each request runs in a `request` [`tracing`] span with
//!   its method, route, request id and status, and ends with one event
//!   recording its status and latency. Health checks and `/metrics` log at
//!   `TRACE`, everything else at `INFO`. Twite installs no subscriber: the
//!   application picks one, such as `tracing_subscriber::fmt` or
//!   `tracing-opentelemetry`.
//! - **Metrics**, recorded through the [`metrics`] facade, so the application
//!   picks the exporter; with the `prometheus` feature, [`Prometheus`] installs
//!   one and serves [`METRICS`]. HTTP metrics follow OpenTelemetry's naming;
//!   twite's own start with `twite.`:
//!
//! | Metric | Kind | Labels |
//! |---|---|---|
//! | [`HTTP_REQUEST_DURATION`] | histogram, seconds | method, route, status, error type |
//! | [`HTTP_ACTIVE_REQUESTS`] | gauge | method, route |
//! | [`BATCH_SIZE`] | histogram | batch |
//! | [`BATCH_QUEUE_DURATION`] | histogram, seconds | batch |
//! | [`BATCH_DURATION`] | histogram, seconds | batch |
//! | [`BATCH_REJECTED`] | counter | batch, reason |
//! | [`TASK_ACTIVE`] | gauge | route, status |
//! | [`TASK_FINISHED`] | counter | route, status |
//! | [`TASK_DURATION`] | histogram, seconds | route, status |
//!
//! A batch is labelled with the route of its endpoint, or with
//! [`BatchLayer::name`](crate::batch::BatchLayer::name) outside HTTP.

use std::convert::Infallible;
use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use http_body::{Frame, SizeHint};
use metrics::{
    Gauge, Unit, describe_counter, describe_gauge, describe_histogram, gauge, histogram,
};
use tokio::time::Instant;
use tower::util::BoxCloneSyncService;
use tower::{Layer, Service, ServiceBuilder};
use tower_http::classify::{ServerErrorsAsFailures, SharedClassifier};
use tower_http::request_id::{
    MakeRequestUuid, PropagateRequestIdLayer, RequestId, SetRequestIdLayer,
};
use tower_http::trace::{DefaultOnBodyChunk, DefaultOnEos, MakeSpan, OnResponse};
use tracing::{Level, Span};
use twite_core::ErrorKind;

use crate::health::{LIVEZ, READYZ};

/// The path metrics are served at, with [`Prometheus::routes`].
pub const METRICS: &str = "/metrics";

/// How long requests take, in seconds.
pub const HTTP_REQUEST_DURATION: &str = "http.server.request.duration";
/// How many requests are being handled.
pub const HTTP_ACTIVE_REQUESTS: &str = "http.server.active_requests";
/// How many requests each batch held.
pub const BATCH_SIZE: &str = "twite.batch.size";
/// How long requests waited for their batch, in seconds.
pub const BATCH_QUEUE_DURATION: &str = "twite.batch.queue_duration";
/// How long batches took to run, in seconds.
pub const BATCH_DURATION: &str = "twite.batch.duration";
/// How many requests a batcher rejected, by `reason`.
///
/// The reason is `queue_full` or `latency_exceeded`.
pub const BATCH_REJECTED: &str = "twite.batch.rejected";
/// How many tasks are pending or running, by `status`.
pub const TASK_ACTIVE: &str = "twite.task.active";
/// How many tasks finished, by `status`: completed, failed or canceled.
pub const TASK_FINISHED: &str = "twite.task.finished";
/// How long task handlers ran, in seconds.
pub const TASK_DURATION: &str = "twite.task.duration";
/// Which instance of each model serves, by `model`.
///
/// 1 for the first, and one more for each reload; 0 while none serves, as
/// while one loads in place of another, after it failed, or once every
/// application in the process that has it is dropped.
pub const MODEL_GENERATION: &str = "twite.model.generation";
/// How many reloads finished, by `model` and `outcome`: `succeeded` or
/// `failed`.
pub const MODEL_RELOADS: &str = "twite.model.reloads";

/// Histogram buckets for durations in seconds, from 5 ms to a minute.
pub const DURATION_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];
/// Histogram buckets for batch sizes.
pub const BATCH_SIZE_BUCKETS: &[f64] = &[1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0];

/// Gives twite's metrics their unit and description in the recorder.
///
/// Call it after installing a recorder; [`Prometheus::install`] does.
pub fn describe() {
    describe_histogram!(
        HTTP_REQUEST_DURATION,
        Unit::Seconds,
        "How long requests take."
    );
    describe_gauge!(HTTP_ACTIVE_REQUESTS, "How many requests are being handled.");
    describe_histogram!(
        BATCH_SIZE,
        Unit::Count,
        "How many requests each batch held."
    );
    describe_histogram!(
        BATCH_QUEUE_DURATION,
        Unit::Seconds,
        "How long requests waited for their batch."
    );
    describe_histogram!(
        BATCH_DURATION,
        Unit::Seconds,
        "How long batches took to run."
    );
    describe_counter!(BATCH_REJECTED, "How many requests a batcher rejected.");
    describe_gauge!(TASK_ACTIVE, "How many tasks are pending or running.");
    describe_counter!(TASK_FINISHED, "How many tasks finished.");
    describe_histogram!(TASK_DURATION, Unit::Seconds, "How long task handlers ran.");
    describe_gauge!(
        MODEL_GENERATION,
        "Which instance of each model serves, 0 while none does."
    );
    describe_counter!(MODEL_RELOADS, "How many model reloads finished.");
}

/// The request span layer [`TelemetryLayer`] uses; see [`trace_layer`].
pub type TraceLayer = tower_http::trace::TraceLayer<
    SharedClassifier<ServerErrorsAsFailures>,
    MakeRequestSpan,
    (),
    OnRequestEnd,
    DefaultOnBodyChunk,
    DefaultOnEos,
    (),
>;

/// A layer that runs each request in a `request` span.
///
/// As described in the [module documentation](self). Request ids are read from
/// the `x-request-id` header, so put it inside tower-http's request id layers.
#[must_use]
pub fn trace_layer() -> TraceLayer {
    tower_http::trace::TraceLayer::new_for_http()
        .make_span_with(MakeRequestSpan)
        .on_request(())
        .on_response(OnRequestEnd)
        .on_failure(())
}

/// Creates the span of a request; see [`trace_layer`].
#[derive(Debug, Clone, Copy, Default)]
pub struct MakeRequestSpan;

impl<B> MakeSpan<B> for MakeRequestSpan {
    fn make_span(&mut self, request: &axum::http::Request<B>) -> Span {
        let method = request.method();
        let route = route(request.extensions().get::<MatchedPath>());
        let request_id = request
            .extensions()
            .get::<RequestId>()
            .and_then(|id| id.header_value().to_str().ok())
            .unwrap_or_default();
        // Levels are fixed per macro call, so the quiet routes get their own.
        if is_quiet(route) {
            tracing::trace_span!(
                "request",
                http.request.method = %method,
                http.route = route,
                request_id,
                http.response.status_code = tracing::field::Empty,
            )
        } else {
            tracing::info_span!(
                "request",
                http.request.method = %method,
                http.route = route,
                request_id,
                http.response.status_code = tracing::field::Empty,
            )
        }
    }
}

/// Records a request's status, and logs its end; see [`trace_layer`].
#[derive(Debug, Clone, Copy, Default)]
pub struct OnRequestEnd;

impl<B> OnResponse<B> for OnRequestEnd {
    fn on_response(self, response: &axum::http::Response<B>, latency: Duration, span: &Span) {
        let status = response.status().as_u16();
        span.record("http.response.status_code", status);
        let latency_ms = latency.as_secs_f64() * 1000.0;
        match span.metadata().map(tracing::Metadata::level) {
            Some(&Level::TRACE) => {
                tracing::trace!(parent: span, status, latency_ms, "request finished");
            }
            Some(_) => {
                tracing::info!(parent: span, status, latency_ms, "request finished");
            }
            // The span is disabled: so is its event.
            None => {}
        }
    }
}

/// An axum middleware recording HTTP request metrics.
///
/// It records [`HTTP_REQUEST_DURATION`] and [`HTTP_ACTIVE_REQUESTS`]. Use it
/// with `axum::middleware::from_fn`.
pub async fn record_http_metrics(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = route(request.extensions().get::<MatchedPath>()).to_owned();
    let active = gauge!(HTTP_ACTIVE_REQUESTS, &http_labels(&method, &route));
    active.increment(1.0);
    // Decrements even if the request is dropped before it is answered.
    let active = Decrement(active);

    let started = Instant::now();
    let response = next.run(request).await;

    let mut labels = http_labels(&method, &route);
    labels.push((
        "http.response.status_code",
        response.status().as_u16().to_string(),
    ));
    if let Some(kind) = response.extensions().get::<ErrorKind>() {
        labels.push(("error.type", kind.as_str().to_owned()));
    } else if response.status().is_client_error() || response.status().is_server_error() {
        labels.push(("error.type", response.status().as_u16().to_string()));
    }

    // The request ends with its body, not its headers: a streamed response
    // is still in progress until its last message is sent.
    let (parts, body) = response.into_parts();
    let body = Body::new(Measured {
        body,
        finish: Some(Finish {
            started,
            labels,
            _active: active,
        }),
    });
    Response::from_parts(parts, body)
}

/// A response body that records the request's duration, and stops counting
/// it as active, once it is fully sent or dropped.
struct Measured {
    body: Body,
    finish: Option<Finish>,
}

struct Finish {
    started: Instant,
    labels: Vec<(&'static str, String)>,
    _active: Decrement,
}

impl http_body::Body for Measured {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for Measured {
    fn drop(&mut self) {
        if let Some(finish) = self.finish.take() {
            histogram!(HTTP_REQUEST_DURATION, &finish.labels)
                .record(finish.started.elapsed().as_secs_f64());
        }
    }
}

fn http_labels(method: &Method, route: &str) -> Vec<(&'static str, String)> {
    vec![
        ("http.request.method", method.as_str().to_owned()),
        ("http.route", route.to_owned()),
    ]
}

/// The route pattern of a request, such as `/users/{id}`, or an empty string
/// for requests that matched no route.
pub(crate) fn route(matched: Option<&MatchedPath>) -> &str {
    matched.map_or("", MatchedPath::as_str)
}

/// Whether a route is a probe or a scrape at its default path: logged at
/// `TRACE`.
fn is_quiet(route: &str) -> bool {
    [LIVEZ, READYZ, METRICS].contains(&route)
}

/// Decrements a gauge when dropped.
struct Decrement(Gauge);

impl Drop for Decrement {
    fn drop(&mut self) {
        self.0.decrement(1.0);
    }
}

/// A layer adding request ids, request spans and HTTP metrics.
///
/// As the [module documentation](self) describes:
///
/// ```
/// use twite_runtime::Router;
/// use twite_runtime::extract::Text;
/// use twite_runtime::telemetry::TelemetryLayer;
///
/// let app: Router = Router::new()
///     .route("/hello", || async { Text::from("hello") })
///     .layer(TelemetryLayer::new());
/// ```
///
/// [`Layers`](crate::middleware::Layers) adds it with a panic handler.
#[derive(Debug, Clone, Copy, Default)]
pub struct TelemetryLayer;

impl TelemetryLayer {
    /// The layer.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

/// The service of a [`TelemetryLayer`], recording each request it handles.
#[derive(Clone)]
pub struct Telemetry {
    inner: BoxCloneSyncService<Request, Response, Infallible>,
}

impl fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Telemetry").finish_non_exhaustive()
    }
}

impl Service<Request> for Telemetry {
    type Error = Infallible;
    type Future = <BoxCloneSyncService<Request, Response, Infallible> as Service<Request>>::Future;
    type Response = Response;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        self.inner.call(request)
    }
}

impl<S, B> Layer<S> for TelemetryLayer
where
    S: Service<Request, Response = axum::http::Response<B>, Error = Infallible>
        + Clone
        + Send
        + Sync
        + 'static,
    S::Future: Send + 'static,
    B: http_body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<axum::BoxError>,
{
    type Service = Telemetry;

    fn layer(&self, inner: S) -> Telemetry {
        // The first layer is the outermost: request ids are set first, then
        // the span starts, then metrics.
        let service = ServiceBuilder::new()
            .map_response(|response: axum::http::Response<_>| response.map(Body::new))
            .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
            .layer(PropagateRequestIdLayer::x_request_id())
            .layer(trace_layer())
            .layer(axum::middleware::from_fn(record_http_metrics))
            .map_response(|response: axum::http::Response<B>| response.map(Body::new))
            .service(inner);
        Telemetry {
            inner: BoxCloneSyncService::new(service),
        }
    }
}

/// A Prometheus recorder for twite's metrics, and the route serving them.
///
/// It uses twite's histogram buckets.
///
/// ```no_run
/// use twite_runtime::Router;
/// use twite_runtime::extract::Text;
/// use twite_runtime::telemetry::Prometheus;
///
/// let prometheus =
///     Prometheus::install().expect("no other recorder is installed");
/// let app: Router = Router::new()
///     .route("/hello", || async { Text::from("hello") })
///     .merge(prometheus.routes());
/// ```
#[cfg(feature = "prometheus")]
#[cfg_attr(docsrs, doc(cfg(feature = "prometheus")))]
#[derive(Debug, Clone)]
pub struct Prometheus {
    handle: metrics_exporter_prometheus::PrometheusHandle,
}

#[cfg(feature = "prometheus")]
impl Prometheus {
    /// Installs the recorder, and describes twite's metrics in it.
    ///
    /// # Errors
    ///
    /// If a recorder is already installed: a process has only one.
    pub fn install() -> Result<Self, metrics_exporter_prometheus::BuildError> {
        use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};

        let handle = PrometheusBuilder::new()
            .set_buckets_for_metric(Matcher::Suffix("duration".to_owned()), DURATION_BUCKETS)?
            .set_buckets_for_metric(Matcher::Full(BATCH_SIZE.to_owned()), BATCH_SIZE_BUCKETS)?
            .install_recorder()?;
        describe();
        Ok(Self { handle })
    }

    /// The route serving the metrics at [`METRICS`], in Prometheus's text
    /// format. Each scrape also runs the recorder's upkeep, which keeps its
    /// histograms bounded.
    pub fn routes<S>(&self) -> crate::Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        let handle = self.handle.clone();
        let route = axum::routing::get(move || {
            handle.run_upkeep();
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
        });
        crate::Router::unlimited(axum::Router::new().route(METRICS, route), [METRICS])
    }

    /// The recorder's handle, to render the metrics elsewhere.
    #[must_use]
    pub fn handle(&self) -> &metrics_exporter_prometheus::PrometheusHandle {
        &self.handle
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::extract::Request;
    use axum::http::{Method, StatusCode};
    use twite_core::Error;

    use super::{
        BATCH_DURATION, BATCH_QUEUE_DURATION, BATCH_SIZE, HTTP_ACTIVE_REQUESTS,
        HTTP_REQUEST_DURATION, TASK_ACTIVE, TASK_DURATION, TASK_FINISHED,
    };
    use crate::Router;
    use crate::batch::{Batch, Fixed, batch};
    use crate::extract::{Json, Text};
    use crate::task::task;
    use crate::testing::{Metric, install_metrics, metric, request, send, send_all};

    fn post(path: &str) -> Request {
        request(Method::POST, path, Some("1"))
    }

    /// The application, with the usual layers.
    fn app(router: Router) -> axum::Router {
        router.layer(crate::middleware::Layers::new()).into()
    }

    #[tokio::test]
    async fn every_response_has_a_request_id() {
        let app = app(Router::new().route("/id", || async { Text::from("ok") }));

        let reply = send(&app, post("/id")).await;
        let generated = reply.headers["x-request-id"].to_str().unwrap();
        assert!(uuid::Uuid::try_parse(generated).is_ok(), "{generated}");

        let mut request = post("/nope");
        request
            .headers_mut()
            .insert("x-request-id", "client-id".parse().unwrap());
        let reply = send(&app, request).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(reply.headers["x-request-id"], "client-id");
    }

    #[tokio::test]
    async fn requests_are_counted_by_route_status_and_error_kind() {
        install_metrics();
        let app = app(Router::new()
            .route("/telemetry/ok", || async { Text::from("ok") })
            .route("/telemetry/forbidden", || async {
                Err::<(), _>(Error::forbidden("no"))
            }));

        send(&app, post("/telemetry/ok")).await;
        send(&app, post("/telemetry/forbidden")).await;

        let ok = [
            ("http.route", "/telemetry/ok"),
            ("http.response.status_code", "200"),
        ];
        assert!(
            matches!(metric(HTTP_REQUEST_DURATION, &ok), Some(Metric::Histogram(values)) if values.len() == 1)
        );
        let forbidden = [
            ("http.route", "/telemetry/forbidden"),
            ("error.type", "forbidden"),
        ];
        assert!(
            matches!(metric(HTTP_REQUEST_DURATION, &forbidden), Some(Metric::Histogram(values)) if values.len() == 1)
        );
        assert_eq!(
            metric(HTTP_ACTIVE_REQUESTS, &[("http.route", "/telemetry/ok")]),
            Some(Metric::Gauge(0.0)),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn streamed_requests_are_measured_until_the_body_ends() {
        use futures_util::StreamExt as _;

        async fn slow() -> twite_core::Result<crate::response::ndjson::Ndjson<i32>> {
            let items = futures_util::stream::iter([1, 2]).then(|n| async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok::<_, Error>(n)
            });
            crate::response::ndjson::Ndjson::new(items).await
        }
        install_metrics();
        let app = app(Router::new().route("/telemetry/stream", slow));

        let reply = send(&app, post("/telemetry/stream")).await;
        assert_eq!(reply.body, "1\n2\n");

        // 5 s before the headers, 5 more while the body streams.
        let route = [("http.route", "/telemetry/stream")];
        match metric(HTTP_REQUEST_DURATION, &route) {
            Some(Metric::Histogram(values)) => {
                assert_eq!(values.len(), 1);
                assert!(values[0] >= 10.0, "{values:?}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            metric(HTTP_ACTIVE_REQUESTS, &route),
            Some(Metric::Gauge(0.0))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn batches_are_measured_under_their_route() {
        async fn echo(Batch(inputs): Batch<Json<u32>>) -> Batch<Json<u32>> {
            inputs.into_iter().collect()
        }
        install_metrics();
        let app = app(Router::new().route(
            "/telemetry/batch",
            batch(echo).schedule(Fixed::new(Duration::from_millis(5))),
        ));

        let replies = send_all(
            &app,
            vec![post("/telemetry/batch"), post("/telemetry/batch")],
        )
        .await;
        assert!(replies.iter().all(|reply| reply.status.is_success()));

        let labels = [("batch", "/telemetry/batch")];
        assert_eq!(
            metric(BATCH_SIZE, &labels),
            Some(Metric::Histogram(vec![2.0]))
        );
        assert!(
            matches!(metric(BATCH_QUEUE_DURATION, &labels), Some(Metric::Histogram(values)) if values.len() == 2)
        );
        assert!(
            matches!(metric(BATCH_DURATION, &labels), Some(Metric::Histogram(values)) if values.len() == 1)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tasks_are_counted_by_route_and_status() {
        install_metrics();
        let app =
            app(Router::new().route("/telemetry/task", task(|| async { Text::from("done") })));

        assert_eq!(
            send(&app, post("/telemetry/task")).await.status,
            StatusCode::ACCEPTED
        );
        tokio::time::sleep(Duration::from_millis(1)).await;

        let route = ("route", "/telemetry/task");
        assert_eq!(
            metric(TASK_FINISHED, &[route, ("status", "completed")]),
            Some(Metric::Counter(1))
        );
        assert!(
            matches!(metric(TASK_DURATION, &[route]), Some(Metric::Histogram(values)) if values.len() == 1)
        );
        // Pending, then running, then neither.
        assert_eq!(metric(TASK_ACTIVE, &[route]), Some(Metric::Gauge(0.0)));
    }

    #[cfg(feature = "prometheus")]
    #[tokio::test]
    async fn metrics_are_served_in_prometheus_format() {
        use metrics_exporter_prometheus::PrometheusBuilder;

        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!(super::TASK_FINISHED, "route" => "/x", "status" => "completed")
                .increment(3);
        });
        let app = axum::Router::from(super::Prometheus { handle }.routes());

        let reply = crate::testing::get(&app, "/metrics").await;
        assert_eq!(reply.status, StatusCode::OK);
        let body = reply.body.as_str().unwrap();
        assert!(
            body.contains("twite_task_finished{route=\"/x\",status=\"completed\"} 3"),
            "{body}"
        );
    }

    #[cfg(feature = "prometheus")]
    #[tokio::test]
    async fn prometheus_cannot_replace_an_installed_recorder() {
        install_metrics();
        assert!(super::Prometheus::install().is_err());
    }
}
