//! The bodies an endpoint reads and answers with: [`Json`], [`Text`] and
//! [`Binary`].

use std::fmt;

use axum::body::Bytes;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse as _, Response};
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use twite_core::{Error, Result};

use super::FromRequest;
use super::media::{check_content_type, content_type};
use crate::openapi;
use crate::response::IntoResponse;
use crate::sealed::{Sealed, Spec};

/// A JSON body, read from a request or answered.
///
/// As an extractor it needs `Content-Type: application/json`. A body that is
/// not valid JSON is an [`InvalidInput`](twite_core::ErrorKind::InvalidInput)
/// error, and one of the wrong shape an
/// [`Unprocessable`](twite_core::ErrorKind::Unprocessable) error naming the
/// field. As a reply, a value that fails to serialize is an
/// [`Internal`](twite_core::ErrorKind::Internal) error.
///
/// `T`'s schema is the body's in the [OpenAPI document](crate::openapi): it
/// derives [`schemars::JsonSchema`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[must_use]
pub struct Json<T>(pub T);

wrapper!(Json);

impl<T> Sealed for Json<T> {}

impl<T, S> FromRequest<S> for Json<T>
where
    T: DeserializeOwned + JsonSchema + Send,
    S: Send + Sync,
{
    async fn from_request(request: Request, state: &S) -> Result<Self> {
        let axum::Json(value) =
            <axum::Json<T> as axum::extract::FromRequest<S>>::from_request(request, state).await?;
        Ok(Self(value))
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            let schema = ctx.schema.subschema_for::<T>();
            openapi::set_body(ctx, operation, "application/json", schema);
            openapi::add_errors(
                ctx,
                operation,
                &[
                    (400, "The body is not valid JSON."),
                    (415, "The body is not `application/json`."),
                    (422, "The body does not match its schema."),
                ],
            );
        });
    }
}

impl<T> IntoResponse for Json<T>
where
    T: Serialize + JsonSchema + Send,
{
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

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            let schema = ctx.schema.subschema_for::<T>();
            let response = openapi::content_response(schema, "application/json", "The result.");
            openapi::set_ok(operation, response);
        });
    }
}

/// A text body, read or answered as `text/plain`.
///
/// As an extractor, a body that is not UTF-8 is an
/// [`InvalidInput`](twite_core::ErrorKind::InvalidInput) error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
#[must_use]
pub struct Text(pub String);

impl Text {
    /// The text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The text, owned.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self(text)
    }
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self(text.to_owned())
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Sealed for Text {}

impl<S> FromRequest<S> for Text
where
    S: Send + Sync,
{
    async fn from_request(request: Request, state: &S) -> Result<Self> {
        let bytes = <Bytes as axum::extract::FromRequest<S>>::from_request(request, state).await?;
        String::from_utf8(bytes.into())
            .map(Self)
            .map_err(|error| Error::invalid_input("The body is not UTF-8 text.").with_source(error))
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            let schema = schemars::json_schema!({"type": "string"});
            openapi::set_body(ctx, operation, "text/plain", schema);
            openapi::add_errors(ctx, operation, &[(400, "The body is not UTF-8 text.")]);
        });
    }
}

impl IntoResponse for Text {
    fn into_response(self) -> Response {
        (
            [(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )],
            self.0,
        )
            .into_response()
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|_, operation| {
            let schema = schemars::json_schema!({"type": "string"});
            let response = openapi::content_response(schema, "text/plain", "The result, as text.");
            openapi::set_ok(operation, response);
        });
    }
}

/// A body of any content type, such as audio or an image.
///
/// It is read or answered whole.
///
/// ```
/// use twite_runtime::extract::Binary;
///
/// async fn speak() -> Binary {
///     Binary::new("audio/wav", vec![0_u8; 44])
/// }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[must_use]
pub struct Binary {
    content_type: Option<String>,
    body: Bytes,
}

impl Binary {
    /// A body of `content_type`, such as `audio/wav`.
    pub fn new(content_type: impl Into<String>, body: impl Into<Bytes>) -> Self {
        Self {
            content_type: Some(content_type.into()),
            body: body.into(),
        }
    }

    /// The body's content type, if it has one.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    /// The body.
    #[must_use]
    pub fn body(&self) -> &Bytes {
        &self.body
    }

    /// The body, owned.
    #[must_use]
    pub fn into_body(self) -> Bytes {
        self.body
    }

    /// Checks the body's content type against patterns such as `audio/*`.
    ///
    /// # Errors
    ///
    /// An [`UnsupportedMediaType`](twite_core::ErrorKind::UnsupportedMediaType)
    /// error if it matches none, or there is none.
    pub fn require_content_type(&self, accepted: &[&str]) -> Result<()> {
        check_content_type("The body", self.content_type(), accepted)
    }
}

impl Sealed for Binary {}

impl<S> FromRequest<S> for Binary
where
    S: Send + Sync,
{
    async fn from_request(request: Request, state: &S) -> Result<Self> {
        let content_type = content_type(request.headers()).map(str::to_owned);
        let body = <Bytes as axum::extract::FromRequest<S>>::from_request(request, state).await?;
        Ok(Self { content_type, body })
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            openapi::set_body(ctx, operation, "*/*", openapi::binary());
            openapi::add_errors(ctx, operation, &[(400, "The body could not be read.")]);
        });
    }
}

impl IntoResponse for Binary {
    fn into_response(self) -> Response {
        let content_type = self
            .content_type
            .as_deref()
            .unwrap_or("application/octet-stream");
        match HeaderValue::from_str(content_type) {
            Ok(value) => ([(CONTENT_TYPE, value)], self.body).into_response(),
            Err(error) => Error::internal(error).into_response(),
        }
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|_, operation| {
            let response = openapi::content_response(
                openapi::binary(),
                "*/*",
                "The result, of the content type its `Content-Type` header names.",
            );
            openapi::set_ok(operation, response);
        });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use axum::http::header::CONTENT_TYPE;
    use serde::Deserialize;
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use super::{Binary, Json, Text};
    use crate::Router;
    use crate::response::IntoResponse as _;
    use crate::testing::{self, post_body};

    #[derive(Debug, Deserialize, schemars::JsonSchema)]
    struct Texts {
        texts: Vec<String>,
    }

    async fn count(Json(body): Json<Texts>) -> Json<usize> {
        Json(body.texts.len())
    }

    #[tokio::test]
    async fn json_is_read_and_its_rejections_are_twite_errors() {
        let app: axum::Router = Router::new().route("/count", count).into();

        let reply = testing::post(&app, "/count", r#"{"texts": ["a", "b"]}"#).await;
        assert_eq!((reply.status, reply.body), (StatusCode::OK, json!(2)));

        let reply = testing::post(&app, "/count", "{not json").await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["kind"], "invalid_input");

        let reply = testing::post(&app, "/count", r#"{"texts": ["a", 1]}"#).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(reply.body["kind"], "unprocessable");
        assert!(reply.body["message"].as_str().unwrap().contains("texts[1]"));
    }

    #[tokio::test]
    async fn json_replies_that_fail_to_serialize_are_internal_errors() {
        // JSON object keys must be strings.
        let unserializable = HashMap::from([((1, 2), 3)]);
        let response = Json(unserializable).into_response();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["kind"], "internal");
    }

    #[tokio::test]
    async fn text_is_read_and_answered() {
        async fn shout(text: Text) -> Text {
            Text(text.as_str().to_uppercase())
        }
        let app: axum::Router = Router::new().route("/shout", shout).into();

        let reply = testing::send(&app, post_body("/shout", "text/plain", "hi")).await;
        assert_eq!((reply.status, reply.body), (StatusCode::OK, json!("HI")));
        assert_eq!(reply.headers[CONTENT_TYPE], "text/plain; charset=utf-8");

        let reply = testing::send(&app, post_body("/shout", "text/plain", vec![0xff_u8])).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["kind"], "invalid_input");
    }

    #[tokio::test]
    async fn binary_is_read_and_answered_with_its_content_type() {
        async fn echo(body: Binary) -> Binary {
            body
        }
        async fn audio(body: Binary) -> twite_core::Result<Binary> {
            body.require_content_type(&["audio/*"])?;
            Ok(body)
        }
        let app: axum::Router = Router::new()
            .route("/echo", echo)
            .route("/audio", audio)
            .into();

        let png = vec![0x89_u8, b'P', b'N', b'G'];
        let response = app
            .clone()
            .oneshot(post_body("/echo", "image/png", png.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_TYPE], "image/png");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), png.as_slice());

        let reply = testing::send(&app, post_body("/audio", "audio/wav", "RIFF")).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers[CONTENT_TYPE], "audio/wav");
        let reply = testing::send(&app, post_body("/audio", "image/png", png)).await;
        assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(reply.body["kind"], "unsupported_media_type");
    }
}
