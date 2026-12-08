//! Multipart forms: files and other fields in one request.
//!
//! Forms are sent as `multipart/form-data`.
//!
//! [`Multipart<T>`](Multipart) reads a form into a type that implements
//! [`FromMultipart`], usually derived:
//!
//! ```
//! use serde::Deserialize;
//! use twite_runtime::extract::Json;
//! use twite_runtime::extract::multipart::{
//!     File, FromMultipart, Multipart, TempFile,
//! };
//!
//! #[derive(Deserialize)]
//! struct Options {
//!     timestamps: bool,
//! }
//!
//! #[derive(FromMultipart)]
//! # #[multipart(crate = "twite_runtime")]
//! struct Transcribe {
//!     #[multipart(limit = "50 MiB", content_type = "audio/*")]
//!     audio: TempFile,
//!     language: Option<String>,
//!     temperature: f32,
//!     options: Json<Options>,
//!     #[multipart(rename = "image")]
//!     images: Vec<File>,
//! }
//!
//! async fn transcribe(Multipart(form): Multipart<Transcribe>) -> String {
//!     format!("{} bytes of audio", form.audio.len())
//! }
//! ```
//!
//! Each field is read from the part of the same name, with [`FromField`]: text
//! as a `String`, `bool` or number, a part holding JSON as a
//! [`Json`], and a file as a [`File`], in memory, or a
//! [`TempFile`], on disk. An `Option` field may be missing, and a `Vec` field
//! collects every part of its name. Parts the type does not name are ignored.
//!
//! # Attributes
//!
//! On a field:
//!
//! - `rename = "name"`: read the part of that name;
//! - `limit = "50 MiB"`: the largest size of the part, as a number of bytes or
//!   with a unit: `B`, `KB`, `KiB`, `MB`, `MiB`, `GB` or `GiB`;
//! - `content_type = "image/*"`, or a list such as `["image/png",
//!   "image/jpeg"]`: the content types the part may declare;
//! - `default`: use `Default::default()` when the part is missing.
//!
//! On the struct:
//!
//! - `rename_all = "camelCase"`: rename every field, with serde's cases;
//! - `deny_unknown_fields`: reject parts the type does not name;
//! - `crate = "path"`: where Twite is, `::twite` unless set.
//!
//! # Errors
//!
//! A request that is not `multipart/form-data` is an
//! [`UnsupportedMediaType`](ErrorKind::UnsupportedMediaType) error, and a
//! malformed one an [`InvalidInput`](ErrorKind::InvalidInput) error. Problems
//! with a field are [`Unprocessable`](ErrorKind::Unprocessable) errors naming
//! it, with the codes [`MISSING_FIELD`], [`INVALID_FIELD`],
//! [`DUPLICATE_FIELD`] and [`UNKNOWN_FIELD`]. A part over its limit is a
//! [`PayloadTooLarge`](ErrorKind::PayloadTooLarge) error, and one of a content
//! type not accepted an
//! [`UnsupportedMediaType`](ErrorKind::UnsupportedMediaType) error.
//!
//! The whole request is also subject to the route's body size limit: the
//! application's, `server.max_body_size`, unless the route
//! sets its own with [`EndpointExt`](crate::endpoint::EndpointExt). A field's
//! `limit` does not raise it.

mod file;

use std::fmt::{self, Display};
use std::str::FromStr;

use axum::body::Bytes;
use axum::extract::multipart::{MultipartError, MultipartRejection};
use axum::extract::{FromRequest, Request};
use axum::http::HeaderMap;
use axum::http::header::CONTENT_TYPE;
use serde::de::DeserializeOwned;
use twite_core::{Error, ErrorKind, Result};
/// Derives [`FromMultipart`] for a struct; see the
/// [module documentation](self).
#[cfg(feature = "macros")]
#[cfg_attr(docsrs, doc(cfg(feature = "macros")))]
pub use twite_macros::FromMultipart;

pub use self::file::{File, TempFile};
use crate::extract::Json;

/// The code of errors for a field that is missing.
pub const MISSING_FIELD: &str = "missing_field";
/// The code of errors for a field whose content is invalid.
pub const INVALID_FIELD: &str = "invalid_field";
/// The code of errors for a field sent more than once.
pub const DUPLICATE_FIELD: &str = "duplicate_field";
/// The code of errors for a field the form does not expect.
pub const UNKNOWN_FIELD: &str = "unknown_field";

/// A `multipart/form-data` body, read into a [`FromMultipart`] type.
///
/// See the [module documentation](self).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Multipart<T>(pub T);

wrapper!(Multipart);

impl<T, S> FromRequest<S> for Multipart<T>
where
    T: FromMultipart,
    S: Send + Sync,
{
    type Rejection = Error;

    async fn from_request(request: Request, state: &S) -> Result<Self> {
        if !is_multipart(request.headers()) {
            return Err(Error::new(
                ErrorKind::UnsupportedMediaType,
                "Expected a request with `Content-Type: multipart/form-data`.",
            ));
        }
        let inner = axum::extract::Multipart::from_request(request, state)
            .await
            .map_err(from_rejection)?;
        T::from_multipart(Fields { inner }).await.map(Self)
    }
}

fn is_multipart(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("multipart/form-data"))
}

/// A type read from a multipart form; derive it with
/// [`FromMultipart`](macro@FromMultipart).
pub trait FromMultipart: Sized + Send {
    /// Reads the form's parts.
    fn from_multipart(fields: Fields) -> impl Future<Output = Result<Self>> + Send;
}

/// The parts of a multipart form, read by hand with `Multipart<Fields>`.
///
/// They come in the order they were sent.
pub struct Fields {
    inner: axum::extract::Multipart,
}

impl Fields {
    /// The next part, or `None` after the last.
    ///
    /// # Errors
    ///
    /// If the body is malformed, or larger than the body size limit.
    pub async fn next_field(&mut self) -> Result<Option<Field<'_>>> {
        let field = self
            .inner
            .next_field()
            .await
            .map_err(from_multipart_error)?;
        Ok(field.map(|inner| Field {
            inner,
            limit: None,
            read: 0,
        }))
    }
}

impl FromMultipart for Fields {
    fn from_multipart(fields: Fields) -> impl Future<Output = Result<Self>> + Send {
        std::future::ready(Ok(fields))
    }
}

impl fmt::Debug for Fields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fields").finish_non_exhaustive()
    }
}

/// One part of a multipart form. Errors reading it name the field.
pub struct Field<'a> {
    inner: axum::extract::multipart::Field<'a>,
    limit: Option<usize>,
    read: usize,
}

impl Field<'_> {
    /// The field's name, from the part's `Content-Disposition`.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.inner.name()
    }

    /// The name of the file the part holds, as the client gave it.
    #[must_use]
    pub fn file_name(&self) -> Option<&str> {
        self.inner.file_name()
    }

    /// The part's content type, as the client declared it.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.inner.content_type()
    }

    /// Limits the part's size: reading more than `bytes` is a
    /// [`PayloadTooLarge`](ErrorKind::PayloadTooLarge) error.
    #[must_use]
    pub fn limit(mut self, bytes: usize) -> Self {
        self.limit = Some(bytes);
        self
    }

    /// Checks the part's content type against patterns such as `image/png`,
    /// `image/*` or `*/*`; parameters such as `charset` are ignored.
    ///
    /// # Errors
    ///
    /// An [`UnsupportedMediaType`](ErrorKind::UnsupportedMediaType) error if
    /// the part declares no content type or one that matches no pattern.
    pub fn require_content_type(&self, accepted: &[&str]) -> Result<()> {
        check_content_type(
            &format!("The field `{}`", self.label()),
            self.content_type(),
            accepted,
        )
    }

    /// The next chunk of the part's data, or `None` at its end.
    ///
    /// # Errors
    ///
    /// If the body is malformed, or the part is over its limit.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        let chunk = self.inner.chunk().await.map_err(from_multipart_error)?;
        if let Some(chunk) = &chunk {
            self.read = self.read.saturating_add(chunk.len());
            if let Some(limit) = self.limit
                && self.read > limit
            {
                return Err(Error::new(
                    ErrorKind::PayloadTooLarge,
                    format!(
                        "The field `{}` is larger than {}.",
                        self.label(),
                        DisplaySize(limit)
                    ),
                ));
            }
        }
        Ok(chunk)
    }

    /// The part's data.
    ///
    /// # Errors
    ///
    /// As [`chunk`](Self::chunk).
    pub async fn bytes(mut self) -> Result<Bytes> {
        let Some(first) = self.chunk().await? else {
            return Ok(Bytes::new());
        };
        let Some(second) = self.chunk().await? else {
            return Ok(first);
        };
        let mut data = Vec::with_capacity(first.len() + second.len());
        data.extend_from_slice(&first);
        data.extend_from_slice(&second);
        while let Some(chunk) = self.chunk().await? {
            data.extend_from_slice(&chunk);
        }
        Ok(data.into())
    }

    /// The part's data as text.
    ///
    /// # Errors
    ///
    /// As [`chunk`](Self::chunk), or an [`INVALID_FIELD`] error if the data
    /// is not UTF-8.
    pub async fn text(self) -> Result<String> {
        let label = self.label().to_owned();
        let bytes = self.bytes().await?;
        String::from_utf8(bytes.into()).map_err(|_| invalid_field(&label, "it is not UTF-8 text"))
    }

    /// The part's text, parsed.
    ///
    /// # Errors
    ///
    /// As [`text`](Self::text), or an [`INVALID_FIELD`] error if the text
    /// does not parse.
    pub async fn parse<T>(self) -> Result<T>
    where
        T: FromStr,
        T::Err: Display,
    {
        let label = self.label().to_owned();
        let text = self.text().await?;
        text.parse().map_err(|error| invalid_field(&label, error))
    }

    /// The part's data, as JSON.
    ///
    /// # Errors
    ///
    /// As [`chunk`](Self::chunk), or an [`INVALID_FIELD`] error if the data
    /// is not JSON of the right shape.
    pub async fn json<T: DeserializeOwned>(self) -> Result<T> {
        let label = self.label().to_owned();
        let bytes = self.bytes().await?;
        serde_json::from_slice(&bytes).map_err(|error| invalid_field(&label, error))
    }

    /// An [`INVALID_FIELD`] error naming the field, for [`FromField`]
    /// implementations.
    #[must_use]
    pub fn invalid(&self, reason: impl Display) -> Error {
        invalid_field(self.label(), reason)
    }

    fn label(&self) -> &str {
        self.name().unwrap_or("(unnamed)")
    }
}

impl fmt::Debug for Field<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Field")
            .field("name", &self.name())
            .field("file_name", &self.file_name())
            .field("content_type", &self.content_type())
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

/// A type read from one part of a multipart form.
///
/// Implement it with the methods of [`Field`], which name the field in their
/// errors:
///
/// ```
/// use std::str::FromStr;
///
/// use twite_core::Result;
/// use twite_runtime::extract::multipart::{Field, FromField};
///
/// enum Task {
///     Transcribe,
///     Translate,
/// }
///
/// impl FromStr for Task {
///     type Err = String;
///
///     fn from_str(text: &str) -> Result<Self, String> {
///         match text {
///             "transcribe" => Ok(Self::Transcribe),
///             "translate" => Ok(Self::Translate),
///             other => Err(format!("unknown task `{other}`")),
///         }
///     }
/// }
///
/// impl FromField for Task {
///     async fn from_field(field: Field<'_>) -> Result<Self> {
///         field.parse().await
///     }
/// }
/// ```
pub trait FromField: Sized + Send {
    /// Reads the part.
    fn from_field(field: Field<'_>) -> impl Future<Output = Result<Self>> + Send;
}

impl FromField for String {
    async fn from_field(field: Field<'_>) -> Result<Self> {
        field.text().await
    }
}

impl FromField for Bytes {
    async fn from_field(field: Field<'_>) -> Result<Self> {
        field.bytes().await
    }
}

impl<T: DeserializeOwned + Send> FromField for Json<T> {
    async fn from_field(field: Field<'_>) -> Result<Self> {
        field.json().await.map(Json)
    }
}

/// Implements [`FromField`] by parsing the part's text.
macro_rules! from_text {
    ($($ty:ty),* $(,)?) => {$(
        impl FromField for $ty {
            async fn from_field(field: Field<'_>) -> Result<Self> {
                field.parse().await
            }
        }
    )*};
}

from_text!(
    bool, char, i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize, f32, f64,
);

/// Support for the derive macro; not part of the API.
#[doc(hidden)]
pub mod __private {
    pub use twite_core::Result;

    use super::{DUPLICATE_FIELD, Error, ErrorKind, MISSING_FIELD, UNKNOWN_FIELD};
    pub use super::{Field, Fields, FromField, FromMultipart};

    #[must_use]
    pub fn missing(name: &str) -> Error {
        Error::new(
            ErrorKind::Unprocessable,
            format!("The field `{name}` is missing."),
        )
        .with_code(MISSING_FIELD)
    }

    #[must_use]
    pub fn duplicate(name: &str) -> Error {
        Error::new(
            ErrorKind::Unprocessable,
            format!("The field `{name}` was sent more than once."),
        )
        .with_code(DUPLICATE_FIELD)
    }

    #[must_use]
    pub fn unknown(name: Option<&str>) -> Error {
        let message = match name {
            Some(name) => format!("The field `{name}` is not expected."),
            None => "A part has no field name.".to_owned(),
        };
        Error::new(ErrorKind::Unprocessable, message).with_code(UNKNOWN_FIELD)
    }
}

fn invalid_field(name: &str, reason: impl Display) -> Error {
    Error::new(
        ErrorKind::Unprocessable,
        format!("The field `{name}` is invalid: {reason}."),
    )
    .with_code(INVALID_FIELD)
}

/// Checks a declared content type against patterns such as `image/*`.
fn check_content_type(subject: &str, content_type: Option<&str>, accepted: &[&str]) -> Result<()> {
    let matches = |actual: &str| {
        let essence = actual.split(';').next().unwrap_or_default().trim();
        accepted
            .iter()
            .any(|pattern| match pattern.strip_suffix("/*") {
                Some("*") => true,
                Some(kind) => essence
                    .split_once('/')
                    .is_some_and(|(actual, _)| actual.eq_ignore_ascii_case(kind)),
                None => essence.eq_ignore_ascii_case(pattern),
            })
    };
    let expected = accepted
        .iter()
        .map(|pattern| format!("`{pattern}`"))
        .collect::<Vec<_>>()
        .join(", ");
    match content_type {
        Some(actual) if matches(actual) => Ok(()),
        Some(actual) => Err(Error::new(
            ErrorKind::UnsupportedMediaType,
            format!("{subject} has the content type `{actual}`; expected {expected}."),
        )),
        None => Err(Error::new(
            ErrorKind::UnsupportedMediaType,
            format!("{subject} has no content type; expected {expected}."),
        )),
    }
}

fn from_rejection(rejection: MultipartRejection) -> Error {
    Error::new(
        ErrorKind::from_status(rejection.status()),
        rejection.body_text(),
    )
    .with_source(rejection)
}

fn from_multipart_error(error: MultipartError) -> Error {
    Error::new(ErrorKind::from_status(error.status()), error.body_text()).with_source(error)
}

/// A size in bytes, in the largest binary unit it is a whole number of.
struct DisplaySize(usize);

impl Display for DisplaySize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [(usize, &str); 3] = [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")];
        let bytes = self.0;
        match UNITS
            .iter()
            .find(|(size, _)| bytes >= *size && bytes.is_multiple_of(*size))
        {
            Some((size, unit)) => write!(f, "{} {unit}", bytes / size),
            None => write!(f, "{bytes} bytes"),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};

    use super::{Fields, Multipart};
    use crate::Router;
    use crate::testing::{Part, multipart, request, send};

    async fn count_parts(Multipart(mut fields): Multipart<Fields>) -> String {
        let mut names = Vec::new();
        while let Some(field) = fields.next_field().await.unwrap() {
            names.push(field.name().unwrap_or_default().to_owned());
        }
        names.join(",")
    }

    #[tokio::test]
    async fn fields_are_read_by_hand() {
        let app: axum::Router = Router::new().route("/parts", count_parts).into();
        let reply = send(
            &app,
            multipart(
                "/parts",
                &[
                    Part::text("a", "1"),
                    Part::file("b", "b.bin", "application/octet-stream", "x"),
                ],
            ),
        )
        .await;
        assert_eq!(reply.body, "a,b");
    }

    #[tokio::test]
    async fn other_content_types_are_rejected() {
        let app: axum::Router = Router::new().route("/parts", count_parts).into();
        let reply = send(&app, request(Method::POST, "/parts", Some("{}"))).await;
        assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(reply.body["kind"], "unsupported_media_type");
    }

    #[cfg(feature = "macros")]
    mod derived {
        use serde::Deserialize;
        use serde_json::{Value, json};

        use super::*;
        use crate::extract::Json;
        use crate::extract::multipart::{
            DUPLICATE_FIELD, File, FromMultipart, INVALID_FIELD, MISSING_FIELD, TempFile,
            UNKNOWN_FIELD,
        };

        #[derive(Debug, Deserialize)]
        struct Options {
            timestamps: bool,
        }

        #[derive(FromMultipart)]
        #[multipart(crate = "crate")]
        struct Transcribe {
            #[multipart(limit = "16 B", content_type = "audio/*")]
            audio: TempFile,
            language: Option<String>,
            temperature: f32,
            #[multipart(default)]
            beams: u32,
            options: Json<Options>,
            #[multipart(rename = "image")]
            images: Vec<File>,
        }

        async fn transcribe(Multipart(form): Multipart<Transcribe>) -> Json<Value> {
            let audio = std::fs::read(form.audio.path()).unwrap();
            Json(json!({
                "audio": String::from_utf8(audio).unwrap(),
                "audio_name": form.audio.file_name(),
                "language": form.language,
                "temperature": form.temperature,
                "beams": form.beams,
                "timestamps": form.options.timestamps,
                "images": form.images.iter().map(File::len).collect::<Vec<_>>(),
            }))
        }

        fn app() -> axum::Router {
            Router::new().route("/transcribe", transcribe).into()
        }

        fn audio() -> Part {
            Part::file("audio", "clip.mp3", "audio/mpeg", "mp3 data")
        }

        fn required() -> Vec<Part> {
            vec![
                audio(),
                Part::text("temperature", "0.5"),
                Part::text("options", r#"{"timestamps": true}"#),
            ]
        }

        async fn call(parts: &[Part]) -> (StatusCode, Value) {
            let reply = send(&app(), multipart("/transcribe", parts)).await;
            (reply.status, reply.body)
        }

        #[tokio::test]
        async fn a_form_is_read_into_its_fields() {
            let mut parts = required();
            parts.extend([
                Part::text("language", "uk"),
                Part::file("image", "a.png", "image/png", vec![0; 3]),
                Part::text("ignored", "x"),
                Part::file("image", "b.png", "image/png", vec![0; 5]),
            ]);
            let (status, body) = call(&parts).await;

            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body,
                json!({
                    "audio": "mp3 data",
                    "audio_name": "clip.mp3",
                    "language": "uk",
                    "temperature": 0.5,
                    "beams": 0,
                    "timestamps": true,
                    "images": [3, 5],
                })
            );
        }

        #[tokio::test]
        async fn missing_invalid_and_repeated_fields_are_named() {
            let (status, body) = call(&[audio(), Part::text("temperature", "0.5")]).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["code"], MISSING_FIELD);
            assert!(
                body["message"].as_str().unwrap().contains("`options`"),
                "{body}"
            );

            let mut parts = required();
            parts[1] = Part::text("temperature", "warm");
            let (status, body) = call(&parts).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["code"], INVALID_FIELD);
            assert!(
                body["message"].as_str().unwrap().contains("`temperature`"),
                "{body}"
            );

            let mut parts = required();
            parts[2] = Part::text("options", r#"{"timestamps": "yes"}"#);
            let (_, body) = call(&parts).await;
            assert_eq!(body["code"], INVALID_FIELD);

            let mut parts = required();
            parts.push(Part::text("temperature", "0.7"));
            let (status, body) = call(&parts).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["code"], DUPLICATE_FIELD);
        }

        #[tokio::test]
        async fn limits_and_content_types_are_enforced() {
            let mut parts = required();
            parts[0] = Part::file("audio", "long.mp3", "audio/mpeg", vec![b'a'; 17]);
            let (status, body) = call(&parts).await;
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(
                body["message"],
                "The field `audio` is larger than 16 bytes."
            );

            let mut parts = required();
            parts[0] = Part::file("audio", "clip.txt", "text/plain", "words");
            let (status, body) = call(&parts).await;
            assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
            assert!(
                body["message"].as_str().unwrap().contains("`audio/*`"),
                "{body}"
            );
        }

        #[tokio::test]
        async fn unknown_fields_can_be_denied() {
            #[derive(FromMultipart)]
            #[multipart(crate = "crate", deny_unknown_fields, rename_all = "camelCase")]
            struct Strict {
                model_name: String,
            }

            let app: axum::Router = Router::new()
                .route("/strict", |Multipart(form): Multipart<Strict>| async move {
                    form.model_name
                })
                .into();
            let reply = send(
                &app,
                multipart("/strict", &[Part::text("modelName", "small")]),
            )
            .await;
            assert_eq!(reply.body, "small");

            let reply = send(
                &app,
                multipart(
                    "/strict",
                    &[Part::text("modelName", "small"), Part::text("extra", "x")],
                ),
            )
            .await;
            assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(reply.body["code"], UNKNOWN_FIELD);
        }

        #[tokio::test]
        async fn temporary_files_are_deleted_when_dropped() {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            let sender = std::sync::Arc::new(std::sync::Mutex::new(Some(sender)));
            let app: axum::Router = Router::new()
                .route("/keep", move |Multipart(form): Multipart<Transcribe>| {
                    let path = form.audio.path().to_owned();
                    assert!(path.exists());
                    sender.lock().unwrap().take().unwrap().send(path).unwrap();
                    async {}
                })
                .into();
            send(&app, multipart("/keep", &required())).await;
            assert!(!receiver.await.unwrap().exists());
        }

        #[tokio::test(start_paused = true)]
        async fn batch_functions_take_forms() {
            use crate::batch::{Batch, Fixed, batch};

            #[derive(FromMultipart)]
            #[multipart(crate = "crate")]
            struct Image {
                image: File,
            }

            async fn sizes(Batch(forms): Batch<Multipart<Image>>) -> Batch<Json<usize>> {
                forms
                    .into_iter()
                    .map(|Multipart(form)| Json(form.image.len()))
                    .collect()
            }

            let app: axum::Router = Router::new()
                .route(
                    "/sizes",
                    batch(sizes).schedule(Fixed::new(std::time::Duration::from_millis(10))),
                )
                .into();
            let replies = crate::testing::send_all(
                &app,
                vec![
                    multipart(
                        "/sizes",
                        &[Part::file("image", "a", "image/png", vec![0; 2])],
                    ),
                    multipart(
                        "/sizes",
                        &[Part::file("image", "b", "image/png", vec![0; 7])],
                    ),
                ],
            )
            .await;
            let sizes: Vec<_> = replies.into_iter().map(|reply| reply.body).collect();
            assert_eq!(sizes, [json!(2), json!(7)]);
        }
    }
}
