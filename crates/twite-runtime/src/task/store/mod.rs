//! Where tasks are kept: a [`TaskStore`], such as the [`MemoryStore`].
//!
//! Stores of other crates keep them elsewhere, such as `twite-sqlite`'s.
//!
//! A store keeps [`TaskRecord`]s: plain data, so a store can write them
//! anywhere. [`Tasks`](super::Tasks) decides what happens to a task; a store
//! only keeps its record and changes it atomically.

mod memory;

use std::future::Future;
use std::pin::Pin;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use twite_core::Result;
use uuid::Uuid;

pub use self::memory::MemoryStore;
use super::status::{TaskInfo, TaskStatus};

/// The future a [`TaskStore`] method returns.
pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Keeps the records of tasks: in memory, in a database, or elsewhere.
///
/// Each method changes the store atomically: [`Tasks`](super::Tasks) relies
/// on [`update`](Self::update) to settle races, such as a task finishing as
/// it is cancelled.
pub trait TaskStore: Send + Sync + 'static {
    /// Adds a new task, unless it has an idempotency key another task of the
    /// same route already has: then returns that task, without its bodies.
    fn insert(&self, record: TaskRecord) -> StoreFuture<'_, Inserted>;

    /// The task of `route` with the idempotency key `key`, without its
    /// bodies, or `None` if no task of the route has it.
    fn by_key(&self, route: &str, key: &str) -> StoreFuture<'_, Option<TaskRecord>>;

    /// The task with this id, with its request and result if `bodies` is
    /// set, and without them otherwise.
    fn get(&self, id: Uuid, bodies: bool) -> StoreFuture<'_, Option<TaskRecord>>;

    /// Applies `update` to the task if its status is one of `from`, and
    /// returns what it [`Updated`]. Returns `None` if there is no such task
    /// or its status is another.
    fn update(
        &self,
        id: Uuid,
        from: &'static [TaskStatus],
        update: TaskUpdate,
    ) -> StoreFuture<'_, Option<Updated>>;

    /// Removes a task, returning its record without bodies, or `None` if
    /// there is no such task.
    fn remove(&self, id: Uuid) -> StoreFuture<'_, Option<TaskRecord>>;

    /// The tasks that are pending or running, with their requests: the ones
    /// a restart interrupted. Oldest first, by `created_at`, so that pending
    /// tasks resume in submission order.
    fn unfinished(&self) -> StoreFuture<'_, Vec<TaskRecord>>;

    /// Removes the tasks that finished before `cutoff`.
    fn remove_finished_before(&self, cutoff: Timestamp) -> StoreFuture<'_, ()>;
}

/// A shared store, such as one kept by two sets of tasks in turn.
impl<T: TaskStore + ?Sized> TaskStore for std::sync::Arc<T> {
    fn insert(&self, record: TaskRecord) -> StoreFuture<'_, Inserted> {
        (**self).insert(record)
    }

    fn by_key(&self, route: &str, key: &str) -> StoreFuture<'_, Option<TaskRecord>> {
        (**self).by_key(route, key)
    }

    fn get(&self, id: Uuid, bodies: bool) -> StoreFuture<'_, Option<TaskRecord>> {
        (**self).get(id, bodies)
    }

    fn update(
        &self,
        id: Uuid,
        from: &'static [TaskStatus],
        update: TaskUpdate,
    ) -> StoreFuture<'_, Option<Updated>> {
        (**self).update(id, from, update)
    }

    fn remove(&self, id: Uuid) -> StoreFuture<'_, Option<TaskRecord>> {
        (**self).remove(id)
    }

    fn unfinished(&self) -> StoreFuture<'_, Vec<TaskRecord>> {
        (**self).unfinished()
    }

    fn remove_finished_before(&self, cutoff: Timestamp) -> StoreFuture<'_, ()> {
        (**self).remove_finished_before(cutoff)
    }
}

/// What [`TaskStore::insert`] did: added the task, or found its key.
#[derive(Debug)]
pub enum Inserted {
    /// The task was added.
    New,
    /// A task with the same idempotency key exists: the task was not added.
    Existing(Box<TaskRecord>),
}

/// What [`TaskStore::update`] did to a task.
///
/// Its status before, and its record after, without bodies.
#[derive(Debug, Clone)]
pub struct Updated {
    /// The task's status before the update.
    pub previous: TaskStatus,
    /// The task's record after the update, without its request and result.
    pub record: TaskRecord,
}

/// A task as a [`TaskStore`] keeps it: its status, request and result.
#[derive(Debug, Clone)]
pub struct TaskRecord {
    /// The task's id.
    pub id: Uuid,
    /// The route it was submitted to, as declared, such as
    /// `/users/{user}/summarize`.
    pub route: String,
    /// The path it was submitted to, such as `/users/alice/summarize`: its
    /// task routes are under it, and answer only for it.
    pub path: String,
    /// Where it is in its life.
    pub status: TaskStatus,
    /// When it was submitted.
    pub created_at: Timestamp,
    /// When its handler started.
    pub started_at: Option<Timestamp>,
    /// When it finished.
    pub finished_at: Option<Timestamp>,
    /// The task this one retries.
    pub retry_of: Option<Uuid>,
    /// Its `Idempotency-Key`, if the request had one.
    pub idempotency: Option<Idempotency>,
    /// Its request, to run it again: kept until it completes.
    pub request: Option<StoredRequest>,
    /// Its handler's response, once it has finished.
    pub result: Option<StoredResponse>,
}

impl TaskRecord {
    /// A new pending task with its request, submitted at `created_at` to
    /// `path`, of `route`.
    ///
    /// It has no idempotency key and retries no task: set
    /// [`idempotency`](Self::idempotency) and [`retry_of`](Self::retry_of)
    /// with struct update syntax.
    #[must_use]
    pub fn pending(
        route: impl Into<String>,
        path: impl Into<String>,
        created_at: Timestamp,
        request: StoredRequest,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            route: route.into(),
            path: path.into(),
            status: TaskStatus::Pending,
            created_at,
            started_at: None,
            finished_at: None,
            retry_of: None,
            idempotency: None,
            request: Some(request),
            result: None,
        }
    }

    /// The task's status and timestamps, as the task routes answer them.
    #[must_use]
    pub fn info(&self) -> TaskInfo {
        TaskInfo {
            id: self.id.to_string(),
            status: self.status,
            created_at: self.created_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            retry_of: self.retry_of.map(|id| id.to_string()),
        }
    }

    /// The record without its request and result.
    #[must_use]
    pub fn without_bodies(&self) -> Self {
        Self {
            id: self.id,
            route: self.route.clone(),
            path: self.path.clone(),
            status: self.status,
            created_at: self.created_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            retry_of: self.retry_of,
            idempotency: self.idempotency.clone(),
            request: None,
            result: None,
        }
    }
}

/// A task's `Idempotency-Key`, and a hash of the request it came with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idempotency {
    /// The key, as the client sent it.
    pub key: String,
    /// The SHA-256 of the request's method, URI, content type and body: a
    /// request with the same key and another fingerprint is rejected.
    pub fingerprint: [u8; 32],
}

/// A task's request, kept to run it again.
///
/// Its method, URI, the headers not
/// [sensitive](super::Tasks::sensitive_headers), and its body.
#[derive(Debug, Clone)]
pub struct StoredRequest {
    /// The method.
    pub method: Method,
    /// The URI, as the client sent it.
    pub uri: Uri,
    /// The headers kept.
    pub headers: HeaderMap,
    /// The body.
    pub body: Bytes,
}

impl StoredRequest {
    /// The request again.
    #[must_use]
    pub fn to_request(&self) -> Request {
        let mut request = Request::new(Body::from(self.body.clone()));
        *request.method_mut() = self.method.clone();
        *request.uri_mut() = self.uri.clone();
        *request.headers_mut() = self.headers.clone();
        request
    }
}

/// A finished task's response, buffered.
#[derive(Debug, Clone)]
pub struct StoredResponse {
    /// The status code.
    pub status: StatusCode,
    /// The headers.
    pub headers: HeaderMap,
    /// The body.
    pub body: Bytes,
}

impl IntoResponse for StoredResponse {
    fn into_response(self) -> Response {
        let mut response = (self.status, self.body).into_response();
        *response.headers_mut() = self.headers;
        response
    }
}

/// A change to a task, for [`TaskStore::update`].
#[derive(Debug, Clone)]
pub struct TaskUpdate {
    /// Its new status.
    pub status: TaskStatus,
    /// When its handler started, if it just did.
    pub started_at: Option<Timestamp>,
    /// When it finished, if it just did.
    pub finished_at: Option<Timestamp>,
    /// Its response, if it just finished with one.
    pub result: Option<StoredResponse>,
    /// Whether to forget its request, which a completed task no longer needs.
    pub drop_request: bool,
}

impl TaskUpdate {
    /// Starts a task's handler at `now`.
    #[must_use]
    pub const fn start(now: Timestamp) -> Self {
        Self {
            status: TaskStatus::Running,
            started_at: Some(now),
            finished_at: None,
            result: None,
            drop_request: false,
        }
    }

    /// Cancels a task at `now`, keeping its request to retry it.
    #[must_use]
    pub const fn cancel(now: Timestamp) -> Self {
        Self {
            status: TaskStatus::Canceled,
            started_at: None,
            finished_at: Some(now),
            result: None,
            drop_request: false,
        }
    }

    /// Finishes a task at `now` with its response: failed for an error
    /// status, keeping its request to retry it, and completed otherwise,
    /// dropping it.
    #[must_use]
    pub fn finish(now: Timestamp, result: StoredResponse) -> Self {
        let failed = result.status.is_client_error() || result.status.is_server_error();
        Self {
            status: if failed {
                TaskStatus::Failed
            } else {
                TaskStatus::Completed
            },
            started_at: None,
            finished_at: Some(now),
            result: Some(result),
            drop_request: !failed,
        }
    }

    /// Applies the update to a record whose status allows it.
    pub(crate) fn apply(self, record: &mut TaskRecord) {
        record.status = self.status;
        record.started_at = self.started_at.or(record.started_at);
        record.finished_at = self.finished_at.or(record.finished_at);
        if self.result.is_some() {
            record.result = self.result;
        }
        if self.drop_request {
            record.request = None;
        }
    }
}

/// Tests every [`TaskStore`] passes, to run on a new, empty store.
///
/// [`run`](conformance::run) them. With the `test-util` feature, they test
/// the stores of other crates.
#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(docsrs, doc(cfg(feature = "test-util")))]
pub mod conformance {
    use axum::body::Bytes;
    use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
    use jiff::Timestamp;
    use uuid::Uuid;

    use super::{
        Idempotency, Inserted, StoredRequest, StoredResponse, TaskRecord, TaskStore, TaskUpdate,
    };
    use crate::task::TaskStatus;

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(1_700_000_000 + second).unwrap()
    }

    /// A pending task with a request and no idempotency key.
    #[must_use]
    pub fn pending(route: &str) -> TaskRecord {
        record(route, None)
    }

    fn record(route: &str, key: Option<&str>) -> TaskRecord {
        record_at(route, key, 0)
    }

    fn record_at(route: &str, key: Option<&str>, created_at: i64) -> TaskRecord {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("text/plain"));
        let request = StoredRequest {
            method: Method::POST,
            uri: "/echo?x=1".parse().unwrap(),
            headers,
            body: Bytes::from_static(b"hello"),
        };
        TaskRecord {
            idempotency: key.map(|key| Idempotency {
                key: key.to_owned(),
                fingerprint: [7; 32],
            }),
            ..TaskRecord::pending(route, route, at(created_at), request)
        }
    }

    fn finish(at_second: i64) -> TaskUpdate {
        let mut headers = HeaderMap::new();
        headers.insert("x-answer", HeaderValue::from_static("yes"));
        TaskUpdate::finish(
            at(at_second),
            StoredResponse {
                status: StatusCode::OK,
                headers,
                body: Bytes::from_static(b"HELLO"),
            },
        )
    }

    /// Runs the tests on `store`, which must be empty.
    ///
    /// # Panics
    ///
    /// If the store fails a test.
    pub async fn run(store: &dyn TaskStore) {
        // Inserting, and reading with and without bodies.
        let first = record("/echo", Some("key"));
        assert!(matches!(
            store.insert(first.clone()).await.unwrap(),
            Inserted::New
        ));
        let read = store.get(first.id, true).await.unwrap().unwrap();
        let request = read.request.unwrap();
        assert_eq!(
            (request.method, request.uri.to_string(), request.body),
            (Method::POST, "/echo?x=1".to_owned(), Bytes::from("hello"))
        );
        assert_eq!(request.headers["content-type"], "text/plain");
        assert_eq!(read.idempotency, first.idempotency);
        assert_eq!(
            (read.route, read.path),
            (first.route.clone(), first.path.clone())
        );
        assert_eq!(read.created_at, first.created_at);
        let bare = store.get(first.id, false).await.unwrap().unwrap();
        assert!(bare.request.is_none() && bare.result.is_none());
        assert!(store.get(Uuid::new_v4(), true).await.unwrap().is_none());

        // An idempotency key is taken per route.
        match store.insert(record("/echo", Some("key"))).await.unwrap() {
            Inserted::Existing(existing) => assert_eq!(existing.id, first.id),
            Inserted::New => panic!("the key was taken"),
        }
        let keyed = store.by_key("/echo", "key").await.unwrap().unwrap();
        assert_eq!(keyed.id, first.id);
        assert!(keyed.request.is_none(), "without its bodies");
        assert!(store.by_key("/other", "key").await.unwrap().is_none());
        assert!(store.by_key("/echo", "other").await.unwrap().is_none());
        let other_route = record("/other", Some("key"));
        assert!(matches!(
            store.insert(other_route).await.unwrap(),
            Inserted::New
        ));

        // Updates apply only from the expected statuses.
        let start = TaskUpdate::start(at(1));
        let wrong = store
            .update(first.id, &[TaskStatus::Running], start.clone())
            .await
            .unwrap();
        assert!(wrong.is_none());
        let started = store
            .update(first.id, &[TaskStatus::Pending], start)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (started.previous, started.record.status),
            (TaskStatus::Pending, TaskStatus::Running)
        );
        assert_eq!(store.unfinished().await.unwrap().len(), 2);

        let done = store
            .update(first.id, &[TaskStatus::Running], finish(5))
            .await
            .unwrap()
            .unwrap()
            .record;
        assert_eq!(
            (done.status, done.started_at, done.finished_at),
            (TaskStatus::Completed, Some(at(1)), Some(at(5)))
        );
        let read = store.get(first.id, true).await.unwrap().unwrap();
        assert!(read.request.is_none(), "a completed task drops its request");
        let result = read.result.unwrap();
        assert_eq!(
            (result.status, result.body),
            (StatusCode::OK, Bytes::from("HELLO"))
        );
        assert_eq!(result.headers["x-answer"], "yes");
        assert_eq!(store.unfinished().await.unwrap().len(), 1);

        // Expiry, and removal frees the key.
        store.remove_finished_before(at(5)).await.unwrap();
        assert!(store.get(first.id, false).await.unwrap().is_some());
        store.remove_finished_before(at(6)).await.unwrap();
        assert!(store.get(first.id, false).await.unwrap().is_none());
        assert!(matches!(
            store.insert(record("/echo", Some("key"))).await.unwrap(),
            Inserted::New
        ));

        let gone = record("/echo", None);
        store.insert(gone.clone()).await.unwrap();
        assert_eq!(store.remove(gone.id).await.unwrap().unwrap().id, gone.id);
        assert!(store.remove(gone.id).await.unwrap().is_none());

        // Unfinished tasks come oldest first, whatever their insertion order.
        let [late, early, middle] = [30, 10, 20].map(|second| record_at("/order", None, second));
        for record in [&late, &early, &middle] {
            store.insert(record.clone()).await.unwrap();
        }
        let ordered: Vec<Uuid> = store
            .unfinished()
            .await
            .unwrap()
            .into_iter()
            .filter(|record| record.route == "/order")
            .map(|record| record.id)
            .collect();
        assert_eq!(ordered, [early.id, middle.id, late.id]);
    }
}
