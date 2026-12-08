//! Health probes: [`Probes`] serves a liveness probe, [`LIVEZ`], and a
//! readiness probe, [`READYZ`].
//!
//! The two answer different questions. Liveness: should the process be
//! restarted? Readiness: should it be sent requests now? Both watch
//! [`Check`]s, such as a [`ModelHandle`], and read the same
//! [`CheckStatus`] two ways:
//!
//! | Status | Readiness | Liveness |
//! |---|---|---|
//! | [`Starting`](CheckStatus::Starting) | fails | passes |
//! | [`Up`](CheckStatus::Up) | passes | passes |
//! | [`Failed`](CheckStatus::Failed) | fails | fails |
//!
//! Which probe watches which check is the service's choice: a model that
//! failed to load fails liveness only if liveness watches it, so the process
//! is restarted to load it again.
//!
//! ```
//! use axum::extract::FromRef;
//! use twite_runtime::Router;
//! use twite_runtime::extract::{Model, ModelHandle};
//! use twite_runtime::health::Probes;
//!
//! struct Embedder;
//! struct Reranker;
//!
//! #[derive(Clone, FromRef)]
//! struct App {
//!     embedder: ModelHandle<Embedder>,
//!     reranker: ModelHandle<Reranker>,
//! }
//!
//! async fn embed(_: Model<Embedder>) -> &'static str {
//!     "embedded"
//! }
//!
//! let probes = Probes::new()
//!     .readiness_model::<Embedder>()
//!     .readiness_model::<Reranker>()
//!     .liveness_model::<Embedder>();
//!
//! let app: Router = Router::new()
//!     .route("/embed", embed)
//!     .merge(probes.routes())
//!     .with_state(App {
//!         embedder: ModelHandle::new(Embedder),
//!         reranker: ModelHandle::new(Reranker),
//!     });
//! ```
//!
//! A model the state does not hold does not compile:
//!
//! ```compile_fail,E0277
//! use twite_runtime::Router;
//! use twite_runtime::extract::ModelHandle;
//! use twite_runtime::health::Probes;
//!
//! struct Embedder;
//! struct Reranker;
//!
//! let app: Router = Router::new()
//!     .merge(Probes::new().readiness_model::<Reranker>().routes())
//!     .with_state(ModelHandle::new(Embedder));
//! ```

use std::fmt;
use std::sync::Arc;

use axum::extract::{FromRef, State};
use axum::http::StatusCode;
use axum::routing::get;
use twite_core::Error;
use twite_core::check::{Check, CheckStatus};

use crate::Router;
use crate::extract::ModelHandle;

/// The path of the liveness probe, unless set with
/// [`Probes::liveness_path`].
pub const LIVEZ: &str = "/livez";

/// The path of the readiness probe, unless set with
/// [`Probes::readiness_path`].
pub const READYZ: &str = "/readyz";

/// The code of the readiness probe's error while a check is starting or
/// failed.
pub const NOT_READY: &str = "not_ready";

/// The code of the liveness probe's error once a check failed.
pub const NOT_LIVE: &str = "not_live";

/// A check a probe watches: given, or read from the state on each probe.
type Watched<S> = Arc<dyn Fn(&S) -> Arc<dyn Check> + Send + Sync>;

/// A service's health probes, and the [`Check`]s they watch; see the [module
/// documentation](self).
///
/// `S` is the state of the router the probes are merged into, which the
/// checks of [`readiness_model`](Self::readiness_model) and
/// [`liveness_model`](Self::liveness_model) are read from.
#[must_use]
pub struct Probes<S = ()> {
    readiness: Vec<Watched<S>>,
    liveness: Vec<Watched<S>>,
    readiness_path: String,
    liveness_path: String,
}

impl<S> Probes<S>
where
    S: Clone + Send + Sync + 'static,
{
    /// Probes that watch nothing: both answer `200 OK` while the process
    /// serves requests.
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
        self.readiness.push(given(check));
        self
    }

    /// Adds a check liveness watches: it fails once the check is
    /// [`Failed`](CheckStatus::Failed), so the process is restarted.
    pub fn liveness(mut self, check: impl Check + 'static) -> Self {
        self.liveness.push(given(check));
        self
    }

    /// Adds the model `M` to the checks readiness waits for: its
    /// [`ModelHandle`], read from the state. It compiles only if the state
    /// holds one.
    pub fn readiness_model<M>(mut self) -> Self
    where
        M: Send + Sync + 'static,
        ModelHandle<M>: FromRef<S>,
    {
        self.readiness.push(model::<S, M>());
        self
    }

    /// Adds the model `M` to the checks liveness watches, so that the process
    /// is restarted if it fails to load: its [`ModelHandle`], read from the
    /// state. It compiles only if the state holds one.
    pub fn liveness_model<M>(mut self) -> Self
    where
        M: Send + Sync + 'static,
        ModelHandle<M>: FromRef<S>,
    {
        self.liveness.push(model::<S, M>());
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

    /// The probes' routes, `GET` at their paths, to merge into a router.
    /// Layers added to the router after merging wrap them, and the
    /// application's limits do not apply to them.
    pub fn routes(&self) -> Router<S> {
        let readiness: Arc<[Watched<S>]> = self.readiness.clone().into();
        let liveness: Arc<[Watched<S>]> = self.liveness.clone().into();
        let routes = axum::Router::new()
            .route(
                &self.readiness_path,
                get(move |State(state): State<S>| {
                    std::future::ready(ready(&checks(&readiness, &state)))
                }),
            )
            .route(
                &self.liveness_path,
                get(move |State(state): State<S>| {
                    std::future::ready(live(&checks(&liveness, &state)))
                }),
            );
        Router::unlimited(
            routes,
            [self.readiness_path.as_str(), self.liveness_path.as_str()],
        )
    }
}

impl<S> Default for Probes<S>
where
    S: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<S> Clone for Probes<S> {
    fn clone(&self) -> Self {
        Self {
            readiness: self.readiness.clone(),
            liveness: self.liveness.clone(),
            readiness_path: self.readiness_path.clone(),
            liveness_path: self.liveness_path.clone(),
        }
    }
}

impl<S> fmt::Debug for Probes<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Probes")
            .field("readiness", &self.readiness.len())
            .field("liveness", &self.liveness.len())
            .field("readiness_path", &self.readiness_path)
            .field("liveness_path", &self.liveness_path)
            .finish()
    }
}

/// A check given as a value.
fn given<S>(check: impl Check + 'static) -> Watched<S> {
    let check: Arc<dyn Check> = Arc::new(check);
    Arc::new(move |_: &S| Arc::clone(&check))
}

/// The model `M`'s handle, read from the state.
fn model<S, M>() -> Watched<S>
where
    M: Send + Sync + 'static,
    ModelHandle<M>: FromRef<S>,
{
    Arc::new(|state: &S| Arc::new(ModelHandle::<M>::from_ref(state)) as Arc<dyn Check>)
}

/// The checks a probe watches, for this state.
fn checks<S>(watched: &[Watched<S>], state: &S) -> Vec<Arc<dyn Check>> {
    watched.iter().map(|watch| watch(state)).collect()
}

/// The names of the checks with `status`, joined.
fn named(checks: &[Arc<dyn Check>], status: CheckStatus) -> String {
    checks
        .iter()
        .filter(|check| check.status() == status)
        .map(Check::name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The readiness probe: ready once every check is up.
fn ready(checks: &[Arc<dyn Check>]) -> Result<StatusCode, Error> {
    let starting = named(checks, CheckStatus::Starting);
    let failed = named(checks, CheckStatus::Failed);
    let message = match (starting.is_empty(), failed.is_empty()) {
        (true, true) => return Ok(StatusCode::OK),
        (false, true) => format!("Not ready: {starting} still starting."),
        (true, false) => format!("Not ready: {failed} failed."),
        (false, false) => format!("Not ready: {starting} still starting, {failed} failed."),
    };
    Err(Error::unavailable(message).with_code(NOT_READY))
}

/// The liveness probe: alive until a check fails.
fn live(checks: &[Arc<dyn Check>]) -> Result<StatusCode, Error> {
    let failed = named(checks, CheckStatus::Failed);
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

    use axum::extract::FromRef;
    use axum::http::{Method, StatusCode};
    use twite_core::Check;
    use twite_core::check::{self, CheckStatus};

    use super::{NOT_LIVE, NOT_READY, Probes};
    use crate::Router;
    use crate::extract::ModelHandle;
    use crate::testing::{Reply, request, send};

    async fn get(app: &axum::Router, path: &str) -> Reply {
        send(app, request(Method::GET, path, None)).await
    }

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
        let app = axum::Router::from(Router::new().merge(Probes::new().routes()));

        assert_eq!(get(&app, "/livez").await.status, StatusCode::OK);
        assert_eq!(get(&app, "/readyz").await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_probes_read_the_same_status_two_ways() {
        let (model, check) = switch("model");
        let check = Arc::new(check);
        let probes = Probes::new().readiness(Arc::clone(&check)).liveness(check);
        let app = axum::Router::from(Router::new().merge(probes.routes()));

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
        let app = axum::Router::from(Router::new().merge(Probes::new().readiness(check).routes()));

        assert_eq!(get(&app, "/livez").await.status, StatusCode::OK);
        assert_eq!(
            get(&app, "/readyz").await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn models_are_read_from_the_state() {
        struct Embedder;
        struct Reranker;

        #[derive(Clone, FromRef)]
        struct App {
            embedder: ModelHandle<Embedder>,
            reranker: ModelHandle<Reranker>,
        }

        let embedder = ModelHandle::pending();
        let probes = Probes::new()
            .readiness_model::<Embedder>()
            .readiness_model::<Reranker>()
            .liveness_model::<Embedder>();
        let app = axum::Router::from(Router::new().merge(probes.routes()).with_state(App {
            embedder: embedder.clone(),
            reranker: ModelHandle::new(Reranker),
        }));

        let reply = get(&app, "/readyz").await;
        let message = reply.body["message"].as_str().unwrap();
        assert!(message.contains("Embedder still starting"), "{message}");
        assert!(!message.contains("Reranker"), "{message}");
        assert_eq!(get(&app, "/livez").await.status, StatusCode::OK);

        embedder.set(Embedder).ok().unwrap();
        assert_eq!(get(&app, "/readyz").await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_paths_can_be_changed() {
        let probes = Probes::new()
            .liveness_path("/healthz")
            .readiness_path("/ready");
        let app = axum::Router::from(Router::new().merge(probes.routes()));

        assert_eq!(get(&app, "/healthz").await.status, StatusCode::OK);
        assert_eq!(get(&app, "/ready").await.status, StatusCode::OK);
        assert_eq!(get(&app, "/livez").await.status, StatusCode::NOT_FOUND);
    }
}
