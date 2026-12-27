//! The models an application registers, and [`Registry`], the ones it
//! started.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use serde::de::IgnoredAny;
use twite_config::{Config, ConfigError, LoadedConfig};
use twite_core::Error;
use twite_core::check::Check;

use super::{Load, Loaded, ModelHandle, ModelId, name};

/// A started model, as the registry holds it: a check, and its handle by
/// type.
trait Started: Check {
    fn as_any(&self) -> &dyn Any;

    /// Its instance now, or why there is none.
    fn take(&self) -> Taken;

    /// Waits until the model is not loading.
    fn ready(self: Arc<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// A model's instance now, or why there is none.
enum Taken {
    /// Not loading: an `Option<Loaded<M>>` of the model, `None` once it
    /// failed.
    Now(Box<dyn Any + Send + Sync>),
    /// Loading: the error for a new request.
    Loading(Error),
}

impl<M: Load> Started for ModelHandle<M> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn take(&self) -> Taken {
        match self.now() {
            Some(now) => Taken::Now(Box::new(now.ok())),
            None => Taken::Loading(super::handle::loading::<M>()),
        }
    }

    fn ready(self: Arc<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            let _ = ModelHandle::ready(&self).await;
        })
    }
}

/// The models a route uses, to take their instances together: what a task
/// runs on.
#[derive(Default)]
pub(crate) struct RouteModels(Vec<(TypeId, Arc<dyn Started>)>);

/// What taking a route's models gives.
pub(crate) enum Admission {
    /// The instance of each one, or that it failed.
    Ready(Instances),
    /// One is loading: the error for a new request, and what waits for it.
    Loading(Error, Pin<Box<dyn Future<Output = ()> + Send>>),
}

impl RouteModels {
    /// Their instances, unless one is loading: then none, rather than some
    /// held while waiting for the rest.
    pub(crate) fn take(&self) -> Admission {
        let mut instances = HashMap::new();
        for (id, model) in &self.0 {
            match model.take() {
                Taken::Now(now) => {
                    instances.insert(*id, now);
                }
                Taken::Loading(error) => {
                    return Admission::Loading(error, Arc::clone(model).ready());
                }
            }
        }
        Admission::Ready(Instances(Arc::new(instances)))
    }
}

/// The instances a task took when it started, by model, or that one had
/// failed: what its extractors give it.
#[derive(Clone, Default)]
pub(crate) struct Instances(Arc<HashMap<TypeId, Box<dyn Any + Send + Sync>>>);

impl Instances {
    /// The instance of `M`, or its error if it had failed; `None` if `M` was
    /// not taken.
    pub(crate) fn get<M: Load>(&self) -> Option<twite_core::Result<Loaded<M>>> {
        let now = self
            .0
            .get(&TypeId::of::<M>())?
            .downcast_ref::<Option<Loaded<M>>>()?;
        Some(now.clone().ok_or_else(super::handle::failed::<M>))
    }
}

impl fmt::Debug for Instances {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Instances")
            .field("count", &self.0.len())
            .finish()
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
    /// If its name is empty, has a character other than a lowercase ASCII
    /// letter, a digit or `_`, or has `__`, as environment variables,
    /// lowercased and split at `__`, would not reach it; or if the section
    /// of its settings is not `[models.<NAME>]`.
    pub(crate) fn of<M: Load>() -> Self {
        let section = <M::Config as Config>::SECTION;
        let model = name::<M>();
        assert!(
            !model.is_empty()
                && !model.contains("__")
                && model
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "the model name `{model}` is not a key of `[models]` that environment variables \
             reach: it must be one, of lowercase ASCII letters, digits and `_`, without `__`"
        );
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
) -> (Registry, Vec<Arc<dyn Check>>) {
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
        Registry {
            handles: Arc::new(handles),
            ..Registry::default()
        },
        checks,
    )
}

/// The models of an application, by type, and the batchers of its batch
/// endpoints, which it owns: dropping the application frees them.
///
/// Public, in a private module, as the hidden methods of batch functions take
/// it.
#[derive(Clone)]
pub struct Registry {
    handles: Arc<HashMap<TypeId, Arc<dyn Started>>>,
    /// The batchers, by endpoint, each a `Batcher` of its endpoint's types,
    /// in a cell of its own, which starts it without holding the map.
    batchers: Arc<Mutex<HashMap<usize, Batcher>>>,
    /// How long a replacement waits for the requests still running on an
    /// instance: the application's request timeout.
    drain: Duration,
    /// The models each route uses, by its path, without a trailing slash.
    routes: Arc<HashMap<String, Vec<TypeId>>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            handles: Arc::default(),
            batchers: Arc::default(),
            drain: crate::config::ServerConfig::DEFAULT_TIMEOUT,
            routes: Arc::default(),
        }
    }
}

/// An endpoint's batcher, once started.
type Batcher = Arc<OnceLock<Box<dyn Any + Send + Sync>>>;

/// A [`Registry`] that does not keep the application's models, nor its
/// batchers: what a batcher reads models through, as the registry owns it.
///
/// Public, in a private module, as the hidden methods of batch functions take
/// it.
#[derive(Clone)]
pub struct WeakRegistry {
    handles: Weak<HashMap<TypeId, Arc<dyn Started>>>,
    batchers: Weak<Mutex<HashMap<usize, Batcher>>>,
    drain: Duration,
    routes: Arc<HashMap<String, Vec<TypeId>>>,
}

impl WeakRegistry {
    /// The registry, while the application lives.
    pub(crate) fn upgrade(&self) -> Option<Registry> {
        Some(Registry {
            handles: self.handles.upgrade()?,
            batchers: self.batchers.upgrade()?,
            drain: self.drain,
            routes: Arc::clone(&self.routes),
        })
    }
}

impl fmt::Debug for WeakRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakRegistry")
            .field("live", &(self.handles.strong_count() > 0))
            .finish_non_exhaustive()
    }
}

impl Registry {
    /// The registry, draining instances within `drain`.
    pub(crate) fn drain_within(self, drain: Duration) -> Self {
        Self { drain, ..self }
    }

    /// The registry, knowing the models each task endpoint uses: `uses`,
    /// by path, which is its tasks' route, without a trailing `/`.
    pub(crate) fn with_routes<'a>(
        self,
        uses: impl IntoIterator<Item = (&'a str, ModelId)>,
    ) -> Self {
        let mut routes: HashMap<String, Vec<TypeId>> = HashMap::new();
        for (path, model) in uses {
            routes
                .entry(crate::task::normalize(path).to_owned())
                .or_default()
                .push(model.id);
        }
        Self {
            routes: Arc::new(routes),
            ..self
        }
    }

    /// The models the task endpoint at `path` uses: what a task submitted
    /// there runs on. Holds the models, not the registry.
    pub(crate) fn models_for(&self, path: &str) -> RouteModels {
        RouteModels(
            self.routes
                .get(crate::task::normalize(path))
                .into_iter()
                .flatten()
                .filter_map(|id| Some((*id, Arc::clone(self.handles.get(id)?))))
                .collect(),
        )
    }

    /// A registry that does not keep this one's models.
    pub(crate) fn downgrade(&self) -> WeakRegistry {
        WeakRegistry {
            handles: Arc::downgrade(&self.handles),
            batchers: Arc::downgrade(&self.batchers),
            drain: self.drain,
            routes: Arc::clone(&self.routes),
        }
    }

    /// The batcher of the endpoint `endpoint`, started with `start` on its
    /// first use in this application.
    ///
    /// # Panics
    ///
    /// If the endpoint's batcher is not a `B`.
    pub(crate) fn batcher<B: Clone + Send + Sync + 'static>(
        &self,
        endpoint: usize,
        start: impl FnOnce() -> B,
    ) -> B {
        let cell = Arc::clone(
            self.batchers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(endpoint)
                .or_default(),
        );
        cell.get_or_init(|| Box::new(start()))
            .downcast_ref::<B>()
            .expect("an endpoint's batcher has the endpoint's types")
            .clone()
    }

    /// How long a replacement waits for the requests on an instance.
    pub(crate) fn drain(&self) -> Duration {
        self.drain
    }

    /// The handle of model `M`, if registered.
    pub(crate) fn get<M: Load>(&self) -> Option<&ModelHandle<M>> {
        self.handles
            .get(&TypeId::of::<M>())?
            .as_any()
            .downcast_ref()
    }
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("count", &self.handles.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use twite_config::{Config, LoadedConfig};
    use twite_core::Result;

    use crate::Router;
    use crate::extract::Model;
    use crate::model::{Load, ModelConfig};

    /// A model whose settings reject unknown keys.
    struct Strict;

    #[derive(Clone, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictConfig {
        #[expect(dead_code, reason = "only whether it reads is tested")]
        text: Option<String>,
    }

    impl Config for StrictConfig {
        const SECTION: &str = "models.strict";
    }

    impl ModelConfig for StrictConfig {
        const NAME: &str = "strict";
    }

    impl Load for Strict {
        type Config = StrictConfig;

        async fn load(_: StrictConfig) -> Result<Self> {
            tokio::task::yield_now().await;
            Ok(Self)
        }
    }

    async fn strict(_: Model<Strict>) {}

    #[test]
    #[should_panic(expected = "models no `Router::model` registers: `/api/strict` uses `strict`")]
    fn an_endpoint_using_an_unregistered_model_fails_the_build() {
        let api = Router::new().route("/strict", strict);
        let _ = axum::Router::from(Router::new().nest("/api", api));
    }

    #[test]
    #[should_panic(expected = "a model named `strict` is already registered")]
    fn a_model_is_registered_once() {
        let _ = Router::<()>::new().model::<Strict>().model::<Strict>();
    }

    #[test]
    #[should_panic(expected = "in the settings of the model `strict`")]
    fn a_models_settings_must_read() {
        let config = LoadedConfig::from_toml("[models.strict]\ntxt = \"typo\"").unwrap();
        let router = Router::new().model::<Strict>().config(&config).unwrap();
        let _ = axum::Router::from(router);
    }

    #[test]
    #[should_panic(expected = "[models] names models that are not registered: [\"ehco\"]")]
    fn configured_models_must_be_registered() {
        let config = LoadedConfig::from_toml("[models.ehco]\ntext = \"typo\"").unwrap();
        let router = Router::new().model::<Strict>().config(&config).unwrap();
        let _ = axum::Router::from(router);
    }

    #[test]
    #[should_panic(expected = "registered models load on a tokio runtime")]
    fn models_load_on_a_tokio_runtime() {
        let _ = axum::Router::from(Router::new().model::<Strict>());
    }

    #[test]
    #[should_panic(expected = "are the section `elsewhere`, not `models.misplaced`")]
    fn a_models_settings_are_its_section() {
        #[derive(Clone, Deserialize)]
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
        #[derive(Clone, Deserialize)]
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

    #[test]
    #[should_panic(expected = "the model name `foo.bar` is not a key of `[models]`")]
    fn a_model_name_is_one_key() {
        #[derive(Clone, Deserialize)]
        struct DottedConfig {}

        impl Config for DottedConfig {
            const SECTION: &str = "models.foo.bar";
        }

        impl ModelConfig for DottedConfig {
            const NAME: &str = "foo.bar";
        }

        struct Dotted;

        impl Load for Dotted {
            type Config = DottedConfig;

            async fn load(_: DottedConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        let _ = Router::<()>::new().model::<Dotted>();
    }

    #[test]
    #[should_panic(expected = "the model name `Echo` is not a key of `[models]` that environment")]
    fn a_model_name_is_lowercase() {
        crate::testing::model_settings!(EchoConfig = "Echo");

        struct Echo;

        impl Load for Echo {
            type Config = EchoConfig;

            async fn load(_: EchoConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        let _ = Router::<()>::new().model::<Echo>();
    }

    #[test]
    #[should_panic(expected = "the model name `text-embedder` is not a key of `[models]`")]
    fn a_model_name_is_one_environment_variables_can_name() {
        crate::testing::model_settings!(EmbedderConfig = "text-embedder");

        struct Embedder;

        impl Load for Embedder {
            type Config = EmbedderConfig;

            async fn load(_: EmbedderConfig) -> Result<Self> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        let _ = Router::<()>::new().model::<Embedder>();
    }
}
