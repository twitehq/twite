//! [`Models`]: the application's models, to reload without downtime.

use std::fmt;
use std::sync::{Arc, OnceLock};

use axum::http::request::Parts;
use schemars::JsonSchema;
use serde::Serialize;
use twite_core::{Error, ErrorKind, Result};

use super::{Load, ModelHandle, Registry, Swap, WeakRegistry, name};
use crate::extract::FromRequestParts;
use crate::sealed::Sealed;

/// The application's models, to reload without downtime.
///
/// They are registered with [`Router::model`](crate::Router::model).
///
/// A reload loads a new instance with [`Load::reload`] while the current one
/// keeps serving, warms it up, then swaps it in: requests already running
/// finish on the previous instance, which is freed once the last of them is
/// done. If the reload fails, or panics, the previous instance keeps serving
/// and the error is returned. A model that failed to load is loaded from
/// scratch, and recovers if it can.
///
/// Get them from [`Router::models`](crate::Router::models), for code
/// outside of the application, or as an extractor, for an admin route of the
/// application's own, behind its own authentication:
///
/// ```
/// use serde::Deserialize;
/// use twite_runtime::Router;
/// use twite_runtime::config::Config;
/// use twite_runtime::extract::Json;
/// use twite_runtime::model::{Load, ModelConfig, Models, Reloaded};
///
/// struct Embedder;
///
/// #[derive(Clone, Deserialize, schemars::JsonSchema)]
/// struct EmbedderConfig {
///     weights: String,
/// }
///
/// // What `#[derive(Config)]` with `#[config(model)]` writes.
/// impl Config for EmbedderConfig {
///     const SECTION: &str = "models.embedder";
/// }
///
/// impl ModelConfig for EmbedderConfig {
///     const NAME: &str = "embedder";
/// }
///
/// impl Load for Embedder {
///     type Config = EmbedderConfig;
///
///     async fn load(_: EmbedderConfig) -> twite_core::Result<Self> {
///         Ok(Self)
///     }
/// }
///
/// /// Swaps the embedder's weights for the ones given.
/// async fn reload(
///     models: Models,
///     Json(settings): Json<EmbedderConfig>,
/// ) -> twite_core::Result<Json<Reloaded>> {
///     models.reload_with::<Embedder>(settings).await.map(Json)
/// }
///
/// let app: Router = Router::new()
///     .route("/admin/reload", reload)
///     .model::<Embedder>();
/// ```
///
/// A swap runs to its end even if its caller goes away: an admin request
/// that times out, `504`, while the model loads leaves the swap running, and
/// its outcome unknown to the client. Check how it went in the logs, or the
/// [settings](Self::settings) serving, before trying again: not the
/// `twite.model.generation` metric alone, which a failed replacement that
/// loads the previous settings again moves on too. For long loads, make the
/// admin route a [task](crate::task), whose status says how it went; but
/// canceling or deleting the task, or its running out of time, stops its
/// handler, not the swap, which may still finish: give such a task no
/// timeout, or one long enough for the swap.
///
/// They do not keep the application: once it is dropped, every method fails,
/// as with one not built.
#[derive(Clone)]
pub struct Models {
    /// The application's registry, once it is built: weakly, so that
    /// state holding the models, which the application's batchers keep,
    /// does not keep the application.
    registry: Arc<OnceLock<WeakRegistry>>,
}

impl Models {
    /// The models of an application, once it is built.
    pub(crate) fn pending() -> Self {
        Self {
            registry: Arc::default(),
        }
    }

    /// Sets the models of the built application.
    pub(crate) fn set(&self, registry: &Registry) {
        // Set once: the application is built once.
        let _ = self.registry.set(registry.downgrade());
    }

    /// Reloads the model `M` with its current settings, such as to read
    /// weights that changed at the same path, without downtime.
    ///
    /// # Errors
    ///
    /// As [`reload_with`](Self::reload_with).
    pub async fn reload<M: Load>(&self) -> Result<Reloaded> {
        self.swap::<M>(None, Swap::Overlap).await
    }

    /// Reloads the model `M` with `settings`, such as new weights, without
    /// downtime: the next instance loads while the current one serves.
    ///
    /// # Errors
    ///
    /// The reload's error, the current instance still serving; a
    /// [`Timeout`](ErrorKind::Timeout) with the code
    /// [`MODEL_STILL_IN_USE`](super::MODEL_STILL_IN_USE), the current
    /// instance serving on, if an instance rejected by an earlier reload is
    /// still being freed after the application's request timeout; a
    /// [`Conflict`](ErrorKind::Conflict) with the code
    /// [`MODEL_RELOADING`](super::MODEL_RELOADING) while `M` already
    /// reloads; an [`Unavailable`](ErrorKind::Unavailable) one while it
    /// first loads, or before the application is built; a
    /// [`NotFound`](ErrorKind::NotFound) one if `M` is not registered; and an
    /// [`Internal`](ErrorKind::Internal) one with the code
    /// [`MODEL_NOT_FREED`](super::MODEL_NOT_FREED) if the destructor of an
    /// instance rejected by an earlier reload panicked, the current instance
    /// serving on, or, for a failed `M`, which loads from scratch, of any
    /// earlier instance.
    pub async fn reload_with<M: Load>(&self, settings: M::Config) -> Result<Reloaded> {
        self.swap::<M>(Some(settings), Swap::Overlap).await
    }

    /// Replaces the model `M` with an instance of its current settings,
    /// where memory does not hold two: see
    /// [`replace_with`](Self::replace_with).
    ///
    /// # Errors
    ///
    /// As [`replace_with`](Self::replace_with).
    pub async fn replace<M: Load>(&self) -> Result<Reloaded> {
        self.swap::<M>(None, Swap::Replace).await
    }

    /// Replaces the model `M` with an instance of `settings`, where memory
    /// does not hold two.
    ///
    /// New requests that use it get `503` with the code
    /// [`MODEL_LOADING`](super::MODEL_LOADING), and readiness fails, while
    /// the requests still running on the current instance finish, within
    /// the application's request timeout; it is freed, and the next one
    /// loads. If the next one fails to load, the previous settings load
    /// again, once the instance it rejected is freed, within the request
    /// timeout again; if it is not, as its destructor blocks or panics, or
    /// the previous settings fail too, the model is failed, and liveness
    /// fails. The error is the next one's either way: whether the previous
    /// settings serve again is in the logs and the health probes.
    ///
    /// # Errors
    ///
    /// As [`reload_with`](Self::reload_with); and a
    /// [`Timeout`](ErrorKind::Timeout) with the code
    /// [`MODEL_STILL_IN_USE`](super::MODEL_STILL_IN_USE) if the requests
    /// running on the current instance do not finish in time, which then
    /// serves on; and an [`Internal`](ErrorKind::Internal) one with the code
    /// [`MODEL_NOT_FREED`](super::MODEL_NOT_FREED), the current instance
    /// serving on, if an earlier instance's destructor panicked: its memory
    /// may not be free, so no replacement loads until the process restarts.
    pub async fn replace_with<M: Load>(&self, settings: M::Config) -> Result<Reloaded> {
        self.swap::<M>(Some(settings), Swap::Replace).await
    }

    /// Reloads the model `M` with `settings` if they differ from the ones of
    /// the instance that serves, as [`reload_with`](Self::reload_with);
    /// `None` if they do not. A model with no instance serving, such as one
    /// that failed to load, loads whatever they are.
    ///
    /// # Errors
    ///
    /// As [`reload_with`](Self::reload_with).
    pub async fn reload_if_changed<M>(&self, settings: M::Config) -> Result<Option<Reloaded>>
    where
        M: Load<Config: PartialEq>,
    {
        let handle = self.handle::<M>()?;
        handle
            .swap(
                Some(settings),
                Swap::Overlap,
                Some(PartialEq::eq),
                self.drain()?,
            )
            .await
    }

    /// Replaces the model `M` with `settings` if they differ from the ones
    /// of the instance that serves, as [`replace_with`](Self::replace_with);
    /// `None` if they do not. A model with no instance serving loads whatever
    /// they are.
    ///
    /// # Errors
    ///
    /// As [`replace_with`](Self::replace_with).
    pub async fn replace_if_changed<M>(&self, settings: M::Config) -> Result<Option<Reloaded>>
    where
        M: Load<Config: PartialEq>,
    {
        let handle = self.handle::<M>()?;
        let drain = self.drain()?;
        handle
            .swap(Some(settings), Swap::Replace, Some(PartialEq::eq), drain)
            .await
    }

    /// The settings of the model `M`'s current instance: the latest that
    /// loaded, or, while none ever has, the first load's. A swap that fails
    /// leaves them as they were, even if the model is failed.
    ///
    /// # Errors
    ///
    /// [`Unavailable`](ErrorKind::Unavailable) before the application is
    /// built, and [`NotFound`](ErrorKind::NotFound) if `M` is not registered.
    pub fn settings<M: Load>(&self) -> Result<M::Config> {
        Ok(self.handle::<M>()?.settings())
    }

    /// Swaps the model `M`'s instance, whatever its settings.
    async fn swap<M: Load>(&self, settings: Option<M::Config>, how: Swap) -> Result<Reloaded> {
        let handle = self.handle::<M>()?;
        let swapped = handle.swap(settings, how, None, self.drain()?).await?;
        Ok(swapped.expect("a swap of any settings runs"))
    }

    /// How long a replacement drains, once the application is built.
    fn drain(&self) -> Result<std::time::Duration> {
        Ok(self.registry()?.drain())
    }

    /// The handle of the model `M`, once the application is built.
    fn handle<M: Load>(&self) -> Result<ModelHandle<M>> {
        self.registry()?.get::<M>().cloned().ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("The model `{}` is not registered.", name::<M>()),
            )
        })
    }
}

impl Models {
    /// The application's registry, once built and while it lives.
    fn registry(&self) -> Result<Registry> {
        self.registry
            .get()
            .and_then(WeakRegistry::upgrade)
            .ok_or_else(|| {
                Error::unavailable(
                    "The application is not built yet, is gone, or these are the models of a \
                     router merged or nested into another: take them from the outermost one.",
                )
            })
    }
}

impl fmt::Debug for Models {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Models")
            .field("built", &self.registry.get().is_some())
            .finish()
    }
}

impl Sealed for Models {}

/// The application's models, in an endpoint.
impl<S: Send + Sync> FromRequestParts<S> for Models {
    fn from_request_parts(parts: &mut Parts, _: &S) -> impl Future<Output = Result<Self>> + Send {
        std::future::ready(
            parts
                .extensions
                .get::<Registry>()
                .map(|registry| Self {
                    registry: Arc::new(OnceLock::from(registry.downgrade())),
                })
                .ok_or_else(|| Error::internal("the application's models are not set up")),
        )
    }
}

/// A reload that succeeded: the model, and its new instance.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[non_exhaustive]
pub struct Reloaded {
    /// The model's name.
    pub model: &'static str,
    /// The new instance's generation: 1 for the first, one more for each
    /// reload.
    pub generation: u64,
    /// How long the whole swap took, in seconds: loading and warming up the
    /// new instance, and, for a replacement, draining and freeing the
    /// previous one first.
    pub seconds: f64,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::http::{HeaderValue, Method, StatusCode};
    use serde::Deserialize;
    use serde_json::json;
    use tokio::sync::Notify;
    use twite_config::{Config, LoadedConfig};
    use twite_core::{ErrorKind, Result};

    use super::{Models, Reloaded};
    use crate::Router;
    use crate::endpoint::Limits;
    use crate::extract::{Json, Model, State};
    use crate::health::{LIVEZ, Probes, READYZ};
    use crate::model::{Load, MODEL_LOADING, MODEL_RELOADING, MODEL_STILL_IN_USE, ModelConfig};
    use crate::testing::{self, request, send};

    /// A model that takes a second to load, and serves its version.
    struct Weights {
        version: u32,
        /// Whether [`Load::reload`] made it.
        reloaded: bool,
    }

    #[derive(Debug, Clone, PartialEq, Deserialize)]
    #[serde(default)]
    struct WeightsConfig {
        version: u32,
        fail: bool,
    }

    impl Default for WeightsConfig {
        fn default() -> Self {
            Self {
                version: 1,
                fail: false,
            }
        }
    }

    impl Config for WeightsConfig {
        const SECTION: &str = "models.weights";
    }

    impl ModelConfig for WeightsConfig {
        const NAME: &str = "weights";
    }

    impl Load for Weights {
        type Config = WeightsConfig;

        async fn load(config: WeightsConfig) -> Result<Self> {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if config.fail {
                return Err(twite_core::Error::internal("no such weights"));
            }
            Ok(Self {
                version: config.version,
                reloaded: false,
            })
        }

        async fn reload(&self, config: WeightsConfig) -> Result<Self> {
            let model = Self::load(config).await?;
            Ok(Self {
                reloaded: true,
                ..model
            })
        }
    }

    fn settings(version: u32) -> WeightsConfig {
        WeightsConfig {
            version,
            fail: false,
        }
    }

    /// Answers the version and generation of the instance it got, and
    /// whether a reload made it.
    async fn version(model: Model<Weights>) -> Json<(u32, u64, bool)> {
        Json((model.version, model.generation(), model.reloaded))
    }

    /// When a held request has its instance, and when to let it finish.
    #[derive(Default)]
    struct Gates {
        holding: Notify,
        release: Notify,
    }

    /// As `version`, once released.
    async fn hold(
        model: Model<Weights>,
        State(gates): State<Arc<Gates>>,
    ) -> Json<(u32, u64, bool)> {
        gates.holding.notify_one();
        gates.release.notified().await;
        Json((model.version, model.generation(), model.reloaded))
    }

    /// The application, and the gates of its held requests.
    fn app() -> (Router, Arc<Gates>) {
        let gates = Arc::new(Gates::default());
        let router = Router::new()
            .route("/version", version)
            .route("/hold", hold)
            .with_state(Arc::clone(&gates))
            .model::<Weights>()
            .health(Probes::new());
        (router, gates)
    }

    async fn version_of(app: &axum::Router) -> serde_json::Value {
        send(app, request(Method::POST, "/version", None))
            .await
            .body
    }

    #[tokio::test(start_paused = true)]
    async fn a_reload_swaps_the_instance_while_running_requests_finish_on_theirs() {
        let (router, gates) = app();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        // A request holding the first instance, still running.
        let running = tokio::spawn({
            let app = app.clone();
            async move { send(&app, request(Method::POST, "/hold", None)).await.body }
        });
        gates.holding.notified().await;

        let swapped = models.reload_with::<Weights>(settings(2)).await.unwrap();
        assert_eq!((swapped.model, swapped.generation), ("weights", 2));
        assert_eq!(version_of(&app).await, json!([2, 2, true]));

        gates.release.notify_one();
        assert_eq!(running.await.unwrap(), json!([1, 1, false]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_reload_without_settings_repeats_the_current_ones() {
        let (router, _) = app();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        models.reload_with::<Weights>(settings(2)).await.unwrap();
        let swapped = models.reload::<Weights>().await.unwrap();
        assert_eq!(swapped.generation, 3);
        assert_eq!(version_of(&app).await, json!([2, 3, true]));
    }

    #[tokio::test(start_paused = true)]
    async fn one_reload_runs_at_a_time() {
        let (router, _) = app();
        let models = router.models();
        let _app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        let first = tokio::spawn({
            let models = models.clone();
            async move { models.reload_with::<Weights>(settings(2)).await }
        });
        // Halfway through its one-second load: the clock only moves once the
        // first reload waits in it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let error = models.reload::<Weights>().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Conflict);
        assert_eq!(error.code(), MODEL_RELOADING);
        assert_eq!(first.await.unwrap().unwrap().generation, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_reload_keeps_the_previous_instance() {
        let (router, _) = app();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        let failing = WeightsConfig {
            version: 2,
            fail: true,
        };
        let error = models.reload_with::<Weights>(failing).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Internal);
        assert_eq!(version_of(&app).await, json!([1, 1, false]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_model_recovers_with_a_reload() {
        let config = LoadedConfig::from_toml("[models.weights]\nfail = true").unwrap();
        let (router, _) = app();
        let router = router.config(&config).unwrap();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            testing::get(&app, LIVEZ).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );

        let swapped = models.reload_with::<Weights>(settings(3)).await.unwrap();
        assert_eq!(swapped.generation, 1);
        assert_eq!(testing::get(&app, LIVEZ).await.status, StatusCode::OK);
        assert_eq!(version_of(&app).await, json!([3, 1, false]));
    }

    #[tokio::test(start_paused = true)]
    async fn reloads_wait_for_the_application_and_its_first_load() {
        let (router, _) = app();
        let models = router.models();
        let error = models.reload::<Weights>().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unavailable);

        let _app = axum::Router::from(router);
        let error = models.reload::<Weights>().await.unwrap_err();
        assert_eq!(error.code(), crate::model::MODEL_LOADING);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reloaded_instance_is_freed_after_its_last_request() {
        static FREED: AtomicUsize = AtomicUsize::new(0);

        struct Tracked;

        impl Drop for Tracked {
            fn drop(&mut self) {
                FREED.fetch_add(1, Ordering::SeqCst);
            }
        }

        crate::testing::model_settings!(TrackedConfig = "tracked");

        impl Load for Tracked {
            type Config = TrackedConfig;

            async fn load(_: TrackedConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        async fn hold(_: Model<Tracked>, State(gates): State<Arc<Gates>>) {
            gates.holding.notify_one();
            gates.release.notified().await;
        }

        let gates = Arc::new(Gates::default());
        let router = Router::new()
            .route("/hold", hold)
            .with_state(Arc::clone(&gates))
            .model::<Tracked>();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_millis(10)).await;

        let running = tokio::spawn({
            let app = app.clone();
            async move {
                send(&app, request(Method::POST, "/hold", None))
                    .await
                    .status
            }
        });
        gates.holding.notified().await;
        models.reload::<Tracked>().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(FREED.load(Ordering::SeqCst), 0, "freed while a request ran");

        gates.release.notify_one();
        assert_eq!(running.await.unwrap(), StatusCode::OK);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(FREED.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_admin_route_reloads_with_the_extractor() {
        async fn reload(models: Models, Json(version): Json<u32>) -> Result<Json<Reloaded>> {
            models
                .reload_with::<Weights>(settings(version))
                .await
                .map(Json)
        }

        let (router, _) = app();
        let app = axum::Router::from(router.route("/admin/reload", reload));
        tokio::time::sleep(Duration::from_secs(2)).await;

        let reply = testing::post(&app, "/admin/reload", "7").await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body["model"], "weights");
        assert_eq!(reply.body["generation"], 2);
        assert_eq!(version_of(&app).await, json!([7, 2, true]));
    }

    /// Answers each number with the version and generation it ran on.
    async fn batched(
        model: Model<Weights>,
        crate::batch::Batch(inputs): crate::batch::Batch<Json<u32>>,
    ) -> crate::batch::Batch<Json<(u32, u32, u64)>> {
        inputs
            .into_iter()
            .map(|Json(n)| Json((n, model.version, model.generation())))
            .collect()
    }

    /// An application with a task and a batch endpoint using the model.
    fn accepting() -> Router {
        use crate::batch::{Fixed, batch};
        use crate::task::task;

        Router::new()
            .route("/version", version)
            .route("/task", task(version))
            .route(
                "/batched",
                batch(batched).schedule(Fixed::new(Duration::from_millis(100))),
            )
            .model::<Weights>()
    }

    /// Where a task's answer says to follow it.
    fn location(reply: &testing::Reply) -> String {
        reply.headers[axum::http::header::LOCATION]
            .to_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test(start_paused = true)]
    async fn new_requests_and_tasks_are_refused_while_loading() {
        let app = axum::Router::from(accepting());

        for path in ["/version", "/batched", "/task"] {
            let reply = send(&app, request(Method::POST, path, Some("1"))).await;
            assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert_eq!(reply.body["code"], MODEL_LOADING, "{path}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let reply = send(&app, request(Method::POST, "/task", None)).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_does_not_wait_for_the_model_of_an_endpoint_at_its_path_with_a_slash() {
        use crate::task::task;

        async fn plain() -> Json<&'static str> {
            Json("plain")
        }

        let app = axum::Router::from(
            Router::new()
                .route("/plain", task(plain))
                .route("/plain/", version)
                .model::<Weights>(),
        );

        // While the model of `/plain/` loads.
        let reply = send(&app, request(Method::POST, "/plain/", None)).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        let submitted = send(&app, request(Method::POST, "/plain", None)).await;
        assert_eq!(
            submitted.status,
            StatusCode::ACCEPTED,
            "{:?}",
            submitted.body
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        let task = testing::get(&app, &location(&submitted)).await;
        assert_eq!(task.body["status"], "completed", "not waiting for it");
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_submitted_again_is_answered_while_its_model_loads() {
        let router = accepting();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let keyed = |key| {
            let mut request = request(Method::POST, "/task", None);
            request
                .headers_mut()
                .insert("idempotency-key", HeaderValue::from_static(key));
            request
        };

        let submitted = send(&app, keyed("first")).await;
        assert_eq!(submitted.status, StatusCode::ACCEPTED);
        let replacing =
            tokio::spawn(async move { models.replace_with::<Weights>(settings(2)).await });
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Not a new task: the one it names.
        let again = send(&app, keyed("first")).await;
        assert_eq!(again.status, StatusCode::ACCEPTED, "{:?}", again.body);
        assert_eq!(again.body["id"], submitted.body["id"]);
        // A new one is refused.
        let new = send(&app, keyed("second")).await;
        assert_eq!(new.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(new.body["code"], MODEL_LOADING);

        replacing.await.unwrap().unwrap();
        let new = send(&app, keyed("second")).await;
        assert_eq!(new.status, StatusCode::ACCEPTED, "not taken while refused");
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_task_waits_pending_for_a_replacement_not_running() {
        use crate::task::{Tasks, task};

        /// Holds the one slot until released.
        async fn occupy(State(gates): State<Arc<Gates>>) -> Json<&'static str> {
            gates.holding.notify_one();
            gates.release.notified().await;
            Json("done")
        }

        let gates = Arc::new(Gates::default());
        let router = Router::new()
            .route("/occupy", task(occupy))
            // Less than the replacement's load.
            .route("/task", task(version).timeout(Duration::from_millis(500)))
            .with_state(Arc::clone(&gates))
            .model::<Weights>()
            .tasks(Tasks::new().max_running(1));
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        send(&app, request(Method::POST, "/occupy", None)).await;
        gates.holding.notified().await;
        // Queued behind it, before the replacement begins.
        let reply = send(&app, request(Method::POST, "/task", None)).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
        let task = location(&reply);
        let replacing =
            tokio::spawn(async move { models.replace_with::<Weights>(settings(2)).await });
        tokio::time::sleep(Duration::from_millis(10)).await;

        // The slot is free while the next instance loads, past the task's
        // time: it waits pending, without the slot.
        gates.release.notify_one();
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(testing::get(&app, &task).await.body["status"], "pending");

        assert_eq!(replacing.await.unwrap().unwrap().generation, 2);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let reply = testing::get(&app, &format!("{task}/result")).await;
        assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
        assert_eq!(reply.body, json!([2, 2, false]), "run on the next instance");
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_is_refused_while_its_model_loads() {
        use crate::task::task;

        async fn failing(_: Model<Weights>) -> Result<Json<u32>> {
            Err(twite_core::Error::internal("failed"))
        }

        let router = Router::new()
            .route("/failing", task(failing))
            .model::<Weights>();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        let reply = send(&app, request(Method::POST, "/failing", None)).await;
        let failed = location(&reply);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(testing::get(&app, &failed).await.body["status"], "failed");

        let replacing =
            tokio::spawn(async move { models.replace_with::<Weights>(settings(2)).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let retry = format!("{failed}/retry");
        let reply = send(&app, request(Method::POST, &retry, None)).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["code"], MODEL_LOADING);
        // One that could never be retried is told so.
        let unknown = format!("/failing/tasks/{}/retry", uuid::Uuid::new_v4());
        let reply = send(&app, request(Method::POST, &unknown, None)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);

        replacing.await.unwrap().unwrap();
        let reply = send(&app, request(Method::POST, &retry, None)).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_batch_waits_for_its_model_to_be_replaced() {
        let router = accepting();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Queued, to run in 100 ms, when the replacement has begun.
        let queued = tokio::spawn({
            let app = app.clone();
            async move { send(&app, request(Method::POST, "/batched", Some("7"))).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let replacing =
            tokio::spawn(async move { models.replace_with::<Weights>(settings(2)).await });

        let reply = queued.await.unwrap();
        assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
        assert_eq!(reply.body, json!([7, 2, 2]), "run on the next instance");
        assert_eq!(replacing.await.unwrap().unwrap().generation, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_no_caller_waits_for_does_not_run() {
        use crate::batch::{Batch, Fixed, batch};

        /// The batches run.
        static RAN: AtomicUsize = AtomicUsize::new(0);

        async fn counted(_: Model<Weights>, Batch(inputs): Batch<Json<u32>>) -> Batch<Json<u32>> {
            RAN.fetch_add(1, Ordering::SeqCst);
            inputs.into_iter().collect()
        }

        let router = Router::new()
            .route(
                "/counted",
                batch(counted)
                    .schedule(Fixed::new(Duration::from_millis(100)))
                    .limits(Limits::new().timeout(Duration::from_millis(300))),
            )
            .model::<Weights>();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Queued, then waiting for the model the replacement loads, past its
        // caller's time.
        let queued = tokio::spawn({
            let app = app.clone();
            async move { send(&app, request(Method::POST, "/counted", Some("7"))).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let replacing =
            tokio::spawn(async move { models.replace_with::<Weights>(settings(2)).await });

        assert_eq!(queued.await.unwrap().status, StatusCode::GATEWAY_TIMEOUT);
        replacing.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(RAN.load(Ordering::SeqCst), 0, "no caller waited for it");
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_drains_frees_then_loads() {
        let (router, gates) = app();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        let running = tokio::spawn({
            let app = app.clone();
            async move { send(&app, request(Method::POST, "/hold", None)).await.body }
        });
        gates.holding.notified().await;
        let replacing = tokio::spawn({
            let models = models.clone();
            async move { models.replace_with::<Weights>(settings(2)).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Draining: new requests and readiness wait for the next instance.
        let reply = send(&app, request(Method::POST, "/version", None)).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["code"], MODEL_LOADING);
        assert_eq!(
            testing::get(&app, READYZ).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(testing::get(&app, LIVEZ).await.status, StatusCode::OK);

        gates.release.notify_one();
        assert_eq!(running.await.unwrap(), json!([1, 1, false]));
        let replaced = replacing.await.unwrap().unwrap();
        assert_eq!(replaced.generation, 2);
        // Loaded from scratch: the previous instance was gone.
        assert_eq!(version_of(&app).await, json!([2, 2, false]));
        assert_eq!(models.settings::<Weights>().unwrap(), settings(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_gives_up_on_an_instance_still_in_use() {
        /// Keeps the instance it got, past its request.
        async fn keep(model: Model<Weights>) {
            tokio::spawn(async move {
                std::future::pending::<()>().await;
                drop(model);
            });
        }

        let (router, _) = app();
        let router = router
            .route("/keep", keep)
            .limits(Limits::new().timeout(Duration::from_secs(5)));
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            send(&app, request(Method::POST, "/keep", None))
                .await
                .status,
            StatusCode::OK
        );

        let started = tokio::time::Instant::now();
        let error = models.replace::<Weights>().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Timeout);
        assert_eq!(error.code(), MODEL_STILL_IN_USE);
        assert_eq!(started.elapsed(), Duration::from_secs(5));
        assert_eq!(version_of(&app).await, json!([1, 1, false]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_replacement_loads_the_previous_settings_again() {
        let (router, _) = app();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        let failing = WeightsConfig {
            version: 2,
            fail: true,
        };
        let error = models.replace_with::<Weights>(failing).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Internal);
        assert_eq!(version_of(&app).await, json!([1, 2, false]));
        assert_eq!(models.settings::<Weights>().unwrap(), settings(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_whose_previous_settings_fail_too_fails_the_model() {
        /// Loads once, then never again.
        struct Once;

        static LOADS: AtomicUsize = AtomicUsize::new(0);

        crate::testing::model_settings!(OnceConfig = "once");

        impl Load for Once {
            type Config = OnceConfig;

            async fn load(_: OnceConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                if LOADS.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Self)
                } else {
                    Err(twite_core::Error::internal("the weights are gone"))
                }
            }
        }

        let router = Router::new().model::<Once>().health(Probes::new());
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_millis(10)).await;

        models.replace::<Once>().await.unwrap_err();
        assert_eq!(LOADS.load(Ordering::SeqCst), 3);
        assert_eq!(
            testing::get(&app, LIVEZ).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test(start_paused = true)]
    async fn only_changed_settings_reload() {
        let (router, _) = app();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        assert_eq!(models.settings::<Weights>().unwrap(), settings(1));
        assert!(
            models
                .reload_if_changed::<Weights>(settings(1))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            models
                .replace_if_changed::<Weights>(settings(1))
                .await
                .unwrap()
                .is_none()
        );

        let reloaded = models
            .reload_if_changed::<Weights>(settings(2))
            .await
            .unwrap();
        assert_eq!(reloaded.map(|reloaded| reloaded.generation), Some(2));
        let replaced = models
            .replace_if_changed::<Weights>(settings(3))
            .await
            .unwrap();
        assert_eq!(replaced.map(|replaced| replaced.generation), Some(3));
        assert_eq!(version_of(&app).await, json!([3, 3, false]));
    }

    #[tokio::test(start_paused = true)]
    async fn generations_go_on_after_a_model_fails_and_recovers() {
        /// Loads first, fails the next two times, then loads again.
        struct Flaky;

        static LOADS: AtomicUsize = AtomicUsize::new(0);

        crate::testing::model_settings!(FlakyConfig = "flaky");

        impl Load for Flaky {
            type Config = FlakyConfig;

            async fn load(_: FlakyConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                match LOADS.fetch_add(1, Ordering::SeqCst) {
                    1 | 2 => Err(twite_core::Error::internal("the weights are gone")),
                    _ => Ok(Self),
                }
            }
        }

        let router = Router::new().model::<Flaky>();
        let models = router.models();
        let _app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_millis(10)).await;

        // The replacement and its rollback fail: the model is failed.
        models.replace::<Flaky>().await.unwrap_err();
        // Unchanged settings still load a failed model, as the next
        // instance, not the first one again.
        let recovered = models.reload_if_changed::<Flaky>(FlakyConfig {}).await;
        assert_eq!(
            recovered.unwrap().map(|swapped| swapped.generation),
            Some(2)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_admitted_on_a_failed_model_fails_though_it_recovers() {
        use crate::extract::FromRequestParts as _;
        use crate::model::{Accepted, Admission, MODEL_FAILED};
        use crate::task::task;

        /// Fails to load at first, then takes a second.
        struct Broken;

        static LOADS: AtomicUsize = AtomicUsize::new(0);

        crate::testing::model_settings!(BrokenConfig = "broken");

        impl Load for Broken {
            type Config = BrokenConfig;

            async fn load(_: BrokenConfig) -> Result<Self> {
                if LOADS.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(twite_core::Error::internal("the weights are gone"));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(Self)
            }
        }

        async fn uses(_: Model<Broken>) {}

        let router = Router::new().route("/uses", task(uses)).model::<Broken>();
        let models = router.models();
        let _app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let registry = models.registry.get().unwrap().upgrade().unwrap();

        // Admitted while it is failed, then it starts to recover.
        let Admission::Ready(instances) = registry.models_for("/uses").take() else {
            panic!("a failed model is not loading");
        };
        let recovering = tokio::spawn(async move { models.reload::<Broken>().await });
        tokio::time::sleep(Duration::from_millis(10)).await;

        let (mut parts, ()) = axum::http::Request::new(()).into_parts();
        parts.extensions.insert(registry);
        parts.extensions.insert(Accepted(instances));
        let extracted = tokio::time::timeout(
            Duration::from_millis(100),
            Model::<Broken>::from_request_parts(&mut parts, &()),
        )
        .await
        .expect("answered at once, not after the recovery");
        assert_eq!(extracted.unwrap_err().code(), MODEL_FAILED);
        recovering.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_waits_for_instances_still_retiring() {
        /// Keeps the instance it got, past its request, until released.
        async fn keep(model: Model<Weights>, State(gates): State<Arc<Gates>>) {
            tokio::spawn(async move {
                gates.release.notified().await;
                drop(model);
            });
        }

        let gates = Arc::new(Gates::default());
        let router = Router::new()
            .route("/version", version)
            .route("/keep", keep)
            .with_state(Arc::clone(&gates))
            .model::<Weights>()
            .limits(Limits::new().timeout(Duration::from_secs(5)));
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;

        // The first instance, kept across a reload, which retires it.
        let kept = send(&app, request(Method::POST, "/keep", None)).await;
        assert_eq!(kept.status, StatusCode::OK);
        models.reload_with::<Weights>(settings(2)).await.unwrap();

        // The replacement cannot free the first instance: it gives up, and
        // the second serves on.
        let error = models
            .replace_with::<Weights>(settings(3))
            .await
            .unwrap_err();
        assert_eq!(error.code(), MODEL_STILL_IN_USE);
        assert_eq!(version_of(&app).await, json!([2, 2, true]));

        gates.release.notify_one();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let replaced = models.replace_with::<Weights>(settings(3)).await.unwrap();
        assert_eq!(replaced.generation, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_stops_if_the_previous_instance_fails_to_be_freed() {
        /// Panics when its first instance is freed.
        struct Brittle;

        static DROPS: AtomicUsize = AtomicUsize::new(0);

        impl Drop for Brittle {
            fn drop(&mut self) {
                assert!(
                    DROPS.fetch_add(1, Ordering::SeqCst) != 0,
                    "the first instance does not free"
                );
            }
        }

        crate::testing::model_settings!(BrittleConfig = "brittle");

        impl Load for Brittle {
            type Config = BrittleConfig;

            async fn load(_: BrittleConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        let router = Router::new().model::<Brittle>().health(Probes::new());
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_millis(10)).await;

        let error = models.replace::<Brittle>().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Internal);
        assert_eq!(
            testing::get(&app, LIVEZ).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_model_is_loading_while_it_recovers() {
        let config = LoadedConfig::from_toml("[models.weights]\nfail = true").unwrap();
        let (router, _) = app();
        let router = router.config(&config).unwrap();
        let models = router.models();
        let app = axum::Router::from(router);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            testing::get(&app, LIVEZ).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );

        let recovering = tokio::spawn({
            let models = models.clone();
            async move { models.replace_with::<Weights>(settings(2)).await }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Halfway through its one-second load: alive, and loading.
        assert_eq!(testing::get(&app, LIVEZ).await.status, StatusCode::OK);
        let reply = send(&app, request(Method::POST, "/version", None)).await;
        assert_eq!(reply.body["code"], MODEL_LOADING);

        assert_eq!(recovering.await.unwrap().unwrap().generation, 1);
        assert_eq!(version_of(&app).await, json!([2, 1, false]));
    }

    // On the real clock: time does not move on its own while a blocking task
    // runs, as the destructor does.
    #[tokio::test]
    async fn a_replacement_gives_up_on_a_destructor_that_blocks() {
        use std::sync::Mutex;
        use std::sync::mpsc::{Receiver, channel};

        static RELEASE: Mutex<Option<Receiver<()>>> = Mutex::new(None);

        /// Its first instance frees once released.
        struct Stuck;

        impl Drop for Stuck {
            fn drop(&mut self) {
                let release = RELEASE.lock().unwrap().take();
                if let Some(release) = release {
                    let _ = release.recv();
                }
            }
        }

        crate::testing::model_settings!(StuckConfig = "stuck");

        impl Load for Stuck {
            type Config = StuckConfig;

            async fn load(_: StuckConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        let (release, waiting) = channel();
        *RELEASE.lock().unwrap() = Some(waiting);
        let router = Router::new()
            .model::<Stuck>()
            .health(Probes::new())
            .limits(Limits::new().timeout(Duration::from_millis(200)));
        let models = router.models();
        let app = axum::Router::from(router);
        while testing::get(&app, READYZ).await.status != StatusCode::OK {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let error = models.replace::<Stuck>().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Internal);
        assert_eq!(
            testing::get(&app, LIVEZ).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        release.send(()).unwrap();
    }
}
