//! [`Ndjson`]: a stream as newline-delimited JSON.

use std::convert::Infallible;
use std::fmt;

use axum::body::{Body, Bytes};
use axum::http::HeaderValue;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use futures_util::stream::{Stream, StreamExt};
use serde::Serialize;
use twite_core::{Error, Result};

use super::{Frame, Frames, Piece};

/// A newline-delimited JSON response: one JSON value per item.
///
/// It is sent as `application/x-ndjson`, one value per line. See the [module
/// documentation](super).
///
/// An error after the first item is a last line `{"error": …}` with the
/// error, so items should not be objects with a top-level `error` key.
#[must_use]
pub struct Ndjson {
    frames: Frames,
}

impl Ndjson {
    /// A stream of lines, each item as JSON.
    ///
    /// # Errors
    ///
    /// The stream's first item, if it is an error, or does not serialize.
    pub async fn new<S, T, E>(stream: S) -> Result<Self>
    where
        S: Stream<Item = Result<T, E>> + Send + 'static,
        T: Serialize,
        E: Into<Error>,
    {
        Ok(Self {
            frames: Frames::start(stream.map(|item| Frame::json(&item.map_err(Into::into)?)))
                .await?,
        })
    }
}

impl IntoResponse for Ndjson {
    fn into_response(self) -> Response {
        let lines = self.frames.into_stream().filter_map(|piece| {
            let line = match piece {
                Piece::Frame(frame) => Some(frame.data + "\n"),
                Piece::Error(error) => Some(format!("{{\"error\":{error}}}\n")),
                Piece::End => None,
            };
            std::future::ready(line.map(|line| Ok::<_, Infallible>(Bytes::from(line))))
        });

        (
            [(
                CONTENT_TYPE,
                HeaderValue::from_static("application/x-ndjson"),
            )],
            Body::from_stream(lines),
        )
            .into_response()
    }
}

impl fmt::Debug for Ndjson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ndjson").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use twite_core::Error;

    use super::Ndjson;
    use crate::testing::{read_response, stream_of};

    #[tokio::test]
    async fn ndjson_sends_one_line_per_item_and_an_error_line() {
        let ndjson = Ndjson::new(stream_of(vec![Ok(1), Ok(2)])).await.unwrap();
        assert_eq!(
            read_response(ndjson).await,
            ("application/x-ndjson".to_owned(), "1\n2\n".to_owned())
        );

        let failed = Ndjson::new(stream_of(vec![
            Ok(1),
            Err(Error::unavailable("gone")),
            Ok(3),
        ]))
        .await
        .unwrap();
        let text = read_response(failed).await.1;
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        let error: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(error["error"]["kind"], "unavailable");
    }
}
