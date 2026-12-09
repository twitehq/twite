//! [`Sse`]: a stream as Server-Sent Events.

use std::borrow::Cow;
use std::convert::Infallible;
use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

use aide::generate::GenContext;
use aide::openapi::{self as spec, Operation, StatusCode};
use axum::response::sse::{self, KeepAlive};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{Stream, StreamExt};
use schemars::JsonSchema;
use serde::Serialize;
use twite_core::{Error, Result};

use super::{Frame, Frames, Piece};
use crate::openapi::{self, OperationOutput};

/// One Server-Sent Event: data, and optionally a name and an id.
///
/// See [`Sse::events`].
///
/// The name lets a client tell kinds of messages apart, such as `token` and
/// `usage`; the id is sent back as `Last-Event-ID` when a browser reconnects.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Event<T> {
    data: T,
    name: Option<Cow<'static, str>>,
    id: Option<String>,
}

impl<T> Event<T> {
    /// An event with this data, sent as JSON.
    pub fn new(data: T) -> Self {
        Self {
            data,
            name: None,
            id: None,
        }
    }

    /// Sets the event's name. `error` and the [`End`] event's name are best
    /// left to twite.
    pub fn name(mut self, name: impl Into<Cow<'static, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets the event's id.
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
}

/// How an [`Sse`] stream marks its normal end.
///
/// So a client can tell the end from a lost connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// An event with this name and `null` data: `event: done`. The default,
    /// with `done`.
    Event(&'static str),
    /// A message with this data and no name, such as OpenAI's `[DONE]`.
    Data(&'static str),
    /// Nothing: the stream just ends.
    None,
}

/// A Server-Sent Events response: one `data:` message per item of type `T`.
///
/// It is sent as `text/event-stream`, each item as JSON. See the [module
/// documentation](super).
///
/// It ends with an [`End`] message, `event: done` unless set otherwise, and
/// sends a keep-alive comment every 15 seconds without messages, so proxies
/// keep idle streams open.
#[must_use]
pub struct Sse<T> {
    frames: Frames,
    end: End,
    keep_alive: Option<Duration>,
    items: PhantomData<fn() -> T>,
}

impl<T: Serialize> Sse<T> {
    /// How often a keep-alive comment is sent without other messages, unless
    /// set with [`keep_alive`](Self::keep_alive).
    pub const DEFAULT_KEEP_ALIVE: Duration = Duration::from_secs(15);

    /// A stream of messages, each item's data as JSON.
    ///
    /// # Errors
    ///
    /// The stream's first item, if it is an error, or does not serialize.
    pub async fn new<S, E>(stream: S) -> Result<Self>
    where
        S: Stream<Item = Result<T, E>> + Send + 'static,
        E: Into<Error>,
    {
        Self::events(stream.map(|item| item.map(Event::new))).await
    }

    /// A stream of [`Event`]s, for messages with names or ids.
    ///
    /// # Errors
    ///
    /// The stream's first item, if it is an error, or does not serialize.
    pub async fn events<S, E>(stream: S) -> Result<Self>
    where
        S: Stream<Item = Result<Event<T>, E>> + Send + 'static,
        E: Into<Error>,
    {
        let frames = stream.map(|item| {
            let event = item.map_err(Into::into)?;
            Ok(Frame {
                name: event.name,
                id: event.id,
                ..Frame::json(&event.data)?
            })
        });
        Ok(Self {
            frames: Frames::start(frames).await?,
            end: End::Event("done"),
            keep_alive: Some(Self::DEFAULT_KEEP_ALIVE),
            items: PhantomData,
        })
    }

    /// Sets how the stream says it ended normally.
    pub fn end(mut self, end: End) -> Self {
        self.end = end;
        self
    }

    /// Sets how often a keep-alive comment is sent without other messages,
    /// or turns keep-alive off with `None`.
    pub fn keep_alive(mut self, interval: Option<Duration>) -> Self {
        self.keep_alive = interval;
        self
    }
}

impl<T> IntoResponse for Sse<T> {
    fn into_response(self) -> Response {
        let end = self.end;
        let events = self.frames.into_stream().filter_map(move |piece| {
            let event = match piece {
                Piece::Frame(frame) => Some(message(frame)),
                Piece::Error(error) => Some(sse::Event::default().event("error").data(error)),
                Piece::End => match end {
                    End::Event(name) => Some(sse::Event::default().event(name).data("null")),
                    End::Data(data) => Some(sse::Event::default().data(data)),
                    End::None => None,
                },
            };
            std::future::ready(event.map(Ok::<_, Infallible>))
        });

        let response = axum::response::Sse::new(events);
        match self.keep_alive {
            Some(interval) => response
                .keep_alive(KeepAlive::new().interval(interval))
                .into_response(),
            None => response.into_response(),
        }
    }
}

/// A `200 OK` `text/event-stream` response, each message's data of `T`'s
/// schema.
impl<T: JsonSchema> OperationOutput for Sse<T> {
    type Inner = T;

    fn operation_response(ctx: &mut GenContext, _: &mut Operation) -> Option<spec::Response> {
        Some(openapi::content_response(
            ctx.schema.subschema_for::<T>(),
            "text/event-stream",
            "Server-Sent Events: a message per item, its data a JSON value of this schema. \
             A failure after the first item ends the stream with an `error` event, its \
             data an error as `kind`, `code` and `message`; otherwise it ends with its \
             end message, `event: done` unless set otherwise.",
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

impl<T> fmt::Debug for Sse<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sse")
            .field("end", &self.end)
            .field("keep_alive", &self.keep_alive)
            .finish_non_exhaustive()
    }
}

fn message(frame: Frame) -> sse::Event {
    let mut event = sse::Event::default().data(frame.data);
    if let Some(name) = frame.name {
        event = event.event(name);
    }
    if let Some(id) = frame.id {
        event = event.id(id);
    }
    event
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::header::CONTENT_TYPE;
    use axum::http::{Method, StatusCode};
    use futures_util::stream::{self, StreamExt as _};
    use twite_core::Error;

    use super::{End, Event, Sse};
    use crate::Router;
    use crate::extract::Json;
    use crate::testing::{read_response, request, send, stream_of};

    #[tokio::test]
    async fn sse_end_marker_is_configurable() {
        let openai = Sse::new(stream_of(vec![Ok("a")]))
            .await
            .unwrap()
            .end(End::Data("[DONE]"));
        assert_eq!(
            read_response(openai).await.1,
            "data: \"a\"\n\ndata: [DONE]\n\n"
        );

        let none = Sse::new(stream_of(vec![Ok("a")]))
            .await
            .unwrap()
            .end(End::None);
        assert_eq!(read_response(none).await.1, "data: \"a\"\n\n");
    }

    #[tokio::test]
    async fn sse_errors_after_the_first_item_end_the_stream_with_an_error_event() {
        let sse = Sse::new(stream_of(vec![
            Ok(1),
            Err(Error::unavailable("model unloaded")),
            Ok(3),
        ]))
        .await
        .unwrap();

        let text = read_response(sse).await.1;
        assert!(
            text.starts_with("data: 1\n\nevent: error\ndata: {"),
            "{text}"
        );
        assert!(text.contains(r#""kind":"unavailable""#), "{text}");
        assert!(
            !text.contains("data: 3") && !text.contains("event: done"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn sse_events_carry_names_and_ids() {
        let events = stream::iter([Ok::<_, Error>(Event::new("hi").name("token").id("7"))]);
        let sse = Sse::events(events).await.unwrap().end(End::None);

        let text = read_response(sse).await.1;
        assert!(
            text.contains("event: token\n") && text.contains("id: 7\n"),
            "{text}"
        );
        assert!(text.contains("data: \"hi\"\n"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn endpoints_stream_and_answer_early_errors_with_a_status() {
        async fn count(Json(to): Json<u32>) -> twite_core::Result<Sse<u32>> {
            if to == 0 {
                return Err(Error::invalid_input("count to at least 1"));
            }
            let slow = stream::iter(1..=to).then(|n| async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok::<_, Error>(n)
            });
            Sse::new(slow).await
        }
        let app: axum::Router = Router::new().route("/count", count).into();

        let reply = send(&app, request(Method::POST, "/count", Some("2"))).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers[CONTENT_TYPE], "text/event-stream");
        assert_eq!(
            reply.body,
            "data: 1\n\ndata: 2\n\nevent: done\ndata: null\n\n"
        );

        let reply = send(&app, request(Method::POST, "/count", Some("0"))).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["kind"], "invalid_input");
    }
}
