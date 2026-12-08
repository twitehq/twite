//! The smallest service: one endpoint, health probes, and the usual layers.
//!
//! ```sh
//! cargo run -p example-hello
//! curl localhost:3000/greet -H 'content-type: application/json' -d '"Ada"'
//! curl localhost:3000/readyz
//! ```

use tokio::net::TcpListener;
use twite::extract::Json;
use twite::health::Probes;
use twite::{Router, middleware};

async fn greet(Json(name): Json<String>) -> Json<String> {
    Json(format!("Hello, {name}!"))
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt().init();

    let app = Router::new()
        .route("/greet", greet)
        .merge(Probes::new().routes())
        .layer(middleware::Layers::new());

    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    twite::serve(listener, app).await
}
