//! Extractors whose rejection is an [`Error`].
//!
//! [`Json`], [`Path`] and [`Query`] work like axum's, but a request they
//! reject is answered with an [`Error`], in the same format as every other
//! error. [`Json`] is also a response.
//!
//! [`Model`] reaches a model in the application's state, held as a
//! [`ModelHandle`]; see [Models](#models). [`multipart::Multipart`] reads a
//! form with files.
//!
//! ```
//! use serde::Deserialize;
//! use twite_runtime::extract::{Json, Path};
//!
//! #[derive(Deserialize)]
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
//! ```
//!
//!
//! # Models
//!
//!
//! A model lives in the state as a [`ModelHandle`], so a handler reaches it
//! with [`Model`] instead of [`State`](axum::extract::State). The state can be
//! the handle itself, or, for several models or other data, a struct deriving
//! axum's `FromRef`:
//!
//! ```
//! use axum::extract::FromRef;
//! use twite_runtime::Router;
//! use twite_runtime::extract::{Model, ModelHandle};
//!
//! struct Embedder;
//! struct Reranker;
//!
//! #[derive(Clone, FromRef)]
//! struct App {
//!     embedder: ModelHandle<Embedder>,
//!     reranker: ModelHandle<Reranker>,
//! }
//!
//! async fn embed(embedder: Model<Embedder>) -> &'static str {
//!     let _: &Embedder = &embedder;
//!     "embedded"
//! }
//!
//! let app: Router = Router::new().route("/embed", embed).with_state(App {
//!     embedder: ModelHandle::new(Embedder),
//!     reranker: ModelHandle::new(Reranker),
//! });
//! ```
//!
//! A handler asking for a model the state does not hold does not compile:
//!
//! ```compile_fail,E0277
//! use twite_runtime::Router;
//! use twite_runtime::extract::{Model, ModelHandle};
//!
//! struct Embedder;
//! struct Reranker;
//!
//! async fn rerank(_: Model<Reranker>) {}
//!
//! let app: Router = Router::new()
//!     .route("/rerank", rerank)
//!     .with_state(ModelHandle::new(Embedder));
//! ```
//!
//! A handle is a [`Check`](twite_core::check::Check): give it to
//! [`Probes`](crate::health::Probes) for `/readyz` to wait for the model, and
//! for `/livez` to fail if it fails to load.
//!
//! A model can be loaded while the server starts, with
//! [`ModelHandle::load`] or [`ModelHandle::load_blocking`]: requests that need
//! it answer that it is loading until then, or that it failed.
//!
//! [`Error`]: twite_core::Error

mod model;

use aide::generate::GenContext;
use aide::openapi::{self as spec, Operation, StatusCode};
use axum::extract::{FromRequest, FromRequestParts};
use axum::http::HeaderValue;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use schemars::JsonSchema;
use serde::Serialize;
use twite_core::Error;

pub use self::model::{MODEL_FAILED, MODEL_LOADING, Model, ModelHandle};
use crate::openapi::{self, OperationInput, OperationOutput};

/// Implements the traits every extractor wrapper shares: `Deref`, `DerefMut`
/// and `From` the inner value.
macro_rules! wrapper {
    ($name:ident) => {
        impl<T> ::std::ops::Deref for $name<T> {
            type Target = T;

            fn deref(&self) -> &T {
                &self.0
            }
        }

        impl<T> ::std::ops::DerefMut for $name<T> {
            fn deref_mut(&mut self) -> &mut T {
                &mut self.0
            }
        }

        impl<T> From<T> for $name<T> {
            fn from(value: T) -> Self {
                Self(value)
            }
        }
    };
}

/// A JSON request body, or a JSON response.
///
/// As an extractor it needs `Content-Type: application/json`. A body that is
/// not valid JSON is an [`InvalidInput`](twite_core::ErrorKind::InvalidInput)
/// error, and one of the wrong shape an
/// [`Unprocessable`](twite_core::ErrorKind::Unprocessable) error naming the
/// field.
///
/// As a response, a value that fails to serialize is an
/// [`Internal`](twite_core::ErrorKind::Internal) error.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, FromRequest)]
#[from_request(via(axum::Json), rejection(Error))]
#[must_use]
pub struct Json<T>(pub T);

wrapper!(Json);

// After `wrapper!`, which it uses.
#[cfg(feature = "multipart")]
#[cfg_attr(docsrs, doc(cfg(feature = "multipart")))]
pub mod multipart;

impl<T: Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        match serde_json::to_vec(&self.0) {
            Ok(body) => (
                [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                body,
            )
                .into_response(),
            Err(error) => Error::internal(error).into_response(),
        }
    }
}

/// Path parameters, such as the `id` in `/users/{id}`.
///
/// Parameters that do not parse are an
/// [`InvalidInput`](twite_core::ErrorKind::InvalidInput) error.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, FromRequestParts)]
#[from_request(via(axum::extract::Path), rejection(Error))]
pub struct Path<T>(pub T);

wrapper!(Path);

/// The query string, such as `?page=2`.
///
/// A query that does not parse is an
/// [`InvalidInput`](twite_core::ErrorKind::InvalidInput) error.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(Error))]
pub struct Query<T>(pub T);

wrapper!(Query);

/// A JSON body of `T`'s schema; bodies that do not parse are documented as
/// errors.
impl<T: JsonSchema> OperationInput for Json<T> {
    fn operation_input(ctx: &mut GenContext, operation: &mut Operation) {
        <axum::Json<T> as OperationInput>::operation_input(ctx, operation);
    }

    fn inferred_early_responses(
        ctx: &mut GenContext,
        _: &mut Operation,
    ) -> Vec<(Option<StatusCode>, spec::Response)> {
        vec![
            (
                Some(StatusCode::Code(400)),
                openapi::error_response(ctx, "The body is not valid JSON."),
            ),
            (
                Some(StatusCode::Code(415)),
                openapi::error_response(ctx, "The body is not `application/json`."),
            ),
            (
                Some(StatusCode::Code(422)),
                openapi::error_response(ctx, "The body does not match its schema."),
            ),
        ]
    }
}

/// A `200 OK` JSON response of `T`'s schema.
impl<T: JsonSchema> OperationOutput for Json<T> {
    type Inner = T;

    fn operation_response(
        ctx: &mut GenContext,
        operation: &mut Operation,
    ) -> Option<spec::Response> {
        <axum::Json<T> as OperationOutput>::operation_response(ctx, operation)
    }

    fn inferred_responses(
        ctx: &mut GenContext,
        operation: &mut Operation,
    ) -> Vec<(Option<StatusCode>, spec::Response)> {
        Self::operation_response(ctx, operation)
            .map(|response| (Some(StatusCode::Code(200)), response))
            .into_iter()
            .collect()
    }
}

/// Path parameters, the properties of `T`'s schema.
impl<T: JsonSchema> OperationInput for Path<T> {
    fn operation_input(ctx: &mut GenContext, operation: &mut Operation) {
        let schema = ctx.schema.subschema_for::<T>();
        let resolved = ctx.resolve_schema(&schema).clone();
        if resolved.get("properties").is_some() {
            <axum::extract::Path<T> as OperationInput>::operation_input(ctx, operation);
            return;
        }
        // Other values have no names: the path names them when the document
        // is made. A tuple's are in order, and a list's or map's values all
        // have one schema.
        let schemas = if let Some(serde_json::Value::Array(items)) = resolved.get("prefixItems") {
            serde_json::Value::Array(items.clone())
        } else if let Some(each) = resolved
            .get("items")
            .or_else(|| resolved.get("additionalProperties"))
            .filter(|each| each.is_object())
        {
            serde_json::json!({"each": each})
        } else if resolved.get("type").is_some_and(|kind| kind == "object")
            || ["allOf", "anyOf", "oneOf"]
                .iter()
                .any(|keyword| resolved.get(*keyword).is_some())
        {
            // An object whose fields are not plain properties, such as a
            // flattened enum's: its values are documented as strings.
            return;
        } else {
            serde_json::json!([schema.to_value()])
        };
        operation
            .extensions
            .insert(openapi::PATH_SCHEMAS.to_owned(), schemas);
    }

    fn inferred_early_responses(
        ctx: &mut GenContext,
        _: &mut Operation,
    ) -> Vec<(Option<StatusCode>, spec::Response)> {
        vec![(
            Some(StatusCode::Code(400)),
            openapi::error_response(ctx, "A path parameter does not parse."),
        )]
    }
}

/// Query parameters, the properties of `T`'s schema.
impl<T: JsonSchema> OperationInput for Query<T> {
    fn operation_input(ctx: &mut GenContext, operation: &mut Operation) {
        <axum::extract::Query<T> as OperationInput>::operation_input(ctx, operation);
    }

    fn inferred_early_responses(
        ctx: &mut GenContext,
        _: &mut Operation,
    ) -> Vec<(Option<StatusCode>, spec::Response)> {
        vec![(
            Some(StatusCode::Code(400)),
            openapi::error_response(ctx, "The query does not parse."),
        )]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use axum::routing::{get, post};
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::{Json, Path, Query};
    use crate::testing;

    #[derive(Debug, Deserialize)]
    struct Texts {
        texts: Vec<String>,
    }

    #[derive(Debug, Deserialize)]
    struct Page {
        page: u32,
    }

    fn app() -> axum::Router {
        axum::Router::new()
            .route(
                "/count",
                post(|Json(body): Json<Texts>| async move { Json(body.texts.len()) }),
            )
            .route(
                "/users/{id}",
                get(|Path(id): Path<u32>| async move { Json(id) }),
            )
            .route(
                "/list",
                get(|Query(page): Query<Page>| async move { Json(page.page) }),
            )
    }

    #[tokio::test]
    async fn valid_requests_are_extracted() {
        let reply = testing::post(&app(), "/count", r#"{"texts": ["a", "b"]}"#).await;
        assert_eq!((reply.status, reply.body), (StatusCode::OK, json!(2)));
        let reply = testing::get(&app(), "/users/7").await;
        assert_eq!((reply.status, reply.body), (StatusCode::OK, json!(7)));
        let reply = testing::get(&app(), "/list?page=3").await;
        assert_eq!((reply.status, reply.body), (StatusCode::OK, json!(3)));
    }

    #[tokio::test]
    async fn rejections_are_twite_errors() {
        let reply = testing::post(&app(), "/count", "{not json").await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["kind"], "invalid_input");

        let reply = testing::post(&app(), "/count", r#"{"texts": ["a", 1]}"#).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(reply.body["kind"], "unprocessable");
        assert!(reply.body["message"].as_str().unwrap().contains("texts[1]"));

        let reply = testing::get(&app(), "/users/seven").await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["kind"], "invalid_input");

        let reply = testing::get(&app(), "/list?page=x").await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["kind"], "invalid_input");
    }

    #[tokio::test]
    async fn json_responses_that_fail_to_serialize_are_internal_errors() {
        // JSON object keys must be strings.
        let unserializable = HashMap::from([((1, 2), 3)]);
        let response = Json(unserializable).into_response();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["kind"], "internal");
    }
}
