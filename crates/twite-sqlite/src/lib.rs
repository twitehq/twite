#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

mod row;
mod schema;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use diesel::connection::SimpleConnection as _;
use diesel::prelude::*;
use diesel_migrations::{EmbeddedMigrations, MigrationHarness as _, embed_migrations};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use twite_config::{Config, ConfigError, LoadedConfig};
use twite_core::{Error, Result};
use twite_runtime::task::TaskStatus;
use twite_runtime::task::store::{
    Inserted, StoreFuture, TaskRecord, TaskStore, TaskUpdate, Updated,
};
use uuid::Uuid;

use self::row::{Changes, Head, Row, micros};
use self::schema::twite_tasks::dsl::{
    created_at, finished_at, idempotency_key, request_body, request_headers, request_method,
    request_uri, route, status, twite_tasks,
};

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

impl Config for SqliteConfig {
    const SECTION: &str = "sqlite";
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

/// The migrations that make the table, run when a store opens.
const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations/sqlite");

/// Keeps tasks in a SQLite database, so that they survive restarts.
///
/// Pending tasks run again when the server starts, and running ones fail with
/// the code [`TASK_INTERRUPTED`](twite_runtime::task::TASK_INTERRUPTED).
///
/// Queries run on tokio's blocking threads, one at a time.
#[derive(Clone)]
pub struct SqliteStore {
    connection: Arc<Mutex<SqliteConnection>>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

impl SqliteStore {
    /// Opens the database at `path`, creating it and its table if needed.
    ///
    /// # Errors
    ///
    /// If the path is not UTF-8, or the database cannot be opened or set up.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let path = path
            .to_str()
            .ok_or_else(|| Error::internal(format!("the path {} is not UTF-8", path.display())))?;
        Self::establish(path)
    }

    /// Opens the database a configuration's `[sqlite]` section names, or
    /// [`tasks.db`](SqliteConfig::DEFAULT_PATH) in the working directory.
    ///
    /// # Errors
    ///
    /// If the section is invalid, or the database cannot be opened or set up.
    pub fn from_config(config: &LoadedConfig) -> std::result::Result<Self, ConfigError> {
        let config: SqliteConfig = config.get()?;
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
        Self::establish(":memory:")
    }

    fn establish(url: &str) -> Result<Self> {
        let mut connection = SqliteConnection::establish(url).map_err(Error::internal)?;
        connection
            .batch_execute("PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 5000;")
            .map_err(Error::internal)?;
        connection
            .run_pending_migrations(MIGRATIONS)
            .map_err(Error::internal)?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    /// Runs `query` in a transaction on a blocking thread.
    fn run<T: Send + 'static>(
        &self,
        query: impl FnOnce(&mut SqliteConnection) -> QueryResult<T> + Send + 'static,
    ) -> StoreFuture<'_, T> {
        let connection = Arc::clone(&self.connection);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut connection = connection.lock().unwrap_or_else(PoisonError::into_inner);
                connection.immediate_transaction(query)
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
            if let Some(idempotency) = &record.idempotency {
                let existing = twite_tasks
                    .filter(route.eq(&record.route))
                    .filter(idempotency_key.eq(&idempotency.key))
                    .select(Head::as_select())
                    .first(connection)
                    .optional()?;
                if let Some(existing) = existing {
                    return Ok(Inserted::Existing(Box::new(existing.into_record()?)));
                }
            }
            diesel::insert_into(twite_tasks)
                .values(Row::new(&record))
                .execute(connection)?;
            Ok(Inserted::New)
        })
    }

    fn by_key(&self, task_route: &str, key: &str) -> StoreFuture<'_, Option<TaskRecord>> {
        let (task_route, key) = (task_route.to_owned(), key.to_owned());
        self.run(move |connection| {
            twite_tasks
                .filter(route.eq(&task_route))
                .filter(idempotency_key.eq(&key))
                .select(Head::as_select())
                .first(connection)
                .optional()?
                .map(Head::into_record)
                .transpose()
        })
    }

    fn get(&self, task: Uuid, bodies: bool) -> StoreFuture<'_, Option<TaskRecord>> {
        self.run(move |connection| {
            if bodies {
                twite_tasks
                    .find(task.to_string())
                    .select(Row::as_select())
                    .first(connection)
                    .optional()?
                    .map(Row::into_record)
                    .transpose()
            } else {
                head(connection, task)
            }
        })
    }

    fn update(
        &self,
        task: Uuid,
        from: &'static [TaskStatus],
        update: TaskUpdate,
    ) -> StoreFuture<'_, Option<Updated>> {
        self.run(move |connection| {
            let Some(before) = head(connection, task)? else {
                return Ok(None);
            };
            if !from.contains(&before.status) {
                return Ok(None);
            }
            let row = || twite_tasks.find(task.to_string());
            diesel::update(row())
                .set(Changes::new(&update))
                .execute(connection)?;
            if update.drop_request {
                diesel::update(row())
                    .set((
                        request_method.eq(None::<String>),
                        request_uri.eq(None::<String>),
                        request_headers.eq(None::<Vec<u8>>),
                        request_body.eq(None::<Vec<u8>>),
                    ))
                    .execute(connection)?;
            }
            Ok(head(connection, task)?.map(|record| Updated {
                previous: before.status,
                record,
            }))
        })
    }

    fn remove(&self, task: Uuid) -> StoreFuture<'_, Option<TaskRecord>> {
        self.run(move |connection| {
            let record = head(connection, task)?;
            diesel::delete(twite_tasks.find(task.to_string())).execute(connection)?;
            Ok(record)
        })
    }

    fn unfinished(&self) -> StoreFuture<'_, Vec<TaskRecord>> {
        self.run(|connection| {
            twite_tasks
                .filter(status.eq_any([TaskStatus::Pending.as_str(), TaskStatus::Running.as_str()]))
                .order(created_at)
                .select(Row::as_select())
                .load(connection)?
                .into_iter()
                .map(Row::into_record)
                .collect()
        })
    }

    fn remove_finished_before(&self, cutoff: Timestamp) -> StoreFuture<'_, ()> {
        self.run(move |connection| {
            diesel::delete(twite_tasks.filter(finished_at.lt(micros(cutoff))))
                .execute(connection)?;
            Ok(())
        })
    }
}

/// A task's record without its bodies.
fn head(connection: &mut SqliteConnection, task: Uuid) -> QueryResult<Option<TaskRecord>> {
    twite_tasks
        .find(task.to_string())
        .select(Head::as_select())
        .first(connection)
        .optional()?
        .map(Head::into_record)
        .transpose()
}

#[cfg(test)]
mod tests {
    use twite_config::LoadedConfig;
    use twite_runtime::task::store::{Inserted, TaskStore as _, conformance};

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

        // Reopened as a configuration names it.
        let config = LoadedConfig::from_toml(&format!(
            "[sqlite]\npath = {:?}",
            path.display().to_string()
        ))
        .unwrap();
        let store = SqliteStore::from_config(&config).unwrap();
        let unfinished = store.unfinished().await.unwrap();
        assert_eq!(unfinished.len(), 1);
        assert_eq!(unfinished[0].id, record.id);
        assert_eq!(
            (&*unfinished[0].route, &*unfinished[0].path),
            ("/echo", "/echo")
        );
        assert_eq!(unfinished[0].request.as_ref().unwrap().body, "hello");
    }
}
