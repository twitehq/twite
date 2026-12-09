//! Endpoints, what [`Router::route`](crate::Router::route) takes, and their
//! limits.
//!
//! An endpoint answers `POST` requests to its path. It is a handler function
//! taking extractors, or an [`Endpoint`] made from one:
//!
//! - [`batch(f)`](crate::batch::batch), which batches requests;
//! - [`task(e)`](crate::task::task), which runs another endpoint in the
//!   background;
//! - any of them with limits of its own: a timeout, a body size limit and a
//!   concurrency limit, set with [`EndpointExt`] on a handler function and with
//!   [`Endpoint`]'s methods on the others.
//!
//! ```
//! use std::time::Duration;
//!
//! use axum::body::Bytes;
//! use twite_runtime::Router;
//! use twite_runtime::batch::{Batch, batch};
//! use twite_runtime::endpoint::{EndpointExt as _, MIB};
//! use twite_runtime::task::task;
//!
//! async fn transcribe(audio: Bytes) -> String {
//!     audio.len().to_string()
//! }
//!
//! async fn lengths(Batch(texts): Batch<String>) -> Batch<String> {
//!     texts.iter().map(|text| text.len().to_string()).collect()
//! }
//!
//! let app: Router = Router::new()
//!     .route(
//!         "/transcribe",
//!         transcribe
//!             .timeout(Duration::from_mins(5))
//!             .max_body_size(100 * MIB)
//!             .max_concurrency(4),
//!     )
//!     .route("/lengths", batch(lengths).max_batch_size(64))
//!     .route(
//!         "/index",
//!         task(batch(lengths)).timeout(Duration::from_hours(1)),
//!     );
//! ```
//!
//! # Limits
//!
//! An endpoint enforces its own limits. Where it sets none, the application's
//! apply: the outermost router's [`Limits`], set with
//! [`Router::limits`](crate::Router::limits), or else a 60-second timeout
//! and a 2 MiB body size limit.
//!
//! The configuration takes precedence over the code, so a deployment can
//! change limits without rebuilding: its `[server]` section over the
//! application's, and its `[routes."/path"]` sections over an endpoint's:
//!
//! ```toml
//! [routes."/transcribe"]
//! timeout = "10m"
//! max_body_size = "200 MiB"
//! ```

mod limits;

use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

use aide::operation::OperationHandler;
use axum::handler::Handler;
use axum::routing::{MethodRouter, post};

pub(crate) use self::limits::{
    Defaults, RouteTimeout, ServerLimits, apply as limits_layer, body_error, enforce_defaults,
    is_too_large,
};
pub use self::limits::{GIB, KIB, Limits, MIB};
use crate::openapi::{Documented, OperationInput, OperationOutput};

/// An endpoint with settings: a [`batch`](crate::batch::batch), a
/// [`task`](crate::task::task), or a limited handler.
///
/// A handler function gets limits from [`EndpointExt`]. See the [module
/// documentation](self).
///
/// `K` is the kind of endpoint, whose own settings, such as a batch's
/// [`max_batch_size`](Self::max_batch_size), are methods of
/// `Endpoint<K>` too.
#[derive(Clone)]
#[must_use]
pub struct Endpoint<K> {
    pub(crate) kind: K,
    limits: Limits,
    text: Text,
}

/// The text of an endpoint's operation in the OpenAPI document.
#[derive(Debug, Clone, Default)]
struct Text {
    summary: Option<String>,
    description: Option<String>,
    tags: Vec<String>,
}

impl<K> Endpoint<K> {
    pub(crate) fn new(kind: K) -> Self {
        Self {
            kind,
            limits: Limits::new(),
            text: Text::default(),
        }
    }

    /// Changes the endpoint's kind, keeping its settings.
    pub(crate) fn map<K2>(self, change: impl FnOnce(K) -> K2) -> Endpoint<K2> {
        Endpoint {
            kind: change(self.kind),
            limits: self.limits,
            text: self.text,
        }
    }

    /// Sets the summary of the endpoint's operation in the
    /// [OpenAPI document](crate::openapi), a short line.
    pub fn summary(mut self, summary: impl Into<String>) -> Self {
        self.text.summary = Some(summary.into());
        self
    }

    /// Sets the description of the endpoint's operation in the
    /// [OpenAPI document](crate::openapi), which may use Markdown.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.text.description = Some(description.into());
        self
    }

    /// Adds a tag to the endpoint's operation in the
    /// [OpenAPI document](crate::openapi), which groups operations.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.text.tags.push(tag.into());
        self
    }

    /// Sets how long a request may take before it is answered with a
    /// [`Timeout`](twite_core::ErrorKind::Timeout) error, replacing the
    /// application's. The time counts until
    /// the response starts, so a streamed body may take longer. For a
    /// [task](crate::task), it is how long the task may run.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.limits = self.limits.timeout(timeout);
        self
    }

    /// Sets the largest request body accepted, in bytes, replacing the
    /// application's.
    pub const fn max_body_size(mut self, bytes: usize) -> Self {
        self.limits = self.limits.max_body_size(bytes);
        self
    }

    /// Sets how many requests to the endpoint may be handled at once.
    /// Requests over the limit are answered at once with an
    /// [`Overloaded`](twite_core::ErrorKind::Overloaded) error, not queued.
    /// The application's concurrency limit, `server.max_concurrency`, still
    /// counts them.
    ///
    /// # Panics
    ///
    /// If `max_concurrency` is 0, which would reject every request.
    pub const fn max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.limits = self.limits.max_concurrency(max_concurrency);
        self
    }

    /// Sets the limits `limits` sets, such as limits shared by several
    /// endpoints. The ones it leaves unset keep the endpoint's.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits.over(self.limits);
        self
    }
}

impl<K> fmt::Debug for Endpoint<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// Sets the limits and text of a handler function, as in
/// `classify.timeout(..)`.
///
/// It makes the function an [`Endpoint`]. See the [module documentation](self).
///
/// It is implemented for every type a handler can be, but only handlers can
/// be routed.
pub trait EndpointExt: Sized {
    /// See [`Endpoint::timeout`].
    fn timeout(self, timeout: Duration) -> Endpoint<Self> {
        Endpoint::new(self).timeout(timeout)
    }

    /// See [`Endpoint::max_body_size`].
    fn max_body_size(self, bytes: usize) -> Endpoint<Self> {
        Endpoint::new(self).max_body_size(bytes)
    }

    /// See [`Endpoint::max_concurrency`].
    ///
    /// # Panics
    ///
    /// If `max_concurrency` is 0.
    fn max_concurrency(self, max_concurrency: usize) -> Endpoint<Self> {
        Endpoint::new(self).max_concurrency(max_concurrency)
    }

    /// See [`Endpoint::limits`].
    fn limits(self, limits: Limits) -> Endpoint<Self> {
        Endpoint::new(self).limits(limits)
    }

    /// See [`Endpoint::summary`].
    fn summary(self, summary: impl Into<String>) -> Endpoint<Self> {
        Endpoint::new(self).summary(summary)
    }

    /// See [`Endpoint::description`].
    fn description(self, description: impl Into<String>) -> Endpoint<Self> {
        Endpoint::new(self).description(description)
    }

    /// See [`Endpoint::tag`].
    fn tag(self, tag: impl Into<String>) -> Endpoint<Self> {
        Endpoint::new(self).tag(tag)
    }
}

impl<H: Clone + Send + 'static> EndpointExt for H {}

/// What [`Router::route`](crate::Router::route) takes: a handler or an
/// [`Endpoint`].
///
/// A handler is a function taking extractors. axum's method routers are
/// handlers too but are not endpoints; route by method with an [`axum::Router`]
/// in [`Router::merge`](crate::Router::merge).
///
/// Every endpoint is documented in the application's
/// [OpenAPI document](crate::openapi), from its types: a handler's arguments
/// implement [`OperationInput`] and its response [`OperationOutput`].
///
/// `M` tells apart the kinds of endpoint it is implemented for; it is
/// inferred.
#[diagnostic::on_unimplemented(
    message = "this cannot be an endpoint",
    label = "an endpoint is a handler function or an `Endpoint`, not a method router",
    note = "endpoints answer POST; for other methods, merge an `axum::Router` with `Router::merge`",
    note = "every argument of a handler implements `openapi::OperationInput`, and its response \
            `openapi::OperationOutput`, so that it is documented: JSON types derive \
            `schemars::JsonSchema`, and a response is a concrete type, not `impl IntoResponse`"
)]
pub trait IntoEndpoint<M, S>: Sized {
    /// The endpoint's routes, for an endpoint at `path`.
    #[doc(hidden)]
    fn into_routes(self, path: &str) -> EndpointRoutes<S>;
}

/// What an endpoint makes of itself at a path: its handler, its limits, the
/// routes that come with it, and their operations in the OpenAPI document.
#[doc(hidden)]
pub struct EndpointRoutes<S> {
    pub(crate) handler: MethodRouter<S>,
    pub(crate) limits: Limits,
    /// The handler's operation.
    pub(crate) operation: Documented,
    /// Routes that come with it, such as a task's.
    pub(crate) extra: Option<axum::Router<S>>,
    /// The operations of the routes that come with it.
    pub(crate) extra_operations: Vec<Documented>,
}

impl<S> EndpointRoutes<S> {
    /// The routes of an endpoint that is only a handler.
    pub(crate) fn handler(handler: MethodRouter<S>, operation: Documented) -> Self {
        Self {
            handler,
            limits: Limits::new(),
            operation,
            extra: None,
            extra_operations: Vec::new(),
        }
    }
}

impl<S> fmt::Debug for EndpointRoutes<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointRoutes")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// A handler function is an endpoint, documented from its argument and
/// return types.
impl<H, T, I, O, S> IntoEndpoint<(T, I, O), S> for H
where
    H: Handler<T, S> + OperationHandler<I, O>,
    T: HandlerMarker + 'static,
    I: OperationInput + 'static,
    O: OperationOutput + 'static,
    S: Clone + Send + Sync + 'static,
{
    fn into_routes(self, path: &str) -> EndpointRoutes<S> {
        EndpointRoutes::handler(post(self), Documented::post::<I, O>(path))
    }
}

/// The [`IntoEndpoint`] marker of an [`Endpoint`].
#[doc(hidden)]
#[derive(Debug)]
pub struct WithSettings<M>(PhantomData<fn() -> M>);

impl<K, M, S> IntoEndpoint<WithSettings<M>, S> for Endpoint<K>
where
    K: IntoEndpoint<M, S>,
{
    fn into_routes(self, path: &str) -> EndpointRoutes<S> {
        let mut routes = self.kind.into_routes(path);
        routes.limits = self.limits.over(routes.limits);
        let text = self.text;
        routes.operation = routes.operation.map(move |_, operation| {
            if text.summary.is_some() {
                operation.summary.clone_from(&text.summary);
            }
            if text.description.is_some() {
                operation.description.clone_from(&text.description);
            }
            operation.tags.extend(text.tags.iter().cloned());
        });
        routes
    }
}

/// The marker of a handler function that can be an endpoint; see
/// [`IntoEndpoint`].
#[doc(hidden)]
pub trait HandlerMarker: sealed::Sealed {}

mod sealed {
    pub trait Sealed {}
}

impl sealed::Sealed for ((),) {}
impl HandlerMarker for ((),) {}

/// Implements [`HandlerMarker`] for the markers of axum's function handlers,
/// `(M, T1, …, Tn)` for 1 to 16 arguments.
macro_rules! handler_markers {
    ($($ty:ident),*) => {
        impl<M, $($ty,)*> sealed::Sealed for (M, $($ty,)*) {}
        impl<M, $($ty,)*> HandlerMarker for (M, $($ty,)*) {}
    };
}

handler_markers!(T1);
handler_markers!(T1, T2);
handler_markers!(T1, T2, T3);
handler_markers!(T1, T2, T3, T4);
handler_markers!(T1, T2, T3, T4, T5);
handler_markers!(T1, T2, T3, T4, T5, T6);
handler_markers!(T1, T2, T3, T4, T5, T6, T7);
handler_markers!(T1, T2, T3, T4, T5, T6, T7, T8);
handler_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9);
handler_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10);
handler_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11);
handler_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12);
handler_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13);
handler_markers!(T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14);
handler_markers!(
    T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14, T15
);
handler_markers!(
    T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14, T15, T16
);
