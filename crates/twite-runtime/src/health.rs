//! Health probes for liveness and readiness, over [`Check`]s.
//!
//! [`Probes`], served by [`Router::health`](crate::Router::health): a
//! liveness probe, [`LIVEZ`], and a readiness probe, [`READYZ`].

use std::fmt;
use std::sync::{Arc, OnceLock};

use axum::http::StatusCode;
use axum::routing::get;
use twite_core::Error;
use twite_core::check::{Check, CheckStatus};

/// The path of the liveness probe, unless set with
/// [`Probes::liveness_path`].
pub const LIVEZ: &str = "/livez";

/// The path of the readiness probe, unless set with
/// [`Probes::readiness_path`].
pub const READYZ: &str = "/readyz";

/// The code of the readiness probe's error while a check is not up.
pub const NOT_READY: &str = "not_ready";

/// The code of the liveness probe's error once a check failed.
pub const NOT_LIVE: &str = "not_live";

/// The checks of the application's models, set when it is built.
pub(crate) type ModelChecks = Arc<OnceLock<Vec<Arc<dyn Check>>>>;

/// A service's health probes, and the [`Check`]s they watch.
///
/// [`Router::health`](crate::Router::health) serves them. Both probes watch
/// every model the application [registers](crate::Router::model), and the
/// checks given here.
///
/// The two answer different questions. Liveness: should the process be
/// restarted? Readiness: should it be sent requests now? Both read the same
/// [`CheckStatus`] two ways:
///
/// | Status | Readiness | Liveness |
/// |---|---|---|
/// | [`Starting`](CheckStatus::Starting) | fails | passes |
/// | [`Up`](CheckStatus::Up) | passes | passes |
/// | [`Failed`](CheckStatus::Failed) | fails | fails |
///
/// So readiness waits for every model to load and warm up, and liveness
/// fails once one failed to, for a supervisor, such as Kubernetes, to restart
/// the process: twite does not exit on its own.
///
/// ```
/// use serde::Deserialize;
/// use twite_runtime::Router;
/// use twite_runtime::config::Config;
/// use twite_runtime::extract::{Model, Text};
/// use twite_runtime::health::Probes;
/// use twite_runtime::model::{Load, ModelConfig};
///
/// struct Embedder;
///
/// #[derive(Clone, Deserialize)]
/// struct EmbedderConfig {}
///
/// // What `#[derive(Config)]` with `#[config(model)]` writes.
/// impl Config for EmbedderConfig {
///     const SECTION: &str = "models.embedder";
/// }
///
/// impl ModelConfig for EmbedderConfig {
///     const NAME: &str = "embedder";
/// }
///
/// impl Load for Embedder {
///     type Config = EmbedderConfig;
///
///     async fn load(_: EmbedderConfig) -> twite_core::Result<Self> {
///         Ok(Self)
///     }
/// }
///
/// async fn embed(_: Model<Embedder>) -> Text {
///     Text::from("embedded")
/// }
///
/// let app: Router = Router::new()
///     .route("/embed", embed)
///     .model::<Embedder>()
///     .health(Probes::new());
/// ```
#[derive(Clone)]
#[must_use]
pub struct Probes {
    readiness: Vec<Arc<dyn Check>>,
    liveness: Vec<Arc<dyn Check>>,
    readiness_path: String,
    liveness_path: String,
}

impl Probes {
    /// Probes that watch the application's models only.
    pub fn new() -> Self {
        Self {
            readiness: Vec::new(),
            liveness: Vec::new(),
            readiness_path: READYZ.to_owned(),
            liveness_path: LIVEZ.to_owned(),
        }
    }

    /// Adds a check readiness waits for: it fails until the check is
    /// [`Up`](CheckStatus::Up), and again whenever it is not.
    pub fn readiness(mut self, check: impl Check + 'static) -> Self {
        self.readiness.push(Arc::new(check));
        self
    }

    /// Adds a check liveness watches: it fails once the check is
    /// [`Failed`](CheckStatus::Failed), so that a supervisor restarts the
    /// process.
    pub fn liveness(mut self, check: impl Check + 'static) -> Self {
        self.liveness.push(Arc::new(check));
        self
    }

    /// Sets the readiness probe's path, [`READYZ`] unless set.
    pub fn readiness_path(mut self, path: impl Into<String>) -> Self {
        self.readiness_path = path.into();
        self
    }

    /// Sets the liveness probe's path, [`LIVEZ`] unless set.
    pub fn liveness_path(mut self, path: impl Into<String>) -> Self {
        self.liveness_path = path.into();
        self
    }

    /// The probes' paths.
    pub(crate) fn paths(&self) -> [&str; 2] {
        [self.readiness_path.as_str(), self.liveness_path.as_str()]
    }

    /// The probes' routes, `GET` at their paths, watching `models` too once
    /// the application is built.
    pub(crate) fn routes<S>(self, models: &ModelChecks) -> axum::Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        let Self {
            readiness,
            liveness,
            readiness_path,
            liveness_path,
        } = self;
        let (ready_models, live_models) = (Arc::clone(models), Arc::clone(models));
        axum::Router::new()
            .route(
                &readiness_path,
                get(move || std::future::ready(ready(watched(&readiness, &ready_models)))),
            )
            .route(
                &liveness_path,
                get(move || std::future::ready(live(watched(&liveness, &live_models)))),
            )
    }
}

impl Default for Probes {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Probes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Probes")
            .field("readiness", &self.readiness.len())
            .field("liveness", &self.liveness.len())
            .field("readiness_path", &self.readiness_path)
            .field("liveness_path", &self.liveness_path)
            .finish()
    }
}

/// A probe's checks: its own, and the models'.
fn watched<'a>(
    own: &'a [Arc<dyn Check>],
    models: &'a ModelChecks,
) -> impl Iterator<Item = &'a Arc<dyn Check>> {
    own.iter().chain(models.get().into_iter().flatten())
}

/// The names of the checks with each status, reading each status once, so
/// that a check changing meanwhile is in one list or the other.
fn observe<'a>(checks: impl Iterator<Item = &'a Arc<dyn Check>>) -> (String, String) {
    let (mut starting, mut failed) = (Vec::new(), Vec::new());
    for check in checks {
        match check.status() {
            CheckStatus::Starting => starting.push(check.name()),
            CheckStatus::Failed => failed.push(check.name()),
            CheckStatus::Up => {}
        }
    }
    (starting.join(", "), failed.join(", "))
}

/// The readiness probe: ready once every check is up.
fn ready<'a>(checks: impl Iterator<Item = &'a Arc<dyn Check>>) -> Result<StatusCode, Error> {
    let (starting, failed) = observe(checks);
    let message = match (starting.is_empty(), failed.is_empty()) {
        (true, true) => return Ok(StatusCode::OK),
        (false, true) => format!("Not ready: {starting} still starting."),
        (true, false) => format!("Not ready: {failed} failed."),
        (false, false) => format!("Not ready: {starting} still starting, {failed} failed."),
    };
    Err(Error::unavailable(message).with_code(NOT_READY))
}

/// The liveness probe: alive until a check fails.
fn live<'a>(checks: impl Iterator<Item = &'a Arc<dyn Check>>) -> Result<StatusCode, Error> {
    let (_, failed) = observe(checks);
    if failed.is_empty() {
        Ok(StatusCode::OK)
    } else {
        Err(Error::unavailable(format!("Not alive: {failed} failed.")).with_code(NOT_LIVE))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::Duration;

    use axum::http::StatusCode;
    use twite_core::check::{self, Check, CheckStatus};

    use super::{NOT_LIVE, NOT_READY, Probes};
    use crate::Router;
    use crate::model::Load;
    use crate::testing::get;

    /// A check whose status the test sets: 0 starting, 1 up, 2 failed.
    fn switch(name: &'static str) -> (Arc<AtomicU8>, impl Check + 'static) {
        let state = Arc::new(AtomicU8::new(0));
        let check = check::from_fn(name, {
            let state = Arc::clone(&state);
            move || match state.load(Ordering::SeqCst) {
                0 => CheckStatus::Starting,
                1 => CheckStatus::Up,
                _ => CheckStatus::Failed,
            }
        });
        (state, check)
    }

    #[tokio::test]
    async fn without_checks_both_probes_pass() {
        let app = axum::Router::from(Router::new().health(Probes::new()));

        assert_eq!(get(&app, "/livez").await.status, StatusCode::OK);
        assert_eq!(get(&app, "/readyz").await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_probes_read_the_same_status_two_ways() {
        let (model, check) = switch("model");
        let check = Arc::new(check);
        let probes = Probes::new().readiness(Arc::clone(&check)).liveness(check);
        let app = axum::Router::from(Router::new().health(probes));

        // Starting: alive, not ready.
        assert_eq!(get(&app, "/livez").await.status, StatusCode::OK);
        let reply = get(&app, "/readyz").await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["code"], NOT_READY);
        let message = reply.body["message"].as_str().unwrap();
        assert!(message.contains("model still starting"), "{message}");

        model.store(1, Ordering::SeqCst);
        assert_eq!(get(&app, "/livez").await.status, StatusCode::OK);
        assert_eq!(get(&app, "/readyz").await.status, StatusCode::OK);

        model.store(2, Ordering::SeqCst);
        let reply = get(&app, "/livez").await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["code"], NOT_LIVE);
        assert_eq!(get(&app, "/readyz").await.body["code"], NOT_READY);
    }

    #[tokio::test]
    async fn liveness_watches_only_its_own_checks() {
        let (reranker, check) = switch("reranker");
        reranker.store(2, Ordering::SeqCst);
        let app = axum::Router::from(Router::new().health(Probes::new().readiness(check)));

        assert_eq!(get(&app, "/livez").await.status, StatusCode::OK);
        assert_eq!(
            get(&app, "/readyz").await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test(start_paused = true)]
    async fn both_probes_watch_the_registered_models() {
        struct Embedder;

        crate::testing::model_settings!(EmbedderConfig = "embedder");

        impl Load for Embedder {
            type Config = EmbedderConfig;

            async fn load(_: EmbedderConfig) -> twite_core::Result<Self> {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(Self)
            }
        }

        let (cache, check) = switch("cache");
        cache.store(1, Ordering::SeqCst);
        let app = axum::Router::from(
            Router::new()
                .model::<Embedder>()
                .health(Probes::new().readiness(check)),
        );

        let reply = get(&app, "/readyz").await;
        let message = reply.body["message"].as_str().unwrap();
        assert!(message.contains("embedder still starting"), "{message}");
        assert!(!message.contains("cache"), "{message}");
        assert_eq!(get(&app, "/livez").await.status, StatusCode::OK);

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(get(&app, "/readyz").await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_paths_can_be_changed() {
        let probes = Probes::new()
            .liveness_path("/healthz")
            .readiness_path("/ready");
        let app = axum::Router::from(Router::new().health(probes));

        assert_eq!(get(&app, "/healthz").await.status, StatusCode::OK);
        assert_eq!(get(&app, "/ready").await.status, StatusCode::OK);
        assert_eq!(get(&app, "/livez").await.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn readiness_reads_each_check_once() {
        // Failed, then up, then failed again, read after read.
        let reads = Arc::new(AtomicU8::new(0));
        let flapping = check::from_fn("flapping", {
            let reads = Arc::clone(&reads);
            move || {
                if reads.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                    CheckStatus::Failed
                } else {
                    CheckStatus::Up
                }
            }
        });
        let app = axum::Router::from(Router::new().health(Probes::new().readiness(flapping)));

        let reply = get(&app, "/readyz").await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }
}
