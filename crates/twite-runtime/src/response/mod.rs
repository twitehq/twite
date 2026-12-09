//! Streamed responses: Server-Sent Events and newline-delimited JSON.
//!
//! See [`Sse`](sse::Sse) and [`Ndjson`](ndjson::Ndjson).
//!
//! Both turn a stream of `Result`s into a response, one message per item:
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
    use futures_util::StreamExt as _;
    use twite_core::{Error, ErrorKind};

    use super::{Frame, Frames, Piece};
    use crate::testing::stream_of;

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
}
