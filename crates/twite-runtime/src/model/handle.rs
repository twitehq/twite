//! [`ModelHandle`]: a registered model's slot, which loading fills and
//! reloads swap.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, RwLock};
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
    state: RwLock<State<M>>,
    /// The settings of the instance that serves, or of the first load while
    /// none does: what a reload without new ones repeats.
    settings: std::sync::Mutex<M::Config>,
    /// Held while the model loads again: one reload at a time.
    reloading: tokio::sync::Mutex<()>,
}

/// How a model's loading went.
enum State<M> {
    Loading,
    Loaded(Loaded<M>),
    Failed,
}

/// A loaded instance of a model, and which one it is.
pub(crate) struct Loaded<M> {
    pub(crate) model: Arc<M>,
    /// 1 for the first instance, and one more for each reload.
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

impl<M: Load> ModelHandle<M> {
    /// Starts loading and warming up the model, on a task of its own, and
    /// returns its handle, loading until then. A loader that fails, or
    /// panics, leaves the model failed.
    pub(super) fn start(config: M::Config) -> Self {
        let handle = Self {
            slot: Arc::new(Slot {
                state: RwLock::new(State::Loading),
                settings: std::sync::Mutex::new(config.clone()),
                reloading: tokio::sync::Mutex::new(()),
            }),
        };
        let slot = Arc::clone(&handle.slot);
        tokio::spawn(async move {
            let settings = config.clone();
            match load::<M>(None, config).await {
                Ok(model) => {
                    slot.install(model, 1, settings);
                    tracing::info!(model = name::<M>(), "model loaded");
                }
                Err(error) => {
                    tracing::error!(
                        model = name::<M>(),
                        error = &error as &dyn std::error::Error,
                        "model failed to load"
                    );
                    *slot.write() = State::Failed;
                }
            }
        });
        handle
    }

    /// The loaded instance, or the error for requests while there is none.
    pub(crate) fn loaded(&self) -> Result<Loaded<M>> {
        match &*self.slot.read() {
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
    /// and swaps it in, `how` says: see [`Models`](super::Models).
    pub(crate) async fn swap(&self, config: Option<M::Config>, how: Swap) -> Result<Reloaded> {
        let slot = Arc::clone(&self.slot);
        // On a task of its own, so that a caller going away, such as a
        // request, does not stop it halfway.
        tokio::spawn(async move { slot.swap(config, how).await })
            .await
            .unwrap_or_else(|error| Err(Error::internal(error)))
    }

    /// The settings of the instance that serves: see
    /// [`Models::settings`](super::Models::settings).
    pub(crate) fn settings(&self) -> M::Config {
        self.slot.settings().clone()
    }
}

/// How a reload swaps instances.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Swap {
    /// Load the next instance while the current one serves.
    Overlap,
    /// Drain the current instance, within the given time, free it, then load
    /// the next one.
    Replace(Duration),
}

impl<M: Load> Slot<M> {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, State<M>> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, State<M>> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn settings(&self) -> std::sync::MutexGuard<'_, M::Config> {
        self.settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Serves `model`, loaded with `settings`, as instance `generation`.
    fn install(&self, model: M, generation: u64, settings: M::Config) {
        *self.write() = State::Loaded(Loaded {
            model: Arc::new(model),
            generation,
        });
        *self.settings() = settings;
        #[expect(
            clippy::cast_precision_loss,
            reason = "generations stay far below 2^52"
        )]
        gauge!(telemetry::MODEL_GENERATION, "model" => name::<M>()).set(generation as f64);
    }

    async fn swap(&self, config: Option<M::Config>, how: Swap) -> Result<Reloaded> {
        let Ok(_reloading) = self.reloading.try_lock() else {
            return Err(Error::conflict(format!(
                "The model `{}` is already reloading.",
                name::<M>()
            ))
            .with_code(MODEL_RELOADING));
        };
        let current = match &*self.read() {
            State::Loading => return Err(loading::<M>()),
            State::Loaded(loaded) => Some(loaded.clone()),
            // A failed model loads from scratch, and recovers if it can.
            State::Failed => None,
        };
        let config = config.unwrap_or_else(|| self.settings().clone());
        let started = Instant::now();
        let outcome = match (how, current) {
            (Swap::Replace(drain), Some(current)) => self.replace(current, config, drain).await,
            (_, current) => self.overlap(current, config).await,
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
        outcome
    }

    /// Loads the next instance while `current` serves, then swaps it in; a
    /// failure leaves `current` serving. Gives the new generation.
    async fn overlap(&self, current: Option<Loaded<M>>, config: M::Config) -> Result<u64> {
        let settings = config.clone();
        let model = load::<M>(current.as_ref().map(|current| &*current.model), config).await?;
        let generation = current.as_ref().map_or(1, |current| current.generation + 1);
        self.install(model, generation, settings);
        if let Some(previous) = current {
            retire(previous);
        }
        Ok(generation)
    }

    /// Stops serving `current`, waits up to `drain` for the requests still
    /// running on it, frees it, then loads the next instance. Gives the new
    /// generation.
    ///
    /// If the requests do not finish in time, `current` serves again. If the
    /// next instance fails to load, the previous settings load again; if
    /// those fail too, the model is failed.
    async fn replace(&self, current: Loaded<M>, config: M::Config, drain: Duration) -> Result<u64> {
        *self.write() = State::Loading;
        if !drained(&current.model, drain).await {
            *self.write() = State::Loaded(current);
            return Err(Error::new(
                ErrorKind::Timeout,
                format!(
                    "The model `{}` was still in use after {}s; it serves on.",
                    name::<M>(),
                    drain.as_secs()
                ),
            )
            .with_code(MODEL_STILL_IN_USE));
        }
        let Loaded { model, generation } = current;
        let _ = tokio::task::spawn_blocking(move || drop(model)).await;
        tracing::info!(
            model = name::<M>(),
            generation,
            "model freed to load the next one"
        );

        let settings = config.clone();
        let error = match load::<M>(None, config).await {
            Ok(model) => {
                self.install(model, generation + 1, settings);
                return Ok(generation + 1);
            }
            Err(error) => error,
        };
        let previous = self.settings().clone();
        match load::<M>(None, previous.clone()).await {
            Ok(model) => {
                tracing::warn!(
                    model = name::<M>(),
                    "the next model failed to load; the previous settings serve again"
                );
                self.install(model, generation + 1, previous);
            }
            Err(again) => {
                tracing::error!(
                    model = name::<M>(),
                    error = &again as &dyn std::error::Error,
                    "the previous settings failed to load again; the model is failed"
                );
                *self.write() = State::Failed;
            }
        }
        Err(error)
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
        model.warm_up().await?;
        Ok(model)
    };
    AssertUnwindSafe(loading)
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| Err(Error::from_panic(&*panic)))
}

/// Frees a swapped-out instance once the requests still running on it are
/// done, on a blocking thread: freeing weights can take a while.
fn retire<M: Load>(previous: Loaded<M>) {
    tokio::spawn(async move {
        let Loaded { model, generation } = previous;
        drained(&model, Duration::MAX).await;
        let _ = tokio::task::spawn_blocking(move || drop(model)).await;
        tracing::info!(model = name::<M>(), generation, "previous model freed");
    });
}

/// Waits up to `limit` for `model` to be held by the caller alone, the
/// requests that held it done. Whether it is.
async fn drained<M>(model: &Arc<M>, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now().checked_add(limit);
    let mut wait = Duration::from_millis(10);
    while Arc::strong_count(model) > 1 {
        let now = tokio::time::Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            return false;
        }
        let wait_until = deadline.map_or(now + wait, |deadline| deadline.min(now + wait));
        tokio::time::sleep_until(wait_until).await;
        wait = (wait * 2).min(Duration::from_secs(1));
    }
    true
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
        match &*self.slot.read() {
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
}
