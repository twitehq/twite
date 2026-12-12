//! [`ModelHandle`]: a registered model's slot, which loading fills and
//! reloads swap.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use metrics::{counter, gauge};
use twite_core::check::{Check, CheckStatus};
use twite_core::{Error, ErrorKind, Result};

use super::{
    Load, MODEL_FAILED, MODEL_LOADING, MODEL_RELOADING, MODEL_STILL_IN_USE, Reloaded, name,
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
    /// Whether each instance swapped out has been freed yet: what a
    /// replacement waits for too.
    retiring: Mutex<Vec<Arc<AtomicBool>>>,
}

/// What changes together: the state, its settings, and its generation.
struct Inner<M: Load> {
    state: State<M>,
    /// The settings of the instance that serves, or of the latest load while
    /// none does: what a reload without new ones repeats.
    settings: M::Config,
    /// The latest generation published, 0 before the first.
    generation: u64,
}

/// How a model's loading went.
enum State<M> {
    Loading,
    Loaded(Loaded<M>),
    Failed,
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

/// An instance of a model, which says when it is freed: once the model is
/// dropped, wherever that is, even if its destructor panics.
pub(crate) struct Instance<M> {
    pub(crate) model: M,
    // After `model`, which is dropped first.
    freed: Freed,
}

/// Set once dropped.
struct Freed(Arc<AtomicBool>);

impl Drop for Freed {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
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
                }),
                reloading: tokio::sync::Mutex::new(()),
                retiring: Mutex::default(),
            }),
        };
        let slot = Arc::clone(&handle.slot);
        // Made before the task, so that one dropped before it first runs
        // drops it too.
        let unfinished = Unfinished::new(&slot, None);
        tokio::spawn(async move {
            let _unfinished = unfinished;
            let settings = config.clone();
            match load::<M>(None, config).await {
                Ok(model) => {
                    slot.install(model, settings);
                    tracing::info!(model = name::<M>(), "model loaded");
                }
                Err(error) => {
                    tracing::error!(
                        model = name::<M>(),
                        error = &error as &dyn std::error::Error,
                        "model failed to load"
                    );
                    slot.write().state = State::Failed;
                }
            }
        });
        handle
    }

    /// The loaded instance, or the error for requests while there is none.
    pub(crate) fn loaded(&self) -> Result<Loaded<M>> {
        match &self.slot.read().state {
            State::Loaded(loaded) => Ok(loaded.clone()),
            State::Loading => Err(loading::<M>()),
            State::Failed => Err(Error::new(
                ErrorKind::Internal,
                format!("The model `{}` failed to load.", name::<M>()),
            )
            .with_code(MODEL_FAILED)),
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
    fn install(&self, model: M, settings: M::Config) -> u64 {
        let mut inner = self.write();
        inner.generation += 1;
        let generation = inner.generation;
        inner.state = State::Loaded(Loaded {
            model: Arc::new(Instance {
                model,
                freed: Freed(Arc::default()),
            }),
            generation,
        });
        inner.settings = settings;
        // Under the lock, so the metric follows the instances in order.
        #[expect(
            clippy::cast_precision_loss,
            reason = "generations stay far below 2^52"
        )]
        gauge!(telemetry::MODEL_GENERATION, "model" => name::<M>()).set(generation as f64);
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
            (Swap::Overlap, Some(current)) => self.overlap(Some(current), config).await,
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
    async fn overlap(&self, current: Option<Loaded<M>>, config: M::Config) -> Result<u64> {
        let settings = config.clone();
        let model = load::<M>(current.as_ref().map(|current| &current.model.model), config).await?;
        let generation = self.install(model, settings);
        if let Some(previous) = current {
            self.retire(previous);
        }
        Ok(generation)
    }

    /// Stops serving `current`, waits up to `drain` for the requests still
    /// running on it and for the instances still retiring to be freed,
    /// frees it, then loads the next instance. Gives the new generation.
    ///
    /// If that does not finish in time, `current` serves again. If the next
    /// instance fails to load, the previous settings load again; if those
    /// fail too, the model is failed. Without a `current`, a failed model's,
    /// it waits for the retiring ones only.
    async fn replace(
        self: &Arc<Self>,
        current: Option<Loaded<M>>,
        config: M::Config,
        drain: Duration,
    ) -> Result<u64> {
        let serving = current.is_some();
        if serving {
            self.write().state = State::Loading;
        }
        // Put back if the replacement stops before it frees `current`.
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
                    "The model `{}` was still in use after {}s; it is as it was.",
                    name::<M>(),
                    drain.as_secs()
                ),
            )
            .with_code(MODEL_STILL_IN_USE));
        }
        if let Some(Loaded { model, generation }) = unfinished.take() {
            // Recorded, so that a replacement after this one stops halfway
            // waits for it too.
            self.record_retiring(&model);
            let disposing = tokio::task::spawn_blocking(move || drop(model));
            // Within the drain's time: a destructor that blocks fails the
            // model, freeing on, rather than holding the swap.
            let disposed = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, disposing).await,
                None => Ok(disposing.await),
            };
            let failure = match disposed {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("failed to be freed: {error}")),
                Err(_) => Some(format!("was still being freed after {}s", drain.as_secs())),
            };
            if let Some(failure) = failure {
                // Its memory may not be freed: the next one does not load.
                self.write().state = State::Failed;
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
        } else {
            // A failed model's recovery: loading, as the first load is, so
            // that liveness passes while it may succeed.
            self.write().state = State::Loading;
        }

        let settings = config.clone();
        let error = match load::<M>(None, config).await {
            Ok(model) => return Ok(self.install(model, settings)),
            Err(error) => error,
        };
        if !serving {
            self.write().state = State::Failed;
            return Err(error);
        }
        let previous = self.read().settings.clone();
        match load::<M>(None, previous.clone()).await {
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
                self.write().state = State::Failed;
            }
        }
        Err(error)
    }

    /// Frees a swapped-out instance once the requests still running on it
    /// are done, on a blocking thread: freeing weights can take a while.
    fn retire(&self, previous: Loaded<M>) {
        self.record_retiring(&previous.model);
        tokio::spawn(async move {
            let Loaded { model, generation } = previous;
            drained(&model, None, 1).await;
            let _ = tokio::task::spawn_blocking(move || drop(model)).await;
            tracing::info!(model = name::<M>(), generation, "previous model freed");
        });
    }

    /// Records an instance being retired, forgetting the ones freed. Its
    /// record is set by the instance itself, once dropped, whoever drops it.
    fn record_retiring(&self, instance: &Instance<M>) {
        let mut retiring = self.retiring.lock().unwrap_or_else(PoisonError::into_inner);
        retiring.retain(|freed| !freed.load(Ordering::Acquire));
        retiring.push(Arc::clone(&instance.freed.0));
    }

    /// The instances still retiring.
    fn retiring(&self) -> Vec<Arc<AtomicBool>> {
        let mut retiring = self.retiring.lock().unwrap_or_else(PoisonError::into_inner);
        retiring.retain(|freed| !freed.load(Ordering::Acquire));
        retiring.clone()
    }
}

/// Loads and warms up a new instance: from `current`, if there is one, with
/// [`Load::reload`], or from scratch. A panic is an error.
async fn load<M: Load>(current: Option<&M>, config: M::Config) -> Result<M> {
    let loading = async move {
        let model = match current {
            Some(current) => current.reload(config).await?,
            None => M::load(config).await?,
        };
        if let Err(error) = model.warm_up().await {
            // Freed on a blocking thread, as a retired one is.
            let _ = tokio::task::spawn_blocking(move || drop(model)).await;
            return Err(error);
        }
        Ok(model)
    };
    AssertUnwindSafe(loading)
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

/// Waits up to `deadline` for the `retiring` instances to be freed, their
/// destructors done. Whether they are.
async fn freed(retiring: &[Arc<AtomicBool>], deadline: Option<tokio::time::Instant>) -> bool {
    wait_until(
        || retiring.iter().all(|freed| freed.load(Ordering::Acquire)),
        deadline,
    )
    .await
}

/// Undoes what a load left halfway when it stops there, such as on a
/// runtime that shut down: a replacement's current instance serves again,
/// or, without one, the model is failed, so a reload can load it from
/// scratch. Only while the slot still loads that load's generation: not once
/// it published one, which a later swap may be replacing.
struct Unfinished<M: Load> {
    slot: Arc<Slot<M>>,
    generation: u64,
    current: Option<Loaded<M>>,
}

impl<M: Load> Unfinished<M> {
    fn new(slot: &Arc<Slot<M>>, current: Option<Loaded<M>>) -> Self {
        Self {
            slot: Arc::clone(slot),
            generation: slot.read().generation,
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
            self.slot.write().state = State::Loaded(current);
        }
    }
}

impl<M: Load> Drop for Unfinished<M> {
    fn drop(&mut self) {
        let mut inner = self.slot.write();
        if matches!(inner.state, State::Loading) && inner.generation == self.generation {
            inner.state = match self.current.take() {
                Some(current) => State::Loaded(current),
                None => State::Failed,
            };
        }
    }
}

/// The error for requests while a model is loading.
fn loading<M: Load>() -> Error {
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

        // The first load's guard, dropped after a replacement began.
        let first = Unfinished {
            slot: std::sync::Arc::clone(&handle.slot),
            generation: 0,
            current: None,
        };
        let current = handle.loaded().unwrap();
        handle.slot.write().state = State::Loading;
        drop(first);
        assert!(matches!(handle.slot.read().state, State::Loading));

        // The replacement's own guard puts its instance back.
        drop(Unfinished::new(&handle.slot, Some(current)));
        assert!(serves(&handle, 1));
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
        assert!(!retiring[0].load(Ordering::Acquire));

        release.send(()).unwrap();
        assert!(freed(&retiring, None).await);
        assert!(
            handle.slot.retiring().is_empty(),
            "freed ones are forgotten"
        );
    }
}
