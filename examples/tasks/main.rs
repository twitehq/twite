//! A task endpoint: a request is accepted at once and runs in the
//! background, and the client follows it under the endpoint's path.
//!
//! ```sh
//! cargo run -p example-tasks
//! curl -i localhost:3000/summarize -H 'content-type: application/json' \
//!   -d '"Twite serves models. It batches requests. It runs tasks."'
//! # 202 Accepted, with `Location: /summarize/tasks/{id}`
//! curl 'localhost:3000/summarize/tasks/{id}?wait=10'
//! curl localhost:3000/summarize/tasks/{id}/result
//! ```

use std::time::Duration;

use tokio::net::TcpListener;
use twite::extract::Json;
use twite::task::{Tasks, task};
use twite::{Router, middleware};

/// A slow summary: the first sentence, after a while.
async fn summarize(Json(text): Json<String>) -> Json<String> {
    tokio::time::sleep(Duration::from_secs(3)).await;
    let first = text.split_inclusive('.').next().unwrap_or_default();
    Json(first.trim().to_owned())
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt().init();

    let app = Router::new()
        .route(
            "/summarize",
            task(summarize).timeout(Duration::from_mins(1)),
        )
        .tasks(Tasks::new().max_running(2))
        .layer(middleware::Layers::new());

    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    twite::serve(listener, app).await
}
