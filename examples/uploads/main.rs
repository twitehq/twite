//! Multipart uploads read into a typed struct: an audio file streamed to
//! disk, and a text field.
//!
//! ```sh
//! cargo run -p example-uploads
//! curl localhost:3000/transcribe -F 'audio=@recording.wav;type=audio/wav' -F language=en
//! ```

use schemars::JsonSchema;
use serde::Serialize;
use tokio::net::TcpListener;
use twite::endpoint::{EndpointExt as _, MIB};
use twite::extract::Json;
use twite::extract::multipart::{FromMultipart, Multipart, TempFile};
use twite::{Router, middleware};

/// The form: an audio file of at most 50 MiB, and an optional language.
#[derive(FromMultipart)]
struct Transcribe {
    #[multipart(limit = "50 MiB", content_type = "audio/*")]
    audio: TempFile,
    language: Option<String>,
}

/// What the endpoint answers: what it received.
#[derive(Serialize, JsonSchema)]
struct Received {
    file_name: Option<String>,
    bytes: u64,
    language: String,
}

async fn transcribe(Multipart(form): Multipart<Transcribe>) -> Json<Received> {
    Json(Received {
        file_name: form.audio.file_name().map(str::to_owned),
        bytes: form.audio.len(),
        language: form.language.unwrap_or_else(|| "auto".to_owned()),
    })
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt().init();

    // The whole request may be a little larger than the file it carries.
    let app = Router::new()
        .route("/transcribe", transcribe.max_body_size(60 * MIB))
        .layer(middleware::Layers::new());

    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    twite::serve(listener, app).await
}
