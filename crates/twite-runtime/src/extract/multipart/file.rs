//! [`File`] and [`TempFile`]: uploaded files, in memory or on disk.

use std::fmt;
use std::path::Path;

use aide::openapi::{MediaType, Operation, ReferenceOr, RequestBody, SchemaObject};
use axum::RequestExt as _;
use axum::body::Bytes;
use axum::extract::Request;
use futures_util::StreamExt as _;
use schemars::{Schema, SchemaGenerator};
use tempfile::{NamedTempFile, TempPath};
use tokio::io::AsyncWriteExt as _;
use twite_core::{Error, Result};

use super::{Field, FromField};
use crate::extract::FromRequest;
use crate::extract::media::{check_content_type, content_type};
use crate::openapi;
use crate::sealed::{Sealed, Spec};

/// An uploaded file, read into memory, with its name and content type.
///
/// It is a field of a [multipart form](super), or, as an extractor of its
/// own, the whole request body, with the request's `Content-Type`:
///
/// ```
/// use twite_runtime::extract::multipart::File;
///
/// async fn classify(image: File) -> twite_core::Result<String> {
///     image.require_content_type(&["image/png", "image/jpeg"])?;
///     Ok(format!("{} bytes", image.len()))
/// }
/// ```
///
/// For large files, prefer [`TempFile`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct File {
    meta: Meta,
    data: Bytes,
}

impl File {
    /// A file with the given data, and no name or content type, such as for
    /// calling a handler in a test.
    #[must_use]
    pub fn new(data: impl Into<Bytes>) -> Self {
        Self {
            meta: Meta::default(),
            data: data.into(),
        }
    }

    /// Sets the file's name.
    #[must_use]
    pub fn with_file_name(mut self, file_name: impl Into<String>) -> Self {
        self.meta.name = Some(file_name.into());
        self
    }

    /// Sets the file's content type.
    #[must_use]
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.meta.content_type = Some(content_type.into());
        self
    }

    /// The file's name, as the client gave it. Do not use it as a path
    /// unchecked.
    #[must_use]
    pub fn file_name(&self) -> Option<&str> {
        self.meta.name.as_deref()
    }

    /// The file's content type, as the client declared it.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.meta.content_type.as_deref()
    }

    /// The file's data.
    #[must_use]
    pub fn data(&self) -> &Bytes {
        &self.data
    }

    /// The file's data, taken out.
    #[must_use]
    pub fn into_data(self) -> Bytes {
        self.data
    }

    /// The file's size, in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether the file is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Checks the file's content type, as
    /// [`Field::require_content_type`].
    ///
    /// # Errors
    ///
    /// An [`UnsupportedMediaType`](twite_core::ErrorKind::UnsupportedMediaType)
    /// error if the file has no content type or one that matches no
    /// pattern.
    pub fn require_content_type(&self, accepted: &[&str]) -> Result<()> {
        self.meta.require_content_type(accepted)
    }
}

impl FromField for File {
    async fn from_field(field: Field<'_>) -> Result<Self> {
        Ok(Self {
            meta: Meta::of(&field),
            data: field.bytes().await?,
        })
    }

    fn schema(_: &mut SchemaGenerator) -> Schema {
        crate::openapi::binary()
    }
}

impl Sealed for File {}

/// A whole body of any content type, in memory.
impl<S: Send + Sync> FromRequest<S> for File {
    async fn from_request(request: Request, state: &S) -> Result<Self> {
        let meta = Meta::of_request(&request);
        let data = <Bytes as axum::extract::FromRequest<S>>::from_request(request, state).await?;
        Ok(Self { meta, data })
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            binary_body(operation);
            openapi::add_errors(ctx, operation, &[(400, "The body could not be read.")]);
        });
    }
}

/// An uploaded file, streamed to a temporary file as it arrives.
///
/// So it need not fit in memory. The file is deleted when this is dropped,
/// unless it is [persisted](Self::persist).
///
/// Like [`File`], it is a field of a [multipart form](super) or the whole
/// request body.
pub struct TempFile {
    meta: Meta,
    path: TempPath,
    len: u64,
}

impl TempFile {
    /// The file's name, as the client gave it. Do not use it as a path
    /// unchecked.
    #[must_use]
    pub fn file_name(&self) -> Option<&str> {
        self.meta.name.as_deref()
    }

    /// The file's content type, as the client declared it.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.meta.content_type.as_deref()
    }

    /// Where the file is, in the system's temporary directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file's size, in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the file is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Checks the file's content type, as
    /// [`Field::require_content_type`].
    ///
    /// # Errors
    ///
    /// An [`UnsupportedMediaType`](twite_core::ErrorKind::UnsupportedMediaType)
    /// error if the file has no content type or one that matches no
    /// pattern.
    pub fn require_content_type(&self, accepted: &[&str]) -> Result<()> {
        self.meta.require_content_type(accepted)
    }

    /// Moves the file to `path`, where it is kept. Moving it to another file
    /// system fails; copy it from [`path`](Self::path) instead.
    ///
    /// # Errors
    ///
    /// An [`Internal`](twite_core::ErrorKind::Internal) error if the file
    /// cannot be moved.
    pub fn persist(self, path: impl AsRef<Path>) -> Result<()> {
        self.path
            .persist(path)
            .map_err(|error| Error::internal(error.error))
    }
}

impl fmt::Debug for TempFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TempFile")
            .field("file_name", &self.meta.name)
            .field("content_type", &self.meta.content_type)
            .field("path", &self.path())
            .field("len", &self.len)
            .finish()
    }
}

impl FromField for TempFile {
    async fn from_field(mut field: Field<'_>) -> Result<Self> {
        let meta = Meta::of(&field);
        let mut writer = Writer::create()?;
        while let Some(chunk) = field.chunk().await? {
            writer.write(&chunk).await?;
        }
        writer.finish(meta).await
    }

    fn schema(_: &mut SchemaGenerator) -> Schema {
        crate::openapi::binary()
    }
}

/// Sets a request body of binary content, of any content type.
fn binary_body(operation: &mut Operation) {
    let mut body = RequestBody {
        required: true,
        ..RequestBody::default()
    };
    body.content.insert(
        "*/*".to_owned(),
        MediaType {
            schema: Some(SchemaObject {
                json_schema: crate::openapi::binary(),
                example: None,
                external_docs: None,
            }),
            ..MediaType::default()
        },
    );
    operation.request_body = Some(ReferenceOr::Item(body));
}

impl Sealed for TempFile {}

/// A whole body of any content type, streamed to a temporary file.
impl<S: Send + Sync> FromRequest<S> for TempFile {
    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            binary_body(operation);
            openapi::add_errors(ctx, operation, &[(400, "The body could not be read.")]);
        });
    }

    async fn from_request(request: Request, _: &S) -> Result<Self> {
        let meta = Meta::of_request(&request);
        let mut body = request.with_limited_body().into_body().into_data_stream();
        let mut writer = Writer::create()?;
        while let Some(chunk) = body.next().await {
            writer
                .write(&chunk.map_err(crate::endpoint::body_error)?)
                .await?;
        }
        writer.finish(meta).await
    }
}

/// Writes a [`TempFile`].
struct Writer {
    file: tokio::fs::File,
    path: TempPath,
    len: u64,
}

impl Writer {
    fn create() -> Result<Self> {
        let (file, path) = NamedTempFile::new().map_err(Error::internal)?.into_parts();
        Ok(Self {
            file: tokio::fs::File::from_std(file),
            path,
            len: 0,
        })
    }

    async fn write(&mut self, chunk: &[u8]) -> Result<()> {
        self.file.write_all(chunk).await.map_err(Error::internal)?;
        self.len += chunk.len() as u64;
        Ok(())
    }

    async fn finish(mut self, meta: Meta) -> Result<TempFile> {
        self.file.flush().await.map_err(Error::internal)?;
        Ok(TempFile {
            meta,
            path: self.path,
            len: self.len,
        })
    }
}

/// An uploaded file's name and content type, as the client gave them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Meta {
    name: Option<String>,
    content_type: Option<String>,
}

impl Meta {
    /// The file name and content type of a part.
    fn of(field: &Field<'_>) -> Self {
        Self {
            name: field.file_name().map(str::to_owned),
            content_type: field.content_type().map(str::to_owned),
        }
    }

    /// The content type of a request, and no file name.
    fn of_request(request: &Request) -> Self {
        Self {
            name: None,
            content_type: content_type(request.headers()).map(str::to_owned),
        }
    }

    fn require_content_type(&self, accepted: &[&str]) -> Result<()> {
        let subject = match &self.name {
            Some(name) => format!("The file `{name}`"),
            None => "The file".to_owned(),
        };
        check_content_type(&subject, self.content_type.as_deref(), accepted)
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::http::header::CONTENT_TYPE;
    use serde_json::json;

    use super::{File, Meta, TempFile};
    use crate::Router;
    use crate::extract::Json;
    use crate::testing::send;

    fn upload(path: &str, content_type: &str, data: &'static [u8]) -> Request {
        Request::post(path)
            .header(CONTENT_TYPE, content_type)
            .body(Body::from(data))
            .unwrap()
    }

    #[tokio::test]
    async fn files_can_be_the_whole_body() {
        async fn in_memory(image: File) -> twite_core::Result<Json<usize>> {
            image.require_content_type(&["image/*"])?;
            Ok(Json(image.len()))
        }
        async fn on_disk(image: TempFile) -> twite_core::Result<Json<u64>> {
            image.require_content_type(&["image/png"])?;
            assert_eq!(std::fs::read(image.path()).unwrap(), b"png data");
            Ok(Json(image.len()))
        }
        let app = axum::Router::from(
            Router::new()
                .route("/memory", in_memory)
                .route("/disk", on_disk)
                .config(&crate::testing::server("max_body_size = 8"))
                .unwrap(),
        );

        let reply = send(&app, upload("/memory", "image/png", b"png data")).await;
        assert_eq!(reply.body, json!(8));
        let reply = send(&app, upload("/disk", "image/png; x=y", b"png data")).await;
        assert_eq!(reply.body, json!(8));

        let reply = send(&app, upload("/memory", "text/plain", b"text")).await;
        assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(
            reply.body["message"],
            "The file has the content type `text/plain`; expected `image/*`."
        );

        let reply = send(&app, upload("/memory", "image/png", b"png data!")).await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
        let reply = send(&app, upload("/disk", "image/png", b"png data!")).await;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn persisted_files_are_kept() {
        let mut writer_file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut writer_file, b"weights").unwrap();
        let file = TempFile {
            meta: Meta::default(),
            path: writer_file.into_temp_path(),
            len: 7,
        };
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("kept.bin");

        file.persist(&kept).unwrap();
        assert_eq!(std::fs::read(&kept).unwrap(), b"weights");
    }
}
