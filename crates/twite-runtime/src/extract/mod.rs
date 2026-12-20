//! What endpoints take: twite's extractors.
//!
//! An endpoint's arguments are a closed set of extractors, which twite
//! documents in the [OpenAPI document](crate::openapi) and whose rejections
//! are [`Error`]s, in the same format as every other error:
//!
//! | Kind | Extractors |
//! |---|---|
//! | The body, the last argument | [`Json`], [`Text`], [`Binary`]; with the `multipart` feature, [`Multipart`](multipart::Multipart), [`File`](multipart::File) and [`TempFile`](multipart::TempFile) |
//! | The path and query | [`Path`], [`Query`] |
//! | The application | [`State`], [`Model`], [`Tasks`](crate::task::Tasks) |
//! | A layer's | [`Local`]: a value a tower layer put in the request's extensions |
//!
//! ```
//! use serde::Deserialize;
//! use twite_runtime::Router;
//! use twite_runtime::extract::{Json, Path};
//!
//! #[derive(Deserialize, schemars::JsonSchema)]
//! struct Rename {
//!     name: String,
//! }
//!
//! async fn rename(
//!     Path(id): Path<u32>,
//!     Json(body): Json<Rename>,
//! ) -> Json<String> {
//!     Json(format!("{id} is now {}", body.name))
//! }
//!
//! let app: Router = Router::new().route("/users/{id}/rename", rename);
//! ```
//!
//! Anything else a handler needs, such as the caller an authentication layer
//! resolved, comes from a tower layer through [`Local`]; and anything an
//! endpoint cannot be, such as a `GET` route or a websocket, is a plain axum
//! route, [merged](crate::Router::merge) in.
//!
//! [`FromRequestParts`] and [`FromRequest`] are sealed: they are implemented
//! for these types only.
//!
//! # Models
//!
//! A handler reaches a model the application
//! [registers](crate::Router::model) with [`Model`]; see
//! [models](crate::model).
//!
//! [`Error`]: twite_core::Error

use axum::extract::Request;
use axum::http::request::Parts;
use twite_core::Result;

pub use self::body::{Binary, Json, Text};
pub use self::model::Model;
pub use self::parts::{Local, Path, Query, State};
use crate::sealed::{Sealed, Spec};

// First: the modules after it use its macro.
#[macro_use]
mod macros;
mod body;
pub(crate) mod media;
mod model;
mod parts;

#[cfg(feature = "multipart")]
#[cfg_attr(docsrs, doc(cfg(feature = "multipart")))]
pub mod multipart;

/// An extractor that reads the request's head, not its body.
///
/// Its path, query, headers and extensions, and the application's state.
///
/// Sealed: implemented for twite's extractors only. See the [module
/// documentation](self).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not one of twite's extractors",
    note = "an endpoint takes twite's extractors: `Path`, `Query`, `State`, `Model`, `Tasks`, \
            `Local`, and a body last; a value of a layer's comes through `Local`"
)]
pub trait FromRequestParts<S>: Sized + Send + Sealed {
    /// Extracts it, or rejects the request.
    #[doc(hidden)]
    fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> impl Future<Output = Result<Self>> + Send;

    /// Adds its part to the endpoint's spec: what it reads, how it rejects
    /// requests, and the model it uses.
    #[doc(hidden)]
    fn describe(spec: &mut Spec<'_>) {
        let _ = spec;
    }
}

/// An extractor that reads the request's body; an endpoint's last argument.
///
/// Sealed: implemented for twite's bodies, and for every
/// [`FromRequestParts`], which may come last too. See the [module
/// documentation](self).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not one of twite's extractors",
    note = "an endpoint's last argument reads the body: `Json`, `Text`, `Binary`, or a form \
            or file with the `multipart` feature"
)]
pub trait FromRequest<S, M = ViaRequest>: Sized + Send + Sealed {
    /// Extracts it, or rejects the request.
    #[doc(hidden)]
    fn from_request(request: Request, state: &S) -> impl Future<Output = Result<Self>> + Send;

    /// Adds its part to the endpoint's spec: what it reads, how it rejects
    /// requests, and the model it uses.
    #[doc(hidden)]
    fn describe(spec: &mut Spec<'_>) {
        let _ = spec;
    }
}

/// The [`FromRequest`] marker of an extractor that reads the body.
#[doc(hidden)]
#[derive(Debug)]
pub enum ViaRequest {}

/// The [`FromRequest`] marker of a [`FromRequestParts`] extractor, which may
/// be an endpoint's last argument too.
#[doc(hidden)]
#[derive(Debug)]
pub enum ViaParts {}

impl<S, T> FromRequest<S, ViaParts> for T
where
    T: FromRequestParts<S>,
    S: Send + Sync,
{
    async fn from_request(request: Request, state: &S) -> Result<Self> {
        let (mut parts, _) = request.into_parts();
        T::from_request_parts(&mut parts, state).await
    }

    fn describe(spec: &mut Spec<'_>) {
        T::describe(spec);
    }
}
