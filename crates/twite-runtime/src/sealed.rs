//! The supertraits that seal twite's extractor, reply and handler traits, and
//! [`Spec`], which their hidden `describe` methods write.

use aide::generate::GenContext;
use aide::openapi::Operation;

use crate::model::{Load, ModelId};

/// Implemented for twite's own types only, so the traits it bounds are
/// implemented for those only.
pub trait Sealed {}

/// [`Sealed`] for handlers, of the shape `T`: implemented for the functions
/// twite's `Handler` is.
pub trait SealedHandler<T> {}

/// What an endpoint's types tell about it: its OpenAPI operation, and the
/// models it uses. Each of twite's extractors and replies adds its part.
///
/// The router describes an endpoint twice: when it is added, for its models,
/// and when the document is made, for its operation.
pub struct Spec<'a> {
    operation: Option<(&'a mut GenContext, &'a mut Operation)>,
    models: Vec<ModelId>,
}

impl<'a> Spec<'a> {
    /// A spec collecting the models only.
    pub(crate) fn models() -> Self {
        Self {
            operation: None,
            models: Vec::new(),
        }
    }

    /// A spec writing `operation`.
    pub(crate) fn operation(ctx: &'a mut GenContext, operation: &'a mut Operation) -> Self {
        Self {
            operation: Some((ctx, operation)),
            models: Vec::new(),
        }
    }

    /// Changes the operation, if this spec writes one.
    pub(crate) fn document(&mut self, write: impl FnOnce(&mut GenContext, &mut Operation)) {
        if let Some((ctx, operation)) = &mut self.operation {
            write(ctx, operation);
        }
    }

    /// Notes that the endpoint uses the model `M`.
    pub(crate) fn uses<M: Load>(&mut self) {
        self.models.push(ModelId::of::<M>());
    }

    /// The models the endpoint uses.
    pub(crate) fn into_models(self) -> Vec<ModelId> {
        self.models
    }
}
