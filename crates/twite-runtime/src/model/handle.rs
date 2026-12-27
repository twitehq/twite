//! [`ModelHandle`]: a registered model's slot, which loading fills and
//! reloads swap.

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use metrics::{counter, gauge};
use twite_core::check::{Check, CheckStatus};
use twite_core::{Error, ErrorKind, Result};

use super::{
    Load, MODEL_FAILED, MODEL_LOADING, MODEL_NOT_FREED, MODEL_RELOADING, MODEL_STILL_IN_USE,
    Reloaded, name,
};
use crate::telemetry;

/// A registered model: loading, loaded, or failed. Clones share the slot.
pub(crate) struct ModelHandle<M: Load> {
    slot: Arc<Slot<M>>,
}

/// What a model's handle holds.
struct Slot<M: Load> {
    inner: RwLock<Inner<M>>,
    /// Held while the model loads again: one swap at a time.
    reloading: tokio::sync::Mutex<()>,
    /// How freeing each instance swapped out, or candidate rejected, goes:
    /// what a replacement waits for too, and is refused by if one could not
    /// be freed.
    retiring: Mutex<Vec<Retiring>>,
    /// Counts it live, for the generation it publishes once dropped.
    #[expect(dead_code, reason = "held only to be dropped with the slot")]
    live: Live,
}

/// How many slots of each model are live, as applications built in one
/// process each have theirs.
static LIVE: Mutex<BTreeMap<&'static str, usize>> = Mutex::new(BTreeMap::new());

/// A live slot of the model it names, counted in [`LIVE`]: once the last
/// one, its application and any swap gone, is dropped, the model serves no
/// more, and its generation is 0, which no swap can follow, as a swap holds
/// its slot.
struct Live(&'static str);

impl Live {
    /// Counts a slot of `model` live.
    fn new(model: &'static str) -> Self {
        let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
        *live.entry(model).or_default() += 1;
        Self(model)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(count) = live.get_mut(self.0) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            live.remove(self.0);
            // Under the lock, so that a slot made meanwhile publishes after.
            gauge!(telemetry::MODEL_GENERATION, "model" => self.0).set(0.0);
        }
    }
}

/// An instance swapped out or rejected, while it is not freed.
struct Retiring {
    record: Record,
    /// Whether it is a candidate, recorded as it warms up, which never
    /// served: one rejected is what an overlap waits for.
    candidate: bool,
}

impl<M: Load> Inner<M> {
    /// Moves to `state`, and publishes the generation serving, 0 while none
    /// does: under the slot's lock, so the metric follows in order.
    fn set(&mut self, state: State<M>) {
        let serving = match &state {
            State::Loaded(loaded) => loaded.generation,
            State::Loading | State::Failed => 0,
        };
        self.state = state;
        self.changed.notify_waiters();
        #[expect(
            clippy::cast_precision_loss,
            reason = "generations stay far below 2^52"
        )]
        gauge!(telemetry::MODEL_GENERATION, "model" => name::<M>()).set(serving as f64);
    }
}

/// What changes together: the state, its settings, and its generation.
struct Inner<M: Load> {
    state: State<M>,
    /// The settings of the instance that serves, or of the latest load while
    /// none does: what a reload without new ones repeats.
    settings: M::Config,
    /// The latest generation published, 0 before the first.
    generation: u64,
    /// The latest load's number, which its guard checks it still is: a
    /// failed load and a recovery after it share their generation.
    attempt: u64,
    /// Woken on each change of state, for [`ModelHandle::ready`].
    changed: Arc<tokio::sync::Notify>,
}

/// How a model's loading went.
enum State<M> {
    Loading,
    Loaded(Loaded<M>),
    Failed,
}

impl<M: Load> State<M> {
    /// The loaded instance, or the error for requests while there is none.
    fn loaded(&self) -> Result<Loaded<M>> {
        match self {
            Self::Loaded(loaded) => Ok(loaded.clone()),
            Self::Loading => Err(loading::<M>()),
            Self::Failed => Err(failed::<M>()),
        }
    }
}

/// The error for a request that uses `M` once it failed to load.
pub(super) fn failed<M: Load>() -> Error {
    Error::new(
        ErrorKind::Internal,
        format!("The model `{}` failed to load.", name::<M>()),
    )
    .with_code(MODEL_FAILED)
}

/// A loaded instance of a model, and which one it is.
pub(crate) struct Loaded<M> {
    pub(crate) model: Arc<Instance<M>>,
    /// 1 for the first instance, and one more for each one after.
    pub(crate) generation: u64,
}

impl<M> Clone for Loaded<M> {
    fn clone(&self) -> Self {
        Self {
            model: Arc::clone(&self.model),
            generation: self.generation,
        }
    }
}

/// An instance of a model, which records how freeing it went once the model
/// is dropped, wherever that is.
pub(crate) struct Instance<M> {
    pub(crate) model: M,
    // After `model`, which is dropped first.
    freed: Freed,
}

impl<M> Instance<M> {
    fn new(model: M) -> Self {
        Self {
            model,
            freed: Freed {
                record: Arc::default(),
                unwinding: false,
            },
        }
    }
}

impl<M> Drop for Instance<M> {
    fn drop(&mut self) {
        // Before its fields: whether a panic, not the model's destructor,
        // drops it.
        self.freed.unwinding = std::thread::panicking();
    }
}

/// How freeing an instance goes: [`RETIRING`], [`FREED`] or [`NOT_FREED`].
type Record = Arc<AtomicU8>;

/// Not freed yet.
const RETIRING: u8 = 0;
/// Its destructor finished.
const FREED: u8 = 1;
/// Its destructor panicked: its memory may not be freed.
const NOT_FREED: u8 = 2;

/// Records how freeing an instance went, once dropped.
struct Freed {
    record: Record,
    /// Whether the thread was unwinding when the instance was dropped.
    unwinding: bool,
}

impl Drop for Freed {
    fn drop(&mut self) {
        // Unwinding now, but not when the instance was dropped: the model's
        // destructor, which ran in between, panicked.
        let outcome = if std::thread::panicking() && !self.unwinding {
            NOT_FREED
        } else {
            FREED
        };
        self.record.store(outcome, Ordering::Release);
    }
}

/// How a swap replaces the instance.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Swap {
    /// Load the next instance while the current one serves.
    Overlap,
    /// Drain the current instance, and the ones still retiring, free them,
    /// then load the next one.
    Replace,
}

/// Whether two settings are the same, for a swap only of changed ones.
pub(crate) type Same<C> = fn(&C, &C) -> bool;

impl<M: Load> ModelHandle<M> {
    /// Starts loading and warming up the model, on a task of its own, and
    /// returns its handle, loading until then. A loader that fails, or
    /// panics, leaves the model failed.
    pub(super) fn start(config: M::Config) -> Self {
        let handle = Self {
            slot: Arc::new(Slot {
                inner: RwLock::new(Inner {
                    state: State::Loading,
                    settings: config.clone(),
                    generation: 0,
                    attempt: 0,
                    changed: Arc::default(),
                }),
                reloading: tokio::sync::Mutex::new(()),
                retiring: Mutex::default(),
                live: Live::new(name::<M>()),
            }),
        };
        let slot = Arc::clone(&handle.slot);
        // Made before the task, so that one dropped before it first runs
        // drops it too; it publishes the state, as every change does.
        let unfinished = Unfinished::new(&slot, None);
        tokio::spawn(async move {
            let _unfinished = unfinished;
            let settings = config.clone();
            match load(&slot, None, config).await {
                Ok(model) => {
                    slot.install(model, settings);
                    tracing::info!(model = name::<M>(), "model loaded");
                }
                // Failed by `unfinished`, under the slot's lock, only while
                // this load's: not over a recovery that started since.
                Err(error) => tracing::error!(
                    model = name::<M>(),
                    error = &error as &dyn std::error::Error,
                    "model failed to load"
                ),
            }
        });
        handle
    }

    /// The loaded instance, or the error for requests while there is none.
    pub(crate) fn loaded(&self) -> Result<Loaded<M>> {
        self.slot.read().state.loaded()
    }

    /// The loaded instance, `None` while loading, or the error once failed.
    pub(crate) fn now(&self) -> Option<Result<Loaded<M>>> {
        let inner = self.slot.read();
        (!matches!(inner.state, State::Loading)).then(|| inner.state.loaded())
    }

    /// The loaded instance, once the model is not loading: what work already
    /// accepted waits for, such as a task's. The error if it failed.
    pub(crate) async fn ready(&self) -> Result<Loaded<M>> {
        loop {
            let changed = Arc::clone(&self.slot.read().changed);
            let notified = changed.notified();
            let mut notified = std::pin::pin!(notified);
            // Before reading the state, so a change after it wakes this.
            notified.as_mut().enable();
            {
                let inner = self.slot.read();
                if !matches!(inner.state, State::Loading) {
                    return inner.state.loaded();
                }
            }
            notified.await;
        }
    }

    /// Loads the model again with `config`, or with its current settings,
    /// and swaps it in, as `how` says: see [`Models`](super::Models). With
    /// `same`, not if a loaded instance serves with the same settings:
    /// `None`.
    /// Instances still being freed are waited for up to `drain`: the
    /// current one, by a replacement, and the retiring ones, by a
    /// replacement or by a load that recovers a failed model.
    pub(crate) async fn swap(
        &self,
        config: Option<M::Config>,
        how: Swap,
        same: Option<Same<M::Config>>,
        drain: Duration,
    ) -> Result<Option<Reloaded>> {
        let slot = Arc::clone(&self.slot);
        // On a task of its own, so that a caller going away, such as a
        // request, does not stop it halfway.
        tokio::spawn(async move { slot.swap(config, how, same, drain).await })
            .await
            .unwrap_or_else(|error| Err(Error::internal(error)))
    }

    /// The settings of the instance that serves: see
    /// [`Models::settings`](super::Models::settings).
    pub(crate) fn settings(&self) -> M::Config {
        self.slot.read().settings.clone()
    }
}

impl<M: Load> Slot<M> {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, Inner<M>> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Inner<M>> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Serves `model`, loaded with `settings`, as the next generation, which
    /// it gives.
    fn install(&self, model: Instance<M>, settings: M::Config) -> u64 {
        let mut inner = self.write();
        inner.generation += 1;
        let generation = inner.generation;
        inner.set(State::Loaded(Loaded {
            model: Arc::new(model),
            generation,
        }));
        inner.settings = settings;
        generation
    }

    async fn swap(
        self: &Arc<Self>,
        config: Option<M::Config>,
        how: Swap,
        same: Option<Same<M::Config>>,
        drain: Duration,
    ) -> Result<Option<Reloaded>> {
        let Ok(_reloading) = self.reloading.try_lock() else {
            return Err(Error::conflict(format!(
                "The model `{}` is already reloading.",
                name::<M>()
            ))
            .with_code(MODEL_RELOADING));
        };
        let (current, config) = {
            let inner = self.read();
            let current = match &inner.state {
                State::Loading => return Err(loading::<M>()),
                State::Loaded(loaded) => Some(loaded.clone()),
                // A failed model loads from scratch, and recovers if it can.
                State::Failed => None,
            };
            let config = config.unwrap_or_else(|| inner.settings.clone());
            // Compared under the swap's lock, with what serves now.
            if current.is_some() && same.is_some_and(|same| same(&inner.settings, &config)) {
                return Ok(None);
            }
            (current, config)
        };
        let started = Instant::now();
        let outcome = match (how, current) {
            (Swap::Replace, current) => self.replace(current, config, drain).await,
            (Swap::Overlap, Some(current)) => self.overlap(current, config, drain).await,
            // A failed model has no instance to load next to: it loads once
            // the instances still retiring, as a replacement stopped halfway
            // can leave, are freed.
            (Swap::Overlap, None) => self.replace(None, config, drain).await,
        };
        let outcome = outcome.map(|generation| Reloaded {
            model: name::<M>(),
            generation,
            seconds: started.elapsed().as_secs_f64(),
        });
        let label = if outcome.is_ok() {
            "succeeded"
        } else {
            "failed"
        };
        counter!(telemetry::MODEL_RELOADS, "model" => name::<M>(), "outcome" => label).increment(1);
        match &outcome {
            Ok(reloaded) => tracing::info!(
                model = name::<M>(),
                generation = reloaded.generation,
                seconds = reloaded.seconds,
                "model reloaded"
            ),
            Err(error) => tracing::warn!(
                model = name::<M>(),
                error = error as &dyn std::error::Error,
                "model failed to reload"
            ),
        }
        outcome.map(Some)
    }

    /// Loads the next instance while `current` serves, then swaps it in; a
    /// failure leaves `current` serving. Gives the new generation.
    ///
    /// Waits up to `drain` for the candidates rejected before, still being
    /// freed, first: refused if they are not, or one could not be, rather
    /// than load another next to their memory.
    async fn overlap(&self, current: Loaded<M>, config: M::Config, drain: Duration) -> Result<u64> {
        let deadline = tokio::time::Instant::now().checked_add(drain);
        let candidates = self.candidates();
        if !freed(&candidates, deadline).await {
            return Err(Error::new(
                ErrorKind::Timeout,
                format!(
                    "The model `{}` rejected before was still being freed after {:?}; the \
                     current one serves on.",
                    name::<M>(),
                    drain
                ),
            )
            .with_code(MODEL_STILL_IN_USE));
        }
        if let Some(refused) = Self::not_freed(&candidates) {
            return Err(refused);
        }
        let settings = config.clone();
        let model = load(self, Some(&current.model.model), config).await?;
        let generation = self.install(model, settings);
        self.retire(current);
        Ok(generation)
    }

    /// Stops serving `current`, waits up to `drain` for the requests still
    /// running on it and for the instances still retiring to be freed,
    /// frees it, then loads the next instance. Gives the new generation.
    ///
    /// If that does not finish in time, `current` serves again. If the next
    /// instance fails to load, the previous settings load again; if those
    /// fail too, the model is failed. Without a `current`, a failed model's,
    /// it waits for the retiring ones only. Refused while an instance swapped
    /// out could not be freed: its memory may not be.
    async fn replace(
        self: &Arc<Self>,
        current: Option<Loaded<M>>,
        config: M::Config,
        drain: Duration,
    ) -> Result<u64> {
        if let Some(refused) = Self::not_freed(&self.retiring()) {
            return Err(refused);
        }
        let serving = current.is_some();
        // Loading from now, a failed model's recovery too, so that liveness
        // passes while it may succeed; put back, or failed again, if the
        // replacement stops before it frees `current`.
        let mut unfinished = Unfinished::new(self, current);
        let deadline = tokio::time::Instant::now().checked_add(drain);
        let held = unfinished
            .current()
            .map(|current| Arc::clone(&current.model));
        let in_use = match &held {
            Some(model) => !drained(model, deadline, 2).await,
            None => false,
        };
        drop(held);
        if in_use || !freed(&self.retiring(), deadline).await {
            unfinished.restore();
            return Err(Error::new(
                ErrorKind::Timeout,
                format!(
                    "The model `{}` was still in use after {:?}; it is as it was.",
                    name::<M>(),
                    drain
                ),
            )
            .with_code(MODEL_STILL_IN_USE));
        }
        // One that finished freeing meanwhile may have failed to.
        if let Some(refused) = Self::not_freed(&self.retiring()) {
            unfinished.restore();
            return Err(refused);
        }
        if let Some(Loaded { model, generation }) = unfinished.take() {
            // Recorded, so that a replacement after this one stops halfway
            // waits for it too.
            self.record(&model, false);
            let disposing = tokio::task::spawn_blocking(move || {
                drop(model);
                tokio::time::Instant::now()
            });
            // Within the drain's time: a destructor that blocks fails the
            // model, freeing on, rather than holding the swap.
            let disposed = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, disposing).await,
                None => Ok(disposing.await),
            };
            let failure = match disposed {
                // When it finished, not when this saw it: late is late.
                Ok(Ok(done)) if deadline.is_some_and(|deadline| done > deadline) => {
                    Some(format!("was still being freed after {drain:?}"))
                }
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(format!("failed to be freed: {error}")),
                Err(_) => Some(format!("was still being freed after {drain:?}")),
            };
            if let Some(failure) = failure {
                // Its memory may not be freed: the next one does not load.
                self.write().set(State::Failed);
                return Err(Error::internal(format!(
                    "the model `{}` {failure}",
                    name::<M>()
                )));
            }
            tracing::info!(
                model = name::<M>(),
                generation,
                "model freed to load the next one"
            );
        }

        let settings = config.clone();
        let error = match load(self, None, config).await {
            Ok(model) => return Ok(self.install(model, settings)),
            Err(error) => error,
        };
        if serving {
            self.roll_back(drain).await;
        } else {
            self.write().set(State::Failed);
        }
        Err(error)
    }

    /// After the next instance failed to load in place of the previous one,
    /// loads the previous settings again: once the instance rejected, if any,
    /// is freed, within `drain` from now, not over its memory. Fails the
    /// model otherwise.
    async fn roll_back(&self, drain: Duration) {
        let deadline = tokio::time::Instant::now().checked_add(drain);
        let rejected = if freed(&self.retiring(), deadline).await {
            Self::not_freed(&self.retiring())
        } else {
            Some(Error::new(
                ErrorKind::Internal,
                format!(
                    "The model `{}` rejected was still being freed after {:?}.",
                    name::<M>(),
                    drain
                ),
            ))
        };
        if let Some(rejected) = rejected {
            tracing::error!(
                model = name::<M>(),
                error = &rejected as &dyn std::error::Error,
                "the previous settings are not loaded again; the model is failed"
            );
            self.write().set(State::Failed);
            return;
        }
        let previous = self.read().settings.clone();
        match load(self, None, previous.clone()).await {
            Ok(model) => {
                tracing::warn!(
                    model = name::<M>(),
                    "the next model failed to load; the previous settings serve again"
                );
                self.install(model, previous);
            }
            Err(again) => {
                tracing::error!(
                    model = name::<M>(),
                    error = &again as &dyn std::error::Error,
                    "the previous settings failed to load again; the model is failed"
                );
                self.write().set(State::Failed);
            }
        }
    }

    /// Frees a swapped-out instance once the requests still running on it
    /// are done, on a blocking thread: freeing weights can take a while.
    fn retire(&self, previous: Loaded<M>) {
        self.record(&previous.model, false);
        tokio::spawn(async move {
            let Loaded { model, generation } = previous;
            drained(&model, None, 1).await;
            match tokio::task::spawn_blocking(move || drop(model)).await {
                Ok(()) => tracing::info!(model = name::<M>(), generation, "previous model freed"),
                Err(error) => tracing::error!(
                    model = name::<M>(),
                    generation,
                    error = &error as &dyn std::error::Error,
                    "the previous model could not be freed"
                ),
            }
        });
    }

    /// The instances not freed, forgetting the ones freed: still retiring,
    /// or that could not be.
    fn unfreed(&self) -> std::sync::MutexGuard<'_, Vec<Retiring>> {
        let mut retiring = self.retiring.lock().unwrap_or_else(PoisonError::into_inner);
        retiring.retain(|retiring| retiring.record.load(Ordering::Acquire) != FREED);
        retiring
    }

    /// Records an instance being retired, or a `candidate` warming up. Its
    /// record is set by the instance itself, once dropped, whoever drops it.
    fn record(&self, instance: &Instance<M>, candidate: bool) {
        self.unfreed().push(Retiring {
            record: Arc::clone(&instance.freed.record),
            candidate,
        });
    }

    /// Forgets a candidate that serves now.
    fn forget(&self, instance: &Instance<M>) {
        self.unfreed()
            .retain(|retiring| !Arc::ptr_eq(&retiring.record, &instance.freed.record));
    }

    /// The instances not freed: still retiring, or that could not be.
    fn retiring(&self) -> Vec<Record> {
        self.unfreed()
            .iter()
            .map(|retiring| Arc::clone(&retiring.record))
            .collect()
    }

    /// The candidates rejected that are not freed.
    fn candidates(&self) -> Vec<Record> {
        self.unfreed()
            .iter()
            .filter(|retiring| retiring.candidate)
            .map(|retiring| Arc::clone(&retiring.record))
            .collect()
    }

    /// The error refusing a swap if one of `records` could not be freed:
    /// its memory may not be, for the next instance's.
    fn not_freed(records: &[Record]) -> Option<Error> {
        let failed = records
            .iter()
            .filter(|record| record.load(Ordering::Acquire) == NOT_FREED)
            .count();
        (failed > 0).then(|| {
            Error::new(
                ErrorKind::Internal,
                format!(
                    "The model `{}` could not free {failed} earlier instance(s), whose \
                     destructor panicked: its memory may not be free to load another \
                     in its place until the process restarts.",
                    name::<M>()
                ),
            )
            .with_code(MODEL_NOT_FREED)
        })
    }
}

/// Loads and warms up a new instance of `slot`'s model: from `current`, if
/// there is one, with [`Load::reload`], or from scratch. A panic is an
/// error.
async fn load<M: Load>(
    slot: &Slot<M>,
    current: Option<&M>,
    config: M::Config,
) -> Result<Instance<M>> {
    let loading = async move {
        let model = match current {
            Some(current) => current.reload(config).await?,
            None => M::load(config).await?,
        };
        // Recorded as it warms up, so that however it is dropped, by a load
        // cut short too, a replacement or recovery waits for it, within its
        // time, and is refused if its destructor panicked.
        let candidate = Instance::new(model);
        slot.record(&candidate, true);
        // Called and caught here, so that a panic, even making the future,
        // frees the candidate as an error does, not as it unwinds.
        let warmed = caught(AssertUnwindSafe(async { candidate.model.warm_up().await })).await;
        if let Err(error) = warmed {
            // Freed on a blocking thread, as a retired one is.
            drop(tokio::task::spawn_blocking(move || drop(candidate)));
            return Err(error);
        }
        slot.forget(&candidate);
        Ok(candidate)
    };
    caught(AssertUnwindSafe(loading)).await
}

/// What `future` gives, or its panic as an error.
async fn caught<T>(future: AssertUnwindSafe<impl Future<Output = Result<T>>>) -> Result<T> {
    future
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| Err(Error::from_panic(&*panic)))
}

/// Waits until `done`, checking with a growing interval, up to `deadline`.
/// Whether it is done.
async fn wait_until(done: impl Fn() -> bool, deadline: Option<tokio::time::Instant>) -> bool {
    if done() {
        return true;
    }
    let mut wait = Duration::from_millis(10);
    loop {
        let now = tokio::time::Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            return false;
        }
        let next = deadline.map_or(now + wait, |deadline| deadline.min(now + wait));
        tokio::time::sleep_until(next).await;
        // Seen done past the deadline is late, however soon after.
        if deadline.is_some_and(|deadline| tokio::time::Instant::now() > deadline) {
            return false;
        }
        if done() {
            return true;
        }
        wait = (wait * 2).min(Duration::from_secs(1));
    }
}

/// Waits up to `deadline` for `model` to be held by `holders` alone, the
/// requests that held it done. Whether it is.
async fn drained<M>(
    model: &Arc<M>,
    deadline: Option<tokio::time::Instant>,
    holders: usize,
) -> bool {
    wait_until(|| Arc::strong_count(model) <= holders, deadline).await
}

/// Waits up to `deadline` for the `retiring` instances' destructors to be
/// done, whether they freed them or not. Whether they are.
async fn freed(retiring: &[Record], deadline: Option<tokio::time::Instant>) -> bool {
    wait_until(
        || {
            retiring
                .iter()
                .all(|record| record.load(Ordering::Acquire) != RETIRING)
        },
        deadline,
    )
    .await
}

/// Undoes what a load left halfway when it stops there, such as on a
/// runtime that shut down: a replacement's current instance serves again,
/// or, without one, the model is failed, so a reload can load it from
/// scratch. Only while the slot is still loading for that load: not once
/// it published an instance, or a later load began.
struct Unfinished<M: Load> {
    slot: Arc<Slot<M>>,
    attempt: u64,
    current: Option<Loaded<M>>,
}

impl<M: Load> Unfinished<M> {
    /// Begins a load: the latest, and loading.
    fn new(slot: &Arc<Slot<M>>, current: Option<Loaded<M>>) -> Self {
        let mut inner = slot.write();
        inner.attempt += 1;
        inner.set(State::Loading);
        let attempt = inner.attempt;
        drop(inner);
        Self {
            slot: Arc::clone(slot),
            attempt,
            current,
        }
    }

    /// The instance to put back, until taken.
    fn current(&self) -> Option<&Loaded<M>> {
        self.current.as_ref()
    }

    /// Takes the instance, to free it: from now on, stopping fails the
    /// model.
    fn take(&mut self) -> Option<Loaded<M>> {
        self.current.take()
    }

    /// Puts the instance back now.
    fn restore(&mut self) {
        if let Some(current) = self.current.take() {
            self.slot.write().set(State::Loaded(current));
        }
    }
}

impl<M: Load> Drop for Unfinished<M> {
    fn drop(&mut self) {
        let mut inner = self.slot.write();
        if matches!(inner.state, State::Loading) && inner.attempt == self.attempt {
            let state = match self.current.take() {
                Some(current) => State::Loaded(current),
                None => State::Failed,
            };
            inner.set(state);
        }
    }
}

/// The error for requests while a model is loading.
pub(super) fn loading<M: Load>() -> Error {
    Error::unavailable(format!("The model `{}` is still loading.", name::<M>()))
        .with_code(MODEL_LOADING)
}

impl<M: Load> Clone for ModelHandle<M> {
    fn clone(&self) -> Self {
        Self {
            slot: Arc::clone(&self.slot),
        }
    }
}

/// A model is up once loaded and warmed up, and failed if either failed.
/// Reloads do not change it: the previous instance serves until the next is
/// ready, and keeps serving if it fails. Its name is the model's.
impl<M: Load> Check for ModelHandle<M> {
    fn name(&self) -> &str {
        name::<M>()
    }

    fn status(&self) -> CheckStatus {
        match &self.slot.read().state {
            State::Loading => CheckStatus::Starting,
            State::Loaded(_) => CheckStatus::Up,
            State::Failed => CheckStatus::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use axum::http::{Method, StatusCode};
    use serde::Deserialize;
    use twite_config::{Config, LoadedConfig};
    use twite_core::{Error, Result};

    use super::{ModelHandle, State, Swap, Unfinished, freed};
    use crate::Router;
    use crate::extract::{Model, Text};
    use crate::health::{LIVEZ, NOT_LIVE, NOT_READY, Probes, READYZ};
    use crate::model::{Load, MODEL_FAILED, MODEL_LOADING, ModelConfig};
    use crate::testing::{request, send};

    /// A model that takes a second to load, and another to warm up.
    struct Echo {
        text: String,
        warm: AtomicBool,
    }

    /// `[models.echo]`.
    #[derive(Clone, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct EchoConfig {
        text: Option<String>,
    }

    impl Config for EchoConfig {
        const SECTION: &str = "models.echo";
    }

    impl ModelConfig for EchoConfig {
        const NAME: &str = "echo";
    }

    impl Load for Echo {
        type Config = EchoConfig;

        async fn load(config: EchoConfig) -> Result<Self> {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(Self {
                text: config.text.unwrap_or_else(|| "hello".to_owned()),
                warm: AtomicBool::new(false),
            })
        }

        async fn warm_up(&self) -> Result<()> {
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.warm.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn echo(model: Model<Echo>) -> Text {
        assert!(
            model.warm.load(Ordering::SeqCst),
            "served before warming up"
        );
        Text::from(model.text.clone())
    }

    /// A model that fails to load.
    struct Broken;

    crate::testing::model_settings!(BrokenConfig = "broken");

    impl Load for Broken {
        type Config = BrokenConfig;

        fn load(_: BrokenConfig) -> impl Future<Output = Result<Self>> + Send {
            std::future::ready(Err(Error::internal(std::io::Error::other(
                "weights not found",
            ))))
        }
    }

    /// A model whose loader panics.
    struct Panicking;

    crate::testing::model_settings!(PanickingConfig = "panicking");

    impl Load for Panicking {
        type Config = PanickingConfig;

        async fn load(_: PanickingConfig) -> Result<Self> {
            tokio::task::yield_now().await;
            panic!("broken loader")
        }
    }

    async fn broken(_: Model<Broken>) {}

    async fn status(app: &axum::Router, method: Method, path: &str) -> StatusCode {
        send(app, request(method, path, None)).await.status
    }

    #[tokio::test(start_paused = true)]
    async fn a_model_loads_and_warms_up_before_it_is_ready() {
        let app: axum::Router = Router::new()
            .route("/echo", echo)
            .model::<Echo>()
            .health(Probes::new())
            .into();

        for _ in 0..2 {
            let reply = send(&app, request(Method::POST, "/echo", None)).await;
            assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(reply.body["code"], MODEL_LOADING);
            let reply = send(&app, request(Method::GET, READYZ, None)).await;
            assert_eq!(reply.body["code"], NOT_READY);
            assert_eq!(status(&app, Method::GET, LIVEZ).await, StatusCode::OK);
            // Past loading, then still warming up.
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }

        assert_eq!(status(&app, Method::GET, READYZ).await, StatusCode::OK);
        let reply = send(&app, request(Method::POST, "/echo", None)).await;
        assert_eq!(reply.body, "hello");
    }

    #[tokio::test(start_paused = true)]
    async fn a_model_loads_from_the_configuration() {
        let config = LoadedConfig::from_toml("[models.echo]\ntext = \"configured\"").unwrap();
        let app: axum::Router = Router::new()
            .route("/echo", echo)
            .model::<Echo>()
            .config(&config)
            .unwrap()
            .into();
        tokio::time::sleep(Duration::from_secs(3)).await;

        let reply = send(&app, request(Method::POST, "/echo", None)).await;
        assert_eq!(reply.body, "configured");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_load_fails_requests_and_both_probes() {
        let app: axum::Router = Router::new()
            .route("/broken", broken)
            .model::<Broken>()
            .health(Probes::new())
            .into();
        tokio::time::sleep(Duration::from_millis(1)).await;

        let reply = send(&app, request(Method::POST, "/broken", None)).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(reply.body["code"], MODEL_FAILED);
        assert!(
            !reply.body.to_string().contains("weights"),
            "{}",
            reply.body
        );

        let reply = send(&app, request(Method::GET, READYZ, None)).await;
        assert_eq!(reply.body["code"], NOT_READY);
        assert!(
            reply.body["message"]
                .as_str()
                .unwrap()
                .contains("broken failed")
        );
        let reply = send(&app, request(Method::GET, LIVEZ, None)).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["code"], NOT_LIVE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_loader_fails_the_model() {
        let app: axum::Router = Router::new()
            .model::<Panicking>()
            .health(Probes::new())
            .into();
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert_eq!(
            status(&app, Method::GET, LIVEZ).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn the_generation_metric_is_the_one_serving_or_zero() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        use super::{Inner, Instance, Loaded};
        use crate::telemetry::MODEL_GENERATION;

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let published = || {
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find(|(key, ..)| key.key().name() == MODEL_GENERATION)
                .map(|(.., value)| match value {
                    DebugValue::Gauge(value) => value.into_inner(),
                    _ => unreachable!("a gauge"),
                })
        };
        let mut inner = Inner::<Echo> {
            state: State::Loading,
            settings: EchoConfig { text: None },
            generation: 0,
            attempt: 0,
            changed: std::sync::Arc::default(),
        };
        let loaded = |generation| {
            State::Loaded(Loaded {
                model: std::sync::Arc::new(Instance::new(Echo {
                    text: String::new(),
                    warm: AtomicBool::new(true),
                })),
                generation,
            })
        };
        metrics::with_local_recorder(&recorder, || {
            inner.set(loaded(1));
            assert_eq!(published(), Some(1.0));
            // A replacement's: none serves while the next one loads.
            inner.set(State::Loading);
            assert_eq!(published(), Some(0.0));
            inner.set(loaded(2));
            assert_eq!(published(), Some(2.0));
            inner.set(State::Failed);
            assert_eq!(published(), Some(0.0));
        });
    }

    #[test]
    fn the_generation_metric_is_zero_once_no_application_has_the_model() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        use super::{Inner, Instance, Live, Loaded, Slot};
        use crate::telemetry::MODEL_GENERATION;

        struct Gauged;

        crate::testing::model_settings!(GaugedConfig = "gauged");

        impl Load for Gauged {
            type Config = GaugedConfig;

            fn load(_: GaugedConfig) -> impl Future<Output = Result<Self>> + Send {
                std::future::ready(Ok(Self))
            }
        }

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let published = || {
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find(|(key, ..)| key.key().name() == MODEL_GENERATION)
                .map(|(.., value)| match value {
                    DebugValue::Gauge(value) => value.into_inner(),
                    _ => unreachable!("a gauge"),
                })
        };
        // A slot of an application, serving `generation`.
        let slot = |generation| {
            let slot = Slot::<Gauged> {
                inner: std::sync::RwLock::new(Inner {
                    state: State::Loading,
                    settings: GaugedConfig {},
                    generation: 0,
                    attempt: 0,
                    changed: std::sync::Arc::default(),
                }),
                reloading: tokio::sync::Mutex::new(()),
                retiring: std::sync::Mutex::default(),
                live: Live::new("gauged"),
            };
            slot.write().set(State::Loaded(Loaded {
                model: std::sync::Arc::new(Instance::new(Gauged)),
                generation,
            }));
            slot
        };
        metrics::with_local_recorder(&recorder, || {
            let old = slot(3);
            // An application built again, as the previous one is dropped.
            let new = slot(1);
            drop(old);
            assert_eq!(published(), Some(1.0), "the model serves on");
            // Its application gone, a model that serves serves no more.
            drop(new);
            assert_eq!(published(), Some(0.0));
        });
    }

    /// Every record of the handle's instances, freed or not.
    fn recorded<M: Load>(handle: &ModelHandle<M>) -> Vec<super::Record> {
        handle
            .slot
            .retiring
            .lock()
            .unwrap()
            .iter()
            .map(|retiring| std::sync::Arc::clone(&retiring.record))
            .collect()
    }

    #[tokio::test]
    async fn a_candidate_whose_warm_up_panics_is_recorded_and_freed_aside() {
        use std::sync::Mutex;
        use std::thread::ThreadId;

        /// The thread that freed the candidate.
        static FREED_ON: Mutex<Option<ThreadId>> = Mutex::new(None);

        /// Panics warming up.
        struct Cold;

        impl Drop for Cold {
            fn drop(&mut self) {
                *FREED_ON.lock().unwrap() = Some(std::thread::current().id());
            }
        }

        crate::testing::model_settings!(ColdConfig = "cold");

        impl Load for Cold {
            type Config = ColdConfig;

            fn load(_: ColdConfig) -> impl Future<Output = Result<Self>> + Send {
                std::future::ready(Ok(Self))
            }

            async fn warm_up(&self) -> Result<()> {
                tokio::task::yield_now().await;
                panic!("broken warm-up")
            }
        }

        let handle = ModelHandle::<Cold>::start(ColdConfig {});
        while !matches!(handle.slot.read().state, State::Failed) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Freed apart from the load, which does not wait for it.
        let freed_on = loop {
            if let Some(freed_on) = *FREED_ON.lock().unwrap() {
                break freed_on;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert_ne!(freed_on, std::thread::current().id(), "freed aside");
        // Recorded, for a recovery to wait for, and freed.
        let recorded = recorded(&handle);
        assert_eq!(recorded.len(), 1);
        // Set once the instance's last field drops, after the model's.
        assert!(freed(&recorded, None).await);
        assert_eq!(recorded[0].load(Ordering::Acquire), super::FREED);
    }

    #[tokio::test]
    async fn a_candidate_whose_warm_up_panics_making_its_future_is_freed_aside() {
        use std::sync::Mutex;
        use std::thread::ThreadId;

        /// The thread that freed the candidate.
        static FREED_ON: Mutex<Option<ThreadId>> = Mutex::new(None);

        /// Panics before its warm-up's future exists.
        struct Hasty;

        impl Drop for Hasty {
            fn drop(&mut self) {
                *FREED_ON.lock().unwrap() = Some(std::thread::current().id());
            }
        }

        crate::testing::model_settings!(HastyConfig = "hasty");

        impl Load for Hasty {
            type Config = HastyConfig;

            fn load(_: HastyConfig) -> impl Future<Output = Result<Self>> + Send {
                std::future::ready(Ok(Self))
            }

            fn warm_up(&self) -> impl Future<Output = Result<()>> + Send {
                panic!("broken warm-up");
                #[expect(unreachable_code, reason = "the future's type")]
                async {
                    Ok(())
                }
            }
        }

        let handle = ModelHandle::<Hasty>::start(HastyConfig {});
        let freed_on = loop {
            if let Some(freed_on) = *FREED_ON.lock().unwrap() {
                break freed_on;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert_ne!(freed_on, std::thread::current().id(), "freed aside");
        assert_eq!(recorded(&handle).len(), 1, "recorded");
    }

    #[test]
    fn a_first_load_cut_short_fails_the_model() {
        /// Loads for an hour.
        struct Slow;

        crate::testing::model_settings!(SlowConfig = "slow");

        impl Load for Slow {
            type Config = SlowConfig;

            async fn load(_: SlowConfig) -> Result<Self> {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(Self)
            }
        }

        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let first = runtime();
        let app: axum::Router =
            first.block_on(async { Router::new().model::<Slow>().health(Probes::new()).into() });
        // Its loader stops halfway with the runtime it ran on.
        drop(first);

        runtime().block_on(async {
            assert_eq!(
                status(&app, Method::GET, LIVEZ).await,
                StatusCode::SERVICE_UNAVAILABLE
            );
        });
    }

    /// Whether the handle's model is loaded, as generation `generation`.
    fn serves(handle: &ModelHandle<Echo>, generation: u64) -> bool {
        handle
            .loaded()
            .is_ok_and(|loaded| loaded.generation == generation)
    }

    #[tokio::test(start_paused = true)]
    async fn a_loads_guard_leaves_a_later_swap_alone() {
        let handle = ModelHandle::<Echo>::start(EchoConfig { text: None });
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(serves(&handle, 1));

        // A load's guard, dropped after a replacement began.
        let current = handle.loaded().unwrap();
        let first = Unfinished::new(&handle.slot, None);
        let replacement = Unfinished::new(&handle.slot, Some(current));
        drop(first);
        assert!(matches!(handle.slot.read().state, State::Loading));

        // The replacement's own guard puts its instance back.
        drop(replacement);
        assert!(serves(&handle, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_loads_guard_leaves_a_recovery_loading() {
        let handle = ModelHandle::<Echo>::start(EchoConfig { text: None });
        // A load that failed, and a recovery, of the same generation, 0,
        // that began before the failed one's guard was dropped.
        let failed = Unfinished::new(&handle.slot, None);
        handle.slot.write().set(State::Failed);
        let recovery = Unfinished::new(&handle.slot, None);
        handle.slot.write().set(State::Loading);
        drop(failed);
        assert!(matches!(handle.slot.read().state, State::Loading));
        // The recovery's own fails it, if it stops.
        drop(recovery);
        assert!(matches!(handle.slot.read().state, State::Failed));
    }

    #[test]
    fn an_instance_records_whether_its_destructor_panicked() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        use super::{FREED, Instance, NOT_FREED};

        /// Panics if told to, when freed.
        struct Fragile(bool);

        impl Drop for Fragile {
            fn drop(&mut self) {
                assert!(!self.0, "broken destructor");
            }
        }

        let outcome = |fragile: bool, panic_around: bool| {
            let instance = Instance::new(Fragile(fragile));
            let record = std::sync::Arc::clone(&instance.freed.record);
            let _ = catch_unwind(AssertUnwindSafe(move || {
                let _instance = instance;
                assert!(!panic_around, "another panic");
            }));
            record.load(Ordering::Acquire)
        };
        assert_eq!(outcome(false, false), FREED);
        assert_eq!(outcome(true, false), NOT_FREED);
        // Dropped by another panic, its destructor freed it.
        assert_eq!(outcome(false, true), FREED);
    }

    #[tokio::test]
    async fn an_instance_not_freed_refuses_replacements_but_not_overlaps() {
        /// Whether the next instance's destructor panics: the first's.
        static FRAGILE: AtomicBool = AtomicBool::new(true);

        /// Panics when freed, the first one.
        struct Brittle(bool);

        impl Drop for Brittle {
            fn drop(&mut self) {
                assert!(!self.0, "broken destructor");
            }
        }

        crate::testing::model_settings!(BrittleConfig = "brittle");

        impl Load for Brittle {
            type Config = BrittleConfig;

            fn load(_: BrittleConfig) -> impl Future<Output = Result<Self>> + Send {
                std::future::ready(Ok(Self(FRAGILE.swap(false, Ordering::SeqCst))))
            }
        }

        let handle = ModelHandle::<Brittle>::start(BrittleConfig {});
        while handle.loaded().is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let drain = Duration::from_secs(60);
        handle.swap(None, Swap::Overlap, None, drain).await.unwrap();
        // The first instance is retired, and its destructor panics.
        while super::Slot::<Brittle>::not_freed(&handle.slot.retiring()).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let refused = handle
            .swap(None, Swap::Replace, None, drain)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), super::MODEL_NOT_FREED);
        let serving = handle.loaded().unwrap().generation;
        assert_eq!(serving, 2, "the current instance serves on");
        // Loading next to the current one needs no memory freed.
        let reloaded = handle.swap(None, Swap::Overlap, None, drain).await;
        assert_eq!(reloaded.unwrap().unwrap().generation, 3);
        let refused = handle.swap(None, Swap::Replace, None, drain).await;
        assert_eq!(refused.unwrap_err().code(), super::MODEL_NOT_FREED, "kept");
    }

    /// A gate of the test's own, `BLOCKED`, and `block`, which closes it:
    /// a destructor that takes it waits until what `block` gave is dropped,
    /// when the test ends, however.
    macro_rules! gate {
        () => {
            static BLOCKED: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>> =
                std::sync::Mutex::new(None);

            fn block() -> std::sync::mpsc::Sender<()> {
                let (release, blocked) = std::sync::mpsc::channel();
                *BLOCKED.lock().unwrap() = Some(blocked);
                release
            }
        };
    }

    /// A model whose first instance serves, and whose second fails to warm
    /// up and then frees as `free` says, with the test's [`gate`] closed
    /// during the swap: the previous settings load again only once it freed
    /// its instance, in time.
    macro_rules! rejected_candidate {
        ($test:ident, $name:literal, $free:expr) => {
            #[tokio::test]
            async fn $test() {
                gate!();

                use std::sync::atomic::AtomicUsize;

                /// The instances loaded.
                static LOADED: AtomicUsize = AtomicUsize::new(0);

                struct Rejected(usize);

                impl Drop for Rejected {
                    fn drop(&mut self) {
                        if self.0 == 2 {
                            $free;
                        }
                    }
                }

                crate::testing::model_settings!(RejectedConfig = $name);

                impl Load for Rejected {
                    type Config = RejectedConfig;

                    fn load(_: RejectedConfig) -> impl Future<Output = Result<Self>> + Send {
                        let number = LOADED.fetch_add(1, Ordering::SeqCst) + 1;
                        std::future::ready(Ok(Self(number)))
                    }

                    fn warm_up(&self) -> impl Future<Output = Result<()>> + Send {
                        std::future::ready(if self.0 == 2 {
                            Err(Error::internal(std::io::Error::other("cold")))
                        } else {
                            Ok(())
                        })
                    }
                }

                let handle = ModelHandle::<Rejected>::start(RejectedConfig {});
                while handle.loaded().is_err() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let drain = Duration::from_millis(200);
                let held = block();
                let error = handle
                    .swap(None, Swap::Replace, None, drain)
                    .await
                    .unwrap_err();
                drop(held);
                assert!(format!("{error:?}").contains("cold"), "{error:?}");
                assert!(matches!(handle.slot.read().state, State::Failed));
                assert_eq!(LOADED.load(Ordering::SeqCst), 2, "no third instance");
            }
        };
    }

    rejected_candidate!(
        a_rejected_candidate_still_freeing_stops_the_rollback,
        "rejected-blocking",
        if let Some(blocked) = BLOCKED.lock().unwrap().take() {
            blocked.recv().ok();
        }
    );

    rejected_candidate!(
        a_rejected_candidate_not_freed_stops_the_rollback,
        "rejected-panicking",
        {
            // Not waiting for the gate.
            drop(BLOCKED.lock().unwrap().take());
            panic!("broken destructor")
        }
    );

    /// A model whose instances fail to warm up as `fails` says by their
    /// number, from 1; a failing one frees once what [`block`] gave is
    /// dropped.
    macro_rules! freed_slowly {
        ($model:ident, $name:literal, $fails:expr) => {
            gate!();

            /// The instances loaded.
            static LOADED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

            struct $model(usize);

            impl $model {
                fn fails(&self) -> bool {
                    let fails: fn(usize) -> bool = $fails;
                    fails(self.0)
                }
            }

            impl Drop for $model {
                fn drop(&mut self) {
                    if self.fails()
                        && let Some(blocked) = BLOCKED.lock().unwrap().take()
                    {
                        blocked.recv().ok();
                    }
                }
            }

            crate::testing::model_settings!(SlowConfig = $name);

            impl Load for $model {
                type Config = SlowConfig;

                fn load(_: SlowConfig) -> impl Future<Output = Result<Self>> + Send {
                    let number = LOADED.fetch_add(1, Ordering::SeqCst) + 1;
                    std::future::ready(Ok(Self(number)))
                }

                fn warm_up(&self) -> impl Future<Output = Result<()>> + Send {
                    std::future::ready(if self.fails() {
                        Err(Error::internal(std::io::Error::other("cold")))
                    } else {
                        Ok(())
                    })
                }
            }
        };
    }

    #[tokio::test]
    async fn an_overlap_waits_for_a_rejected_candidate_to_be_freed() {
        freed_slowly!(Overlapped, "overlapped", |number| number == 2);

        let handle = ModelHandle::<Overlapped>::start(SlowConfig {});
        while handle.loaded().is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let drain = Duration::from_millis(200);
        let release = block();
        let error = handle
            .swap(None, Swap::Overlap, None, drain)
            .await
            .unwrap_err();
        assert!(format!("{error:?}").contains("cold"), "{error:?}");

        // Its candidate still being freed, the next is not loaded next to it.
        let refused = handle
            .swap(None, Swap::Overlap, None, drain)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), super::MODEL_STILL_IN_USE);
        assert_eq!(LOADED.load(Ordering::SeqCst), 2, "no third instance");
        assert_eq!(handle.loaded().unwrap().generation, 1, "serving on");

        drop(release);
        let reloaded = handle.swap(None, Swap::Overlap, None, drain).await;
        assert_eq!(reloaded.unwrap().unwrap().generation, 2);
    }

    #[tokio::test]
    async fn an_overlap_is_refused_by_a_rejected_candidate_not_freed() {
        use std::sync::atomic::AtomicUsize;

        /// The instances loaded.
        static LOADED: AtomicUsize = AtomicUsize::new(0);

        /// Its second instance fails to warm up, and its destructor panics.
        struct Leaky(usize);

        impl Drop for Leaky {
            fn drop(&mut self) {
                assert!(self.0 != 2, "broken destructor");
            }
        }

        crate::testing::model_settings!(LeakyConfig = "leaky");

        impl Load for Leaky {
            type Config = LeakyConfig;

            fn load(_: LeakyConfig) -> impl Future<Output = Result<Self>> + Send {
                let number = LOADED.fetch_add(1, Ordering::SeqCst) + 1;
                std::future::ready(Ok(Self(number)))
            }

            fn warm_up(&self) -> impl Future<Output = Result<()>> + Send {
                std::future::ready(if self.0 == 2 {
                    Err(Error::internal(std::io::Error::other("cold")))
                } else {
                    Ok(())
                })
            }
        }

        let handle = ModelHandle::<Leaky>::start(LeakyConfig {});
        while handle.loaded().is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let drain = Duration::from_millis(200);
        let error = handle
            .swap(None, Swap::Overlap, None, drain)
            .await
            .unwrap_err();
        assert!(format!("{error:?}").contains("cold"), "{error:?}");

        // Its memory may not be freed: the next is not loaded next to it.
        let refused = handle
            .swap(None, Swap::Overlap, None, drain)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), super::MODEL_NOT_FREED);
        assert_eq!(LOADED.load(Ordering::SeqCst), 2, "no third instance");
        assert_eq!(handle.loaded().unwrap().generation, 1, "serving on");
    }

    #[tokio::test]
    async fn a_recovery_is_starting_while_it_waits_for_a_rejected_candidate() {
        use twite_core::check::{Check as _, CheckStatus};

        freed_slowly!(Recovered, "recovered", |number| number == 1);

        let release = block();
        let handle = ModelHandle::<Recovered>::start(SlowConfig {});
        while handle.status() != CheckStatus::Failed {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let recovery = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .swap(None, Swap::Overlap, None, Duration::from_secs(60))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(handle.status(), CheckStatus::Starting, "recovering");

        drop(release);
        let recovered = recovery.await.unwrap().unwrap().unwrap();
        assert_eq!(recovered.generation, 1);
        assert_eq!(handle.status(), CheckStatus::Up);
    }

    #[test]
    fn a_candidate_dropped_by_a_load_cut_short_is_recorded() {
        /// Whether it began warming up.
        static WARMING: AtomicBool = AtomicBool::new(false);

        /// Warms up for an hour, and its destructor panics.
        struct Stuck;

        impl Drop for Stuck {
            fn drop(&mut self) {
                panic!("broken destructor");
            }
        }

        crate::testing::model_settings!(StuckConfig = "stuck");

        impl Load for Stuck {
            type Config = StuckConfig;

            fn load(_: StuckConfig) -> impl Future<Output = Result<Self>> + Send {
                std::future::ready(Ok(Self))
            }

            async fn warm_up(&self) -> Result<()> {
                WARMING.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(())
            }
        }

        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let first = runtime();
        let handle = first.block_on(async {
            let handle = ModelHandle::<Stuck>::start(StuckConfig {});
            while !WARMING.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            handle
        });
        // The load stops warming up with the runtime it ran on, which drops
        // the candidate there.
        drop(first);

        runtime().block_on(async {
            // Within a second: a recovery that is not refused warms up for an
            // hour.
            let recovery = handle.swap(None, Swap::Overlap, None, Duration::from_secs(1));
            let refused = tokio::time::timeout(Duration::from_secs(1), recovery)
                .await
                .expect("refused at once")
                .unwrap_err();
            assert_eq!(refused.code(), super::MODEL_NOT_FREED);
        });
    }

    #[tokio::test]
    async fn a_retiring_instance_is_freed_once_its_destructor_is_done() {
        use std::sync::Mutex;
        use std::sync::mpsc::{Receiver, channel};

        /// Started freeing, and what lets it finish: the first instance's.
        static STARTED: AtomicBool = AtomicBool::new(false);
        static RELEASE: Mutex<Option<Receiver<()>>> = Mutex::new(None);

        /// Frees once released.
        struct Heavy;

        impl Drop for Heavy {
            fn drop(&mut self) {
                let release = RELEASE.lock().unwrap().take();
                if let Some(release) = release {
                    STARTED.store(true, Ordering::SeqCst);
                    let _ = release.recv();
                }
            }
        }

        crate::testing::model_settings!(HeavyConfig = "heavy");

        impl Load for Heavy {
            type Config = HeavyConfig;

            async fn load(_: HeavyConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        let (release, waiting) = channel();
        *RELEASE.lock().unwrap() = Some(waiting);
        let handle = ModelHandle::<Heavy>::start(HeavyConfig {});
        while handle.loaded().is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let drain = Duration::from_secs(60);
        handle.swap(None, Swap::Overlap, None, drain).await.unwrap();

        // Unheld, the first instance is dropping: not freed until released.
        while !STARTED.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let retiring = handle.slot.retiring();
        assert_eq!(retiring.len(), 1);
        assert_eq!(retiring[0].load(Ordering::Acquire), super::RETIRING);

        release.send(()).unwrap();
        assert!(freed(&retiring, None).await);
        assert!(
            handle.slot.retiring().is_empty(),
            "freed ones are forgotten"
        );
    }
}
