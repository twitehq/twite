//! A model registered with the application, loaded in the background, and
//! reloaded without downtime when its settings change.
//!
//! ```sh
//! TWITE_CONFIG=examples/models/twite.toml cargo run -p example-models
//! curl localhost:3000/readyz        # 503 for the first two seconds
//! curl localhost:3000/classify -H 'content-type: application/json' -d '"what a great day"'
//!
//! # Edit `positive` in examples/models/twite.toml, then:
//! kill -HUP $(pgrep example-models)
//! ```

use std::time::Duration;

use serde::Deserialize;
use tokio::net::TcpListener;
use twite::config::{Config, LoadedConfig};
use twite::extract::{Json, Model};
use twite::health::Probes;
use twite::model::{Load, Models};
use twite::{Router, middleware};

/// A toy sentiment model: whether a text has a word it knows as positive.
struct Sentiment {
    positive: Vec<String>,
}

/// Its settings, `[models.sentiment]`, which name it.
#[derive(Clone, PartialEq, Deserialize, Config)]
#[config(model)]
#[serde(default, deny_unknown_fields)]
struct SentimentConfig {
    /// The words it knows as positive.
    positive: Vec<String>,
}

impl Default for SentimentConfig {
    fn default() -> Self {
        Self {
            positive: ["good", "great", "happy", "love", "nice"]
                .map(str::to_owned)
                .into(),
        }
    }
}

impl Load for Sentiment {
    type Config = SentimentConfig;

    /// Loads the model, slowly, as a real one would.
    async fn load(config: SentimentConfig) -> twite::Result<Self> {
        tokio::time::sleep(Duration::from_secs(2)).await;
        // Lowercase, as the words of a request are.
        Ok(Self {
            positive: config
                .positive
                .iter()
                .map(|word| word.to_lowercase())
                .collect(),
        })
    }
}

impl Sentiment {
    fn is_positive(&self, text: &str) -> bool {
        text.split_whitespace()
            .any(|word| self.positive.contains(&word.to_lowercase()))
    }
}

async fn classify(model: Model<Sentiment>, Json(text): Json<String>) -> Json<bool> {
    Json(model.is_positive(&text))
}

/// Reloads the models whose settings changed, on each of `hangups`.
#[cfg(unix)]
async fn reload_on_hangup(mut hangups: tokio::signal::unix::Signal, models: Models) {
    use twite::model::MODEL_LOADING;

    while hangups.recv().await.is_some() {
        let settings = LoadedConfig::load().and_then(|config| settings(&config));
        let reloaded = match settings {
            Ok(settings) => models.reload_if_changed::<Sentiment>(settings).await,
            Err(error) => {
                tracing::error!(%error, "settings not reloaded");
                continue;
            }
        };
        match reloaded {
            Ok(Some(reloaded)) => tracing::info!(generation = reloaded.generation, "reloaded"),
            Ok(None) => tracing::info!("settings unchanged"),
            Err(error) if error.code() == MODEL_LOADING => {
                tracing::warn!("the model is still loading: send SIGHUP again once it is ready");
            }
            Err(error) => tracing::error!(%error, "reload failed"),
        }
    }
}

/// The model's settings, of a configuration whose `[models]` names no other
/// model: a misspelled section is an error, as it is at start-up, not the
/// defaults.
#[cfg(unix)]
fn settings(config: &LoadedConfig) -> Result<SentimentConfig, twite::config::ConfigError> {
    use std::collections::BTreeMap;

    use serde::de::IgnoredAny;
    use twite::config::ConfigError;

    #[expect(
        clippy::zero_sized_map_values,
        reason = "only the sections' names are read"
    )]
    let sections: BTreeMap<String, IgnoredAny> = config.section("models")?;
    if let Some(unknown) = sections.keys().find(|name| *name != "sentiment") {
        return Err(ConfigError::new(format!(
            "[models] names `{unknown}`, no model"
        )));
    }
    config.get()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().init();

    let config = LoadedConfig::load()?;
    let app = Router::new()
        .route("/classify", classify)
        .model::<Sentiment>()
        .health(Probes::new())
        .config(&config)?
        .layer(middleware::Layers::new());
    // Listened for before serving, so that failing to is an error here.
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let hangups = signal(SignalKind::hangup())?;
        tokio::spawn(reload_on_hangup(hangups, app.models()));
    }

    let listener = TcpListener::bind("127.0.0.1:3000").await?;
    twite::serve(listener, app).await?;
    Ok(())
}
