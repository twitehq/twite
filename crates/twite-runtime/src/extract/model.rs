//! [`Model`]: a registered model, in a handler.

use std::fmt;
use std::ops::Deref;

use axum::http::request::Parts;
use futures_util::future::Either;
use twite_core::{Error, Result};

use super::FromRequestParts;
use crate::model::{Accepted, Load, Loaded, ModelHandle, Registry};
use crate::sealed::{Sealed, Spec};

/// A model the application registered, once it is loaded.
///
/// It is registered with [`Router::model`](crate::Router::model), and
/// dereferences to `M`.
///
/// While the model is still loading, the request gets an
/// [`Unavailable`](twite_core::ErrorKind::Unavailable) error with the code
/// [`MODEL_LOADING`](crate::model::MODEL_LOADING); once it failed to load,
/// an [`Internal`](twite_core::ErrorKind::Internal) error with the code
/// [`MODEL_FAILED`](crate::model::MODEL_FAILED). A [task](crate::task),
/// already accepted, gets the instance it started with. See
/// [models](crate::model).
///
/// It keeps the instance it was given for the whole request: a
/// [reload](crate::model::Models::reload) in the meantime serves the next
/// requests, and this one finishes on the instance it started with.
pub struct Model<M>(Loaded<M>);

impl<M: Load> Model<M> {
    /// The model from the application's registry, if registered and loaded.
    pub(crate) fn from_registry(registry: Option<&Registry>) -> Result<Self> {
        handle::<M>(registry)?.loaded().map(Self)
    }

    /// The model as the instance `loaded`.
    pub(crate) fn of(loaded: Loaded<M>) -> Self {
        Self(loaded)
    }

    /// The model from the application's registry now, or its error once it
    /// failed; `None` while it loads.
    pub(crate) fn now(registry: Option<&Registry>) -> Option<Result<Self>> {
        match handle::<M>(registry) {
            Ok(handle) => handle.now().map(|now| now.map(Self)),
            Err(error) => Some(Err(error)),
        }
    }

    /// The model from the application's registry, once it is not loading:
    /// for work already accepted. Holds the model, not the registry, while
    /// it waits.
    pub(crate) fn when_ready(
        registry: Option<&Registry>,
    ) -> impl Future<Output = Result<Self>> + Send + use<M> {
        let handle = handle::<M>(registry).cloned();
        async move { handle?.ready().await.map(Self) }
    }
}

/// The handle of `M` in the application's registry.
fn handle<M: Load>(registry: Option<&Registry>) -> Result<&ModelHandle<M>> {
    registry.and_then(Registry::get::<M>).ok_or_else(|| {
        // Building the application checks that every endpoint's model is
        // registered, so this is a model outside of it.
        Error::internal(format!(
            "The model `{}` is not registered with `Router::model`.",
            crate::model::name::<M>()
        ))
    })
}

impl<M> Model<M> {
    /// Which instance of the model this is: 1 for the first, and one more for
    /// each [reload](crate::model::Models::reload).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.0.generation
    }
}

impl<M: Load> Deref for Model<M> {
    type Target = M;

    fn deref(&self) -> &M {
        &self.0.model.model
    }
}

impl<M> Clone for Model<M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<M: Load> fmt::Debug for Model<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Model")
            .field(&crate::model::name::<M>())
            .finish()
    }
}

impl<M> Sealed for Model<M> {}

/// The model, while loaded: a `503` while it is still loading, which every
/// endpoint documents, and a `500` if it failed to load. A task gets the
/// instance it started with.
impl<M, S> FromRequestParts<S> for Model<M>
where
    M: Load,
    S: Send + Sync,
{
    fn from_request_parts(parts: &mut Parts, _: &S) -> impl Future<Output = Result<Self>> + Send {
        let registry = parts.extensions.get::<Registry>();
        match parts.extensions.get::<Accepted>() {
            // The instance the task started with, or the error of the model
            // that had failed then, even if it recovers meanwhile.
            Some(Accepted(instances)) => match instances.get::<M>() {
                Some(now) => Either::Right(std::future::ready(now.map(Self))),
                None => Either::Left(Self::when_ready(registry)),
            },
            None => Either::Right(std::future::ready(Self::from_registry(registry))),
        }
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            crate::openapi::add_errors(ctx, operation, &[(500, "The model failed to load.")]);
        });
        spec.uses::<M>();
    }
}
