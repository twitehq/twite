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

/// A configuration with `[server]` settings, such as `timeout = "1s"`.
pub(crate) fn server(settings: &str) -> crate::config::LoadedConfig {
    crate::config::LoadedConfig::from_toml(&format!("[server]\n{settings}")).unwrap()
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

/// A `POST` request with a body of `content_type`.
pub(crate) fn post_body(path: &str, content_type: &str, body: impl Into<Body>) -> Request {
    Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(CONTENT_TYPE, content_type)
        .body(body.into())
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

/// Sends a `GET` request with no body.
pub(crate) async fn get(app: &axum::Router, path: &str) -> Reply {
    send(app, request(Method::GET, path, None)).await
}

/// Sends a `POST` request with a JSON body.
pub(crate) async fn post(app: &axum::Router, path: &str, json: &str) -> Reply {
    send(app, request(Method::POST, path, Some(json))).await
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

/// A stream of the given items, for streaming responses.
pub(crate) fn stream_of<T: Send + 'static>(
    items: Vec<twite_core::Result<T>>,
) -> impl futures_util::Stream<Item = twite_core::Result<T>> + Send + 'static {
    futures_util::stream::iter(items)
}

/// A response's content type and body text.
pub(crate) async fn read_response(
    response: impl crate::response::IntoResponse,
) -> (String, String) {
    let response = response.into_response();
    let content_type = response.headers()[CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_owned();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (content_type, String::from_utf8(bytes.to_vec()).unwrap())
}

/// One part of a multipart test request.
#[cfg(feature = "multipart")]
pub(crate) struct Part {
    name: &'static str,
    file_name: Option<&'static str>,
    content_type: Option<&'static str>,
    data: Vec<u8>,
}

#[cfg(feature = "multipart")]
impl Part {
    pub(crate) fn text(name: &'static str, text: &str) -> Self {
        Self {
            name,
            file_name: None,
            content_type: None,
            data: text.as_bytes().to_vec(),
        }
    }

    pub(crate) fn file(
        name: &'static str,
        file_name: &'static str,
        content_type: &'static str,
        data: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            name,
            file_name: Some(file_name),
            content_type: Some(content_type),
            data: data.into(),
        }
    }
}

/// A `multipart/form-data` request.
#[cfg(feature = "multipart")]
pub(crate) fn multipart(path: &str, parts: &[Part]) -> Request {
    const BOUNDARY: &str = "twite-test-boundary";
    let mut body = Vec::new();
    for part in parts {
        body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        let file_name = part
            .file_name
            .map(|file_name| format!("; filename=\"{file_name}\""))
            .unwrap_or_default();
        let disposition = format!(
            "Content-Disposition: form-data; name=\"{}\"{file_name}",
            part.name
        );
        body.extend_from_slice(disposition.as_bytes());
        body.extend_from_slice(b"\r\n");
        if let Some(content_type) = part.content_type {
            body.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(&part.data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(
            CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .unwrap()
}

/// Settings for a test model named `$model`, with none: what
/// `#[derive(Config)]` with `#[config(model)]` writes.
macro_rules! model_settings {
    ($name:ident = $model:literal) => {
        #[derive(Clone, PartialEq, serde::Deserialize)]
        struct $name {}

        impl $crate::config::Config for $name {
            const SECTION: &str = concat!("models.", $model);
        }

        impl $crate::model::ModelConfig for $name {
            const NAME: &str = $model;
        }
    };
}

pub(crate) use model_settings;
