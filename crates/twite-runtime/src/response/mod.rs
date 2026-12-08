//! Streamed responses: Server-Sent Events and newline-delimited JSON.
//!
//! See [`Sse`](sse::Sse) and [`Ndjson`].
//!
//! Both turn a stream of `Result`s into a response, one message per item:
//!
//! ```
//! use axum::Json;
//! use futures_util::stream;
//! use twite_runtime::Router;
//! use twite_runtime::response::sse::Sse;
//!
//! async fn count(Json(to): Json<u32>) -> twite_core::Result<Sse> {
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
//! …}` line for [`Ndjson`]. Either way the error is logged.
//!
//! A client that disconnects drops the stream, which stops whatever produces
//! it, such as a model generating tokens.

mod ndjson;
pub mod sse;

use std::borrow::Cow;
use std::pin::Pin;

use futures_util::stream::{self, Stream, StreamExt};
use serde::Serialize;
use twite_core::{Error, Result};

pub use self::ndjson::Ndjson;
use self::sse::Event;

/// A message, encoded: its data as JSON, and its SSE event name and id.
pub(super) struct Frame {
    pub(super) data: String,
    pub(super) name: Option<Cow<'static, str>>,
    pub(super) id: Option<String>,
}

type FrameStream = Pin<Box<dyn Stream<Item = Result<Frame>> + Send>>;

/// A stream whose first item has been read.
pub(super) struct Frames {
    first: Option<Frame>,
    rest: FrameStream,
}

impl Frames {
    /// Encodes the items of `stream`, and reads the first, so an error before
    /// any output can still be an ordinary response.
    pub(super) async fn start<S, T, E>(stream: S) -> Result<Self>
    where
        S: Stream<Item = Result<Event<T>, E>> + Send + 'static,
        T: Serialize,
        E: Into<Error>,
    {
        let mut rest: FrameStream = Box::pin(stream.map(|item| {
            let event = item.map_err(Into::into)?;
            let data = serde_json::to_string(&event.data).map_err(Error::internal)?;
            Ok(Frame {
                data,
                name: event.name,
                id: event.id,
            })
        }));
        let first = rest.next().await.transpose()?;
        Ok(Self { first, rest })
    }

    pub(super) fn into_stream(self) -> impl Stream<Item = Result<Frame>> + Send {
        stream::iter(self.first.map(Ok)).chain(self.rest)
    }
}

/// Logs an error that ended a stream, as an error response would be logged.
pub(super) fn log(error: &Error) {
    let source: &(dyn std::error::Error + 'static) = error;
    if error.kind().is_server_error() {
        tracing::error!(kind = %error.kind(), code = %error.code(), error = source, "stream failed");
    } else {
        tracing::debug!(kind = %error.kind(), code = %error.code(), error = source, "stream ended with an error");
    }
}
