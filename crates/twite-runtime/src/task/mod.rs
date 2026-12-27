//! Tasks: endpoints that answer at once and run in the background.
//!
//! [`task`] turns any endpoint into one that accepts the request, answers
//! `202 Accepted` with the task's [`TaskInfo`] and its location, and runs the
//! handler in the background. Clients follow the task through routes under
//! the endpoint's path, here `/summarize`:
//!
//! | Route | Answer |
//! |---|---|
//! | `GET /summarize/tasks/{id}` | The task's [`TaskInfo`]: its status and timestamps. With `?wait=30`, waits up to 30 seconds for the task to finish first. |
//! | `GET /summarize/tasks/{id}/result` | The handler's response, once the task has finished. |
//! | `POST /summarize/tasks/{id}/cancel` | Cancels the task, stopping its handler. |
//! | `POST /summarize/tasks/{id}/retry` | Runs a failed or cancelled task again, as a new task. |
//! | `DELETE /summarize/tasks/{id}` | Removes the task and its result, cancelling it first. |
//!
//! The task routes are the endpoint's: they get its middleware, such as
//! authentication, and its nesting. They answer only for the tasks submitted
//! at the same path: when the path has parameters, such as
//! `/users/{user}/summarize`, a task submitted for `alice` is not found under
//! `/users/bob/summarize/tasks/{id}`.
//!
//! ```
//! use std::time::Duration;
//!
//! use twite_runtime::Router;
//! use twite_runtime::extract::Json;
//! use twite_runtime::task::{Tasks, task};
//!
//! async fn summarize(Json(text): Json<String>) -> Json<String> {
//!     Json(text.split('.').next().unwrap_or_default().to_owned())
//! }
//!
//! // A task may run for an hour; at most 4 run at once.
//! let app: Router = Router::new()
//!     .route(
//!         "/summarize",
//!         task(summarize).timeout(Duration::from_hours(1)),
//!     )
//!     .tasks(Tasks::new().max_running(4));
//! ```
//!
//! # Running
//!
//! A task finishes [`Completed`](TaskStatus::Completed) when its handler
//! answers with a success status, and [`Failed`](TaskStatus::Failed) when it
//! answers with an error status, which includes a request its extractors
//! reject, panics, or runs out of time, with the code [`TASK_TIMED_OUT`]. Its
//! time is its route's [`timeout`](crate::endpoint::Endpoint::timeout) if it
//! sets one, and the [`Tasks::timeout`] otherwise, from when it starts
//! running; the application's timeout only covers accepting it.
//!
//! A task starts once a slot is free and the [models](crate::model) its
//! route uses are loaded, and runs on those instances. While one loads, such
//! as during a [replacement](crate::model::Models::replace), it stays
//! pending, and new tasks and retries at its route are refused with the code
//! [`MODEL_LOADING`](crate::model::MODEL_LOADING). Either way its response is
//! kept, and `GET .../tasks/{id}/result` answers with it as it was.
//!
//! A [streamed](crate::response) response is kept whole once its stream ends,
//! up to the [`max_result_size`](Tasks::max_result_size).
//!
//! # Waiting
//!
//! Unfinished tasks are answered with `Retry-After`, the seconds to wait
//! before asking again. Instead of polling, a client can wait for a task with
//! `GET .../tasks/{id}?wait=30`, or submit it with `Prefer: wait=30` (RFC
//! 7240): if the task finishes in time, the answer is its result rather than
//! `202 Accepted`. Both wait at most the [`max_wait`](Tasks::max_wait), and
//! `Prefer: wait=` also within the route's timeout, which covers submitting
//! the task.
//!
//! # Idempotency
//!
//! A request with an `Idempotency-Key` header submits a task once: the same
//! key on the same route, with the same request, answers with the task it
//! made, and with a different request is an
//! [`Unprocessable`](twite_core::ErrorKind::Unprocessable) error with the code
//! [`IDEMPOTENCY_KEY_REUSED`]. The key is kept as long as its task.
//!
//! # Running again
//!
//! A task keeps its request until it completes, without the
//! [sensitive headers](Tasks::sensitive_headers) such as `Authorization`.
//! A retry, or a pending task a durable [store] resumes after a
//! restart, sends that request through the application again, with its
//! middleware: a retry adds the sensitive headers of the retry request, so
//! the client's current credentials apply, and a resumed task runs without
//! them. A request a middleware rejects fails the task with that response.
//! Tasks that were running when the process stopped fail with the code
//! [`TASK_INTERRUPTED`] once the application is built again.
//!
//! The router keeps its tasks in memory unless given [`Tasks`] with
//! [`Router::tasks`](crate::Router::tasks); converting it into the
//! application sets them up, and picks up the tasks a durable store kept.

mod openapi;
mod status;
pub mod store;
mod tasks;

use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRequestParts, MatchedPath, OriginalUri, Request};
use axum::handler::Handler;
use axum::http::header::{CONTENT_TYPE, LOCATION, RETRY_AFTER};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use axum::{Json, RequestExt as _};
use schemars::JsonSchema;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tower::ServiceExt as _;
use twite_core::{Error, Result};
use uuid::Uuid;

pub use self::status::{
    IDEMPOTENCY_KEY_REUSED, TASK_FINISHED, TASK_INTERRUPTED, TASK_NOT_FINISHED, TASK_NOT_FOUND,
    TASK_NOT_RETRYABLE, TASK_RESULT_TOO_LARGE, TASK_TIMED_OUT, TaskInfo, TaskStatus, UnknownStatus,
};
use self::store::{Idempotency, StoredRequest};
use self::tasks::Scope;
pub use self::tasks::Tasks;
use crate::endpoint::{self, Endpoint, EndpointRoutes, IntoEndpoint, RouteTimeout};
use crate::model::{Accepted, Admission, Instances, Registry, RouteModels};

/// Where an endpoint's task routes are, under its path.
const TASKS: &str = "/tasks";

/// The name of the task id's parameter in the task routes' paths. The
/// handlers read the id by splitting the request's path, not by this name.
const TASK_ID: &str = "task_id";

/// The longest `Idempotency-Key` accepted.
const MAX_IDEMPOTENCY_KEY: usize = 255;

/// Turns an endpoint into a task, which runs in the background.
///
/// Requests are accepted at once. See the [module documentation](self).
///
/// `endpoint` is any endpoint, including a [`batch`](crate::batch::batch):
/// `task(batch(embed))` runs batched work as tasks. Its limits become the
/// task's, so its timeout is how long the task may run.
pub fn task<E>(endpoint: E) -> Endpoint<Task<E>> {
    Endpoint::new(Task { endpoint })
}

/// The kind of a task [`Endpoint`]; see [`task`].
#[must_use]
#[derive(Clone)]
pub struct Task<E> {
    endpoint: E,
}

impl<E> fmt::Debug for Task<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Task").finish_non_exhaustive()
    }
}

/// The [`IntoEndpoint`] marker of a task endpoint.
#[doc(hidden)]
#[derive(Debug)]
pub struct TaskEndpoint<M>(PhantomData<fn() -> M>);

/// A task endpoint brings its task routes, under its path.
impl<E, M, S> IntoEndpoint<TaskEndpoint<M>, S> for Task<E>
where
    E: IntoEndpoint<M, S>,
    S: Clone + Send + Sync + 'static,
{
    fn into_routes(self, path: &str) -> EndpointRoutes<S> {
        let inner = self.endpoint.into_routes(path);
        let mut routes = routes(path);
        if let Some(extra) = inner.extra {
            routes = routes.merge(extra);
        }
        let (operation, mut extra_operations) = self::openapi::operations(path, &inner.operation);
        extra_operations.extend(inner.extra_operations);
        EndpointRoutes {
            handler: post(TaskRun(inner.handler)),
            limits: inner.limits,
            operation,
            extra: Some(routes),
            extra_operations,
            uses: inner.uses,
            task: true,
        }
    }
}

/// A task endpoint's handler: accepts tasks, and runs them with the
/// endpoint's own handler.
#[derive(Clone)]
struct TaskRun<S>(MethodRouter<S>);

/// The [`Handler`] marker of a [`TaskRun`].
struct TaskRunMarker;

impl<S> Handler<TaskRunMarker, S> for TaskRun<S>
where
    S: Clone + Send + Sync + 'static,
{
    type Future = Pin<Box<dyn Future<Output = Response> + Send>>;

    fn call(self, request: Request, state: S) -> Self::Future {
        Box::pin(async move {
            match accept(self.0, request, state).await {
                Ok(response) | Err(response) => response,
            }
        })
    }
}

/// The extension of a request [`Tasks`] sends through the router itself, to
/// run a stored task: a pending task resumed after a restart, or a retry.
#[derive(Debug, Clone, Copy)]
struct Resume(Uuid);

/// The extension of the response to a [`Resume`] request, once a task
/// endpoint has scheduled it.
#[derive(Debug, Clone, Copy)]
struct Resumed;

/// Reads the request's body, so the handler can run after the response is
/// sent, and submits the task; or schedules a stored task [`Tasks`] sent.
async fn accept<S>(
    handler: MethodRouter<S>,
    mut request: Request,
    state: S,
) -> Result<Response, Response>
where
    S: Clone + Send + Sync + 'static,
{
    let tasks = request
        .extensions()
        .get::<Tasks>()
        .cloned()
        .ok_or_else(|| tasks::not_set_up().into_response())?;
    let timeout = request
        .extensions()
        .get::<RouteTimeout>()
        .map(|timeout| timeout.0)
        .or_else(|| tasks.run_timeout());

    // What the task runs on: taken once it has a slot, and waited for while
    // it is pending, not running, while one loads.
    let models = route_models(
        request.extensions().get::<Registry>(),
        request
            .extensions()
            .get::<MatchedPath>()
            .map_or("", MatchedPath::as_str),
    );

    if let Some(Resume(id)) = request.extensions_mut().remove::<Resume>() {
        tasks.schedule(id, timeout, models, move |instances| {
            run(handler, request, state, instances)
        });
        let mut response = StatusCode::ACCEPTED.into_response();
        response.extensions_mut().insert(Resumed);
        return Ok(response);
    }

    let route = normalize(crate::telemetry::route(
        request.extensions().get::<MatchedPath>(),
    ))
    .to_owned();
    let key = idempotency_key(request.headers()).map_err(IntoResponse::into_response)?;
    let wait = prefer_wait(request.headers());
    // The URI as the client sent it, outside any nesting, to send it through
    // the whole router again.
    let uri = request
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| request.uri().clone(), |original| original.0.clone());
    let path = normalize(uri.path()).to_owned();
    let scope = Scope {
        route: &route,
        path: &path,
    };

    // The body is read whole within the route's body size limit, as the
    // extractors would.
    let (parts, body) = request.with_limited_body().into_parts();
    let body = to_bytes(body, usize::MAX)
        .await
        .map_err(|error| endpoint::body_error(error).into_response())?;
    let stored = StoredRequest {
        method: parts.method.clone(),
        uri,
        headers: tasks.kept_headers(&parts.headers),
        body: body.clone(),
    };
    let idempotency = key.map(|key| Idempotency {
        fingerprint: fingerprint(&stored),
        key,
    });
    let request = Request::from_parts(parts, Body::from(body));

    let submitted = tasks
        // A new task is refused while a model it uses loads, as a new
        // request is: only work already accepted waits.
        .submit(scope, stored, idempotency, || refuse_while_loading(&models))
        .await
        .map_err(IntoResponse::into_response)?;
    if submitted.is_new {
        tasks.schedule(submitted.id, timeout, models, move |instances| {
            run(handler, request, state, instances)
        });
    }

    let mut info = submitted.info;
    if let Some(wait) = wait {
        info = tasks
            .wait_in(Some(scope), &info.id, wait)
            .await
            .map_err(IntoResponse::into_response)?;
        if info.status.is_finished() {
            return tasks
                .result(Some(scope), &info.id)
                .await
                .map_err(IntoResponse::into_response);
        }
    }
    Ok(accepted(&path, info))
}

/// The models the route at `path` uses, if the application has any.
fn route_models(registry: Option<&Registry>, path: &str) -> RouteModels {
    registry
        .map(|registry| registry.models_for(path))
        .unwrap_or_default()
}

/// The error for a new task while a model its route uses is loading.
fn refuse_while_loading(models: &RouteModels) -> Result<()> {
    match models.take() {
        Admission::Loading(error, _) => Err(error),
        Admission::Ready(_) => Ok(()),
    }
}

/// Runs the endpoint's handler on a task's request: accepted, with the
/// instances of the models it uses that it took when it started.
async fn run<S>(
    handler: MethodRouter<S>,
    mut request: Request,
    state: S,
    instances: Instances,
) -> Response
where
    S: Clone + Send + Sync + 'static,
{
    request.extensions_mut().insert(Accepted(instances));
    let Ok(response) = handler.with_state::<()>(state).oneshot(request).await;
    response
}

/// The answer to a task submitted at `path`: `202 Accepted`, where to follow
/// it, and when to ask.
fn accepted(path: &str, info: TaskInfo) -> Response {
    let location = HeaderValue::try_from(format!("{}{TASKS}/{}", base(path), info.id))
        .expect("a task's location is a valid header value");
    (
        StatusCode::ACCEPTED,
        [
            (LOCATION, location),
            (RETRY_AFTER, HeaderValue::from(1_u16)),
        ],
        Json(info),
    )
        .into_response()
}

/// The request's `Idempotency-Key`, without the quotes of a structured
/// field string.
fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let invalid = || {
        Error::invalid_input(format!(
            "The Idempotency-Key must be 1 to {MAX_IDEMPOTENCY_KEY} visible ASCII characters."
        ))
    };
    let key = value.to_str().map_err(|_| invalid())?.trim();
    let key = key
        .strip_prefix('"')
        .and_then(|key| key.strip_suffix('"'))
        .unwrap_or(key);
    if key.is_empty() || key.len() > MAX_IDEMPOTENCY_KEY {
        return Err(invalid());
    }
    Ok(Some(key.to_owned()))
}

/// The `wait` preference of the request's `Prefer` headers, in seconds.
fn prefer_wait(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get_all("prefer")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|preference| {
            let preference = preference.split(';').next()?.trim();
            let (name, value) = preference.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("wait")
                .then(|| value.trim().trim_matches('"').parse().ok())
                .flatten()
        })
        .map(Duration::from_secs)
}

/// A hash of what makes a request the same: its method, URI, content type
/// and body.
fn fingerprint(request: &StoredRequest) -> [u8; 32] {
    let content_type = request
        .headers
        .get(CONTENT_TYPE)
        .map_or(&[][..], HeaderValue::as_bytes);
    let mut hasher = Sha256::new();
    for part in [
        request.method.as_str().as_bytes(),
        request.uri.to_string().as_bytes(),
        content_type,
        &request.body,
    ] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// The task routes of the task endpoint at `path`, which report on, wait
/// for, return the results of, cancel, retry and remove its tasks.
fn routes<S>(path: &str) -> axum::Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let [task, result, cancel, retry] = route_paths(path);
    axum::Router::new()
        .route(&task, get(status).delete(delete))
        .route(&result, get(self::result))
        .route(&cancel, post(self::cancel))
        .route(&retry, post(self::retry))
}

/// The paths of the task routes of the endpoint at `path`: a task's, its
/// result's, and its cancel and retry actions'.
fn route_paths(path: &str) -> [String; 4] {
    let task = format!("{}{TASKS}/{{{}}}", base(path), task_id(path));
    let result = format!("{task}/result");
    let cancel = format!("{task}/cancel");
    let retry = format!("{task}/retry");
    [task, result, cancel, retry]
}

/// The name of the task's id in the task routes of the endpoint at `path`:
/// `task_id`, or, if its path captures one, the first of `task_id_2`, ...
/// it does not. The routes read the id by its place, not its name.
fn task_id(path: &str) -> String {
    let captures = |name: &str| {
        path.contains(&format!("{{{name}}}")) || path.contains(&format!("{{*{name}}}"))
    };
    let mut name = TASK_ID.to_owned();
    let mut number = 2;
    while captures(&name) {
        name = format!("{TASK_ID}_{number}");
        number += 1;
    }
    name
}

/// A path without a trailing slash, or `/` for the root.
pub(crate) fn normalize(path: &str) -> &str {
    match path.trim_end_matches('/') {
        "" => "/",
        trimmed => trimmed,
    }
}

/// A path to put sub-paths under: without a trailing slash, and empty for the
/// root.
fn base(path: &str) -> &str {
    path.trim_end_matches('/')
}

/// The task a request to a task route is about, and the endpoint it is
/// under: the route's path and the request's, without their last `DEPTH`
/// segments, such as `tasks/{task_id}/result`.
struct TaskPath<const DEPTH: usize> {
    id: String,
    route: String,
    path: String,
}

impl<const DEPTH: usize> TaskPath<DEPTH> {
    fn scope(&self) -> Scope<'_> {
        Scope {
            route: &self.route,
            path: &self.path,
        }
    }
}

impl<S: Send + Sync, const DEPTH: usize> FromRequestParts<S> for TaskPath<DEPTH> {
    type Rejection = Error;

    fn from_request_parts(parts: &mut Parts, _: &S) -> impl Future<Output = Result<Self>> + Send {
        let matched = parts
            .extensions
            .get::<MatchedPath>()
            .map_or("", MatchedPath::as_str);
        let uri = parts
            .extensions
            .get::<OriginalUri>()
            .map_or(&parts.uri, |original| &original.0);
        let (route, _) = split_last(matched, DEPTH);
        let (path, tail) = split_last(uri.path(), DEPTH);
        // `tail` is `tasks`, the id, then any action.
        let id = tail.get(1).copied().unwrap_or_default();
        std::future::ready(Ok(Self {
            id: id.to_owned(),
            route: normalize(route).to_owned(),
            path: normalize(path).to_owned(),
        }))
    }
}

/// Splits the last `count` segments off a path: the rest, and the segments
/// in order.
fn split_last(path: &str, count: usize) -> (&str, Vec<&str>) {
    let mut segments: Vec<&str> = path.rsplitn(count + 1, '/').collect();
    let rest = if segments.len() > count {
        segments.pop().unwrap_or_default()
    } else {
        ""
    };
    segments.reverse();
    (rest, segments)
}

/// The query of `GET .../tasks/{task_id}`.
#[derive(Debug, Deserialize, JsonSchema)]
struct StatusQuery {
    /// How many seconds to wait for the task to finish.
    wait: Option<u64>,
}

async fn status(
    tasks: Tasks,
    task: TaskPath<2>,
    query: std::result::Result<axum::extract::Query<StatusQuery>, QueryRejection>,
) -> Result<Response> {
    let axum::extract::Query(query) = query?;
    let scope = Some(task.scope());
    let info = match query.wait {
        Some(seconds) => {
            tasks
                .wait_in(scope, &task.id, Duration::from_secs(seconds))
                .await?
        }
        None => tasks.info_in(scope, &task.id).await?,
    };
    let mut response = Json(&info).into_response();
    if !info.status.is_finished() {
        response
            .headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from(1_u16));
    }
    Ok(response)
}

async fn result(tasks: Tasks, task: TaskPath<3>) -> Result<Response> {
    tasks.result(Some(task.scope()), &task.id).await
}

async fn cancel(tasks: Tasks, task: TaskPath<3>) -> Result<Json<TaskInfo>> {
    tasks
        .cancel_in(Some(task.scope()), &task.id)
        .await
        .map(Json)
}

async fn retry(
    tasks: Tasks,
    task: TaskPath<3>,
    registry: Option<axum::Extension<Registry>>,
    headers: HeaderMap,
) -> Result<Response> {
    // A new task, refused while a model it uses loads.
    let registry = registry.map(|axum::Extension(registry)| registry);
    let models = route_models(registry.as_ref(), &task.route);
    let info = tasks
        .retry(task.scope(), &task.id, &headers, || {
            refuse_while_loading(&models)
        })
        .await?;
    Ok(accepted(&task.path, info))
}

async fn delete(tasks: Tasks, task: TaskPath<2>) -> Result<StatusCode> {
    tasks.delete_in(Some(task.scope()), &task.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    // Task tests. They run on tokio's paused clock, so time advances only when
    // every task waits, and long-running handlers finish at once.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::http::header::{AUTHORIZATION, LOCATION, RETRY_AFTER};
    use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
    use serde_json::Value;
    use twite_core::Error;

    use super::store::{MemoryStore, TaskRecord, TaskStore as _};
    use super::{
        IDEMPOTENCY_KEY_REUSED, TASK_FINISHED, TASK_INTERRUPTED, TASK_NOT_FINISHED, TASK_NOT_FOUND,
        TASK_NOT_RETRYABLE, TASK_RESULT_TOO_LARGE, TASK_TIMED_OUT, TaskStatus, Tasks, task,
    };
    use crate::Router;
    use crate::batch::{Batch, Fixed, batch};
    use crate::extract::{Json, Local, Text};
    use crate::testing::{self, Reply};

    const SLOW: Duration = Duration::from_secs(10);

    async fn send(app: &axum::Router, method: Method, uri: &str, body: Option<&str>) -> Reply {
        send_with(app, method, uri, body, &[]).await
    }

    async fn send_with(
        app: &axum::Router,
        method: Method,
        uri: &str,
        body: Option<&str>,
        headers: &[(&str, &str)],
    ) -> Reply {
        let mut request = testing::request(method, uri, body);
        for (name, value) in headers {
            request.headers_mut().append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        testing::send(app, request).await
    }

    /// Submits a task and returns where it is.
    async fn submit(app: &axum::Router, path: &str, body: Option<&str>) -> String {
        let response = send(app, Method::POST, path, body).await;
        assert_eq!(response.status, StatusCode::ACCEPTED, "{:?}", response.body);
        location(&response)
    }

    fn location(response: &Reply) -> String {
        response.headers[LOCATION].to_str().unwrap().to_owned()
    }

    async fn status(app: &axum::Router, task: &str) -> Value {
        testing::get(app, task).await.body["status"].clone()
    }

    async fn result(app: &axum::Router, task: &str) -> Reply {
        testing::get(app, &format!("{task}/result")).await
    }

    async fn post(app: &axum::Router, task: &str, action: &str) -> Reply {
        send(app, Method::POST, &format!("{task}/{action}"), None).await
    }

    fn serve(router: Router, tasks: Tasks) -> axum::Router {
        router.tasks(tasks).into()
    }

    async fn slow() -> Text {
        tokio::time::sleep(SLOW).await;
        Text::from("done")
    }

    async fn shout(Text(text): Text) -> Text {
        Text(text.to_uppercase())
    }

    /// The request's `Authorization` header, or `none`.
    #[derive(Clone)]
    struct Credentials(String);

    /// Copies the request's `Authorization` header into its extensions, for
    /// handlers to read with [`Local`].
    async fn keep_credentials(
        mut request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        let credentials = request
            .headers()
            .get(AUTHORIZATION)
            .map_or("none", |value| value.to_str().unwrap())
            .to_owned();
        request.extensions_mut().insert(Credentials(credentials));
        next.run(request).await
    }

    /// A handler that fails on its first call and then answers with the
    /// request's `Authorization` header.
    fn fails_once() -> impl Fn(Local<Credentials>) -> std::future::Ready<Result<Text, Error>> + Clone
    {
        let calls = Arc::new(AtomicUsize::new(0));
        move |Local(Credentials(credentials))| {
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            std::future::ready(if first {
                Err(Error::unavailable("try again"))
            } else {
                Ok(Text(credentials))
            })
        }
    }

    /// `/flaky`, a [`fails_once`] task that sees the request's credentials.
    fn flaky() -> Router {
        Router::new()
            .route("/flaky", task(fails_once()))
            .layer(axum::middleware::from_fn(keep_credentials))
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_answers_at_once_and_keeps_its_response() {
        let app = serve(Router::new().route("/shout", task(shout)), Tasks::new());

        let response = testing::post(&app, "/shout", "hello").await;
        assert_eq!(response.status, StatusCode::ACCEPTED);
        assert_eq!(response.body["status"], "pending");
        assert_eq!(response.headers[RETRY_AFTER], "1");
        let id = response.body["id"].as_str().unwrap();
        let task = format!("/shout/tasks/{id}");
        assert_eq!(location(&response), task);

        tokio::time::sleep(Duration::from_millis(1)).await;
        let info = testing::get(&app, &task).await;
        assert_eq!(info.body["status"], "completed");
        assert!(info.headers.get(RETRY_AFTER).is_none());
        assert!(info.body["started_at"].is_string() && info.body["finished_at"].is_string());

        let response = result(&app, &task).await;
        assert_eq!(
            (response.status, response.body),
            (StatusCode::OK, Value::from("HELLO"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn error_responses_and_rejections_fail_the_task_and_are_kept() {
        let app = serve(
            Router::new()
                .route(
                    "/forbidden",
                    task(|| async { Err::<(), _>(Error::forbidden("no")) }),
                )
                .route("/number", task(|Json(n): Json<u32>| async move { Json(n) })),
            Tasks::new(),
        );

        let forbidden = submit(&app, "/forbidden", None).await;
        let rejected = submit(&app, "/number", Some("\"seven\"")).await;
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert_eq!(status(&app, &forbidden).await, "failed");
        let response = result(&app, &forbidden).await;
        assert_eq!(response.status, StatusCode::FORBIDDEN);
        assert_eq!(response.body["message"], "no");

        assert_eq!(status(&app, &rejected).await, "failed");
        assert_eq!(
            result(&app, &rejected).await.status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_task_fails_with_an_internal_error() {
        let app = serve(
            Router::new().route(
                "/panic",
                task(|| async {
                    panic!("secret");
                    #[expect(unreachable_code, reason = "the handler needs a return type")]
                    Text::default()
                }),
            ),
            Tasks::new(),
        );

        let id = submit(&app, "/panic", None).await;
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert_eq!(status(&app, &id).await, "failed");
        let response = result(&app, &id).await;
        assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!response.body.to_string().contains("secret"));
    }

    #[tokio::test(start_paused = true)]
    async fn max_running_keeps_extra_tasks_pending() {
        let app = serve(
            Router::new().route("/slow", task(slow)),
            Tasks::new().max_running(1),
        );

        let first = submit(&app, "/slow", None).await;
        let second = submit(&app, "/slow", None).await;
        tokio::time::sleep(SLOW / 2).await;
        assert_eq!(status(&app, &first).await, "running");
        assert_eq!(status(&app, &second).await, "pending");

        tokio::time::sleep(SLOW).await;
        assert_eq!(status(&app, &first).await, "completed");
        assert_eq!(status(&app, &second).await, "running");
    }

    /// A slow handler that records whether it ran to the end.
    fn watched() -> (
        Arc<AtomicBool>,
        impl Fn() -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Clone,
    ) {
        let finished = Arc::new(AtomicBool::new(false));
        let handler = {
            let finished = Arc::clone(&finished);
            move || {
                let finished = Arc::clone(&finished);
                Box::pin(async move {
                    tokio::time::sleep(SLOW).await;
                    finished.store(true, Ordering::SeqCst);
                }) as std::pin::Pin<Box<dyn Future<Output = ()> + Send>>
            }
        };
        (finished, handler)
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_stops_the_handler() {
        let (finished, handler) = watched();
        let app = serve(Router::new().route("/slow", task(handler)), Tasks::new());

        let id = submit(&app, "/slow", None).await;
        tokio::time::sleep(SLOW / 2).await;
        let response = post(&app, &id, "cancel").await;
        assert_eq!(
            (response.status, response.body["status"].clone()),
            (StatusCode::OK, Value::from("canceled"))
        );

        tokio::time::sleep(SLOW * 2).await;
        assert!(!finished.load(Ordering::SeqCst), "the handler kept running");
        assert_eq!(result(&app, &id).await.body["code"], TASK_FINISHED);
        let again = post(&app, &id, "cancel").await;
        assert_eq!(
            (again.status, again.body["code"].clone()),
            (StatusCode::CONFLICT, Value::from(TASK_FINISHED))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn deleting_cancels_and_removes_the_task() {
        let (finished, handler) = watched();
        let app = serve(Router::new().route("/slow", task(handler)), Tasks::new());

        let id = submit(&app, "/slow", None).await;
        tokio::time::sleep(SLOW / 2).await;
        let response = send(&app, Method::DELETE, &id, None).await;
        assert_eq!(response.status, StatusCode::NO_CONTENT);

        tokio::time::sleep(SLOW * 2).await;
        assert!(!finished.load(Ordering::SeqCst), "the handler kept running");
        let response = testing::get(&app, &id).await;
        assert_eq!(response.body["code"], TASK_NOT_FOUND);
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_tasks_and_unfinished_results_are_errors() {
        let app = serve(Router::new().route("/slow", task(slow)), Tasks::new());

        for id in ["not-a-uuid", "6f1c64e8-0b43-4a0b-9b8e-1b2c3d4e5f60"] {
            let response = testing::get(&app, &format!("/slow/tasks/{id}")).await;
            assert_eq!(
                (response.status, response.body["code"].clone()),
                (StatusCode::NOT_FOUND, Value::from(TASK_NOT_FOUND))
            );
        }

        let id = submit(&app, "/slow", None).await;
        let response = result(&app, &id).await;
        assert_eq!(
            (response.status, response.body["code"].clone()),
            (StatusCode::CONFLICT, Value::from(TASK_NOT_FINISHED))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pending_tasks_resume_after_a_restart() {
        let store = Arc::new(MemoryStore::new());
        let router = || {
            Router::new()
                .route("/slow", task(slow))
                .route("/shout", task(shout))
        };

        let before = Tasks::new().store(Arc::clone(&store)).max_running(1);
        let app = serve(router(), before.clone());
        let running = submit(&app, "/slow", None).await;
        let pending = submit(&app, "/shout", Some("again")).await;
        tokio::time::sleep(SLOW / 2).await;
        before.stop();
        drop(app);

        let app = serve(router(), Tasks::new().store(Arc::clone(&store)));
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert_eq!(status(&app, &running).await, "failed");
        assert_eq!(status(&app, &pending).await, "completed");
        assert_eq!(result(&app, &pending).await.body, "AGAIN");
    }

    #[tokio::test(start_paused = true)]
    async fn tasks_left_running_by_a_crash_fail_on_restart() {
        let store = Arc::new(MemoryStore::new());
        let mut record: TaskRecord = super::store::conformance::pending("/slow");
        record.status = TaskStatus::Running;
        let id = format!("/slow/tasks/{}", record.id);
        store.insert(record).await.unwrap();

        let tasks = Tasks::new().store(Arc::clone(&store));
        let app = serve(Router::new().route("/slow", task(slow)), tasks);
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert_eq!(status(&app, &id).await, "failed");
        assert_eq!(result(&app, &id).await.body["code"], TASK_INTERRUPTED);
    }

    #[tokio::test(start_paused = true)]
    async fn tasks_run_for_their_routes_timeout_or_the_tasks_one() {
        let router = Router::new()
            .route("/short", task(slow).timeout(SLOW / 2))
            .route("/long", task(slow).timeout(SLOW * 2))
            .route("/default", task(slow));
        // The application's own timeout only covers accepting the task.
        let app = axum::Router::from(
            router
                .config(&testing::server("timeout = 1"))
                .unwrap()
                .tasks(Tasks::new().timeout(SLOW / 4)),
        );

        let short = submit(&app, "/short", None).await;
        let long = submit(&app, "/long", None).await;
        let default = submit(&app, "/default", None).await;
        tokio::time::sleep(SLOW * 2).await;

        for id in [&short, &default] {
            assert_eq!(status(&app, id).await, "failed");
            let response = result(&app, id).await;
            assert_eq!(response.status, StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(response.body["code"], TASK_TIMED_OUT);
        }
        assert_eq!(status(&app, &long).await, "completed");
    }

    #[tokio::test(start_paused = true)]
    async fn results_over_the_size_limit_fail_the_task() {
        let app = serve(
            Router::new().route("/shout", task(shout)),
            Tasks::new().max_result_size(4),
        );

        let fits = submit(&app, "/shout", Some("abcd")).await;
        let too_large = submit(&app, "/shout", Some("abcde")).await;
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert_eq!(status(&app, &fits).await, "completed");
        assert_eq!(status(&app, &too_large).await, "failed");
        assert_eq!(
            result(&app, &too_large).await.body["code"],
            TASK_RESULT_TOO_LARGE
        );
    }

    #[tokio::test(start_paused = true)]
    async fn clients_can_wait_for_a_task_up_to_the_max_wait() {
        let app = serve(
            Router::new().route("/slow", task(slow)),
            Tasks::new().max_wait(SLOW * 2),
        );

        let id = submit(&app, "/slow", None).await;
        let short = testing::get(&app, &format!("{id}?wait=1")).await;
        assert_eq!(short.body["status"], "running");
        assert_eq!(short.headers[RETRY_AFTER], "1");

        let long = testing::get(&app, &format!("{id}?wait=3600")).await;
        assert_eq!(long.body["status"], "completed");

        let app = serve(
            Router::new().route("/slow", task(slow)),
            Tasks::new().max_wait(SLOW / 2),
        );
        let id = submit(&app, "/slow", None).await;
        let capped = testing::get(&app, &format!("{id}?wait=3600")).await;
        assert_eq!(capped.body["status"], "running");
    }

    #[tokio::test(start_paused = true)]
    async fn prefer_wait_answers_with_the_result_when_it_is_in_time() {
        let app = serve(
            Router::new()
                .route("/shout", task(shout))
                .route("/slow", task(slow)),
            Tasks::new(),
        );

        let prefer = [("prefer", "respond-async, wait=5")];
        let quick = send_with(&app, Method::POST, "/shout", Some("hi"), &prefer).await;
        assert_eq!(
            (quick.status, quick.body),
            (StatusCode::OK, Value::from("HI"))
        );

        let late = send_with(&app, Method::POST, "/slow", None, &prefer).await;
        assert_eq!(late.status, StatusCode::ACCEPTED);
        assert_eq!(late.body["status"], "running");
    }

    #[tokio::test(start_paused = true)]
    async fn an_idempotency_key_submits_a_task_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = {
            let calls = Arc::clone(&calls);
            move |text: Text| {
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(text)
            }
        };
        let app = serve(
            Router::new()
                .route("/echo", task(counted.clone()))
                .route("/other", task(counted)),
            Tasks::new(),
        );
        let key = [("idempotency-key", "\"order-1\"")];

        let first = send_with(&app, Method::POST, "/echo", Some("a"), &key).await;
        let again = send_with(&app, Method::POST, "/echo", Some("a"), &key).await;
        assert_eq!(again.status, StatusCode::ACCEPTED);
        assert_eq!(again.body["id"], first.body["id"]);

        let other_route = send_with(&app, Method::POST, "/other", Some("a"), &key).await;
        assert_ne!(other_route.body["id"], first.body["id"]);

        let different = send_with(&app, Method::POST, "/echo", Some("b"), &key).await;
        assert_eq!(
            (different.status, different.body["code"].clone()),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Value::from(IDEMPOTENCY_KEY_REUSED)
            )
        );

        let empty = send_with(
            &app,
            Method::POST,
            "/echo",
            Some("a"),
            &[("idempotency-key", "")],
        )
        .await;
        assert_eq!(empty.status, StatusCode::BAD_REQUEST);

        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_runs_the_request_again_with_the_retry_requests_credentials() {
        let app = serve(flaky(), Tasks::new());

        let submitted = send_with(
            &app,
            Method::POST,
            "/flaky",
            None,
            &[("authorization", "Bearer old")],
        )
        .await;
        let id = submitted.body["id"].as_str().unwrap();
        let task = location(&submitted);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(status(&app, &task).await, "failed");

        let retry = send_with(
            &app,
            Method::POST,
            &format!("{task}/retry"),
            None,
            &[("authorization", "Bearer new")],
        )
        .await;
        assert_eq!(retry.status, StatusCode::ACCEPTED);
        assert_eq!(retry.body["retry_of"], id);
        let retried_id = retry.body["id"].as_str().unwrap();
        assert_ne!(retried_id, id);
        let retried = location(&retry);
        assert_eq!(retried, format!("/flaky/tasks/{retried_id}"));

        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(status(&app, &retried).await, "completed");
        // The original credentials were not kept.
        assert_eq!(result(&app, &retried).await.body, "Bearer new");

        let completed = post(&app, &retried, "retry").await;
        assert_eq!(
            (completed.status, completed.body["code"].clone()),
            (StatusCode::CONFLICT, Value::from(TASK_NOT_RETRYABLE))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unfinished_tasks_cannot_be_retried() {
        let app = serve(Router::new().route("/slow", task(slow)), Tasks::new());

        let id = submit(&app, "/slow", None).await;
        let response = post(&app, &id, "retry").await;
        assert_eq!(
            (response.status, response.body["code"].clone()),
            (StatusCode::CONFLICT, Value::from(TASK_NOT_FINISHED))
        );
    }

    async fn require_authorization(
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;

        if request.headers().contains_key(AUTHORIZATION) {
            next.run(request).await
        } else {
            Error::unauthorized("who are you?").into_response()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn task_routes_and_retries_go_through_the_endpoints_middleware() {
        let router = flaky().layer(axum::middleware::from_fn(require_authorization));
        let app = serve(router, Tasks::new());

        let auth = [("authorization", "Bearer token")];
        let submitted = send_with(&app, Method::POST, "/flaky", None, &auth).await;
        let task = location(&submitted);
        tokio::time::sleep(Duration::from_millis(1)).await;

        for (method, path) in [
            (Method::GET, task.clone()),
            (Method::GET, format!("{task}/result")),
            (Method::POST, format!("{task}/retry")),
            (Method::POST, format!("{task}/cancel")),
            (Method::DELETE, task.clone()),
        ] {
            let denied = send(&app, method, &path, None).await;
            assert_eq!(denied.status, StatusCode::UNAUTHORIZED, "{path}");
        }

        let failed = send_with(&app, Method::GET, &task, None, &auth).await;
        assert_eq!(failed.body["status"], "failed");
        let retry = send_with(&app, Method::POST, &format!("{task}/retry"), None, &auth).await;
        assert_eq!(retry.status, StatusCode::ACCEPTED);
        let retried = location(&retry);
        tokio::time::sleep(Duration::from_millis(1)).await;
        let response =
            send_with(&app, Method::GET, &format!("{retried}/result"), None, &auth).await;
        assert_eq!(response.body, "Bearer token");
    }

    #[tokio::test(start_paused = true)]
    async fn resumed_tasks_run_without_the_stored_credentials() {
        let store = Arc::new(MemoryStore::new());
        let router = || {
            Router::new()
                .route("/guarded", task(shout))
                .layer(axum::middleware::from_fn(require_authorization))
                .route("/slow", task(slow))
        };
        let auth = [("authorization", "Bearer token")];

        let before = Tasks::new().store(Arc::clone(&store)).max_running(1);
        let app = serve(router(), before.clone());
        submit(&app, "/slow", None).await;
        let pending = send_with(&app, Method::POST, "/guarded", Some("hi"), &auth).await;
        let pending = location(&pending);
        before.stop();
        drop(app);

        let app = serve(router(), Tasks::new().store(Arc::clone(&store)));
        tokio::time::sleep(Duration::from_millis(1)).await;

        let response =
            send_with(&app, Method::GET, &format!("{pending}/result"), None, &auth).await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        let info = send_with(&app, Method::GET, &pending, None, &auth).await;
        assert_eq!(info.body["status"], "failed");
    }

    #[tokio::test(start_paused = true)]
    async fn finished_tasks_expire() {
        let app = serve(
            Router::new().route("/quick", task(|| async { Text::from("quick") })),
            Tasks::new().ttl(Duration::from_secs(1)),
        );

        let id = submit(&app, "/quick", None).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(status(&app, &id).await, "completed");

        tokio::time::sleep(Duration::from_secs(1)).await;
        let response = testing::get(&app, &id).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(start_paused = true)]
    async fn large_requests_are_rejected_at_once() {
        let app = axum::Router::from(Router::new().route(
            "/echo",
            task(|body: Text| async move { body }).max_body_size(4),
        ));

        let response = testing::post(&app, "/echo", "too long").await;
        assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test(start_paused = true)]
    async fn nested_tasks_run_again_at_their_full_path() {
        let app = serve(Router::new().nest("/api", flaky()), Tasks::new());

        let id = submit(&app, "/api/flaky", None).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(id.starts_with("/api/flaky/tasks/"), "{id}");
        let retried = location(&post(&app, &id, "retry").await);
        assert!(retried.starts_with("/api/flaky/tasks/"), "{retried}");
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(status(&app, &retried).await, "completed");
    }

    #[tokio::test(start_paused = true)]
    async fn batched_endpoints_run_as_tasks() {
        async fn double(Batch(inputs): Batch<Json<u32>>) -> Batch<Json<u32>> {
            inputs.into_iter().map(|Json(n)| Json(n * 2)).collect()
        }
        let app = serve(
            Router::new().route(
                "/double",
                task(batch(double).schedule(Fixed::new(Duration::from_millis(5)))),
            ),
            Tasks::new(),
        );

        let id = submit(&app, "/double", Some("21")).await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        assert_eq!(status(&app, &id).await, "completed");
        assert_eq!(result(&app, &id).await.body, Value::from(42));
    }

    #[test]
    fn prefer_wait_is_read_among_other_preferences() {
        let headers = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("prefer", HeaderValue::from_str(value).unwrap());
            headers
        };

        assert_eq!(
            super::prefer_wait(&headers("respond-async, wait=10")),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            super::prefer_wait(&headers("Wait = 3; foo")),
            Some(Duration::from_secs(3))
        );
        assert_eq!(super::prefer_wait(&headers("respond-async")), None);
        assert_eq!(super::prefer_wait(&headers("wait=soon")), None);
    }
}
