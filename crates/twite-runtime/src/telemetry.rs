//! Logs, traces and metrics.
//!
//! [`Server`](crate::Server) adds all of it:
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
//!   picks the exporter; with the `prometheus` feature,
//!   [`Server::prometheus`](crate::Server::prometheus) installs one and serves
//!   `/metrics`. HTTP metrics follow OpenTelemetry's naming; twite's own start
//!   with `twite.`:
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

use std::time::Duration;

use axum::extract::{MatchedPath, Request};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use metrics::{
    Gauge, Unit, describe_counter, describe_gauge, describe_histogram, gauge, histogram,
};
use tokio::time::Instant;
use tower_http::classify::{ServerErrorsAsFailures, SharedClassifier};
use tower_http::request_id::RequestId;
use tower_http::trace::{DefaultOnBodyChunk, DefaultOnEos, MakeSpan, OnResponse};
use tracing::{Level, Span};
use twite_core::ErrorKind;

use crate::server::{LIVEZ, METRICS, READYZ};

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
/// How many requests a batcher rejected, by `reason`: `queue_full` or
/// `latency_exceeded`.
pub const BATCH_REJECTED: &str = "twite.batch.rejected";
/// How many tasks are pending or running, by `status`.
pub const TASK_ACTIVE: &str = "twite.task.active";
/// How many tasks finished, by `status`: completed, failed or canceled.
pub const TASK_FINISHED: &str = "twite.task.finished";
/// How long task handlers ran, in seconds.
pub const TASK_DURATION: &str = "twite.task.duration";

/// Histogram buckets for durations in seconds, from 5 ms to a minute.
pub const DURATION_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];
/// Histogram buckets for batch sizes.
pub const BATCH_SIZE_BUCKETS: &[f64] = &[1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0];

/// Gives every metric twite records its unit and description, in the
/// installed recorder. Call it after installing one;
/// [`Server::prometheus`](crate::Server::prometheus) does.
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
}

/// The request span layer [`Server`](crate::Server) uses; see
/// [`trace_layer`].
pub type TraceLayer = tower_http::trace::TraceLayer<
    SharedClassifier<ServerErrorsAsFailures>,
    MakeRequestSpan,
    (),
    OnRequestEnd,
    DefaultOnBodyChunk,
    DefaultOnEos,
    (),
>;

/// A layer that runs each request in a `request` span, as described in the
/// [module documentation](self). Request ids are read from the
/// `x-request-id` header, so put it inside tower-http's request id layers.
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

/// An axum middleware recording [`HTTP_REQUEST_DURATION`] and
/// [`HTTP_ACTIVE_REQUESTS`]. Use it with `axum::middleware::from_fn`.
pub async fn record_http_metrics(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = route(request.extensions().get::<MatchedPath>()).to_owned();
    let active = gauge!(HTTP_ACTIVE_REQUESTS, &http_labels(&method, &route));
    active.increment(1.0);
    // Decrements even if the request is dropped before it is answered.
    let _active = Decrement(active);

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
    histogram!(HTTP_REQUEST_DURATION, &labels).record(started.elapsed().as_secs_f64());
    response
}

fn http_labels(method: &Method, route: &str) -> Vec<(&'static str, String)> {
    vec![
        ("http.request.method", method.as_str().to_owned()),
        ("http.route", route.to_owned()),
    ]
}

/// The route pattern of a request, such as `/tasks/{id}`, or an empty string
/// for requests that matched no route.
pub(crate) fn route(matched: Option<&MatchedPath>) -> &str {
    matched.map_or("", MatchedPath::as_str)
}

/// Whether a route is a probe or a scrape, logged at `TRACE`.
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

/// Installs a Prometheus recorder with twite's histogram buckets, and
/// describes twite's metrics in it.
#[cfg(feature = "prometheus")]
pub(crate) fn install_prometheus()
-> Result<metrics_exporter_prometheus::PrometheusHandle, metrics_exporter_prometheus::BuildError> {
    use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};

    let handle = PrometheusBuilder::new()
        .set_buckets_for_metric(Matcher::Suffix("duration".to_owned()), DURATION_BUCKETS)?
        .set_buckets_for_metric(Matcher::Full(BATCH_SIZE.to_owned()), BATCH_SIZE_BUCKETS)?
        .install_recorder()?;
    describe();
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::Json;
    use axum::extract::Request;
    use axum::http::{Method, StatusCode};
    use twite_core::Error;

    use super::{
        BATCH_DURATION, BATCH_QUEUE_DURATION, BATCH_SIZE, HTTP_ACTIVE_REQUESTS,
        HTTP_REQUEST_DURATION, TASK_ACTIVE, TASK_DURATION, TASK_FINISHED,
    };
    use crate::batch::{Batch, Fixed, batch};
    use crate::task::task;
    use crate::testing::{Metric, install_metrics, metric, request, send, send_all};
    use crate::{Router, Server};

    fn post(path: &str) -> Request {
        request(Method::POST, path, Some("1"))
    }

    #[tokio::test]
    async fn every_response_has_a_request_id() {
        let app = Server::new(Router::new().route("/id", || async { "ok" })).into_router();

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
        let app = Server::new(
            Router::new()
                .route("/telemetry/ok", || async { "ok" })
                .route("/telemetry/forbidden", || async { Error::forbidden("no") }),
        )
        .into_router();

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
    async fn batches_are_measured_under_their_route() {
        async fn echo(Batch(inputs): Batch<Json<u32>>) -> Batch<Json<u32>> {
            inputs.into_iter().collect()
        }
        install_metrics();
        let app = Server::new(Router::new().route(
            "/telemetry/batch",
            batch(echo).schedule(Fixed::new(Duration::from_millis(5))),
        ))
        .into_router();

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
        let app = Server::new(Router::new().route("/telemetry/task", task(|| async { "done" })))
            .into_router();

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
        let app = axum::Router::new().route(
            crate::server::METRICS,
            crate::server::metrics_endpoint(handle),
        );

        let reply = send(&app, request(Method::GET, "/metrics", None)).await;
        assert_eq!(reply.status, StatusCode::OK);
        let body = reply.body.as_str().unwrap();
        assert!(
            body.contains("twite_task_finished{route=\"/x\",status=\"completed\"} 3"),
            "{body}"
        );
    }

    #[cfg(feature = "prometheus")]
    #[tokio::test]
    async fn prometheus_gives_way_to_an_installed_recorder() {
        install_metrics();
        let app = Server::new(Router::new()).prometheus().into_router();

        let reply = send(&app, request(Method::GET, "/metrics", None)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    }
}
