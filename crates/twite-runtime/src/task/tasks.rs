//! [`Tasks`]: runs tasks, and answers for them.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::FromRequestParts;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::response::{IntoResponse, Response};
use jiff::{SignedDuration, Timestamp};
use metrics::{counter, gauge, histogram};
use tokio::sync::{Semaphore, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;
use tower::ServiceExt as _;
use twite_config::TasksConfig;
use twite_core::{Error, ErrorKind, Result};
use uuid::Uuid;

use super::status::{
    IDEMPOTENCY_KEY_REUSED, TASK_FINISHED, TASK_INTERRUPTED, TASK_NOT_FINISHED, TASK_NOT_FOUND,
    TASK_NOT_RETRYABLE, TASK_RESULT_TOO_LARGE, TASK_TIMED_OUT, TaskInfo, TaskStatus,
};
use super::store::{
    Idempotency, Inserted, MemoryStore, StoredRequest, StoredResponse, TaskRecord, TaskStore,
    TaskUpdate,
};
use super::{Resume, Resumed};
use crate::{endpoint, telemetry};

const PENDING: &[TaskStatus] = &[TaskStatus::Pending];
const RUNNING: &[TaskStatus] = &[TaskStatus::Running];
const UNFINISHED: &[TaskStatus] = &[TaskStatus::Pending, TaskStatus::Running];

/// The tasks of a service: runs them, and keeps them in a [`TaskStore`].
///
/// A router keeps them in memory unless given others with
/// [`Router::tasks`](crate::Router::tasks). Clones share the same tasks. The
/// builder methods start a new set of tasks: call them before serving.
///
/// Tasks are kept in a [`MemoryStore`] unless set with
/// [`store`](Self::store), and finished ones are forgotten after
/// [`ttl`](Self::ttl).
#[derive(Clone)]
pub struct Tasks {
    inner: Arc<Inner>,
}

struct Inner {
    settings: Settings,
    /// One permit per task allowed to run at once.
    running: Arc<Semaphore>,
    /// The tasks this process scheduled and has not finished, to stop them.
    handles: Mutex<HashMap<Uuid, AbortHandle>>,
    /// Counts finished tasks, to wake those waiting for one.
    finished: watch::Sender<u64>,
    clock: Clock,
    /// The application, to run tasks again: resumed after a restart, or
    /// retried. Weak, as the application holds the tasks.
    router: Mutex<Weak<axum::Router>>,
    /// Whether the tasks a previous process left were recovered.
    recovered: AtomicBool,
}

#[derive(Clone)]
struct Settings {
    store: Arc<dyn TaskStore>,
    max_running: Option<usize>,
    ttl: Duration,
    timeout: Option<Duration>,
    max_result_size: usize,
    max_wait: Duration,
    sensitive_headers: Arc<[HeaderName]>,
}

/// The endpoint a request to a task route is for: only that endpoint's
/// tasks, submitted at that path, are found through it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Scope<'a> {
    /// The endpoint's route, as declared, such as `/users/{user}/summarize`.
    pub(super) route: &'a str,
    /// The path, such as `/users/alice/summarize`.
    pub(super) path: &'a str,
}

/// What [`Tasks::submit`] did.
pub(super) struct Submitted {
    pub(super) id: Uuid,
    pub(super) info: TaskInfo,
    /// Whether the task is new, rather than one with the same idempotency
    /// key, which is not run again.
    pub(super) is_new: bool,
}

impl Tasks {
    /// The largest response a task keeps unless set with
    /// [`max_result_size`](Self::max_result_size): 64 MiB.
    pub const DEFAULT_MAX_RESULT_SIZE: usize = TasksConfig::DEFAULT_MAX_RESULT_SIZE;
    /// The longest wait for a task unless set with
    /// [`max_wait`](Self::max_wait).
    pub const DEFAULT_MAX_WAIT: Duration = TasksConfig::DEFAULT_MAX_WAIT;
    /// The request headers not kept with a task unless set with
    /// [`sensitive_headers`](Self::sensitive_headers).
    pub const DEFAULT_SENSITIVE_HEADERS: [&str; 4] = TasksConfig::DEFAULT_SENSITIVE_HEADERS;
    /// How long finished tasks are kept unless set with [`ttl`](Self::ttl).
    pub const DEFAULT_TTL: Duration = TasksConfig::DEFAULT_TTL;

    /// No tasks, kept in memory, with no limit on how many run at once or for
    /// how long.
    #[must_use]
    pub fn new() -> Self {
        Self::with_settings(Settings {
            store: Arc::new(MemoryStore::new()),
            max_running: None,
            ttl: Self::DEFAULT_TTL,
            timeout: None,
            max_result_size: Self::DEFAULT_MAX_RESULT_SIZE,
            max_wait: Self::DEFAULT_MAX_WAIT,
            sensitive_headers: Self::DEFAULT_SENSITIVE_HEADERS
                .map(HeaderName::from_static)
                .into(),
        })
    }

    /// Sets where tasks are kept, such as a `SqliteStore` so that they
    /// survive restarts.
    #[must_use]
    pub fn store(self, store: impl TaskStore) -> Self {
        self.with(|settings| settings.store = Arc::new(store))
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
        self.with(|settings| settings.max_running = Some(max_running))
    }

    /// Sets how long finished tasks, and their results, are kept.
    #[must_use]
    pub fn ttl(self, ttl: Duration) -> Self {
        self.with(|settings| settings.ttl = ttl)
    }

    /// Sets how long a task may run before it fails with the code
    /// [`TASK_TIMED_OUT`], unless its route sets a timeout of its own with
    /// [`EndpointExt::timeout`](crate::endpoint::Endpoint::timeout).
    #[must_use]
    pub fn timeout(self, timeout: Duration) -> Self {
        self.with(|settings| settings.timeout = Some(timeout))
    }

    /// Sets the largest response a task keeps, in bytes. A larger one fails
    /// the task with the code [`TASK_RESULT_TOO_LARGE`].
    #[must_use]
    pub fn max_result_size(self, bytes: usize) -> Self {
        self.with(|settings| settings.max_result_size = bytes)
    }

    /// Sets the longest a client may wait for a task to finish, with
    /// `GET .../tasks/{id}?wait=` or `Prefer: wait=`.
    #[must_use]
    pub fn max_wait(self, max_wait: Duration) -> Self {
        self.with(|settings| settings.max_wait = max_wait)
    }

    /// Sets the request headers not kept with a task, such as credentials:
    /// a task that runs again, resumed after a restart or retried, runs
    /// without them, but a retry takes them from the retry request.
    #[must_use]
    pub fn sensitive_headers(self, headers: impl IntoIterator<Item = HeaderName>) -> Self {
        let headers = headers.into_iter().collect();
        self.with(|settings| settings.sensitive_headers = headers)
    }

    /// The tasks a configuration describes, in memory unless it names a
    /// SQLite database.
    ///
    /// # Errors
    ///
    /// An [`Internal`](ErrorKind::Internal) error if a sensitive header name
    /// is invalid, or the SQLite database cannot be opened, or is set
    /// without the `sqlite` feature.
    pub fn from_config(config: &TasksConfig) -> Result<Self> {
        let invalid =
            |message: String| Error::internal(format!("invalid configuration: {message}"));
        let headers = config
            .sensitive_headers
            .iter()
            .map(|name| {
                HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                    invalid(format!(
                        "tasks.sensitive_headers has an invalid name {name:?}"
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut tasks = Self::new()
            .ttl(config.ttl)
            .max_result_size(config.max_result_size)
            .max_wait(config.max_wait)
            .sensitive_headers(headers);
        if let Some(max_running) = config.max_running {
            tasks = tasks.max_running(max_running.get());
        }
        if let Some(timeout) = config.timeout {
            tasks = tasks.timeout(timeout);
        }
        if let Some(path) = &config.sqlite {
            #[cfg(feature = "sqlite")]
            {
                let store = super::store::SqliteStore::open(path).map_err(|error| {
                    invalid(format!(
                        "cannot open tasks.sqlite {}: {error}",
                        path.display()
                    ))
                })?;
                tasks = tasks.store(store);
            }
            #[cfg(not(feature = "sqlite"))]
            return Err(invalid(format!(
                "tasks.sqlite is set to {}, but twite was built without the `sqlite` feature",
                path.display()
            )));
        }
        Ok(tasks)
    }

    fn with(self, change: impl FnOnce(&mut Settings)) -> Self {
        let mut settings = self.inner.settings.clone();
        change(&mut settings);
        Self::with_settings(settings)
    }

    fn with_settings(settings: Settings) -> Self {
        let permits = settings.max_running.unwrap_or(Semaphore::MAX_PERMITS);
        Self {
            inner: Arc::new(Inner {
                settings,
                running: Arc::new(Semaphore::new(permits)),
                handles: Mutex::default(),
                finished: watch::Sender::new(0),
                clock: Clock::new(),
                router: Mutex::new(Weak::new()),
                recovered: AtomicBool::new(false),
            }),
        }
    }

    /// The status and timestamps of a task.
    ///
    /// # Errors
    ///
    /// A [`NotFound`](ErrorKind::NotFound) error with the code
    /// [`TASK_NOT_FOUND`] if there is no such task, or an
    /// [`Internal`](ErrorKind::Internal) error if the store fails.
    pub async fn info(&self, id: &str) -> Result<TaskInfo> {
        self.info_in(None, id).await
    }

    pub(super) async fn info_in(&self, scope: Option<Scope<'_>>, id: &str) -> Result<TaskInfo> {
        Ok(self.find(scope, id, false).await?.info())
    }

    /// Waits for a task to finish, for at most `wait` and the
    /// [`max_wait`](Self::max_wait), and returns its status and timestamps.
    ///
    /// # Errors
    ///
    /// As [`info`](Self::info).
    pub async fn wait(&self, id: &str, wait: Duration) -> Result<TaskInfo> {
        self.wait_in(None, id, wait).await
    }

    pub(super) async fn wait_in(
        &self,
        scope: Option<Scope<'_>>,
        id: &str,
        wait: Duration,
    ) -> Result<TaskInfo> {
        let deadline = Instant::now() + wait.min(self.inner.settings.max_wait);
        let mut finished = self.inner.finished.subscribe();
        loop {
            finished.borrow_and_update();
            let info = self.info_in(scope, id).await?;
            if info.status.is_finished() {
                return Ok(info);
            }
            if tokio::time::timeout_at(deadline, finished.changed())
                .await
                .is_err()
            {
                return self.info_in(scope, id).await;
            }
        }
    }

    /// Cancels a task that has not finished, stopping its handler.
    ///
    /// # Errors
    ///
    /// As [`info`](Self::info), or a [`Conflict`](ErrorKind::Conflict) error
    /// with the code [`TASK_FINISHED`] if the task has finished.
    pub async fn cancel(&self, id: &str) -> Result<TaskInfo> {
        self.cancel_in(None, id).await
    }

    pub(super) async fn cancel_in(&self, scope: Option<Scope<'_>>, id: &str) -> Result<TaskInfo> {
        let record = self.find(scope, id, false).await?;
        match self.cancel_record(record.id).await? {
            Some(info) => Ok(info),
            None => Err(
                Error::new(ErrorKind::Conflict, "The task has already finished.")
                    .with_code(TASK_FINISHED),
            ),
        }
    }

    /// Removes a task and its result, cancelling it first if it has not
    /// finished.
    ///
    /// # Errors
    ///
    /// As [`info`](Self::info).
    pub async fn delete(&self, id: &str) -> Result<()> {
        self.delete_in(None, id).await
    }

    pub(super) async fn delete_in(&self, scope: Option<Scope<'_>>, id: &str) -> Result<()> {
        let record = self.find(scope, id, false).await?;
        if !record.status.is_finished() {
            self.cancel_record(record.id).await?;
        }
        self.backend().remove(record.id).await?;
        Ok(())
    }

    /// Stops every task this process runs, without changing its record, as
    /// the process stopping would.
    #[cfg(test)]
    pub(crate) fn stop(&self) {
        for (_, handle) in self.handles().drain() {
            handle.abort();
        }
    }

    /// [`recover`](Self::recover)s on the current tokio runtime, once: when
    /// the application is built. Outside a runtime, it does nothing.
    pub(crate) fn recover_in_background(&self) {
        if self.inner.recovered.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let tasks = self.clone();
            runtime.spawn(async move { tasks.recover().await });
        }
    }

    /// Picks up the tasks a previous process left unfinished: runs the
    /// pending ones, and fails the running ones with the code
    /// [`TASK_INTERRUPTED`]: the ones that were running when it stopped.
    pub(crate) async fn recover(&self) {
        // Without its application, which has been dropped, these tasks
        // cannot run anything: the tasks are left for another to recover.
        let alive = self
            .inner
            .router
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
            .is_some();
        if !alive {
            return;
        }
        let unfinished = match self.backend().unfinished().await {
            Ok(unfinished) => unfinished,
            Err(error) => {
                tracing::error!(
                    error = &error as &dyn std::error::Error,
                    "cannot recover tasks"
                );
                return;
            }
        };
        let scheduled: Vec<Uuid> = self.handles().keys().copied().collect();
        let mut resumed = 0_usize;
        for record in unfinished {
            if scheduled.contains(&record.id) {
                continue;
            }
            active(&record.route, record.status).increment(1.0);
            if record.status == TaskStatus::Running {
                self.finish(record.id, RUNNING, store_error(&interrupted_error()))
                    .await;
            } else {
                resumed += 1;
                let tasks = self.clone();
                tokio::spawn(async move { tasks.dispatch(record, HeaderMap::new()).await });
            }
        }
        if resumed > 0 {
            tracing::info!(resumed, "resuming pending tasks");
        }
    }

    /// Sets the router that runs tasks again.
    pub(crate) fn set_router(&self, router: Weak<axum::Router>) {
        *self
            .inner
            .router
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = router;
    }

    /// The response of a finished task.
    pub(super) async fn result(&self, scope: Option<Scope<'_>>, id: &str) -> Result<Response> {
        let record = self.find(scope, id, true).await?;
        match (record.result, record.status) {
            (Some(result), _) => Ok(result.into_response()),
            (None, TaskStatus::Canceled) => {
                Err(Error::new(ErrorKind::Conflict, "The task was cancelled.")
                    .with_code(TASK_FINISHED))
            }
            (None, _) => Err(not_finished()),
        }
    }

    /// Runs a failed or cancelled task again, as a new task, with the
    /// [sensitive headers](Self::sensitive_headers) of `headers`.
    pub(super) async fn retry(
        &self,
        scope: Scope<'_>,
        id: &str,
        headers: &HeaderMap,
    ) -> Result<TaskInfo> {
        let record = self.find(Some(scope), id, true).await?;
        match record.status {
            TaskStatus::Pending | TaskStatus::Running => return Err(not_finished()),
            TaskStatus::Completed => {
                return Err(not_retryable(
                    "Only failed or cancelled tasks can be retried.",
                ));
            }
            _ => {}
        }
        let Some(request) = record.request else {
            return Err(not_retryable("The task's request is no longer kept."));
        };

        self.forget_expired().await;
        let retry = TaskRecord {
            id: Uuid::new_v4(),
            route: record.route,
            path: record.path,
            status: TaskStatus::Pending,
            created_at: self.now(),
            started_at: None,
            finished_at: None,
            retry_of: Some(record.id),
            idempotency: None,
            request: Some(request),
            result: None,
        };
        let id = retry.id.to_string();
        self.backend().insert(retry.clone()).await?;
        active(&retry.route, TaskStatus::Pending).increment(1.0);

        let mut credentials = HeaderMap::new();
        for name in self.inner.settings.sensitive_headers.iter() {
            for value in headers.get_all(name) {
                credentials.append(name.clone(), value.clone());
            }
        }
        self.dispatch(retry, credentials).await;
        self.info_in(Some(scope), &id).await
    }

    /// Adds a pending task with its request, unless a task of the route has
    /// the same idempotency key: then returns that one.
    pub(super) async fn submit(
        &self,
        scope: Scope<'_>,
        request: StoredRequest,
        idempotency: Option<Idempotency>,
    ) -> Result<Submitted> {
        self.forget_expired().await;
        let fingerprint = idempotency
            .as_ref()
            .map(|idempotency| idempotency.fingerprint);
        let record = TaskRecord {
            id: Uuid::new_v4(),
            route: scope.route.to_owned(),
            path: scope.path.to_owned(),
            status: TaskStatus::Pending,
            created_at: self.now(),
            started_at: None,
            finished_at: None,
            retry_of: None,
            idempotency,
            request: Some(request),
            result: None,
        };
        let (id, info) = (record.id, record.info());
        match self.backend().insert(record).await? {
            Inserted::New => {
                active(scope.route, TaskStatus::Pending).increment(1.0);
                Ok(Submitted {
                    id,
                    info,
                    is_new: true,
                })
            }
            Inserted::Existing(existing) => {
                let same = existing
                    .idempotency
                    .as_ref()
                    .map(|idempotency| idempotency.fingerprint)
                    == fingerprint;
                if !same {
                    return Err(Error::new(
                        ErrorKind::Unprocessable,
                        "The Idempotency-Key was already used for a different request.",
                    )
                    .with_code(IDEMPOTENCY_KEY_REUSED));
                }
                Ok(Submitted {
                    id: existing.id,
                    info: existing.info(),
                    is_new: false,
                })
            }
        }
    }

    /// Runs a pending task in the background once a slot is free, for at
    /// most `timeout`.
    pub(super) fn schedule<F, Fut>(&self, id: Uuid, timeout: Option<Duration>, run: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let tasks = self.clone();
        // Held while spawning, so the task cannot remove its handle before
        // it is added.
        let mut handles = self.handles();
        let task = tokio::spawn(async move {
            tasks.run(id, timeout, run).await;
            tasks.handles().remove(&id);
        });
        handles.insert(id, task.abort_handle());
    }

    /// How long tasks may run, unless their route sets a timeout.
    pub(super) fn run_timeout(&self) -> Option<Duration> {
        self.inner.settings.timeout
    }

    /// The headers kept with a task: all but the sensitive ones.
    pub(super) fn kept_headers(&self, headers: &HeaderMap) -> HeaderMap {
        let mut kept = headers.clone();
        for name in self.inner.settings.sensitive_headers.iter() {
            kept.remove(name);
        }
        kept
    }

    async fn run<F, Fut>(&self, id: Uuid, timeout: Option<Duration>, run: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let Ok(_permit) = Arc::clone(&self.inner.running).acquire_owned().await else {
            return;
        };
        let start = TaskUpdate {
            status: TaskStatus::Running,
            started_at: Some(self.now()),
            finished_at: None,
            result: None,
            drop_request: false,
        };
        match self.backend().update(id, PENDING, start).await {
            Ok(Some((before, after))) => self.transitioned(before, &after),
            // Cancelled meanwhile.
            Ok(None) => return,
            Err(error) => {
                tracing::error!(task = %id, error = &error as &dyn std::error::Error, "cannot start a task");
                return;
            }
        }

        // Its own task, so a panic fails only this task; aborted with this
        // one when the task is cancelled, and when it runs out of time.
        let mut handler = AbortOnDrop(tokio::spawn(run()));
        let outcome = match timeout {
            Some(timeout) => tokio::time::timeout(timeout, &mut handler.0).await.ok(),
            None => Some((&mut handler.0).await),
        };
        let stored = match outcome {
            Some(Ok(response)) => self.buffer(response).await,
            Some(Err(error)) if error.is_panic() => {
                let error = Error::from_panic(&*error.into_panic());
                tracing::error!(task = %id, error = &error as &dyn std::error::Error, "task handler panicked");
                store_error(&error)
            }
            Some(Err(error)) => store_error(&Error::internal(format!("task failed: {error}"))),
            None => store_error(
                &Error::timeout("The task did not finish in time.").with_code(TASK_TIMED_OUT),
            ),
        };
        self.finish(id, RUNNING, stored).await;
    }

    /// Sends a stored task's request through the application again, for
    /// its endpoint to run it. If the request never reaches the endpoint,
    /// such as when a middleware rejects it, its response fails the task.
    async fn dispatch(&self, record: TaskRecord, credentials: HeaderMap) {
        let id = record.id;
        let Some(stored) = record.request else {
            let error = Error::internal("the task's request is not kept");
            return self.finish(id, PENDING, store_error(&error)).await;
        };
        let router = self
            .inner
            .router
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade();
        let Some(router) = router else {
            let error = Error::unavailable("The task cannot run: the server is not running.");
            return self.finish(id, PENDING, store_error(&error)).await;
        };

        let mut request = stored.to_request();
        for (name, value) in &credentials {
            request.headers_mut().append(name, value.clone());
        }
        request.extensions_mut().insert(Resume(id));
        let Ok(response) = (*router).clone().oneshot(request).await;
        if response.extensions().get::<Resumed>().is_none() {
            let stored = self.buffer(response).await;
            self.finish(id, PENDING, stored).await;
        }
    }

    /// Cancels an unfinished task; `None` if it has finished.
    async fn cancel_record(&self, id: Uuid) -> Result<Option<TaskInfo>> {
        let update = TaskUpdate {
            status: TaskStatus::Canceled,
            started_at: None,
            finished_at: Some(self.now()),
            result: None,
            drop_request: false,
        };
        let Some((before, after)) = self.backend().update(id, UNFINISHED, update).await? else {
            return Ok(None);
        };
        if let Some(handle) = self.handles().remove(&id) {
            handle.abort();
        }
        self.transitioned(before, &after);
        Ok(Some(after.info()))
    }

    /// Ends a task with a response, if its status is one of `from`: failed
    /// for an error status, completed otherwise.
    async fn finish(&self, id: Uuid, from: &'static [TaskStatus], result: StoredResponse) {
        let status = if result.status.is_client_error() || result.status.is_server_error() {
            TaskStatus::Failed
        } else {
            TaskStatus::Completed
        };
        let update = TaskUpdate {
            status,
            started_at: None,
            finished_at: Some(self.now()),
            result: Some(result),
            drop_request: status == TaskStatus::Completed,
        };
        match self.backend().update(id, from, update).await {
            Ok(Some((before, after))) => self.transitioned(before, &after),
            Ok(None) => {}
            Err(error) => {
                tracing::error!(task = %id, error = &error as &dyn std::error::Error, "cannot store a task's result");
            }
        }
    }

    /// Records a task's change of status in the metrics, and wakes those
    /// waiting for it to finish.
    fn transitioned(&self, before: TaskStatus, after: &TaskRecord) {
        if !before.is_finished() {
            active(&after.route, before).decrement(1.0);
        }
        if !after.status.is_finished() {
            active(&after.route, after.status).increment(1.0);
            return;
        }
        let labels = labels(&after.route, after.status);
        counter!(telemetry::TASK_FINISHED, &labels).increment(1);
        if let (Some(started), Some(finished)) = (after.started_at, after.finished_at) {
            histogram!(telemetry::TASK_DURATION, &labels)
                .record(finished.duration_since(started).as_secs_f64());
        }
        self.inner
            .finished
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Buffers a response to keep it, up to the
    /// [`max_result_size`](Self::max_result_size).
    async fn buffer(&self, response: Response) -> StoredResponse {
        let (parts, body) = response.into_parts();
        let limit = self.inner.settings.max_result_size;
        match to_bytes(body, limit).await {
            Ok(body) => StoredResponse {
                status: parts.status,
                headers: parts.headers,
                body,
            },
            Err(error) if endpoint::is_too_large(&error) => store_error(
                &Error::internal(format!("The task's result is larger than {limit} bytes."))
                    .with_code(TASK_RESULT_TOO_LARGE),
            ),
            Err(error) => store_error(&Error::internal(error)),
        }
    }

    /// Finds a task that exists, has not expired, and belongs to `scope`.
    async fn find(&self, scope: Option<Scope<'_>>, id: &str, bodies: bool) -> Result<TaskRecord> {
        let id = Uuid::try_parse(id).map_err(|_| not_found())?;
        let record = self
            .backend()
            .get(id, bodies)
            .await?
            .ok_or_else(not_found)?;
        let expired = record
            .finished_at
            .is_some_and(|finished| finished < self.cutoff());
        let elsewhere =
            scope.is_some_and(|scope| scope.route != record.route || scope.path != record.path);
        if expired || elsewhere {
            return Err(not_found());
        }
        Ok(record)
    }

    async fn forget_expired(&self) {
        if let Err(error) = self.backend().remove_finished_before(self.cutoff()).await {
            tracing::error!(
                error = &error as &dyn std::error::Error,
                "cannot remove expired tasks"
            );
        }
    }

    /// When the tasks that finished before have expired.
    fn cutoff(&self) -> Timestamp {
        SignedDuration::try_from(self.inner.settings.ttl)
            .ok()
            .and_then(|ttl| self.now().checked_sub(ttl).ok())
            .unwrap_or(Timestamp::MIN)
    }

    fn now(&self) -> Timestamp {
        self.inner.clock.now()
    }

    fn backend(&self) -> &dyn TaskStore {
        &*self.inner.settings.store
    }

    fn handles(&self) -> MutexGuard<'_, HashMap<Uuid, AbortHandle>> {
        // Every change is made whole under the lock.
        self.inner
            .handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for Tasks {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Tasks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let settings = &self.inner.settings;
        f.debug_struct("Tasks")
            .field("max_running", &settings.max_running)
            .field("ttl", &settings.ttl)
            .field("timeout", &settings.timeout)
            .field("max_result_size", &settings.max_result_size)
            .field("max_wait", &settings.max_wait)
            .field("sensitive_headers", &settings.sensitive_headers)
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

/// Wall-clock time that advances with tokio's clock, so that a paused clock
/// in tests also pauses task timestamps and expiry.
struct Clock {
    start: Timestamp,
    instant: Instant,
}

impl Clock {
    fn new() -> Self {
        Self {
            start: Timestamp::now(),
            instant: Instant::now(),
        }
    }

    fn now(&self) -> Timestamp {
        SignedDuration::try_from(self.instant.elapsed())
            .ok()
            .and_then(|elapsed| self.start.checked_add(elapsed).ok())
            .unwrap_or(Timestamp::MAX)
    }
}

/// The error for a task id that does not exist, or has expired.
fn not_found() -> Error {
    Error::not_found("There is no such task.").with_code(TASK_NOT_FOUND)
}

fn not_finished() -> Error {
    Error::new(ErrorKind::Conflict, "The task has not finished yet.").with_code(TASK_NOT_FINISHED)
}

fn not_retryable(message: &'static str) -> Error {
    Error::new(ErrorKind::Conflict, message).with_code(TASK_NOT_RETRYABLE)
}

fn interrupted_error() -> Error {
    Error::unavailable("The server stopped before the task finished.").with_code(TASK_INTERRUPTED)
}

/// The error when a request has no [`Tasks`] in its extensions.
pub(super) fn not_set_up() -> Error {
    Error::internal(
        "tasks are not set up: convert the `twite::Router` into the application, or add \
         `Extension(Tasks)` to the router",
    )
}

/// Aborts a task when dropped, so stopping a task stops its handler too.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The [`TASK_ACTIVE`](telemetry::TASK_ACTIVE) gauge for a route and status.
fn active(route: &str, status: TaskStatus) -> metrics::Gauge {
    gauge!(telemetry::TASK_ACTIVE, &labels(route, status))
}

fn labels(route: &str, status: TaskStatus) -> [(&'static str, String); 2] {
    [
        ("route", route.to_owned()),
        ("status", status.as_str().to_owned()),
    ]
}

/// An error as a stored response, as its `IntoResponse` would send it.
fn store_error(error: &Error) -> StoredResponse {
    let body = serde_json::to_vec(error).unwrap_or_default();
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    StoredResponse {
        status: error.kind().status(),
        headers,
        body: body.into(),
    }
}
