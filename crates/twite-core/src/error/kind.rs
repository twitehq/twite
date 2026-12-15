use std::fmt;

use serde::{Deserialize, Serialize};

/// The category of an [`Error`], which decides its HTTP status code.
///
/// The kind decides how an error is reported, such as its HTTP status code. It
/// is serialized in `snake_case`, e.g. `"not_found"`, which is also the default
/// [`code`] of an error of this kind.
///
/// [`Error`]: crate::Error
/// [`code`]: crate::Error::code
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorKind {
    /// The request is malformed, such as a body that is not valid JSON.
    InvalidInput,
    /// The request lacks valid credentials.
    Unauthorized,
    /// The credentials are valid but do not allow the request.
    Forbidden,
    /// The requested resource does not exist.
    NotFound,
    /// The resource exists but does not accept the request's method.
    MethodNotAllowed,
    /// The request conflicts with the current state of the resource.
    Conflict,
    /// The request body is larger than the server accepts.
    PayloadTooLarge,
    /// The request body has a content type the server does not accept.
    UnsupportedMediaType,
    /// The request is well-formed but its content is invalid, such as a field
    /// of the wrong type.
    Unprocessable,
    /// The client sent too many requests.
    TooManyRequests,
    /// The server failed for a reason the client cannot act on.
    Internal,
    /// The service cannot handle requests at the moment, such as while a model
    /// is still loading.
    Unavailable,
    /// The service has more work than it can finish in time.
    Overloaded,
    /// The server could not finish the request in time.
    Timeout,
}

impl ErrorKind {
    /// The kind's name, as it is serialized: `"not_found"` for
    /// [`NotFound`](Self::NotFound).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::Conflict => "conflict",
            Self::PayloadTooLarge => "payload_too_large",
            Self::UnsupportedMediaType => "unsupported_media_type",
            Self::Unprocessable => "unprocessable",
            Self::TooManyRequests => "too_many_requests",
            Self::Internal => "internal",
            Self::Unavailable => "unavailable",
            Self::Overloaded => "overloaded",
            Self::Timeout => "timeout",
        }
    }

    /// Whether errors of this kind are the server's fault rather than the
    /// client's.
    #[must_use]
    pub const fn is_server_error(self) -> bool {
        matches!(
            self,
            Self::Internal | Self::Unavailable | Self::Overloaded | Self::Timeout
        )
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::ErrorKind;

    const ALL: [ErrorKind; 14] = [
        ErrorKind::InvalidInput,
        ErrorKind::Unauthorized,
        ErrorKind::Forbidden,
        ErrorKind::NotFound,
        ErrorKind::MethodNotAllowed,
        ErrorKind::Conflict,
        ErrorKind::PayloadTooLarge,
        ErrorKind::UnsupportedMediaType,
        ErrorKind::Unprocessable,
        ErrorKind::TooManyRequests,
        ErrorKind::Internal,
        ErrorKind::Unavailable,
        ErrorKind::Overloaded,
        ErrorKind::Timeout,
    ];

    #[test]
    fn as_str_matches_serialized_name() {
        for kind in ALL {
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
            assert_eq!(serde_json::from_str::<ErrorKind>(&json).unwrap(), kind);
        }
    }

    #[cfg(feature = "axum")]
    #[test]
    fn status_round_trips_where_unambiguous() {
        for kind in ALL {
            let expected = match kind {
                // Both are 503; a 503 alone reads as `Unavailable`.
                ErrorKind::Overloaded => ErrorKind::Unavailable,
                other => other,
            };
            assert_eq!(ErrorKind::from_status(kind.status()), expected, "{kind}");
            assert_eq!(kind.is_server_error(), kind.status().is_server_error());
        }
    }
}
