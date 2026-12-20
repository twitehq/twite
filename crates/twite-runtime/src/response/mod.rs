//! What endpoints answer: `200 OK` with a body, or an [`Error`].
//!
//! An endpoint's reply is one of twite's [`IntoResponse`] types:
//!
//! | Reply | Sent as |
//! |---|---|
//! | [`Json`](crate::extract::Json), [`Text`](crate::extract::Text), [`Binary`](crate::extract::Binary) | the body, `200 OK` |
//! | `()` | an empty `200 OK` |
//! | [`Sse`](sse::Sse), [`Ndjson`](ndjson::Ndjson) | a stream, `200 OK` |
//! | `Result<R, Error>` | `R`, or the error, with its kind's status |
//!
//! Nothing else: an endpoint answering another status, such as a redirect, is
//! a plain axum route, [merged](crate::Router::merge) in. So every reply is
//! documented exactly in the [OpenAPI document](crate::openapi).
//!
//! # Streams
//!
//! [`Sse`](sse::Sse) and [`Ndjson`](ndjson::Ndjson) turn a stream of
//! `Result`s into a response, one message per item:
//!
//! ```
//! use futures_util::stream;
//! use twite_runtime::Router;
//! use twite_runtime::extract::Json;
//! use twite_runtime::response::sse::Sse;
//!
//! async fn count(Json(to): Json<u32>) -> twite_core::Result<Sse<u32>> {
//!     Sse::new(stream::iter((1..=to).map(Ok::<_, twite_core::Error>))).await
//! }
//!
//! let app: Router = Router::new().route("/count", count);
//! ```
//!
//! Creating one waits for the stream's first item, so an error before any
//! output is an ordinary error response, with its status code. An error
//! after that ends the stream with an error message, in the same format as
//! every other [`Error`]: `event: error` for [`Sse`](sse::Sse), an `{"error":
//! …}` line for [`Ndjson`](ndjson::Ndjson). Either way the error is logged.
//!
//! A client that disconnects drops the stream, which stops whatever produces
//! it, such as a model generating tokens.

pub mod ndjson;
pub mod sse;

use aide::openapi::Response as Documentation;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};

use crate::openapi;
use crate::sealed::{Sealed, Spec};

/// What an endpoint answers: `200 OK` with this, or an [`Error`].
///
/// Sealed: implemented for twite's replies only, which the [module
/// documentation](self) lists. axum's trait of the same name takes any
/// status; this one takes a body, so that every reply is documented.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an endpoint's reply",
    note = "an endpoint answers `200` with `Json`, `Text`, `Binary`, `()` or a stream, or an \
            `Error`, whose kind gives the status; for another status, merge an `axum::Router`"
)]
pub trait IntoResponse: Send + Sealed {
    /// The response.
    #[doc(hidden)]
    fn into_response(self) -> Response;

    /// Adds the responses it answers with to the endpoint's spec.
    #[doc(hidden)]
    fn describe(spec: &mut Spec<'_>);
}

impl Sealed for () {}

/// An empty `200 OK`.
impl IntoResponse for () {
    fn into_response(self) -> Response {
        StatusCode::OK.into_response()
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|_, operation| {
            openapi::set_ok(
                operation,
                Documentation {
                    description: "Done, with no body.".to_owned(),
                    ..Documentation::default()
                },
            );
        });
    }
}

impl<R, E> Sealed for Result<R, E> {}

/// `R`, or the error with its kind's status.
impl<R: IntoResponse> IntoResponse for Result<R> {
    fn into_response(self) -> Response {
        match self {
            Ok(reply) => reply.into_response(),
            Err(error) => error.into_response(),
        }
    }

    fn describe(spec: &mut Spec<'_>) {
        R::describe(spec);
        spec.document(|ctx, operation| {
            let error = openapi::error_response(ctx, "An error, as `kind`, `code` and `message`.");
            openapi::merge_response(operation, None, error);
        });
    }
}

use std::borrow::Cow;
use std::future::ready;
use std::pin::Pin;

use futures_util::stream::{self, Stream, StreamExt};
use serde::Serialize;
use twite_core::{Error, Result};

/// A message, encoded: its data as JSON, and its SSE event name and id.
struct Frame {
    data: String,
    name: Option<Cow<'static, str>>,
    id: Option<String>,
}

impl Frame {
    /// A message with this data, as JSON, and no name or id.
    fn json(data: &impl Serialize) -> Result<Self> {
        Ok(Self {
            data: serde_json::to_string(data).map_err(Error::internal)?,
            name: None,
            id: None,
        })
    }
}

/// What a streamed response sends, in order.
enum Piece {
    /// A message.
    Frame(Frame),
    /// The error that ended the stream, as JSON; it is the last piece.
    Error(String),
    /// The stream ended without an error; it is the last piece.
    End,
}

type FrameStream = Pin<Box<dyn Stream<Item = Result<Frame>> + Send>>;

/// A stream whose first item has been read.
struct Frames {
    first: Option<Frame>,
    rest: FrameStream,
}

impl Frames {
    /// Reads the first message of `stream`, so an error before any output can
    /// still be an ordinary response.
    async fn start<S>(stream: S) -> Result<Self>
    where
        S: Stream<Item = Result<Frame>> + Send + 'static,
    {
        let mut rest: FrameStream = Box::pin(stream);
        let first = rest.next().await.transpose()?;
        Ok(Self { first, rest })
    }

    /// The messages, then either the first error, logged, or the end.
    fn into_stream(self) -> impl Stream<Item = Piece> + Send {
        let items = stream::iter(self.first.map(Ok))
            .chain(self.rest)
            .map(Some)
            // `None` marks the end of the items.
            .chain(stream::once(ready(None)));
        items.scan(false, |stopped, item| {
            if *stopped {
                return ready(None);
            }
            ready(Some(match item {
                Some(Ok(frame)) => Piece::Frame(frame),
                Some(Err(error)) => {
                    *stopped = true;
                    log(&error);
                    Piece::Error(serde_json::to_string(&error).unwrap_or_default())
                }
                None => Piece::End,
            }))
        })
    }
}

/// Logs an error that ended a stream, as an error response would be logged.
fn log(error: &Error) {
    let source: &(dyn std::error::Error + 'static) = error;
    if error.kind().is_server_error() {
        tracing::error!(kind = %error.kind(), code = %error.code(), error = source, "stream failed");
    } else {
        tracing::debug!(kind = %error.kind(), code = %error.code(), error = source, "stream ended with an error");
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use futures_util::StreamExt as _;
    use serde_json::Value;
    use twite_core::{Error, ErrorKind};

    use super::{Frame, Frames, Piece};
    use crate::Router;
    use crate::testing::{self, stream_of};

    async fn start(items: Vec<twite_core::Result<u32>>) -> twite_core::Result<Frames> {
        Frames::start(stream_of(items).map(|item| Frame::json(&item?))).await
    }

    /// The pieces, with messages as their data and errors as their kind.
    async fn pieces(frames: Frames) -> Vec<String> {
        frames
            .into_stream()
            .map(|piece| match piece {
                Piece::Frame(frame) => frame.data,
                Piece::Error(json) => {
                    let error: serde_json::Value = serde_json::from_str(&json).unwrap();
                    format!("error: {}", error["kind"].as_str().unwrap())
                }
                Piece::End => "end".to_owned(),
            })
            .collect()
            .await
    }

    #[tokio::test]
    async fn an_error_before_any_output_is_an_ordinary_error() {
        let error = start(vec![Err(Error::forbidden("no"))])
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::Forbidden);
    }

    #[tokio::test]
    async fn an_empty_stream_only_ends() {
        let frames = start(vec![]).await.unwrap();
        assert_eq!(pieces(frames).await, ["end"]);
    }

    #[tokio::test]
    async fn the_first_later_error_ends_the_stream() {
        let frames = start(vec![
            Ok(1),
            Err(Error::unavailable("gone")),
            Ok(3),
            Err(Error::internal("again")),
        ])
        .await
        .unwrap();
        assert_eq!(pieces(frames).await, ["1", "error: unavailable"]);
    }

    #[tokio::test]
    async fn a_unit_reply_is_an_empty_ok() {
        async fn nothing() {}
        let app: axum::Router = Router::new().route("/nothing", nothing).into();

        let reply = testing::send(&app, testing::request(Method::POST, "/nothing", None)).await;
        assert_eq!((reply.status, reply.body), (StatusCode::OK, Value::Null));
    }
}
