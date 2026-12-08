//! [`Tasks`]: the tasks of a service, their state and their results.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::body::{Bytes, to_bytes};
use axum::extract::FromRequestParts;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use metrics::{counter, gauge, histogram};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;
use twite_config::TasksConfig;
use twite_core::{Error, ErrorKind, Result};
use uuid::Uuid;

use crate::telemetry;

/// The code of errors for task ids that do not exist, or have expired.
pub const TASK_NOT_FOUND: &str = "task_not_found";

/// The code of errors for results asked for before the task has finished.
pub const TASK_NOT_FINISHED: &str = "task_not_finished";

/// The code of errors for results of cancelled tasks, and for cancelling a
/// task that has already finished.
pub const TASK_FINISHED: &str = "task_finished";

/// The code of the error stored for tasks the server stopped before they
/// finished.
pub const TASK_INTERRUPTED: &str = "task_interrupted";

/// Where a task is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskStatus {
    /// Accepted, waiting for a free slot.
    Pending,
    /// Its handler is running.
    Running,
    /// Its handler responded with a success status.
    Completed,
    /// Its handler responded with an error status, panicked, or the server
    /// stopped before it finished.
    Failed,
    /// Cancelled before it finished.
    Canceled,
}

impl TaskStatus {
    /// The status's name, as it is serialized: `"pending"` for
    /// [`Pending`](Self::Pending).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    /// Whether the task has stopped: completed, failed or cancelled.
    #[must_use]
    pub const fn is_finished(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }
}

/// A task's status and timestamps, as `GET /tasks/{id}` returns them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TaskInfo {
    /// The task's id.
    pub id: String,
    /// Where the task is in its life.
    pub status: TaskStatus,
    /// When the task was submitted. Serialized in RFC 3339, as every
    /// timestamp here.
    pub created_at: Timestamp,
    /// When its handler started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
    /// When it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<Timestamp>,
}

/// The tasks of a service: which are pending, running or finished, and the
/// responses of the finished ones.
///
/// [`Server`](crate::Server) creates one unless given one with
/// [`Server::tasks`](crate::Server::tasks). Clones share the same tasks.
///
/// Tasks are kept in memory: they are lost when the process stops, and
/// finished ones are forgotten after [`ttl`](Self::ttl).
#[derive(Clone)]
pub struct Tasks {
    inner: Arc<Inner>,
}

struct Inner {
    entries: Mutex<HashMap<Uuid, Entry>>,
    /// One permit per task allowed to run at once.
    running: Arc<Semaphore>,
    config: Config,
}

#[derive(Debug, Clone, Copy)]
struct Config {
    max_running: Option<usize>,
    max_request_size: usize,
    ttl: Duration,
}

struct Entry {
    status: TaskStatus,
    /// The route the task was submitted to, its label in metrics.
    route: Arc<str>,
    created_at: Timestamp,
    started_at: Option<Timestamp>,
    /// When its handler started, monotonic, for its duration.
    started: Option<Instant>,
    /// When it finished, and the monotonic time, for expiry.
    finished_at: Option<(Timestamp, Instant)>,
    result: Option<Stored>,
    /// Stops the task, while it has not finished.
    abort: Option<AbortHandle>,
}

/// A finished task's response, buffered.
#[derive(Debug, Clone)]
struct Stored {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Tasks {
    /// The largest request body a task accepts, unless set with
    /// [`max_request_size`](Self::max_request_size): 2 MiB, as axum's
    /// default body limit.
    pub const DEFAULT_MAX_REQUEST_SIZE: usize = TasksConfig::DEFAULT_MAX_REQUEST_SIZE;
    /// How long finished tasks are kept, unless set with [`ttl`](Self::ttl).
    pub const DEFAULT_TTL: Duration = TasksConfig::DEFAULT_TTL;

    /// An empty set of tasks, with no limit on how many run at once.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(Config {
            max_running: None,
            max_request_size: Self::DEFAULT_MAX_REQUEST_SIZE,
            ttl: Self::DEFAULT_TTL,
        })
    }

    /// Sets how many tasks may run at once. Tasks over the limit stay
    /// [`Pending`](TaskStatus::Pending) until one finishes, in submission
    /// order.
    ///
    /// # Panics
    ///
    /// If `max_running` is 0.
    #[must_use]
    pub fn max_running(self, max_running: usize) -> Self {
        assert!(max_running > 0, "at least one task must be able to run");
        Self::with_config(Config {
            max_running: Some(max_running),
            ..self.inner.config
        })
    }

    /// Sets the largest request body a task accepts. Larger requests are
    /// rejected with a [`PayloadTooLarge`](ErrorKind::PayloadTooLarge) error.
    #[must_use]
    pub fn max_request_size(self, bytes: usize) -> Self {
        Self::with_config(Config {
            max_request_size: bytes,
            ..self.inner.config
        })
    }

    /// Sets how long finished tasks, and their results, are kept.
    #[must_use]
    pub fn ttl(self, ttl: Duration) -> Self {
        Self::with_config(Config {
            ttl,
            ..self.inner.config
        })
    }

    fn with_config(config: Config) -> Self {
        let permits = config.max_running.unwrap_or(Semaphore::MAX_PERMITS);
        Self {
            inner: Arc::new(Inner {
                entries: Mutex::default(),
                running: Arc::new(Semaphore::new(permits)),
                config,
            }),
        }
    }

    /// The status and timestamps of a task.
    ///
    /// # Errors
    ///
    /// A [`NotFound`](ErrorKind::NotFound) error with the code
    /// [`TASK_NOT_FOUND`] if there is no such task.
    pub fn info(&self, id: &str) -> Result<TaskInfo> {
        let (id, entries) = self.find(id)?;
        let entry = entries.get(&id).ok_or_else(not_found)?;
        Ok(info(id, entry))
    }

    /// Cancels a task that has not finished, stopping its handler.
    ///
    /// # Errors
    ///
    /// A [`NotFound`](ErrorKind::NotFound) error if there is no such task,
    /// or a [`Conflict`](ErrorKind::Conflict) error with the code
    /// [`TASK_FINISHED`] if it has finished.
    pub fn cancel(&self, id: &str) -> Result<TaskInfo> {
        let (id, mut entries) = self.find(id)?;
        let entry = entries.get_mut(&id).ok_or_else(not_found)?;
        if entry.status.is_finished() {
            return Err(
                Error::new(ErrorKind::Conflict, "The task has already finished.")
                    .with_code(TASK_FINISHED),
            );
        }
        finish(entry, TaskStatus::Canceled, None);
        Ok(info(id, entry))
    }

    /// Stops every task that has not finished, marking it
    /// [`Failed`](TaskStatus::Failed) with an
    /// [`Unavailable`](ErrorKind::Unavailable) error and the code
    /// [`TASK_INTERRUPTED`]. [`Server`](crate::Server) calls it when it shuts
    /// down.
    pub fn interrupt(&self) {
        let error = Error::unavailable("The server stopped before the task finished.")
            .with_code(TASK_INTERRUPTED);
        let stored = store_error(&error);
        let mut interrupted = 0_usize;
        for entry in self.lock().values_mut() {
            if !entry.status.is_finished() {
                finish(entry, TaskStatus::Failed, Some(stored.clone()));
                interrupted += 1;
            }
        }
        if interrupted > 0 {
            tracing::warn!(interrupted, "stopped tasks that had not finished");
        }
    }

    /// The response of a finished task.
    pub(super) fn result(&self, id: &str) -> Result<Response> {
        let (id, entries) = self.find(id)?;
        let entry = entries.get(&id).ok_or_else(not_found)?;
        match (&entry.result, entry.status) {
            (Some(stored), _) => {
                let mut response = (stored.status, stored.body.clone()).into_response();
                *response.headers_mut() = stored.headers.clone();
                Ok(response)
            }
            (None, TaskStatus::Canceled) => {
                Err(Error::new(ErrorKind::Conflict, "The task was cancelled.")
                    .with_code(TASK_FINISHED))
            }
            (None, _) => Err(
                Error::new(ErrorKind::Conflict, "The task has not finished yet.")
                    .with_code(TASK_NOT_FINISHED),
            ),
        }
    }

    /// The largest request body a task accepts.
    pub(super) fn request_size_limit(&self) -> usize {
        self.inner.config.max_request_size
    }

    /// Accepts a task and starts running `run` in the background once a slot
    /// is free.
    pub(super) fn submit<F, Fut>(&self, route: &str, run: F) -> TaskInfo
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let id = Uuid::new_v4();
        let mut entries = self.lock();
        self.forget_expired(&mut entries);

        let tasks = self.clone();
        let running = Arc::clone(&self.inner.running);
        let task = tokio::spawn(async move {
            let Ok(_permit) = running.acquire_owned().await else {
                return;
            };
            if !tasks.start(id) {
                return;
            }
            // Its own task, so a panic fails only this task; aborted with
            // this one when the task is cancelled.
            let mut handler = AbortOnDrop(tokio::spawn(run()));
            let stored = match (&mut handler.0).await {
                Ok(response) => store(response).await,
                Err(error) if error.is_panic() => {
                    let error = Error::from_panic(&*error.into_panic());
                    tracing::error!(
                        task = %id,
                        error = &error as &dyn std::error::Error,
                        "task handler panicked"
                    );
                    store_error(&error)
                }
                Err(error) => store_error(&Error::internal(format!("task failed: {error}"))),
            };
            tasks.complete(id, stored);
        });

        let entry = Entry {
            status: TaskStatus::Pending,
            route: Arc::from(route),
            created_at: Timestamp::now(),
            started_at: None,
            started: None,
            finished_at: None,
            result: None,
            abort: Some(task.abort_handle()),
        };
        let info = info(id, &entry);
        active(&entry).increment(1.0);
        entries.insert(id, entry);
        info
    }

    /// Marks a pending task running, unless it was cancelled meanwhile.
    fn start(&self, id: Uuid) -> bool {
        let mut entries = self.lock();
        match entries.get_mut(&id) {
            Some(entry) if entry.status == TaskStatus::Pending => {
                active(entry).decrement(1.0);
                entry.status = TaskStatus::Running;
                entry.started_at = Some(Timestamp::now());
                entry.started = Some(Instant::now());
                active(entry).increment(1.0);
                true
            }
            _ => false,
        }
    }

    /// Stores a running task's response, unless it was cancelled or
    /// interrupted meanwhile.
    fn complete(&self, id: Uuid, stored: Stored) {
        let mut entries = self.lock();
        if let Some(entry) = entries.get_mut(&id)
            && entry.status == TaskStatus::Running
        {
            let status = if stored.status.is_client_error() || stored.status.is_server_error() {
                TaskStatus::Failed
            } else {
                TaskStatus::Completed
            };
            entry.abort = None;
            finish(entry, status, Some(stored));
        }
    }

    /// Finds a task that exists and has not expired.
    fn find(&self, id: &str) -> Result<(Uuid, MutexGuard<'_, HashMap<Uuid, Entry>>)> {
        let id = Uuid::try_parse(id).map_err(|_| not_found())?;
        let mut entries = self.lock();
        self.forget_expired(&mut entries);
        if entries.contains_key(&id) {
            Ok((id, entries))
        } else {
            Err(not_found())
        }
    }

    fn forget_expired(&self, entries: &mut HashMap<Uuid, Entry>) {
        let ttl = self.inner.config.ttl;
        entries.retain(|_, entry| match entry.finished_at {
            Some((_, finished)) => finished.elapsed() < ttl,
            None => true,
        });
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Uuid, Entry>> {
        // A panic while the lock is held cannot leave an entry half-updated
        // in a way that matters, so a poisoned lock is still used.
        self.inner
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for Tasks {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Tasks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tasks")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

/// The [`Tasks`] of the server, from the request's extensions.
impl<S: Send + Sync> FromRequestParts<S> for Tasks {
    type Rejection = Error;

    fn from_request_parts(parts: &mut Parts, _: &S) -> impl Future<Output = Result<Self>> + Send {
        std::future::ready(
            parts
                .extensions
                .get::<Self>()
                .cloned()
                .ok_or_else(not_set_up),
        )
    }
}

/// The error for a task id that does not exist, or has expired.
fn not_found() -> Error {
    Error::not_found("There is no such task.").with_code(TASK_NOT_FOUND)
}

/// The error when a request has no [`Tasks`] in its extensions.
pub(super) fn not_set_up() -> Error {
    Error::internal(
        "tasks are not set up: serve with `twite::Server`, or add `Extension(Tasks)` and \
         `task::routes()` to the router",
    )
}

/// Aborts a task when dropped, so cancelling a task stops its handler too.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Ends a task: stops it, and records how it finished.
fn finish(entry: &mut Entry, status: TaskStatus, result: Option<Stored>) {
    if let Some(abort) = entry.abort.take() {
        abort.abort();
    }
    active(entry).decrement(1.0);
    entry.status = status;
    entry.result = result;
    entry.finished_at = Some((Timestamp::now(), Instant::now()));

    let labels = labels(entry);
    counter!(telemetry::TASK_FINISHED, &labels).increment(1);
    if let Some(started) = entry.started {
        histogram!(telemetry::TASK_DURATION, &labels).record(started.elapsed().as_secs_f64());
    }
}

/// The [`TASK_ACTIVE`](telemetry::TASK_ACTIVE) gauge for a task's route and
/// current status.
fn active(entry: &Entry) -> metrics::Gauge {
    gauge!(telemetry::TASK_ACTIVE, &labels(entry))
}

fn labels(entry: &Entry) -> [(&'static str, String); 2] {
    [
        ("route", entry.route.to_string()),
        ("status", entry.status.as_str().to_owned()),
    ]
}

fn info(id: Uuid, entry: &Entry) -> TaskInfo {
    TaskInfo {
        id: id.to_string(),
        status: entry.status,
        created_at: entry.created_at,
        started_at: entry.started_at,
        finished_at: entry.finished_at.map(|(time, _)| time),
    }
}

/// Buffers a response to store it. Streaming responses are read to the end.
async fn store(response: Response) -> Stored {
    let (parts, body) = response.into_parts();
    match to_bytes(body, usize::MAX).await {
        Ok(body) => Stored {
            status: parts.status,
            headers: parts.headers,
            body,
        },
        Err(error) => store_error(&Error::internal(error)),
    }
}

/// An error as a stored response, as its `IntoResponse` would send it.
fn store_error(error: &Error) -> Stored {
    let body = serde_json::to_vec(error).unwrap_or_default();
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Stored {
        status: error.kind().status(),
        headers,
        body: body.into(),
    }
}
