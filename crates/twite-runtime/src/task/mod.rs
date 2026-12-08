//! Tasks: endpoints that answer at once and run in the background.
//!
//! [`task`] turns any endpoint into one that accepts the request, answers
//! `202 Accepted` with the task's id, and runs the handler in the background.
//! Clients follow the task through routes every service has:
//!
//! | Route | Answer |
//! |---|---|
//! | `GET /tasks/{id}` | The task's [`TaskInfo`]: its status and timestamps. |
//! | `GET /tasks/{id}/result` | The handler's response, once the task has finished. |
//! | `DELETE /tasks/{id}` | Cancels the task, stopping its handler. |
//!
//! ```
//! use std::time::Duration;
//!
//! use axum::Json;
//! use twite_runtime::task::{Tasks, task};
//! use twite_runtime::{Router, Server};
//!
//! async fn summarize(Json(text): Json<String>) -> Json<String> {
//!     Json(text.split('.').next().unwrap_or_default().to_owned())
//! }
//!
//! let app: Router = Router::new().route("/summarize", task(summarize));
//!
//! // `Server` adds the task routes; at most 4 tasks run at once.
//! let server = Server::new(app).tasks(Tasks::new().max_running(4));
//! ```
//!
//! A task finishes [`Completed`](TaskStatus::Completed) when its handler
//! answers with a success status, and [`Failed`](TaskStatus::Failed) when it
//! answers with an error status, which includes a request its extractors
//! reject, or panics. Either way its response is kept, and
//! `GET /tasks/{id}/result` answers with it as it was. Tasks still running
//! when the server shuts down are marked failed with the code
//! [`TASK_INTERRUPTED`].
//!
//! Without [`Server`](crate::Server), add the [`Tasks`] as an extension and
//! merge [`routes`]:
//!
//! ```
//! use axum::Extension;
//! use twite_runtime::Router;
//! use twite_runtime::task::{self, Tasks};
//!
//! let app: axum::Router = Router::new()
//!     .route("/echo", task::task(|body: String| async move { body }))
//!     .merge(task::routes())
//!     .layer(Extension(Tasks::new()))
//!     .into();
//! ```

mod store;

use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;

use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{MatchedPath, Request};
use axum::handler::Handler;
use axum::http::header::LOCATION;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use twite_core::{Error, ErrorKind, Result};

pub use self::store::{
    TASK_FINISHED, TASK_INTERRUPTED, TASK_NOT_FINISHED, TASK_NOT_FOUND, TaskInfo, TaskStatus, Tasks,
};
use crate::extract::Path;

/// Where the task routes are.
const TASKS: &str = "/tasks";

/// Turns an endpoint into a task: requests are accepted at once and run in
/// the background. See the [module documentation](self).
///
/// `handler` is any endpoint, including a [`batch`](crate::batch::batch):
/// `task(batch(embed))` runs batched work as tasks.
pub fn task<H, T>(handler: H) -> Task<H, T> {
    Task {
        handler,
        marker: PhantomData,
    }
}

/// An endpoint run as a task; see [`task`].
#[must_use]
pub struct Task<H, T> {
    handler: H,
    marker: PhantomData<fn() -> T>,
}

impl<H: Clone, T> Clone for Task<H, T> {
    fn clone(&self) -> Self {
        Self {
            handler: self.handler.clone(),
            marker: PhantomData,
        }
    }
}

impl<H, T> fmt::Debug for Task<H, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Task").finish_non_exhaustive()
    }
}

impl<H, T, S> Handler<T, S> for Task<H, T>
where
    H: Handler<T, S>,
    S: Clone + Send + Sync + 'static,
    T: 'static,
{
    type Future = Pin<Box<dyn Future<Output = Response> + Send>>;

    fn call(self, request: Request, state: S) -> Self::Future {
        Box::pin(async move {
            match accept(self.handler, request, state).await {
                Ok(response) | Err(response) => response,
            }
        })
    }
}

/// Reads the request's body, so the handler can run after the response is
/// sent, and submits the task.
async fn accept<H, T, S>(handler: H, request: Request, state: S) -> Result<Response, Response>
where
    H: Handler<T, S>,
    S: Clone + Send + Sync + 'static,
    T: 'static,
{
    let tasks = request
        .extensions()
        .get::<Tasks>()
        .cloned()
        .ok_or_else(|| store::not_set_up().into_response())?;

    let route = crate::telemetry::route(request.extensions().get::<MatchedPath>()).to_owned();
    let (parts, body) = request.into_parts();
    let limit = tasks.request_size_limit();
    let body = to_bytes(body, limit).await.map_err(|_| {
        Error::new(
            ErrorKind::PayloadTooLarge,
            format!("The request body is larger than {limit} bytes, or could not be read."),
        )
        .into_response()
    })?;
    let request = Request::from_parts(parts, Body::from(body));

    let info = tasks.submit(&route, move || handler.call(request, state));
    let location = HeaderValue::try_from(format!("{TASKS}/{}", info.id))
        .expect("a task's location is a valid header value");
    Ok((StatusCode::ACCEPTED, [(LOCATION, location)], Json(info)).into_response())
}

/// The routes that report on, return the results of, and cancel tasks. See
/// the [module documentation](self).
pub fn routes<S>() -> axum::Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    axum::Router::new()
        .route("/tasks/{id}", get(status).delete(cancel))
        .route("/tasks/{id}/result", get(result))
}

async fn status(tasks: Tasks, Path(id): Path<String>) -> Result<Json<TaskInfo>> {
    tasks.info(&id).map(Json)
}

async fn result(tasks: Tasks, Path(id): Path<String>) -> Result<Response> {
    tasks.result(&id)
}

async fn cancel(tasks: Tasks, Path(id): Path<String>) -> Result<Json<TaskInfo>> {
    tasks.cancel(&id).map(Json)
}

#[cfg(test)]
mod tests {
    // Task tests. They run on tokio's paused clock, so time advances only when
    // every task waits, and long-running handlers finish at once.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use axum::Json;
    use axum::http::header::LOCATION;
    use axum::http::{Method, StatusCode};
    use serde_json::Value;
    use twite_core::Error;

    use super::{TASK_FINISHED, TASK_INTERRUPTED, TASK_NOT_FINISHED, TASK_NOT_FOUND, Tasks, task};
    use crate::batch::{Batch, Fixed, batch};
    use crate::testing::{self, Reply};
    use crate::{Router, Server};

    const SLOW: Duration = Duration::from_secs(10);

    async fn send(app: &axum::Router, method: Method, uri: &str, body: Option<&str>) -> Reply {
        testing::send(app, testing::request(method, uri, body)).await
    }

    /// Submits a task and returns its id.
    async fn submit(app: &axum::Router, path: &str, body: Option<&str>) -> String {
        let response = send(app, Method::POST, path, body).await;
        assert_eq!(response.status, StatusCode::ACCEPTED, "{:?}", response.body);
        response.body["id"].as_str().unwrap().to_owned()
    }

    async fn status(app: &axum::Router, id: &str) -> Value {
        send(app, Method::GET, &format!("/tasks/{id}"), None)
            .await
            .body["status"]
            .clone()
    }

    async fn result(app: &axum::Router, id: &str) -> Reply {
        send(app, Method::GET, &format!("/tasks/{id}/result"), None).await
    }

    fn serve(router: Router, tasks: Tasks) -> axum::Router {
        Server::new(router).tasks(tasks).into_router()
    }

    async fn slow() -> &'static str {
        tokio::time::sleep(SLOW).await;
        "done"
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_answers_at_once_and_keeps_its_response() {
        let app = serve(
            Router::new().route(
                "/shout",
                task(|text: String| async move { text.to_uppercase() }),
            ),
            Tasks::new(),
        );

        let response = send(&app, Method::POST, "/shout", Some("hello")).await;
        assert_eq!(response.status, StatusCode::ACCEPTED);
        assert_eq!(response.body["status"], "pending");
        let id = response.body["id"].as_str().unwrap();
        assert_eq!(response.headers[LOCATION], format!("/tasks/{id}"));

        tokio::time::sleep(Duration::from_millis(1)).await;
        let info = send(&app, Method::GET, &format!("/tasks/{id}"), None)
            .await
            .body;
        assert_eq!(info["status"], "completed");
        assert!(info["started_at"].is_string() && info["finished_at"].is_string());

        let response = result(&app, id).await;
        assert_eq!(
            (response.status, response.body),
            (StatusCode::OK, Value::from("HELLO"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn error_responses_and_rejections_fail_the_task_and_are_kept() {
        let app = serve(
            Router::new()
                .route("/forbidden", task(|| async { Error::forbidden("no") }))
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
                    ""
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

    #[tokio::test(start_paused = true)]
    async fn cancelling_stops_the_handler() {
        let finished = Arc::new(AtomicBool::new(false));
        let app = serve(
            Router::new().route(
                "/slow",
                task({
                    let finished = Arc::clone(&finished);
                    move || async move {
                        tokio::time::sleep(SLOW).await;
                        finished.store(true, Ordering::SeqCst);
                    }
                }),
            ),
            Tasks::new(),
        );

        let id = submit(&app, "/slow", None).await;
        tokio::time::sleep(SLOW / 2).await;
        let response = send(&app, Method::DELETE, &format!("/tasks/{id}"), None).await;
        assert_eq!(
            (response.status, response.body["status"].clone()),
            (StatusCode::OK, Value::from("canceled"))
        );

        tokio::time::sleep(SLOW * 2).await;
        assert!(!finished.load(Ordering::SeqCst), "the handler kept running");
        assert_eq!(result(&app, &id).await.body["code"], TASK_FINISHED);
        let again = send(&app, Method::DELETE, &format!("/tasks/{id}"), None).await;
        assert_eq!(
            (again.status, again.body["code"].clone()),
            (StatusCode::CONFLICT, Value::from(TASK_FINISHED))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_tasks_and_unfinished_results_are_errors() {
        let app = serve(Router::new().route("/slow", task(slow)), Tasks::new());

        for id in ["not-a-uuid", "6f1c64e8-0b43-4a0b-9b8e-1b2c3d4e5f60"] {
            let response = send(&app, Method::GET, &format!("/tasks/{id}"), None).await;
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
    async fn interrupting_fails_unfinished_tasks() {
        let tasks = Tasks::new().max_running(1);
        let app = serve(Router::new().route("/slow", task(slow)), tasks.clone());

        let running = submit(&app, "/slow", None).await;
        let pending = submit(&app, "/slow", None).await;
        tokio::time::sleep(SLOW / 2).await;
        tasks.interrupt();

        for id in [running, pending] {
            assert_eq!(status(&app, &id).await, "failed");
            let response = result(&app, &id).await;
            assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.body["code"], TASK_INTERRUPTED);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn finished_tasks_expire() {
        let app = serve(
            Router::new().route("/quick", task(|| async { "quick" })),
            Tasks::new().ttl(Duration::from_secs(1)),
        );

        let id = submit(&app, "/quick", None).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(status(&app, &id).await, "completed");

        tokio::time::sleep(Duration::from_secs(1)).await;
        let response = send(&app, Method::GET, &format!("/tasks/{id}"), None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(start_paused = true)]
    async fn large_requests_are_rejected_at_once() {
        let app = serve(
            Router::new().route("/echo", task(|body: String| async move { body })),
            Tasks::new().max_request_size(4),
        );

        let response = send(&app, Method::POST, "/echo", Some("too long")).await;
        assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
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

    #[tokio::test(start_paused = true)]
    async fn without_tasks_set_up_submitting_is_an_internal_error() {
        let app: axum::Router = Router::new()
            .route("/quick", task(|| async { "quick" }))
            .into();

        let response = send(&app, Method::POST, "/quick", None).await;
        assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
