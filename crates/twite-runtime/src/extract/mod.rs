//! Extractors whose rejection is an [`Error`].
//!
//! [`Json`], [`Path`] and [`Query`] work like axum's, but a request they
//! reject is answered with an [`Error`], in the same format as every other
//! error. [`Json`] is also a response.
//!
//! [`Model`] reaches a model in the application's state, held as a
//! [`ModelHandle`]; see the [`model`] module. [`Multipart`] reads a form with
//! files; see the [`multipart`] module.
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
//! [`Error`]: twite_core::Error

pub mod model;

use axum::extract::{FromRequest, FromRequestParts};
use axum::http::HeaderValue;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use twite_core::Error;

pub use self::model::{Model, ModelHandle};
#[cfg(feature = "multipart")]
pub use self::multipart::Multipart;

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

/// Path parameters, such as the `id` in `/users/{id}`. Parameters that do not
/// parse are an [`InvalidInput`](twite_core::ErrorKind::InvalidInput) error.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, FromRequestParts)]
#[from_request(via(axum::extract::Path), rejection(Error))]
pub struct Path<T>(pub T);

wrapper!(Path);

/// The query string, such as `?page=2`. A query that does not parse is an
/// [`InvalidInput`](twite_core::ErrorKind::InvalidInput) error.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(Error))]
pub struct Query<T>(pub T);

wrapper!(Query);

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use axum::body::to_bytes;
    use axum::http::{Method, StatusCode};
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

    async fn call(method: Method, uri: &str, body: Option<&'static str>) -> (StatusCode, Value) {
        let reply = testing::send(&app(), testing::request(method, uri, body)).await;
        (reply.status, reply.body)
    }

    #[tokio::test]
    async fn valid_requests_are_extracted() {
        assert_eq!(
            call(Method::POST, "/count", Some(r#"{"texts": ["a", "b"]}"#)).await,
            (StatusCode::OK, json!(2)),
        );
        assert_eq!(
            call(Method::GET, "/users/7", None).await,
            (StatusCode::OK, json!(7))
        );
        assert_eq!(
            call(Method::GET, "/list?page=3", None).await,
            (StatusCode::OK, json!(3))
        );
    }

    #[tokio::test]
    async fn rejections_are_twite_errors() {
        let (status, body) = call(Method::POST, "/count", Some("{not json")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["kind"], "invalid_input");

        let (status, body) = call(Method::POST, "/count", Some(r#"{"texts": ["a", 1]}"#)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["kind"], "unprocessable");
        assert!(body["message"].as_str().unwrap().contains("texts[1]"));

        let (status, body) = call(Method::GET, "/users/seven", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["kind"], "invalid_input");

        let (status, body) = call(Method::GET, "/list?page=x", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["kind"], "invalid_input");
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
