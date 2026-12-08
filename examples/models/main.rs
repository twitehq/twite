//! A model loaded in the background: requests and `/readyz` answer that it
//! is loading until it is ready.
//!
//! ```sh
//! cargo run -p example-models
//! curl localhost:3000/readyz        # 503 for the first two seconds
//! curl localhost:3000/classify -H 'content-type: application/json' -d '"what a great day"'
//! ```

use std::time::Duration;

use tokio::net::TcpListener;
use twite::extract::{Json, Model, ModelHandle};
use twite::health::Probes;
use twite::{Router, middleware};

/// A toy sentiment model: the share of a text's words it knows as positive.
struct Sentiment {
    positive: Vec<&'static str>,
}

impl Sentiment {
    /// Loads the model, slowly, as a real one would.
    async fn load() -> twite::Result<Self> {
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(Self {
            positive: vec!["good", "great", "happy", "love", "nice"],
        })
    }

    fn is_positive(&self, text: &str) -> bool {
        text.split_whitespace()
            .any(|word| self.positive.contains(&word.to_lowercase().as_str()))
    }
}

async fn classify(model: Model<Sentiment>, Json(text): Json<String>) -> Json<bool> {
    Json(model.is_positive(&text))
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt().init();

    let sentiment = ModelHandle::load(Sentiment::load());
    let probes = Probes::new()
        .readiness_model::<Sentiment>()
        .liveness_model::<Sentiment>();

    let app = Router::new()
        .route("/classify", classify)
        .merge(probes.routes())
        .layer(middleware::Layers::new())
        .with_state(sentiment);

    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    twite::serve(listener, app).await
}
