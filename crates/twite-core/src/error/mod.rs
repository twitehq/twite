//! The error type shared by every part of Twite.

mod kind;
#[cfg(feature = "openapi")]
mod openapi;
#[cfg(feature = "axum")]
mod response;

use std::any::Any;
use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use self::kind::ErrorKind;

/// A boxed error, used as the cause of an [`Error`].
type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A [`Result`](std::result::Result) whose error defaults to [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error sent to a client as JSON: a kind, a code and a message.
///
/// Every error Twite reports is one of these, whether a handler returned it,
/// an extractor rejected the request or the server was overloaded, so clients
/// see a single format:
///
/// ```json
/// {"kind": "not_found", "code": "model_not_found", "message": "model `gliner` is not loaded"}
/// ```
///
/// - [`kind`](Self::kind) is the broad category. It decides the HTTP status
///   code.
/// - [`code`](Self::code) is a specific, machine-readable identifier for
///   clients to match on. It defaults to the kind's name.
/// - [`message`](Self::message) is a human-readable description. **It is sent
///   to clients**, so it must not contain internal details.
///
/// The underlying cause, set with [`with_source`](Self::with_source), is never
/// serialized. It is available through [`std::error::Error::source`] and is
/// logged when the error is turned into a response.
///
/// # Converting other errors
///
/// There is no blanket conversion from other error types, because only the
/// caller knows what a failure means for the client. Convert explicitly:
///
/// ```
/// use twite_core::{Error, Result};
///
/// fn load(path: &str) -> Result<Vec<u8>> {
///     // An unexpected failure: the client gets a generic message, and the
///     // I/O error is kept as the source for the logs.
///     std::fs::read(path).map_err(Error::internal)
/// }
///
/// fn find(id: u32) -> Result<&'static str> {
///     // A failure the client should hear about.
///     let models = ["gliner", "bert"];
///     models.get(id as usize).copied().ok_or_else(|| {
///         Error::not_found(format!("no model with id {id}"))
///             .with_code("model_not_found")
///     })
/// }
/// # assert!(find(7).is_err());
/// ```
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Error {
    /// The broad category, which decides the HTTP status code.
    kind: ErrorKind,
    /// A machine-readable identifier, the kind's name unless more specific.
    code: Cow<'static, str>,
    /// A human-readable description.
    message: Cow<'static, str>,
    /// Sent as the `Retry-After` header, not in the body.
    #[serde(skip)]
    retry_after: Option<Duration>,
    #[serde(skip)]
    source: Option<BoxError>,
}

impl Error {
    /// The message of errors created with [`Error::internal`].
    pub const INTERNAL_MESSAGE: &'static str = "An internal error occurred.";

    /// Creates an error of the given kind. Its code is the kind's name.
    #[must_use]
    pub fn new(kind: ErrorKind, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            kind,
            code: Cow::Borrowed(kind.as_str()),
            message: message.into(),
            retry_after: None,
            source: None,
        }
    }

    /// Creates an [`Internal`](ErrorKind::Internal) error caused by `source`.
    ///
    /// The client gets a generic message; `source` is kept for the logs.
    #[must_use]
    pub fn internal(source: impl Into<BoxError>) -> Self {
        Self::new(ErrorKind::Internal, Self::INTERNAL_MESSAGE).with_source(source)
    }

    /// Creates an [`Internal`](ErrorKind::Internal) error for a caught panic,
    /// from its payload, such as the one `std::panic::catch_unwind` returns.
    ///
    /// The panic's message becomes the source: logged, never sent to the
    /// client.
    #[must_use]
    pub fn from_panic(payload: &(dyn Any + Send)) -> Self {
        let message = if let Some(message) = payload.downcast_ref::<&str>() {
            (*message).to_owned()
        } else if let Some(message) = payload.downcast_ref::<String>() {
            message.clone()
        } else {
            "a panic with a non-string payload".to_owned()
        };
        Self::internal(format!("panicked: {message}"))
    }

    /// Creates an [`InvalidInput`](ErrorKind::InvalidInput) error.
    #[must_use]
    pub fn invalid_input(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::InvalidInput, message)
    }

    /// Creates an [`Unauthorized`](ErrorKind::Unauthorized) error.
    #[must_use]
    pub fn unauthorized(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::Unauthorized, message)
    }

    /// Creates a [`Forbidden`](ErrorKind::Forbidden) error.
    #[must_use]
    pub fn forbidden(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::Forbidden, message)
    }

    /// Creates a [`NotFound`](ErrorKind::NotFound) error.
    #[must_use]
    pub fn not_found(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }

    /// Creates a [`MethodNotAllowed`](ErrorKind::MethodNotAllowed) error.
    #[must_use]
    pub fn method_not_allowed(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::MethodNotAllowed, message)
    }

    /// Creates a [`Conflict`](ErrorKind::Conflict) error.
    #[must_use]
    pub fn conflict(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::Conflict, message)
    }

    /// Creates a [`PayloadTooLarge`](ErrorKind::PayloadTooLarge) error.
    #[must_use]
    pub fn payload_too_large(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::PayloadTooLarge, message)
    }

    /// Creates an [`UnsupportedMediaType`](ErrorKind::UnsupportedMediaType)
    /// error.
    #[must_use]
    pub fn unsupported_media_type(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::UnsupportedMediaType, message)
    }

    /// Creates an [`Unprocessable`](ErrorKind::Unprocessable) error.
    #[must_use]
    pub fn unprocessable(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::Unprocessable, message)
    }

    /// Creates a [`TooManyRequests`](ErrorKind::TooManyRequests) error.
    #[must_use]
    pub fn too_many_requests(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::TooManyRequests, message)
    }

    /// Creates an [`Unavailable`](ErrorKind::Unavailable) error.
    #[must_use]
    pub fn unavailable(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::Unavailable, message)
    }

    /// Creates an [`Overloaded`](ErrorKind::Overloaded) error.
    #[must_use]
    pub fn overloaded(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::Overloaded, message)
    }

    /// Creates a [`Timeout`](ErrorKind::Timeout) error.
    #[must_use]
    pub fn timeout(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::Timeout, message)
    }

    /// Sets the machine-readable code, replacing the kind's name.
    #[must_use]
    pub fn with_code(mut self, code: impl Into<Cow<'static, str>>) -> Self {
        self.code = code.into();
        self
    }

    /// Sets the underlying cause. It is logged, never sent to the client.
    #[must_use]
    pub fn with_source(mut self, source: impl Into<BoxError>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Sets how long the client should wait before retrying. It is sent as the
    /// `Retry-After` header, rounded up to whole seconds.
    #[must_use]
    pub fn with_retry_after(mut self, retry_after: Duration) -> Self {
        self.retry_after = Some(retry_after);
        self
    }

    /// The broad category of the error.
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The machine-readable code: set with [`with_code`](Self::with_code), or
    /// the kind's name.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// The human-readable message sent to the client.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// How long the client should wait before retrying, if set.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Lets services that cannot fail, such as a `tower::service_fn` returning
/// `Result<_, Infallible>`, be used where an [`Error`] is expected.
impl From<std::convert::Infallible> for Error {
    fn from(never: std::convert::Infallible) -> Self {
        match never {}
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::time::Duration;

    use serde_json::json;

    use super::{Error, ErrorKind};

    #[test]
    fn serializes_kind_code_and_message_only() {
        let error = Error::not_found("no such model")
            .with_retry_after(Duration::from_secs(1))
            .with_source(std::io::Error::other("disk"));

        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({"kind": "not_found", "code": "not_found", "message": "no such model"}),
        );
    }

    #[test]
    fn code_defaults_to_kind_and_can_be_set() {
        assert_eq!(Error::overloaded("busy").code(), "overloaded");
        assert_eq!(
            Error::overloaded("busy")
                .with_code("batch_queue_full")
                .code(),
            "batch_queue_full",
        );
    }

    #[test]
    fn deserializes() {
        let error: Error = serde_json::from_value(
            json!({"kind": "timeout", "code": "deadline", "message": "too slow"}),
        )
        .unwrap();

        assert_eq!(error.kind(), ErrorKind::Timeout);
        assert_eq!(error.code(), "deadline");
        assert_eq!(error.message(), "too slow");
        assert!(error.source().is_none());
    }

    #[test]
    fn panics_become_internal_errors_with_the_message_as_source() {
        for (payload, message) in [
            (
                Box::new("static") as Box<dyn std::any::Any + Send>,
                "panicked: static",
            ),
            (Box::new(String::from("owned")), "panicked: owned"),
            (Box::new(42), "panicked: a panic with a non-string payload"),
        ] {
            let error = Error::from_panic(&*payload);
            assert_eq!(error.kind(), ErrorKind::Internal);
            assert_eq!(error.message(), Error::INTERNAL_MESSAGE);
            assert_eq!(error.source().unwrap().to_string(), message);
        }
    }

    #[test]
    fn internal_hides_the_source_in_the_message() {
        let error = Error::internal(std::io::Error::other("connection refused to 10.0.0.3"));

        assert_eq!(error.kind(), ErrorKind::Internal);
        assert_eq!(error.message(), Error::INTERNAL_MESSAGE);
        assert_eq!(error.to_string(), Error::INTERNAL_MESSAGE);
        assert_eq!(
            error.source().unwrap().to_string(),
            "connection refused to 10.0.0.3",
        );
    }
}
