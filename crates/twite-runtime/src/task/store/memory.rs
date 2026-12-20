//! [`MemoryStore`]: tasks in memory.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use jiff::Timestamp;
use uuid::Uuid;

use super::{Inserted, StoreFuture, TaskRecord, TaskStore, TaskUpdate, Updated};
use crate::task::TaskStatus;

/// Keeps tasks in memory: the default store of [`Tasks`](crate::task::Tasks).
///
/// Tasks are lost when the process stops.
#[derive(Debug, Default)]
pub struct MemoryStore {
    records: Mutex<Records>,
}

#[derive(Debug, Default)]
struct Records {
    tasks: HashMap<Uuid, TaskRecord>,
    /// The task holding each idempotency key.
    keys: HashMap<KeyScope, Uuid>,
}

/// An idempotency key, which is unique within its route.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct KeyScope {
    route: String,
    key: String,
}

impl KeyScope {
    /// The scope of a record's idempotency key, if it has one.
    fn of(record: &TaskRecord) -> Option<Self> {
        record.idempotency.as_ref().map(|idempotency| Self {
            route: record.route.clone(),
            key: idempotency.key.clone(),
        })
    }
}

impl Records {
    fn remove(&mut self, id: Uuid) -> Option<TaskRecord> {
        let record = self.tasks.remove(&id)?;
        if let Some(scope) = KeyScope::of(&record) {
            self.keys.remove(&scope);
        }
        Some(record)
    }
}

impl MemoryStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Records> {
        // Every change is made whole under the lock, so a poisoned lock
        // still holds consistent records.
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl TaskStore for MemoryStore {
    fn insert(&self, record: TaskRecord) -> StoreFuture<'_, Inserted> {
        let mut records = self.lock();
        if let Some(scope) = KeyScope::of(&record) {
            if let Some(existing) = records
                .keys
                .get(&scope)
                .and_then(|id| records.tasks.get(id))
            {
                return ready(Inserted::Existing(Box::new(existing.without_bodies())));
            }
            records.keys.insert(scope, record.id);
        }
        records.tasks.insert(record.id, record);
        ready(Inserted::New)
    }

    fn by_key(&self, route: &str, key: &str) -> StoreFuture<'_, Option<TaskRecord>> {
        let records = self.lock();
        let scope = KeyScope {
            route: route.to_owned(),
            key: key.to_owned(),
        };
        let record = records
            .keys
            .get(&scope)
            .and_then(|id| records.tasks.get(id))
            .map(TaskRecord::without_bodies);
        ready(record)
    }

    fn get(&self, id: Uuid, bodies: bool) -> StoreFuture<'_, Option<TaskRecord>> {
        let records = self.lock();
        let record = records.tasks.get(&id).map(|record| {
            if bodies {
                record.clone()
            } else {
                record.without_bodies()
            }
        });
        ready(record)
    }

    fn update(
        &self,
        id: Uuid,
        from: &'static [TaskStatus],
        update: TaskUpdate,
    ) -> StoreFuture<'_, Option<Updated>> {
        let mut records = self.lock();
        let updated = records
            .tasks
            .get_mut(&id)
            .filter(|record| from.contains(&record.status))
            .map(|record| {
                let previous = record.status;
                update.apply(record);
                Updated {
                    previous,
                    record: record.without_bodies(),
                }
            });
        ready(updated)
    }

    fn remove(&self, id: Uuid) -> StoreFuture<'_, Option<TaskRecord>> {
        let removed = self.lock().remove(id).map(|record| record.without_bodies());
        ready(removed)
    }

    fn unfinished(&self) -> StoreFuture<'_, Vec<TaskRecord>> {
        let mut unfinished: Vec<TaskRecord> = self
            .lock()
            .tasks
            .values()
            .filter(|record| !record.status.is_finished())
            .cloned()
            .collect();
        unfinished.sort_by_key(|record| record.created_at);
        ready(unfinished)
    }

    fn remove_finished_before(&self, cutoff: Timestamp) -> StoreFuture<'_, ()> {
        let mut records = self.lock();
        let expired: Vec<Uuid> = records
            .tasks
            .values()
            .filter(|record| record.finished_at.is_some_and(|finished| finished < cutoff))
            .map(|record| record.id)
            .collect();
        for id in expired {
            records.remove(id);
        }
        ready(())
    }
}

fn ready<'a, T: Send + 'a>(value: T) -> StoreFuture<'a, T> {
    Box::pin(std::future::ready(Ok(value)))
}

#[cfg(test)]
mod tests {
    use super::MemoryStore;

    #[tokio::test]
    async fn passes_the_store_conformance_tests() {
        super::super::conformance::run(&MemoryStore::new()).await;
    }
}
