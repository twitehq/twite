//! [`Models`]: the application's models, to reload without downtime.

use std::fmt;
use std::sync::{Arc, OnceLock};

use axum::http::request::Parts;
use schemars::JsonSchema;
use serde::Serialize;
use twite_core::{Error, ErrorKind, Result};

use super::{Load, ModelHandle, Registry, name};
use crate::extract::FromRequestParts;
use crate::sealed::{Sealed, Spec};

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
#[derive(Clone)]
pub struct Models {
    /// The application's registry, once it is built.
    registry: Arc<OnceLock<Registry>>,
}

impl Models {
    /// The models of an application, once it is built.
    pub(crate) fn pending() -> Self {
        Self {
            registry: Arc::default(),
        }
    }

    /// Sets the models of the built application.
    pub(crate) fn set(&self, registry: Registry) {
        // Set once: the application is built once.
        let _ = self.registry.set(registry);
    }

    /// Reloads the model `M` with its current settings, the ones of the
    /// latest load, such as to read weights that changed at the same path.
    ///
    /// # Errors
    ///
    /// As [`reload_with`](Self::reload_with).
    pub async fn reload<M: Load>(&self) -> Result<Reloaded> {
        self.handle::<M>()?.reload(None).await
    }

    /// Reloads the model `M` with `settings`, such as new weights.
    ///
    /// # Errors
    ///
    /// The reload's error, the previous instance still serving; a
    /// [`Conflict`](ErrorKind::Conflict) with the code
    /// [`MODEL_RELOADING`](super::MODEL_RELOADING) while `M` already
    /// reloads; an [`Unavailable`](ErrorKind::Unavailable) one while it
    /// first loads, or before the application is built; and a
    /// [`NotFound`](ErrorKind::NotFound) one if `M` is not registered.
    pub async fn reload_with<M: Load>(&self, settings: M::Config) -> Result<Reloaded> {
        self.handle::<M>()?.reload(Some(settings)).await
    }

    /// The handle of the model `M`, once the application is built.
    fn handle<M: Load>(&self) -> Result<ModelHandle<M>> {
        let registry = self.registry.get().ok_or_else(|| {
            Error::unavailable(
                "The application is not built yet, or these are the models of a router merged or \
                 nested into another: take them from the outermost one.",
            )
        })?;
        registry.get::<M>().cloned().ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("The model `{}` is not registered.", name::<M>()),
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
                    registry: Arc::new(OnceLock::from(registry.clone())),
                })
                .ok_or_else(|| Error::internal("the application's models are not set up")),
        )
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            crate::openapi::add_errors(
                ctx,
                operation,
                &[
                    (404, "The model is not registered."),
                    (409, "The model is already reloading."),
                ],
            );
        });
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
    /// How long loading and warming it up took, in seconds.
    pub seconds: f64,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::http::{Method, StatusCode};
    use serde::Deserialize;
    use serde_json::json;
    use tokio::sync::Notify;
    use twite_config::{Config, LoadedConfig};
    use twite_core::{ErrorKind, Result};

    use super::{Models, Reloaded};
    use crate::Router;
    use crate::extract::{Json, Model, State};
    use crate::health::{LIVEZ, Probes};
    use crate::model::{Load, MODEL_RELOADING, ModelConfig};
    use crate::testing::{self, request, send};

    /// A model that takes a second to load, and serves its version.
    struct Weights {
        version: u32,
        /// Whether [`Load::reload`] made it.
        reloaded: bool,
    }

    #[derive(Clone, Deserialize)]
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
}
