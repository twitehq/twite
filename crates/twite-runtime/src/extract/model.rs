//! [`Model`] and [`ModelHandle`]: models in the application's state.
//!
//! A model lives in the state as a [`ModelHandle`], so a handler reaches it
//! with [`Model`] instead of [`State`](axum::extract::State). The state can be
//! the handle itself, or, for several models or other data, a struct deriving
//! axum's `FromRef`:
//!
//! ```
//! use axum::extract::FromRef;
//! use twite_runtime::Router;
//! use twite_runtime::extract::{Model, ModelHandle};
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
//! async fn embed(embedder: Model<Embedder>) -> &'static str {
//!     let _: &Embedder = &embedder;
//!     "embedded"
//! }
//!
//! let app: Router = Router::new().route("/embed", embed).with_state(App {
//!     embedder: ModelHandle::new(Embedder),
//!     reranker: ModelHandle::new(Reranker),
//! });
//! ```
//!
//! A handler asking for a model the state does not hold does not compile:
//!
//! ```compile_fail,E0277
//! use twite_runtime::Router;
//! use twite_runtime::extract::{Model, ModelHandle};
//!
//! struct Embedder;
//! struct Reranker;
//!
//! async fn rerank(_: Model<Reranker>) {}
//!
//! let app: Router = Router::new()
//!     .route("/rerank", rerank)
//!     .with_state(ModelHandle::new(Embedder));
//! ```
//!
//! A handle is a [`Check`]: give it to [`Probes`](crate::health::Probes)
//! for `/readyz` to wait for the model, and for `/livez` to fail if it fails
//! to load.
//!
//! A model can be loaded while the server starts, with
//! [`ModelHandle::load`] or [`ModelHandle::load_blocking`]: requests that need
//! it answer that it is loading until then, or that it failed.

use std::any::type_name;
use std::fmt;
use std::ops::Deref;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, OnceLock};

use axum::extract::{FromRef, FromRequestParts};
use axum::http::request::Parts;
use futures_util::FutureExt as _;
use twite_core::check::{Check, CheckStatus};
use twite_core::{Error, ErrorKind, Result};

/// The code of errors for requests to a model that is still loading.
pub const MODEL_LOADING: &str = "model_loading";

/// The code of errors for requests to a model that failed to load.
pub const MODEL_FAILED: &str = "model_failed";

/// A model in the application's state: loaded, loading, or failed to load.
/// Clones share the model.
///
/// [`load`](Self::load) and [`load_blocking`](Self::load_blocking) start
/// loading at once and return a handle that is loading until then. Requests
/// that need a loading model get an
/// [`Unavailable`](twite_core::ErrorKind::Unavailable) error with the code
/// [`MODEL_LOADING`]; once it failed, an
/// [`Internal`](twite_core::ErrorKind::Internal) error with the code
/// [`MODEL_FAILED`], and the cause is logged once. A handle is a
/// [`Check`] for the [health probes](crate::health).
pub struct ModelHandle<M> {
    /// Empty while loading; then the model, or why it failed to load.
    model: Arc<OnceLock<Result<M>>>,
}

impl<M> ModelHandle<M> {
    /// A handle to a loaded model.
    #[must_use]
    pub fn new(model: M) -> Self {
        Self {
            model: Arc::new(OnceLock::from(Ok(model))),
        }
    }

    /// A handle to a model provided later with [`set`](Self::set). Prefer
    /// [`load`](Self::load) or [`load_blocking`](Self::load_blocking), which
    /// also report a failed load.
    #[must_use]
    pub fn pending() -> Self {
        Self {
            model: Arc::default(),
        }
    }

    /// Provides the model of a [pending](Self::pending) handle.
    ///
    /// # Errors
    ///
    /// Gives `model` back if the handle already has a model or a failure.
    pub fn set(&self, model: M) -> Result<(), M> {
        self.model.set(Ok(model)).map_err(|already| match already {
            Ok(model) => model,
            Err(_) => unreachable!("`set` only stores models"),
        })
    }

    /// The model, once loaded.
    #[must_use]
    pub fn get(&self) -> Option<&M> {
        self.model.get().and_then(|model| model.as_ref().ok())
    }

    /// Whether the model is loaded.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.status() == CheckStatus::Up
    }

    /// Whether the model failed to load.
    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.status() == CheckStatus::Failed
    }

    pub(crate) fn status(&self) -> CheckStatus {
        match self.model.get() {
            None => CheckStatus::Starting,
            Some(Ok(_)) => CheckStatus::Up,
            Some(Err(_)) => CheckStatus::Failed,
        }
    }

    /// The handle, or the error for requests while the model is not loaded.
    fn loaded(&self) -> Result<Self> {
        match self.status() {
            CheckStatus::Up => Ok(self.clone()),
            CheckStatus::Starting => Err(Error::unavailable(format!(
                "The model `{}` is still loading.",
                type_name::<M>()
            ))
            .with_code(MODEL_LOADING)),
            CheckStatus::Failed => Err(Error::new(
                ErrorKind::Internal,
                format!("The model `{}` failed to load.", type_name::<M>()),
            )
            .with_code(MODEL_FAILED)),
        }
    }

    /// Stores how loading went, and logs it.
    fn finish(&self, outcome: std::thread::Result<Result<M>>) {
        let outcome = outcome.unwrap_or_else(|panic| Err(Error::from_panic(&*panic)));
        match &outcome {
            Ok(_) => tracing::info!(model = type_name::<M>(), "model loaded"),
            Err(error) => tracing::error!(
                model = type_name::<M>(),
                error = error as &dyn std::error::Error,
                "model failed to load"
            ),
        }
        // Only `pending` handles can be set elsewhere, and loaders make their
        // own handles, so the slot is empty.
        self.model.set(outcome).ok();
    }
}

impl<M: Send + Sync + 'static> ModelHandle<M> {
    /// Starts loading a model with an async loader, on a task of its own, and
    /// returns its handle, loading until the loader finishes.
    ///
    /// ```no_run
    /// use twite_core::Error;
    /// use twite_runtime::extract::ModelHandle;
    ///
    /// struct Embedder;
    ///
    /// async fn fetch_weights() -> std::io::Result<Embedder> {
    ///     Ok(Embedder)
    /// }
    ///
    /// # async fn run() {
    /// // Errors other than twite's are converted explicitly, as anywhere else.
    /// let embedder = ModelHandle::load(async {
    ///     fetch_weights().await.map_err(Error::internal)
    /// });
    /// # }
    /// ```
    ///
    /// A loader that fails, or panics, leaves the model failed.
    ///
    /// # Panics
    ///
    /// If called outside a tokio runtime.
    pub fn load<F, E>(loader: F) -> Self
    where
        F: Future<Output = Result<M, E>> + Send + 'static,
        E: Into<Error>,
    {
        let handle = Self::pending();
        let loading = handle.clone();
        tokio::spawn(async move {
            let outcome = AssertUnwindSafe(loader).catch_unwind().await;
            loading.finish(outcome.map(|result| result.map_err(Into::into)));
        });
        handle
    }

    /// Starts loading a model with a blocking loader, such as one reading
    /// weights from disk, on tokio's blocking thread pool, and returns its
    /// handle, loading until the loader returns.
    ///
    /// A loader that fails, or panics, leaves the model failed.
    ///
    /// # Panics
    ///
    /// If called outside a tokio runtime.
    pub fn load_blocking<F, E>(loader: F) -> Self
    where
        F: FnOnce() -> Result<M, E> + Send + 'static,
        E: Into<Error>,
    {
        let handle = Self::pending();
        let loading = handle.clone();
        tokio::task::spawn_blocking(move || {
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(loader));
            loading.finish(outcome.map(|result| result.map_err(Into::into)));
        });
        handle
    }
}

impl<M> Clone for ModelHandle<M> {
    fn clone(&self) -> Self {
        Self {
            model: Arc::clone(&self.model),
        }
    }
}

impl<M> fmt::Debug for ModelHandle<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelHandle")
            .field("model", &type_name::<M>())
            .field("ready", &self.is_ready())
            .finish()
    }
}

/// Extracts a loaded model from the application's state, where it is a
/// [`ModelHandle<M>`]. It dereferences to `M`.
///
/// It compiles only if the state holds a `ModelHandle<M>`, through axum's
/// `FromRef`. While the model is still loading, the request gets an
/// [`Unavailable`](twite_core::ErrorKind::Unavailable) error with the code
/// [`MODEL_LOADING`].
pub struct Model<M>(ModelHandle<M>);

impl<M> Model<M> {
    /// The handle the model came from.
    #[must_use]
    pub fn handle(&self) -> &ModelHandle<M> {
        &self.0
    }

    /// The model, from a handle known to be loaded.
    pub(crate) fn from_handle(handle: &ModelHandle<M>) -> Result<Self> {
        handle.loaded().map(Self)
    }
}

impl<M> Deref for Model<M> {
    type Target = M;

    fn deref(&self) -> &M {
        self.0
            .get()
            .expect("a `Model` is only made from a loaded handle")
    }
}

impl<M> Clone for Model<M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<M> fmt::Debug for Model<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Model").field(&type_name::<M>()).finish()
    }
}

impl<M, S> FromRequestParts<S> for Model<M>
where
    M: Send + Sync,
    ModelHandle<M>: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = Error;

    fn from_request_parts(_: &mut Parts, state: &S) -> impl Future<Output = Result<Self>> + Send {
        std::future::ready(Self::from_handle(&ModelHandle::from_ref(state)))
    }
}

/// A model is up once it is loaded, and failed if it failed to load. Its
/// name is its type's.
impl<M: Send + Sync> Check for ModelHandle<M> {
    fn name(&self) -> &str {
        type_name::<M>()
    }

    fn status(&self) -> CheckStatus {
        Self::status(self)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::{Method, StatusCode};
    use twite_core::Error;

    use super::{CheckStatus, MODEL_FAILED, MODEL_LOADING, Model, ModelHandle};
    use crate::Router;
    use crate::health::{NOT_READY, Probes, READYZ};
    use crate::testing::{request, send};

    /// Waits for a handle to stop loading, in real time, for blocking loaders.
    async fn settled<M>(handle: &ModelHandle<M>) {
        for _ in 0..400 {
            if handle.status() != CheckStatus::Starting {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the model is still loading");
    }

    fn app(handle: &ModelHandle<Echo>) -> axum::Router {
        Router::new()
            .route("/echo", echo)
            .merge(Probes::new().readiness(handle.clone()).routes())
            .with_state(handle.clone())
            .into()
    }

    #[derive(Debug, PartialEq)]
    struct Echo(&'static str);

    async fn echo(model: Model<Echo>) -> &'static str {
        let Echo(text) = *model;
        text
    }

    #[test]
    fn a_pending_handle_is_set_once() {
        let handle = ModelHandle::pending();
        let clone = handle.clone();
        assert!(!handle.is_ready());

        clone.set(Echo("hi")).unwrap();
        assert_eq!(handle.get(), Some(&Echo("hi")));
        assert_eq!(handle.set(Echo("again")), Err(Echo("again")));
    }

    #[tokio::test]
    async fn the_state_can_be_the_handle_itself() {
        let app: axum::Router = Router::new()
            .route("/echo", echo)
            .with_state(ModelHandle::new(Echo("hello")))
            .into();

        let reply = send(&app, request(Method::POST, "/echo", None)).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body, "hello");
    }

    #[tokio::test]
    async fn requests_wait_for_a_pending_model() {
        let handle = ModelHandle::pending();
        let app: axum::Router = Router::new()
            .route("/echo", echo)
            .with_state(handle.clone())
            .into();

        let reply = send(&app, request(Method::POST, "/echo", None)).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["code"], MODEL_LOADING);

        handle.set(Echo("loaded")).unwrap();
        let reply = send(&app, request(Method::POST, "/echo", None)).await;
        assert_eq!(reply.body, "loaded");
    }

    #[tokio::test(start_paused = true)]
    async fn an_async_loader_loads_in_the_background() {
        let handle = ModelHandle::load(async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok::<_, Error>(Echo("loaded"))
        });
        let app = app(&handle);

        assert_eq!(
            send(&app, request(Method::GET, READYZ, None)).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            send(&app, request(Method::POST, "/echo", None)).await.body["code"],
            MODEL_LOADING
        );

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(handle.is_ready());
        assert_eq!(
            send(&app, request(Method::GET, READYZ, None)).await.status,
            StatusCode::OK
        );
        assert_eq!(
            send(&app, request(Method::POST, "/echo", None)).await.body,
            "loaded"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_load_is_reported_by_requests_and_readyz() {
        let handle = ModelHandle::load(async {
            Err::<Echo, _>(Error::internal(std::io::Error::other("weights not found")))
        });
        tokio::time::sleep(Duration::from_millis(1)).await;
        let app = app(&handle);
        assert!(handle.is_failed());

        let reply = send(&app, request(Method::POST, "/echo", None)).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(reply.body["code"], MODEL_FAILED);
        assert!(
            !reply.body.to_string().contains("weights"),
            "{}",
            reply.body
        );

        let reply = send(&app, request(Method::GET, READYZ, None)).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["code"], NOT_READY);
        assert!(
            reply.body["message"].as_str().unwrap().contains("failed"),
            "{}",
            reply.body
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_loader_fails_the_model() {
        let handle = ModelHandle::<Echo>::load(async {
            panic!("broken loader");
            #[expect(unreachable_code, reason = "the loader needs a return type")]
            Ok::<_, Error>(Echo(""))
        });
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert!(handle.is_failed());
    }

    #[tokio::test]
    async fn a_blocking_loader_runs_on_the_blocking_pool() {
        let loaded = ModelHandle::load_blocking(|| {
            std::thread::sleep(Duration::from_millis(20));
            Ok::<_, Error>(Echo("blocking"))
        });
        let failed = ModelHandle::<Echo>::load_blocking(|| Err(Error::internal("no weights")));
        settled(&loaded).await;
        settled(&failed).await;

        assert_eq!(loaded.get(), Some(&Echo("blocking")));
        assert!(failed.is_failed());
    }
}
