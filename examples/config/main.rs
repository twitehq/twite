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

use axum::extract::State;
use serde::Deserialize;
use tokio::net::TcpListener;
use twite::config::{Config, ServerConfig};
use twite::endpoint::Limits;
use twite::extract::Json;
use twite::{Router, middleware};

/// The application's own `[greeting]` section.
#[derive(Debug, Deserialize)]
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

    let config = Config::load()?;
    let server: ServerConfig = config.section("server")?;
    let greeting: Greeting = config.section("greeting")?;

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
