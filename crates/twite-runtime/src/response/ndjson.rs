//! [`Ndjson`]: a stream as newline-delimited JSON.

use std::convert::Infallible;
use std::fmt;
use std::marker::PhantomData;

use aide::generate::GenContext;
use aide::openapi::{self as spec, Operation, StatusCode};
use axum::body::{Body, Bytes};
use axum::http::HeaderValue;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use futures_util::stream::{Stream, StreamExt};
use schemars::JsonSchema;
use serde::Serialize;
use twite_core::{Error, Result};

use super::{Frame, Frames, Piece};
use crate::openapi::{self, OperationOutput};

/// A newline-delimited JSON response: one JSON value per item of type `T`.
///
/// It is sent as `application/x-ndjson`, one value per line. See the [module
/// documentation](super).
///
/// An error after the first item is a last line `{"error": …}` with the
/// error, so items should not be objects with a top-level `error` key.
#[must_use]
pub struct Ndjson<T> {
    frames: Frames,
    items: PhantomData<fn() -> T>,
}

impl<T: Serialize> Ndjson<T> {
    /// A stream of lines, each item as JSON.
    ///
    /// # Errors
    ///
    /// The stream's first item, if it is an error, or does not serialize.
    pub async fn new<S, E>(stream: S) -> Result<Self>
    where
        S: Stream<Item = Result<T, E>> + Send + 'static,
        E: Into<Error>,
    {
        Ok(Self {
            frames: Frames::start(stream.map(|item| Frame::json(&item.map_err(Into::into)?)))
                .await?,
            items: PhantomData,
        })
    }
}

impl<T> IntoResponse for Ndjson<T> {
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

/// A `200 OK` `application/x-ndjson` response, each line of `T`'s schema.
impl<T: JsonSchema> OperationOutput for Ndjson<T> {
    type Inner = T;

    fn operation_response(ctx: &mut GenContext, _: &mut Operation) -> Option<spec::Response> {
        // A failure after the first item ends the stream with an error line.
        let item = ctx.schema.subschema_for::<T>().to_value();
        let error = ctx.schema.subschema_for::<Error>().to_value();
        let line = schemars::json_schema!({
            "anyOf": [
                item,
                {
                    "type": "object",
                    "properties": {"error": error},
                    "required": ["error"],
                },
            ],
        });
        Some(openapi::content_response(
            line,
            "application/x-ndjson",
            "Newline-delimited JSON, one item per line; a failure after the first \
             item ends the stream with an `{\"error\": …}` line.",
        ))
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

impl<T> fmt::Debug for Ndjson<T> {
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
