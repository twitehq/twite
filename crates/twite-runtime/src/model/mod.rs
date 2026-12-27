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
//! #[derive(Clone, Deserialize)]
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
//! #[derive(Clone, Deserialize, Config)]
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
//! Work already accepted waits for a model that loads instead: a
//! [task](crate::task) queued, or recovered when the application starts,
//! stays pending, without a slot, until the models its route uses loaded,
//! then runs on the instances it took, in a batch too, its time starting
//! then, or fails at once if one had failed; a request already in a
//! [batch](crate::batch) waits within its own time, and a batch no caller
//! waits for any more does not run. A new request is refused, as
//! is a new task or a retry at a route using the model.
//!
//! # Reloading
//!
//! [`Models`] swaps a model's weights without downtime: the new instance
//! loads with [`Load::reload`] and warms up while the current one serves,
//! requests already running finish on theirs, and a failed reload keeps the
//! current one serving.
//! [`Model::generation`](crate::extract::Model::generation) tells the instances
//! apart.
//!
//! Where memory does not hold two instances,
//! [`Models::replace`] drains the current one, frees it, then loads the next,
//! answering new requests `503` meanwhile, while accepted work waits.
//! [`Models::reload_if_changed`] and [`Models::replace_if_changed`] swap only
//! when the settings changed, such as on `SIGHUP`, which the application
//! handles: twite does not.
//!
//! An endpoint using a model no [`Router::model`](crate::Router::model)
//! registers is a mistake building the application reports, by panicking,
//! before any request is served.

use std::any::TypeId;

use twite_config::Config;
use twite_core::Result;

/// The code of errors for requests to a model that is still loading.
pub const MODEL_LOADING: &str = "model_loading";

/// The code of errors for requests to a model that failed to load.
pub const MODEL_FAILED: &str = "model_failed";

/// The code of errors for reloading a model that is already reloading.
pub const MODEL_RELOADING: &str = "model_reloading";

/// The code of errors for swapping a model before an instance is free.
///
/// A replacement's current instance still had requests running after the
/// request timeout, or an instance swapped out or rejected earlier was still
/// being freed. The current instance serves on.
pub const MODEL_STILL_IN_USE: &str = "model_still_in_use";

/// The code of errors for replacing a model, or recovering it, after an
/// earlier instance's destructor panicked.
///
/// Its memory may not be free for another: reloads that load next to the
/// current instance still swap.
pub const MODEL_NOT_FREED: &str = "model_not_freed";

mod handle;
mod models;
mod registry;

pub(crate) use self::handle::{Loaded, ModelHandle, Swap};
pub use self::models::{Models, Reloaded};
pub(crate) use self::registry::{
    Admission, Instances, Registration, Registry, RouteModels, WeakRegistry, start_all,
};

/// The extension of a request for work already accepted, such as a task's,
/// with the instances it took when it started, or the failure of one that
/// had failed: the models it uses are those, or waited for while they load,
/// not refused, as a new request's are.
#[derive(Debug, Clone, Default)]
pub(crate) struct Accepted(pub(crate) Instances);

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
    /// The model's settings, which name it. A reload without new settings
    /// repeats a copy of the current ones.
    type Config: ModelConfig + Clone + Send + Sync + 'static;

    /// Loads the model as the application starts. Blocking work, such as
    /// reading the weights, goes on tokio's blocking threads.
    fn load(config: Self::Config) -> impl Future<Output = Result<Self>> + Send;

    /// Runs after each load and reload, before the instance serves, so the
    /// first slow inference is not a client's. Nothing unless implemented.
    fn warm_up(&self) -> impl Future<Output = Result<()>> + Send {
        std::future::ready(Ok(()))
    }

    /// Loads an instance to replace this one, which keeps serving meanwhile:
    /// see [`Models`]. A full [`load`](Self::load) unless implemented;
    /// implement it to reuse what has not changed, such as a tokenizer, or a
    /// base model under new adapter weights.
    fn reload(&self, config: Self::Config) -> impl Future<Output = Result<Self>> + Send {
        Self::load(config)
    }
}

/// The name of the model `M`.
pub(crate) fn name<M: Load>() -> &'static str {
    <M::Config as ModelConfig>::NAME
}

/// A model, by type: what an endpoint uses, and an application registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ModelId {
    pub(super) id: TypeId,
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
