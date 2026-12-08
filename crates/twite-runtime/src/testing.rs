//! Test helpers shared by the modules' tests.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, Method, StatusCode};
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use serde_json::Value;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

/// A response, read whole.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    /// The body as JSON, or as a JSON string if it is not JSON, or `null`
    /// if it is empty.
    pub(crate) body: Value,
}

/// A request with no body, or with a JSON body.
pub(crate) fn request(method: Method, path: &str, json: Option<&str>) -> Request {
    let builder = Request::builder().method(method).uri(path);
    match json {
        Some(json) => builder
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(json.to_owned())),
        None => builder.body(Body::empty()),
    }
    .unwrap()
}

/// Sends a request to the app and reads the response.
pub(crate) async fn send(app: &axum::Router, request: Request) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    Reply {
        status,
        headers,
        body,
    }
}

/// Sends every request at once, and returns the replies in request order.
pub(crate) async fn send_all(app: &axum::Router, requests: Vec<Request>) -> Vec<Reply> {
    let mut calls = JoinSet::new();
    for (index, request) in requests.into_iter().enumerate() {
        let app = app.clone();
        calls.spawn(async move { (index, send(&app, request).await) });
    }
    let mut replies: Vec<_> = calls.join_all().await;
    replies.sort_by_key(|(index, _)| *index);
    replies.into_iter().map(|(_, reply)| reply).collect()
}

/// A recorded metric, summed over every label set that matched.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Metric {
    Counter(u64),
    Gauge(f64),
    Histogram(Vec<f64>),
}

type Key = (String, Vec<(String, String)>);

struct Recorded {
    snapshotter: Snapshotter,
    /// Every value drained from the recorder so far: its snapshots reset
    /// what they read, and tests run in parallel.
    values: Mutex<HashMap<Key, Metric>>,
}

/// Installs a debugging recorder for the whole test process, once.
fn recorded() -> &'static Recorded {
    static RECORDED: OnceLock<Recorded> = OnceLock::new();
    RECORDED.get_or_init(|| {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        recorder
            .install()
            .expect("no other metrics recorder is installed in tests");
        Recorded {
            snapshotter,
            values: Mutex::default(),
        }
    })
}

/// Makes sure the test recorder is installed, before anything that records.
pub(crate) fn install_metrics() {
    recorded();
}

/// The value of metric `name` over every label set that includes `labels`,
/// or `None` if none was recorded.
pub(crate) fn metric(name: &str, labels: &[(&str, &str)]) -> Option<Metric> {
    let recorded = recorded();
    let mut values = recorded.values.lock().unwrap();
    for (key, _, _, value) in recorded.snapshotter.snapshot().into_vec() {
        let key = key.key();
        let labels = key
            .labels()
            .map(|label| (label.key().to_owned(), label.value().to_owned()))
            .collect();
        let slot = values.entry((key.name().to_owned(), labels));
        match value {
            DebugValue::Counter(n) => match slot.or_insert(Metric::Counter(0)) {
                Metric::Counter(total) => *total += n,
                _ => unreachable!("a metric keeps its kind"),
            },
            DebugValue::Gauge(n) => match slot.or_insert(Metric::Gauge(0.0)) {
                Metric::Gauge(total) => *total += n.into_inner(),
                _ => unreachable!("a metric keeps its kind"),
            },
            DebugValue::Histogram(ns) => match slot.or_insert(Metric::Histogram(Vec::new())) {
                Metric::Histogram(all) => all.extend(ns.into_iter().map(|n| n.0)),
                _ => unreachable!("a metric keeps its kind"),
            },
        }
    }

    values
        .iter()
        .filter(|((key_name, key_labels), _)| {
            key_name == name
                && labels
                    .iter()
                    .all(|(k, v)| key_labels.iter().any(|(kk, vv)| kk == k && vv == v))
        })
        .map(|(_, value)| value.clone())
        .reduce(|a, b| match (a, b) {
            (Metric::Counter(a), Metric::Counter(b)) => Metric::Counter(a + b),
            (Metric::Gauge(a), Metric::Gauge(b)) => Metric::Gauge(a + b),
            (Metric::Histogram(mut a), Metric::Histogram(b)) => {
                a.extend(b);
                Metric::Histogram(a)
            }
            _ => unreachable!("a metric keeps its kind"),
        })
}
