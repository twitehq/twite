//! A model registered with the application, loaded in the background:
//! requests and `/readyz` answer that it is loading until it is ready.
//!
//! ```sh
//! cargo run -p example-models
//! curl localhost:3000/readyz        # 503 for the first two seconds
//! curl localhost:3000/classify -H 'content-type: application/json' -d '"what a great day"'
//! ```

use std::time::Duration;

use serde::Deserialize;
use tokio::net::TcpListener;
use twite::config::Config;
use twite::extract::{Json, Model};
use twite::health::Probes;
use twite::model::Load;
use twite::{Router, middleware};

/// A toy sentiment model: the share of a text's words it knows as positive.
struct Sentiment {
    positive: Vec<&'static str>,
}

/// Its settings, `[models.sentiment]`, which name it: none yet.
#[derive(Clone, Deserialize, Config)]
#[config(model)]
struct SentimentConfig {}

impl Load for Sentiment {
    type Config = SentimentConfig;

    /// Loads the model, slowly, as a real one would.
    async fn load(_: SentimentConfig) -> twite::Result<Self> {
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(Self {
            positive: vec!["good", "great", "happy", "love", "nice"],
        })
    }
}

impl Sentiment {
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

    let app = Router::new()
        .route("/classify", classify)
        .model::<Sentiment>()
        .health(Probes::new())
        .layer(middleware::Layers::new());

    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    twite::serve(listener, app).await
}
