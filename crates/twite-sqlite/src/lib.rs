#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension as _, Row, params};
use serde::{Deserialize, Serialize};
use twite_config::{Config, ConfigError};
use twite_core::{Error, Result};
use twite_runtime::task::TaskStatus;
use twite_runtime::task::store::{
    Idempotency, Inserted, StoreFuture, StoredRequest, StoredResponse, TaskRecord, TaskStore,
    TaskUpdate,
};
use uuid::Uuid;

/// The `[sqlite]` section, which [`SqliteStore::from_config`] reads.
///
/// ```toml
/// [sqlite]
/// path = "/var/lib/service/tasks.db"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct SqliteConfig {
    /// The database file, created if it does not exist.
    pub path: PathBuf,
}

impl SqliteConfig {
    /// The database file unless set.
    pub const DEFAULT_PATH: &str = "tasks.db";
}

impl Default for SqliteConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from(Self::DEFAULT_PATH),
        }
    }
}

/// The table's schema. Timestamps are microseconds since the Unix epoch, and
/// headers JSON arrays of name and value bytes.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS twite_tasks (
        id TEXT PRIMARY KEY,
        route TEXT NOT NULL,
        path TEXT NOT NULL,
        status TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        started_at INTEGER,
        finished_at INTEGER,
        retry_of TEXT,
        idempotency_key TEXT,
        fingerprint BLOB,
        request_method TEXT,
        request_uri TEXT,
        request_headers BLOB,
        request_body BLOB,
        result_status INTEGER,
        result_headers BLOB,
        result_body BLOB
    );
    CREATE UNIQUE INDEX IF NOT EXISTS twite_tasks_idempotency
        ON twite_tasks (route, idempotency_key) WHERE idempotency_key IS NOT NULL;
    CREATE INDEX IF NOT EXISTS twite_tasks_status ON twite_tasks (status);
    CREATE INDEX IF NOT EXISTS twite_tasks_finished_at ON twite_tasks (finished_at);
";

/// The columns of a record with its bodies.
const WITH_BODIES: &str = "id, route, status, created_at, started_at, finished_at, retry_of, \
     idempotency_key, fingerprint, request_method, request_uri, request_headers, request_body, \
     result_status, result_headers, result_body, path";

/// The columns of a record without its bodies, in the same places.
const WITHOUT_BODIES: &str = "id, route, status, created_at, started_at, finished_at, retry_of, \
     idempotency_key, fingerprint, NULL, NULL, NULL, NULL, NULL, NULL, NULL, path";

/// Keeps tasks in a SQLite database, so that they survive restarts.
///
/// Pending tasks run again when the server starts, and running ones fail with
/// the code [`TASK_INTERRUPTED`](twite_runtime::task::TASK_INTERRUPTED).
///
/// Queries run on tokio's blocking threads, one at a time.
#[derive(Debug, Clone)]
pub struct SqliteStore {
    connection: Arc<Mutex<Connection>>,
}

impl SqliteStore {
    /// Opens the database at `path`, creating it and its table if needed.
    ///
    /// # Errors
    ///
    /// If the database cannot be opened or set up.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::setup(Connection::open(path).map_err(Error::internal)?)
    }

    /// Opens the database a configuration's `[sqlite]` section names, or
    /// [`tasks.db`](SqliteConfig::DEFAULT_PATH) in the working directory.
    ///
    /// # Errors
    ///
    /// If the section is invalid, or the database cannot be opened or set up.
    pub fn from_config(config: &Config) -> std::result::Result<Self, ConfigError> {
        let config: SqliteConfig = config.section("sqlite")?;
        Self::open(&config.path).map_err(|error| {
            ConfigError::new(format!(
                "cannot open the SQLite database {}: {error}",
                config.path.display()
            ))
        })
    }

    /// A database in memory, for tests.
    ///
    /// # Errors
    ///
    /// If the database cannot be set up.
    pub fn open_in_memory() -> Result<Self> {
        Self::setup(Connection::open_in_memory().map_err(Error::internal)?)
    }

    fn setup(connection: Connection) -> Result<Self> {
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .and_then(|()| connection.busy_timeout(std::time::Duration::from_secs(5)))
            .and_then(|()| connection.execute_batch(SCHEMA))
            .map_err(Error::internal)?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    /// Runs `query` on a blocking thread.
    fn run<T: Send + 'static>(
        &self,
        query: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> StoreFuture<'_, T> {
        let connection = Arc::clone(&self.connection);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut connection = connection
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                query(&mut connection)
            })
            .await
            .map_err(Error::internal)?
            .map_err(Error::internal)
        })
    }
}

impl TaskStore for SqliteStore {
    fn insert(&self, record: TaskRecord) -> StoreFuture<'_, Inserted> {
        self.run(move |connection| {
            let transaction = connection.transaction()?;
            if let Some(idempotency) = &record.idempotency {
                let existing = transaction
                    .query_row(
                        &format!(
                            "SELECT {WITHOUT_BODIES} FROM twite_tasks \
                             WHERE route = ?1 AND idempotency_key = ?2"
                        ),
                        params![record.route, idempotency.key],
                        read_record,
                    )
                    .optional()?;
                if let Some(existing) = existing {
                    return Ok(Inserted::Existing(Box::new(existing)));
                }
            }
            let request = record.request.as_ref();
            let result = record.result.as_ref();
            transaction.execute(
                &format!(
                    "INSERT INTO twite_tasks ({WITH_BODIES}) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)"
                ),
                params![
                    record.id.to_string(),
                    record.route,
                    record.status.as_str(),
                    micros(record.created_at),
                    record.started_at.map(micros),
                    record.finished_at.map(micros),
                    record.retry_of.map(|id| id.to_string()),
                    record
                        .idempotency
                        .as_ref()
                        .map(|idempotency| &idempotency.key),
                    record
                        .idempotency
                        .as_ref()
                        .map(|idempotency| idempotency.fingerprint.to_vec()),
                    request.map(|request| request.method.as_str()),
                    request.map(|request| request.uri.to_string()),
                    request.map(|request| encode_headers(&request.headers)),
                    request.map(|request| request.body.to_vec()),
                    result.map(|result| result.status.as_u16()),
                    result.map(|result| encode_headers(&result.headers)),
                    result.map(|result| result.body.to_vec()),
                    record.path,
                ],
            )?;
            transaction.commit()?;
            Ok(Inserted::New)
        })
    }

    fn get(&self, id: Uuid, bodies: bool) -> StoreFuture<'_, Option<TaskRecord>> {
        self.run(move |connection| select(connection, id, bodies))
    }

    fn update(
        &self,
        id: Uuid,
        from: &'static [TaskStatus],
        update: TaskUpdate,
    ) -> StoreFuture<'_, Option<(TaskStatus, TaskRecord)>> {
        self.run(move |connection| {
            let transaction = connection.transaction()?;
            let Some(before) = select(&transaction, id, false)? else {
                return Ok(None);
            };
            if !from.contains(&before.status) {
                return Ok(None);
            }
            let result = update.result.as_ref();
            transaction.execute(
                "UPDATE twite_tasks SET
                    status = ?2,
                    started_at = COALESCE(?3, started_at),
                    finished_at = COALESCE(?4, finished_at),
                    result_status = COALESCE(?5, result_status),
                    result_headers = COALESCE(?6, result_headers),
                    result_body = COALESCE(?7, result_body),
                    request_method = CASE WHEN ?8 THEN NULL ELSE request_method END,
                    request_uri = CASE WHEN ?8 THEN NULL ELSE request_uri END,
                    request_headers = CASE WHEN ?8 THEN NULL ELSE request_headers END,
                    request_body = CASE WHEN ?8 THEN NULL ELSE request_body END
                 WHERE id = ?1",
                params![
                    id.to_string(),
                    update.status.as_str(),
                    update.started_at.map(micros),
                    update.finished_at.map(micros),
                    result.map(|result| result.status.as_u16()),
                    result.map(|result| encode_headers(&result.headers)),
                    result.map(|result| result.body.to_vec()),
                    update.drop_request,
                ],
            )?;
            let after = select(&transaction, id, false)?;
            transaction.commit()?;
            Ok(after.map(|after| (before.status, after)))
        })
    }

    fn remove(&self, id: Uuid) -> StoreFuture<'_, Option<TaskRecord>> {
        self.run(move |connection| {
            let transaction = connection.transaction()?;
            let record = select(&transaction, id, false)?;
            transaction.execute(
                "DELETE FROM twite_tasks WHERE id = ?1",
                params![id.to_string()],
            )?;
            transaction.commit()?;
            Ok(record)
        })
    }

    fn unfinished(&self) -> StoreFuture<'_, Vec<TaskRecord>> {
        self.run(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {WITH_BODIES} FROM twite_tasks \
                 WHERE status IN ('pending', 'running') ORDER BY created_at"
            ))?;
            statement.query_map([], read_record)?.collect()
        })
    }

    fn remove_finished_before(&self, cutoff: Timestamp) -> StoreFuture<'_, ()> {
        self.run(move |connection| {
            connection.execute(
                "DELETE FROM twite_tasks WHERE finished_at < ?1",
                params![micros(cutoff)],
            )?;
            Ok(())
        })
    }
}

fn select(connection: &Connection, id: Uuid, bodies: bool) -> rusqlite::Result<Option<TaskRecord>> {
    let columns = if bodies { WITH_BODIES } else { WITHOUT_BODIES };
    connection
        .query_row(
            &format!("SELECT {columns} FROM twite_tasks WHERE id = ?1"),
            params![id.to_string()],
            read_record,
        )
        .optional()
}

/// Reads a record from a row of [`WITH_BODIES`] or [`WITHOUT_BODIES`].
fn read_record(row: &Row<'_>) -> rusqlite::Result<TaskRecord> {
    let status: String = row.get(2)?;
    let key: Option<String> = row.get(7)?;
    let fingerprint: Option<Vec<u8>> = row.get(8)?;
    let method: Option<String> = row.get(9)?;
    let result_status: Option<u16> = row.get(13)?;

    let request = match method {
        Some(method) => {
            let uri: String = row.get(10)?;
            let headers: Vec<u8> = row.get(11)?;
            let body: Vec<u8> = row.get(12)?;
            Some(StoredRequest {
                method: Method::from_bytes(method.as_bytes()).map_err(|error| invalid(9, error))?,
                uri: uri.parse::<Uri>().map_err(|error| invalid(10, error))?,
                headers: decode_headers(&headers).map_err(|error| invalid(11, error))?,
                body: Bytes::from(body),
            })
        }
        None => None,
    };
    let result = match result_status {
        Some(status) => {
            let headers: Vec<u8> = row.get(14)?;
            let body: Vec<u8> = row.get(15)?;
            Some(StoredResponse {
                status: StatusCode::from_u16(status).map_err(|error| invalid(13, error))?,
                headers: decode_headers(&headers).map_err(|error| invalid(14, error))?,
                body: Bytes::from(body),
            })
        }
        None => None,
    };
    let idempotency = match (key, fingerprint) {
        (Some(key), Some(fingerprint)) => Some(Idempotency {
            key,
            fingerprint: fingerprint
                .try_into()
                .map_err(|_| invalid(8, "a fingerprint is 32 bytes"))?,
        }),
        _ => None,
    };

    Ok(TaskRecord {
        id: uuid(row, 0)?,
        route: row.get(1)?,
        path: row.get(16)?,
        status: TaskStatus::from_name(&status)
            .ok_or_else(|| invalid(2, format!("unknown status {status:?}")))?,
        created_at: timestamp(row.get(3)?, 3)?,
        started_at: row
            .get::<_, Option<i64>>(4)?
            .map(|micros| timestamp(micros, 4))
            .transpose()?,
        finished_at: row
            .get::<_, Option<i64>>(5)?
            .map(|micros| timestamp(micros, 5))
            .transpose()?,
        retry_of: match row.get::<_, Option<String>>(6)? {
            Some(id) => Some(Uuid::try_parse(&id).map_err(|error| invalid(6, error))?),
            None => None,
        },
        idempotency,
        request,
        result,
    })
}

fn uuid(row: &Row<'_>, column: usize) -> rusqlite::Result<Uuid> {
    let id: String = row.get(column)?;
    Uuid::try_parse(&id).map_err(|error| invalid(column, error))
}

fn micros(timestamp: Timestamp) -> i64 {
    timestamp.as_microsecond()
}

fn timestamp(micros: i64, column: usize) -> rusqlite::Result<Timestamp> {
    Timestamp::from_microsecond(micros).map_err(|error| invalid(column, error))
}

/// A column whose value does not read back.
fn invalid(
    column: usize,
    error: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Blob, error.into())
}

fn encode_headers(headers: &HeaderMap) -> Vec<u8> {
    let pairs: Vec<(&str, &[u8])> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect();
    serde_json::to_vec(&pairs).expect("headers serialize to JSON")
}

fn decode_headers(
    bytes: &[u8],
) -> std::result::Result<HeaderMap, Box<dyn std::error::Error + Send + Sync>> {
    let pairs: Vec<(String, Vec<u8>)> = serde_json::from_slice(bytes)?;
    let mut headers = HeaderMap::with_capacity(pairs.len());
    for (name, value) in pairs {
        headers.append(
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_bytes(&value)?,
        );
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::header::LOCATION;
    use axum::http::{Method, StatusCode};
    use tower::ServiceExt as _;
    use twite_config::Config;
    use twite_runtime::Router;
    use twite_runtime::task::store::{Inserted, TaskStore as _, conformance};
    use twite_runtime::task::{Tasks, task};

    use super::SqliteStore;

    #[tokio::test]
    async fn passes_the_store_conformance_tests() {
        conformance::run(&SqliteStore::open_in_memory().unwrap()).await;
    }

    #[tokio::test]
    async fn records_survive_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.db");
        let record = {
            let store = SqliteStore::open(&path).unwrap();
            let record = conformance::pending("/echo");
            assert!(matches!(
                store.insert(record.clone()).await.unwrap(),
                Inserted::New
            ));
            record
        };

        let store = SqliteStore::open(&path).unwrap();
        let unfinished = store.unfinished().await.unwrap();
        assert_eq!(unfinished.len(), 1);
        assert_eq!(unfinished[0].id, record.id);
        assert_eq!(unfinished[0].request.as_ref().unwrap().body, "hello");
    }

    async fn call(
        app: &axum::Router,
        method: Method,
        uri: &str,
        body: &str,
    ) -> (StatusCode, String, String) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let location = response
            .headers()
            .get(LOCATION)
            .map(|value| value.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, location, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn shout(text: String) -> String {
        text.to_uppercase()
    }

    async fn slow() -> &'static str {
        tokio::time::sleep(Duration::from_secs(60)).await;
        "done"
    }

    #[tokio::test]
    async fn pending_tasks_resume_after_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.db");
        let router = || Router::new().route("/shout", task(shout));

        // A first application whose only slot is taken, so a task waits.
        let before = Tasks::new()
            .store(SqliteStore::open(&path).unwrap())
            .max_running(1);
        let app: axum::Router = router().route("/slow", task(slow)).tasks(before).into();
        call(&app, Method::POST, "/slow", "").await;
        let (status, pending, _) = call(&app, Method::POST, "/shout", "persisted").await;
        assert_eq!(status, StatusCode::ACCEPTED);
        drop(app);

        let config = Config::from_toml(&format!(
            "[sqlite]\npath = {:?}",
            path.display().to_string()
        ))
        .unwrap();
        let tasks = Tasks::new().store(SqliteStore::from_config(&config).unwrap());
        let after: axum::Router = router().tasks(tasks).into();
        let (_, _, info) = call(&after, Method::GET, &format!("{pending}?wait=10"), "").await;
        assert!(info.contains("\"completed\""), "{info}");
        let (_, _, result) = call(&after, Method::GET, &format!("{pending}/result"), "").await;
        assert_eq!(result, "PERSISTED");
    }
}
