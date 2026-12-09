//! Streamed responses: Server-Sent Events, as an LLM streams its tokens, and
//! newline-delimited JSON.
//!
//! ```sh
//! cargo run -p example-streaming
//! curl -N localhost:3000/generate -H 'content-type: application/json' -d '"tell me a story"'
//! curl -N localhost:3000/count -H 'content-type: application/json' -d '5'
//! ```

use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use tokio::net::TcpListener;
use twite::extract::Json;
use twite::response::ndjson::Ndjson;
use twite::response::sse::Sse;
use twite::{Error, Router, middleware};

/// A toy generator: one word at a time, as a model's tokens arrive.
async fn generate(Json(prompt): Json<String>) -> twite::Result<Sse<String>> {
    let words: Vec<String> = format!("Once upon a time, someone asked: {prompt}.")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let tokens = stream::iter(words).then(|word| async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        Ok::<_, Error>(word)
    });
    Sse::new(tokens).await
}

/// Counts up to a number, one line per second.
async fn count(Json(to): Json<u32>) -> twite::Result<Ndjson<u32>> {
    let numbers = stream::iter(1..=to).then(|n| async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        Ok::<_, Error>(n)
    });
    Ndjson::new(numbers).await
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt().init();

    let app = Router::new()
        .route("/generate", generate)
        .route("/count", count)
        .layer(middleware::Layers::new());

    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    twite::serve(listener, app).await
}
