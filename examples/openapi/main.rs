//! An OpenAPI document of the service's endpoints, made from their types, and
//! a page to browse it.
//!
//! ```sh
//! cargo run -p example-openapi
//! curl localhost:3000/openapi.json
//! open http://localhost:3000/docs
//! ```

use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use twite::endpoint::EndpointExt as _;
use twite::extract::{Json, Path};
use twite::openapi::OpenApi;
use twite::task::task;
use twite::{Router, middleware};

/// A text to classify.
#[derive(Deserialize, JsonSchema)]
struct Text {
    /// The text, in any language.
    text: String,
}

/// How positive a text is.
#[derive(Serialize, JsonSchema)]
struct Sentiment {
    /// From 0, negative, to 1, positive.
    score: f32,
    label: Label,
}

/// A sentiment's label.
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Label {
    Negative,
    Neutral,
    Positive,
}

/// The model to classify with, in the path.
#[derive(Deserialize, JsonSchema)]
struct Model {
    /// The model's name, such as `small`.
    model: String,
}

/// A toy classifier: positive words against negative ones.
async fn classify(
    Path(model): Path<Model>,
    Json(text): Json<Text>,
) -> twite::Result<Json<Sentiment>> {
    if model.model != "small" {
        return Err(twite::Error::not_found(format!(
            "no model named `{}`",
            model.model
        )));
    }
    let words = text.text.to_lowercase();
    let good = ["good", "great", "love"]
        .iter()
        .filter(|word| words.contains(*word))
        .count();
    let bad = ["bad", "awful", "hate"]
        .iter()
        .filter(|word| words.contains(*word))
        .count();
    let (score, label) = match good.cmp(&bad) {
        std::cmp::Ordering::Greater => (0.9, Label::Positive),
        std::cmp::Ordering::Less => (0.1, Label::Negative),
        std::cmp::Ordering::Equal => (0.5, Label::Neutral),
    };
    Ok(Json(Sentiment { score, label }))
}

/// A slow report on a text, run as a task.
async fn report(Json(text): Json<Text>) -> Json<Sentiment> {
    tokio::time::sleep(Duration::from_secs(2)).await;
    let score = if text.text.contains('!') { 0.8 } else { 0.5 };
    Json(Sentiment {
        score,
        label: Label::Neutral,
    })
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt().init();

    let app = Router::new()
        .route(
            "/models/{model}/classify",
            classify
                .summary("Classifies a text's sentiment")
                .tag("sentiment"),
        )
        .route(
            "/report",
            task(report).summary("Reports on a text, in the background"),
        )
        .openapi(OpenApi::new("sentiment", "1.0.0").description("Classifies texts."))
        .layer(middleware::Layers::new());

    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    twite::serve(listener, app).await
}
