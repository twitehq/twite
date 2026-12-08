//! HTTP support for [`Error`]: status codes, `IntoResponse`, and conversions
//! from axum's extractor rejections.

use axum::Json;
use axum::extract::rejection::{
    BytesRejection, ExtensionRejection, FormRejection, JsonRejection, PathRejection,
    QueryRejection, RawFormRejection, RawPathParamsRejection, StringRejection,
};
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use super::{Error, ErrorKind};

impl ErrorKind {
    /// The HTTP status code for errors of this kind.
    #[cfg_attr(docsrs, doc(cfg(feature = "axum")))]
    #[must_use]
    pub const fn status(self) -> StatusCode {
        match self {
            Self::InvalidInput => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::Conflict => StatusCode::CONFLICT,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::Unprocessable => StatusCode::UNPROCESSABLE_ENTITY,
            Self::TooManyRequests => StatusCode::TOO_MANY_REQUESTS,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Unavailable | Self::Overloaded => StatusCode::SERVICE_UNAVAILABLE,
            Self::Timeout => StatusCode::GATEWAY_TIMEOUT,
        }
    }

    /// The kind for an HTTP error status code, for errors that only carry a
    /// status. A status with no kind of its own maps to
    /// [`InvalidInput`](Self::InvalidInput) for 4xx and
    /// [`Internal`](Self::Internal) otherwise.
    #[cfg_attr(docsrs, doc(cfg(feature = "axum")))]
    #[must_use]
    pub fn from_status(status: StatusCode) -> Self {
        match status {
            StatusCode::UNAUTHORIZED => Self::Unauthorized,
            StatusCode::FORBIDDEN => Self::Forbidden,
            StatusCode::NOT_FOUND => Self::NotFound,
            StatusCode::METHOD_NOT_ALLOWED => Self::MethodNotAllowed,
            StatusCode::CONFLICT => Self::Conflict,
            StatusCode::PAYLOAD_TOO_LARGE => Self::PayloadTooLarge,
            StatusCode::UNSUPPORTED_MEDIA_TYPE => Self::UnsupportedMediaType,
            StatusCode::UNPROCESSABLE_ENTITY => Self::Unprocessable,
            StatusCode::TOO_MANY_REQUESTS => Self::TooManyRequests,
            StatusCode::SERVICE_UNAVAILABLE => Self::Unavailable,
            StatusCode::GATEWAY_TIMEOUT => Self::Timeout,
            status if status.is_client_error() => Self::InvalidInput,
            _ => Self::Internal,
        }
    }
}

/// Responds with the kind's status code and the error as JSON, with
/// `Retry-After` when set.
///
/// Server errors are logged at `error` level and client errors at `debug`,
/// with the source, which the response never contains. The response carries
/// the [`ErrorKind`] as an extension, for middleware such as metrics.
#[cfg_attr(docsrs, doc(cfg(feature = "axum")))]
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let error: &(dyn std::error::Error + 'static) = &self;
        if self.kind.is_server_error() {
            tracing::error!(kind = %self.kind, code = %self.code, error, "request failed");
        } else {
            tracing::debug!(kind = %self.kind, code = %self.code, error, "request rejected");
        }

        let mut response = (self.kind.status(), Json(&self)).into_response();
        if let Some(retry_after) = self.retry_after {
            let seconds = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(seconds));
        }
        response.extensions_mut().insert(self.kind);
        response
    }
}

/// Converts axum's extractor rejections, keeping axum's status code and
/// message and the rejection itself as the source.
macro_rules! from_rejections {
    ($feature:literal: $($rejection:ty),* $(,)?) => {$(
        #[cfg_attr(docsrs, doc(cfg(feature = $feature)))]
        impl From<$rejection> for Error {
            fn from(rejection: $rejection) -> Self {
                Self::new(ErrorKind::from_status(rejection.status()), rejection.body_text())
                    .with_source(rejection)
            }
        }
    )*};
}

from_rejections!(
    "axum":
    BytesRejection,
    ExtensionRejection,
    FormRejection,
    JsonRejection,
    PathRejection,
    QueryRejection,
    RawFormRejection,
    RawPathParamsRejection,
    StringRejection,
);

#[cfg(feature = "multipart")]
from_rejections!(
    "multipart":
    axum::extract::multipart::MultipartError,
    axum::extract::multipart::MultipartRejection,
);

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::{Body, to_bytes};
    use axum::extract::{FromRequest, Request};
    use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::{Json, Router};
    use serde_json::{Value, json};

    use crate::{Error, ErrorKind};

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn responds_with_status_json_and_kind_extension() {
        let response = Error::not_found("no such model")
            .with_code("model_not_found")
            .into_response();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers()[CONTENT_TYPE],
            HeaderValue::from_static("application/json"),
        );
        assert_eq!(
            response.extensions().get::<ErrorKind>(),
            Some(&ErrorKind::NotFound),
        );
        assert_eq!(
            body_json(response).await,
            json!({"kind": "not_found", "code": "model_not_found", "message": "no such model"}),
        );
    }

    #[tokio::test]
    async fn internal_errors_do_not_leak_their_source() {
        let response = Error::internal(std::io::Error::other("secret path /etc/x")).into_response();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_json(response).await.to_string();
        assert!(!body.contains("secret"), "{body}");
    }

    #[test]
    fn retry_after_is_a_header_rounded_up_to_seconds() {
        let response = Error::overloaded("busy")
            .with_retry_after(Duration::from_millis(1500))
            .into_response();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[RETRY_AFTER], HeaderValue::from(2_u64));

        let response = Error::overloaded("busy").into_response();
        assert!(response.headers().get(RETRY_AFTER).is_none());
    }

    #[tokio::test]
    async fn json_rejections_convert_with_axums_status_and_message() {
        #[derive(Debug, serde::Deserialize)]
        struct Body {
            #[expect(dead_code, reason = "only deserialized")]
            texts: Vec<String>,
        }

        let reject = |body: &'static str| async move {
            let request = Request::builder()
                .header(CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body))
                .unwrap();
            Error::from(Json::<Body>::from_request(request, &()).await.unwrap_err())
        };

        let syntax = reject("{not json").await;
        assert_eq!(syntax.kind(), ErrorKind::InvalidInput);

        let data = reject(r#"{"texts": ["a", 1]}"#).await;
        assert_eq!(data.kind(), ErrorKind::Unprocessable);
        assert!(data.message().contains("texts[1]"), "{}", data.message());
    }

    #[tokio::test]
    async fn handlers_can_return_errors_with_question_mark() {
        use tower::ServiceExt as _;

        async fn handler() -> crate::Result<&'static str> {
            Err(Error::forbidden("no"))
        }

        let response = Router::new()
            .route("/", axum::routing::get(handler))
            .oneshot(Request::new(Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
