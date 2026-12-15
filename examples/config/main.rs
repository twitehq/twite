//! Configuration from `twite.toml` and `TWITE_` environment variables: the
//! application's limits in code, overridden by `[server]`, and a section of
//! the application's own.
//!
//! ```sh
//! TWITE_CONFIG=examples/config/twite.toml cargo run -p example-config
//! TWITE_GREETING__TEXT=Hi TWITE_CONFIG=examples/config/twite.toml cargo run -p example-config
//! curl localhost:3000/greet -H 'content-type: application/json' -d '"Ada"'
//! ```

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio::net::TcpListener;
use twite::config::{Config, LoadedConfig, ServerConfig};
use twite::endpoint::Limits;
use twite::extract::{Json, State};
use twite::{Router, middleware};

/// The application's own `[greeting]` section.
#[derive(Debug, Deserialize, Config)]
#[serde(default, deny_unknown_fields)]
struct Greeting {
    text: String,
}

impl Default for Greeting {
    fn default() -> Self {
        Self {
            text: "Hello".to_owned(),
        }
    }
}

async fn greet(State(greeting): State<Arc<Greeting>>, Json(name): Json<String>) -> Json<String> {
    Json(format!("{}, {name}!", greeting.text))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().init();

    let config = LoadedConfig::load()?;
    let server: ServerConfig = config.get()?;
    let greeting: Greeting = config.get()?;

    let app = Router::new()
        .route("/greet", greet)
        .limits(Limits::new().timeout(Duration::from_secs(30)))
        .config(&config)?
        .layer(middleware::Layers::new())
        .with_state(Arc::new(greeting));

    let listener = TcpListener::bind(&server.address).await?;
    twite::serve(listener, app).await?;
    Ok(())
}
