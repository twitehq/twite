//! A batch endpoint: requests that arrive one by one run through the model
//! together, in batches sized to keep within a latency target.
//!
//! ```sh
//! cargo run -p example-batching
//! for word in one two three; do
//!   curl localhost:3000/embed -H 'content-type: application/json' -d "\"$word\"" &
//! done; wait
//! ```

use tokio::net::TcpListener;
use twite::batch::{Batch, batch};
use twite::extract::Json;
use twite::{Router, middleware};

/// A toy embedding: the text's length and its share of vowels.
#[expect(clippy::cast_precision_loss, reason = "a toy embedding of short texts")]
fn embed_one(text: &str) -> Vec<f32> {
    let length = text.chars().count() as f32;
    let vowels = text.chars().filter(|c| "aeiou".contains(*c)).count() as f32;
    vec![length, vowels / length.max(1.0)]
}

/// Embeds a whole batch at once, as a model on a GPU would.
async fn embed(Batch(texts): Batch<Json<String>>) -> Batch<Json<Vec<f32>>> {
    tracing::info!(size = texts.len(), "running a batch");
    texts
        .iter()
        .map(|Json(text)| Json(embed_one(text)))
        .collect()
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt().init();

    let app = Router::new()
        .route("/embed", batch(embed).max_batch_size(32))
        .layer(middleware::Layers::new());

    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    twite::serve(listener, app).await
}
