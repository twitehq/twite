//! Models: the [`Load`] contract, and the models an application registers.
//!
//! A model implements [`Load`]: its settings, how it loads, and how it warms
//! up. Its settings are a [`ModelConfig`], which names the model and its
//! section of the configuration, `[models.<name>]`.
//! [`Router::model`](crate::Router::model) registers it, and handlers reach
//! it with [`Model<M>`](crate::extract::Model):
//!
//! ```
//! use serde::Deserialize;
//! use twite_runtime::Router;
//! use twite_runtime::config::Config;
//! use twite_runtime::extract::{Json, Model};
//! use twite_runtime::model::{Load, ModelConfig};
//!
//! struct Embedder {
//!     dimensions: usize,
//! }
//!
//! /// `[models.embedder]`.
//! #[derive(Deserialize)]
//! struct EmbedderConfig {
//!     dimensions: Option<usize>,
//! }
//!
//! // What `#[derive(Config)]` with `#[config(model)]` writes.
//! impl Config for EmbedderConfig {
//!     const SECTION: &str = "models.embedder";
//! }
//!
//! impl ModelConfig for EmbedderConfig {
//!     const NAME: &str = "embedder";
//! }
//!
//! impl Load for Embedder {
//!     type Config = EmbedderConfig;
//!
//!     async fn load(config: EmbedderConfig) -> twite_core::Result<Self> {
//!         Ok(Self {
//!             dimensions: config.dimensions.unwrap_or(4),
//!         })
//!     }
//! }
//!
//! async fn embed(
//!     model: Model<Embedder>,
//!     Json(text): Json<String>,
//! ) -> Json<Vec<f32>> {
//!     Json(vec![text.len() as f32; model.dimensions])
//! }
//!
//! let app: Router = Router::new().route("/embed", embed).model::<Embedder>();
//! ```
//!
//! With the `macros` feature, the settings derive both traits:
//!
//! ```ignore
//! #[derive(Deserialize, Config)]
//! #[config(model)]                  // [models.embedder], named `embedder`
//! struct EmbedderConfig { .. }
//! ```
//!
//! A model without settings has an empty settings type, which still names
//! it.
//!
//! # Settings
//!
//! A model's settings are read from its section of the
//! [configuration](crate::Router::config), or are their default without one.
//! Building the application panics if a section does not read, or names no
//! registered model, before any model starts loading.
//!
//! # Loading
//!
//! Models load in the background when the application is built, then warm
//! up. Until then, requests that use one get an
//! [`Unavailable`](twite_core::ErrorKind::Unavailable) error with the code
//! [`MODEL_LOADING`]; if it failed, an
//! [`Internal`](twite_core::ErrorKind::Internal) error with the code
//! [`MODEL_FAILED`], and the cause is logged once. The
//! [health probes](crate::Router::health) watch every registered model.
//!
//! An endpoint using a model no [`Router::model`](crate::Router::model)
//! registers is a mistake building the application reports, by panicking,
//! before any request is served.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, OnceLock};

use futures_util::FutureExt as _;
use serde::de::IgnoredAny;
use twite_config::{Config, ConfigError, LoadedConfig};
use twite_core::check::{Check, CheckStatus};
use twite_core::{Error, ErrorKind, Result};

pub(crate) use self::registry::Models;

/// The code of errors for requests to a model that is still loading.
pub const MODEL_LOADING: &str = "model_loading";

/// The code of errors for requests to a model that failed to load.
pub const MODEL_FAILED: &str = "model_failed";

/// A model's settings: a [`Config`] that names the model.
///
/// Its section is `[models.<NAME>]`.
///
/// `#[derive(Config)]` with `#[config(model)]` implements both, naming the
/// model after the type: see the [module documentation](self).
pub trait ModelConfig: Config {
    /// The model's name: in its section, `[models.<NAME>]`, and in errors,
    /// logs and health probes.
    const NAME: &str;
}

/// How a model loads: the contract [`Router::model`](crate::Router::model)
/// registers.
///
/// See the [module documentation](self).
pub trait Load: Sized + Send + Sync + 'static {
    /// The model's settings, which name it.
    type Config: ModelConfig + Send + 'static;

    /// Loads the model as the application starts. Blocking work, such as
    /// reading the weights, goes on tokio's blocking threads.
    fn load(config: Self::Config) -> impl Future<Output = Result<Self>> + Send;

    /// Runs once after loading, before the model is ready, so the first slow
    /// inference is not a client's. Nothing unless implemented.
    fn warm_up(&self) -> impl Future<Output = Result<()>> + Send {
        std::future::ready(Ok(()))
    }
}

/// The name of the model `M`.
pub(crate) fn name<M: Load>() -> &'static str {
    <M::Config as ModelConfig>::NAME
}

/// A model, by type: what an endpoint uses, and an application registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ModelId {
    id: TypeId,
    pub(crate) name: &'static str,
}

impl ModelId {
    pub(crate) fn of<M: Load>() -> Self {
        Self {
            id: TypeId::of::<M>(),
            name: name::<M>(),
        }
    }
}

/// A registered model: loaded, loading, or failed. Clones share the model.
pub(crate) struct ModelHandle<M> {
    /// Empty while loading; then the model, or why it failed to load.
    model: Arc<OnceLock<Result<M>>>,
}

impl<M: Load> ModelHandle<M> {
    /// Starts loading and warming up the model, on a task of its own, and
    /// returns its handle, loading until then. A loader that fails, or
    /// panics, leaves the model failed.
    fn start(config: M::Config) -> Self {
        let handle = Self {
            model: Arc::default(),
        };
        let loading = handle.clone();
        tokio::spawn(async move {
            let loader = async move {
                let model = M::load(config).await?;
                model.warm_up().await?;
                Ok(model)
            };
            loading.finish(AssertUnwindSafe(loader).catch_unwind().await);
        });
        handle
    }

    /// The model, once loaded.
    pub(crate) fn get(&self) -> Option<&M> {
        self.model.get().and_then(|model| model.as_ref().ok())
    }

    fn status(&self) -> CheckStatus {
        match self.model.get() {
            None => CheckStatus::Starting,
            Some(Ok(_)) => CheckStatus::Up,
            Some(Err(_)) => CheckStatus::Failed,
        }
    }

    /// The handle, or the error for requests while the model is not loaded.
    pub(crate) fn loaded(&self) -> Result<Self> {
        match self.status() {
            CheckStatus::Up => Ok(self.clone()),
            CheckStatus::Starting => Err(Error::unavailable(format!(
                "The model `{}` is still loading.",
                name::<M>()
            ))
            .with_code(MODEL_LOADING)),
            CheckStatus::Failed => Err(Error::new(
                ErrorKind::Internal,
                format!("The model `{}` failed to load.", name::<M>()),
            )
            .with_code(MODEL_FAILED)),
        }
    }

    /// Stores how loading went, and logs it.
    fn finish(&self, outcome: std::thread::Result<Result<M>>) {
        let outcome = outcome.unwrap_or_else(|panic| Err(Error::from_panic(&*panic)));
        match &outcome {
            Ok(_) => tracing::info!(model = name::<M>(), "model loaded"),
            Err(error) => tracing::error!(
                model = name::<M>(),
                error = error as &dyn std::error::Error,
                "model failed to load"
            ),
        }
        // Only the loader sets the slot, once.
        let _ = self.model.set(outcome);
    }
}

impl<M> Clone for ModelHandle<M> {
    fn clone(&self) -> Self {
        Self {
            model: Arc::clone(&self.model),
        }
    }
}

/// A model is up once it is loaded and warmed up, and failed if either
/// failed. Its name is the model's.
impl<M: Load> Check for ModelHandle<M> {
    fn name(&self) -> &str {
        name::<M>()
    }

    fn status(&self) -> CheckStatus {
        Self::status(self)
    }
}

/// A started model, as the registry holds it: a check, and its handle by
/// type.
trait Started: Check {
    fn as_any(&self) -> &dyn Any;
}

impl<M: Load> Started for ModelHandle<M> {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

mod registry {
    //! [`Models`], which the hidden methods of batch functions take, so it is
    //! public in a private module.

    use std::any::TypeId;
    use std::collections::HashMap;
    use std::fmt;
    use std::sync::Arc;

    use super::{Load, ModelHandle, Started};

    /// The models of an application, by type.
    #[derive(Clone, Default)]
    pub struct Models {
        pub(super) handles: Arc<HashMap<TypeId, Arc<dyn Started>>>,
    }

    impl Models {
        /// The handle of model `M`, if registered.
        pub(crate) fn get<M: Load>(&self) -> Option<&ModelHandle<M>> {
            self.handles
                .get(&TypeId::of::<M>())?
                .as_any()
                .downcast_ref()
        }
    }

    impl fmt::Debug for Models {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Models")
                .field("count", &self.handles.len())
                .finish()
        }
    }
}

/// A model the application registers, to start when it is built.
#[derive(Clone, Copy)]
pub(crate) struct Registration {
    pub(crate) model: ModelId,
    /// Reads the model's settings, and returns what starts it with them.
    prepare: fn(&LoadedConfig) -> Result<Prepared, ConfigError>,
}

/// A model with its settings read, ready to start.
type Prepared = Box<dyn FnOnce() -> Arc<dyn Started> + Send>;

impl Registration {
    /// The registration of `M`.
    ///
    /// # Panics
    ///
    /// If the section of its settings is not `[models.<NAME>]`.
    pub(crate) fn of<M: Load>() -> Self {
        let section = <M::Config as Config>::SECTION;
        assert!(
            section.strip_prefix("models.") == Some(name::<M>()),
            "the settings of the model `{}` are the section `{section}`, not `models.{}`: derive \
             them with `#[config(model)]`",
            name::<M>(),
            name::<M>()
        );
        Self {
            model: ModelId::of::<M>(),
            prepare: prepare::<M>,
        }
    }
}

impl fmt::Debug for Registration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Registration")
            .field(&self.model.name)
            .finish()
    }
}

/// Reads `M`'s settings, from `[models.<NAME>]`.
fn prepare<M: Load>(config: &LoadedConfig) -> Result<Prepared, ConfigError> {
    let settings: M::Config = config.get()?;
    Ok(Box::new(move || {
        Arc::new(ModelHandle::<M>::start(settings)) as Arc<dyn Started>
    }))
}

/// Reads every registered model's settings, then starts them all, returning
/// their registry and the checks the probes watch.
///
/// # Panics
///
/// If a model's section does not read, or `[models]` names a model that is
/// not registered; and outside a tokio runtime.
pub(crate) fn start_all(
    registrations: &[Registration],
    config: &LoadedConfig,
) -> (Models, Vec<Arc<dyn Check>>) {
    #[expect(
        clippy::zero_sized_map_values,
        reason = "only the sections' names are read"
    )]
    let sections: BTreeMap<String, IgnoredAny> = config
        .section("models")
        .unwrap_or_else(|error| panic!("{error}"));
    let unknown: Vec<&str> = sections
        .keys()
        .map(String::as_str)
        .filter(|name| {
            !registrations
                .iter()
                .any(|registered| registered.model.name == *name)
        })
        .collect();
    assert!(
        unknown.is_empty(),
        "invalid configuration: [models] names models that are not registered: {unknown:?}"
    );
    let prepared: Vec<(ModelId, Prepared)> = registrations
        .iter()
        .map(|registration| {
            let prepared = (registration.prepare)(config).unwrap_or_else(|error| {
                panic!(
                    "{error}, in the settings of the model `{}`",
                    registration.model.name
                )
            });
            (registration.model, prepared)
        })
        .collect();
    assert!(
        prepared.is_empty() || tokio::runtime::Handle::try_current().is_ok(),
        "registered models load on a tokio runtime: convert the router into an axum router \
         inside one"
    );

    let mut handles = HashMap::new();
    let mut checks = Vec::new();
    for (model, start) in prepared {
        let started = start();
        checks.push(Arc::clone(&started) as Arc<dyn Check>);
        handles.insert(model.id, started);
    }
    (
        Models {
            handles: Arc::new(handles),
        },
        checks,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use axum::http::{Method, StatusCode};
    use serde::Deserialize;
    use twite_config::{Config, LoadedConfig};
    use twite_core::{Error, Result};

    use super::{Load, MODEL_FAILED, MODEL_LOADING, ModelConfig};
    use crate::Router;
    use crate::extract::{Model, Text};
    use crate::health::{LIVEZ, NOT_LIVE, NOT_READY, Probes, READYZ};
    use crate::testing::{request, send};

    /// A model that takes a second to load, and another to warm up.
    struct Echo {
        text: String,
        warm: AtomicBool,
    }

    /// `[models.echo]`.
    #[derive(Deserialize)]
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
    #[should_panic(expected = "models no `Router::model` registers: `/api/broken` uses `broken`")]
    fn an_endpoint_using_an_unregistered_model_fails_the_build() {
        let api = Router::new().route("/broken", broken);
        let _ = axum::Router::from(Router::new().nest("/api", api));
    }

    #[test]
    #[should_panic(expected = "a model named `echo` is already registered")]
    fn a_model_is_registered_once() {
        let _ = Router::<()>::new().model::<Echo>().model::<Echo>();
    }

    #[test]
    #[should_panic(expected = "in the settings of the model `echo`")]
    fn a_models_settings_must_read() {
        let config = LoadedConfig::from_toml("[models.echo]\ntxt = \"typo\"").unwrap();
        let router = Router::new().model::<Echo>().config(&config).unwrap();
        let _ = axum::Router::from(router);
    }

    #[test]
    #[should_panic(expected = "[models] names models that are not registered: [\"ehco\"]")]
    fn configured_models_must_be_registered() {
        let config = LoadedConfig::from_toml("[models.ehco]\ntext = \"typo\"").unwrap();
        let router = Router::new().model::<Echo>().config(&config).unwrap();
        let _ = axum::Router::from(router);
    }

    #[test]
    #[should_panic(expected = "registered models load on a tokio runtime")]
    fn models_load_on_a_tokio_runtime() {
        let _ = axum::Router::from(Router::new().model::<Echo>());
    }

    #[test]
    #[should_panic(expected = "are the section `elsewhere`, not `models.misplaced`")]
    fn a_models_settings_are_its_section() {
        #[derive(Deserialize)]
        struct MisplacedConfig {}

        impl Config for MisplacedConfig {
            const SECTION: &str = "elsewhere";
        }

        impl ModelConfig for MisplacedConfig {
            const NAME: &str = "misplaced";
        }

        struct Misplaced;

        impl Load for Misplaced {
            type Config = MisplacedConfig;

            async fn load(_: MisplacedConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        let _ = Router::<()>::new().model::<Misplaced>();
    }

    #[test]
    #[should_panic(expected = "missing field `weights`")]
    fn a_required_setting_fails_the_build() {
        #[derive(Deserialize)]
        struct WeightedConfig {
            #[expect(dead_code, reason = "only its absence is tested")]
            weights: String,
        }

        impl Config for WeightedConfig {
            const SECTION: &str = "models.weighted";
        }

        impl ModelConfig for WeightedConfig {
            const NAME: &str = "weighted";
        }

        struct Weighted;

        impl Load for Weighted {
            type Config = WeightedConfig;

            async fn load(_: WeightedConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        let _ = axum::Router::from(Router::new().model::<Weighted>());
    }
}
