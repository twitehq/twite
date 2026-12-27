//! [`batch`] and [`batch_blocking`]: batch functions as endpoints.

use std::any::TypeId;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use axum::extract::{FromRef, MatchedPath, Request};
use axum::response::Response;
use axum::routing::post;
use tower::{Layer as _, Service as _};
use twite_core::Error;

use super::blocking::blocking;
use super::items::Batch;
use super::layer::{BatchLayer, Batcher};
use super::output::{BatchOutput, Grouped, replicate};
use super::schedule::{Adaptive, Fixed, Schedule, ScheduleExt as _, WarmUp};
use crate::config::RouterConfig;
use crate::endpoint::{Endpoint, EndpointRoutes, IntoEndpoint};
use crate::extract::{FromRequest, Model, State};
use crate::model::{Accepted, Instances, Load, Registry, WeakRegistry};
use crate::openapi::{self};
use crate::response::IntoResponse;
use crate::sealed::Spec;

/// Turns a batch function into an endpoint that takes one request at a time.
///
/// A batch function is an `async fn` that takes a [`Batch<In>`], optionally
/// after a [`State<T>`] or a [`Model<M>`], and returns a [`BatchOutput`] such
/// as [`Batch<Out>`] or `twite::Result<Batch<Out>>`. `In` is an extractor
/// applied to each request, such as `Json<T>`, and `Out` is each request's
/// response:
///
/// ```
/// use std::sync::Arc;
/// use std::time::Duration;
///
/// use twite_runtime::Router;
/// use twite_runtime::batch::{Batch, Fixed, batch};
/// use twite_runtime::extract::{Json, State};
///
/// struct Model;
///
/// impl Model {
///     fn embed(&self, text: &str) -> Vec<f32> {
///         vec![text.len() as f32]
///     }
/// }
///
/// async fn embed(
///     State(model): State<Arc<Model>>,
///     Batch(texts): Batch<Json<String>>,
/// ) -> Batch<Json<Vec<f32>>> {
///     texts
///         .iter()
///         .map(|Json(text)| Json(model.embed(text)))
///         .collect()
/// }
///
/// let app: Router = Router::new()
///     .route("/embed", batch(embed))
///     .route(
///         "/embed-fixed",
///         batch(embed).schedule(Fixed::new(Duration::from_millis(5))),
///     )
///     .with_state(Arc::new(Model));
/// ```
///
/// Each request is extracted on its own; a request whose extractor rejects
/// it gets the rejection and never joins a batch. The rest wait for their
/// batch, which runs the function, and get their own output, or the error
/// for the whole batch, or a batching error (see the [module
/// documentation](super#errors)).
///
/// A function of a [`Model<M>`] runs on the instance its requests use: a
/// [task](crate::task)'s request on the one its task took, in a batch with
/// the requests of tasks that took the same one; the others on the one that
/// serves, waiting for it while it loads.
///
/// The batcher starts on the endpoint's first request and is shared by its
/// clones in an application, so a route has one batcher; to share one
/// between routes, register the same `batch(..)` value on both. The
/// application owns it: dropping the application stops it.
pub fn batch<F, T>(function: F) -> Endpoint<Batched<F, T>> {
    Endpoint::new(Batched {
        function,
        layer: BatchLayer::default(),
        custom_schedule: false,
        batcher: Arc::default(),
        marker: PhantomData,
    })
}

/// Like [`batch`], for a blocking batch function.
///
/// Such as one that calls into ONNX Runtime or burn. Its batches run on a
/// thread of their own.
pub fn batch_blocking<F, T>(function: F) -> Endpoint<Batched<BlockingFn<F>, T>> {
    batch(BlockingFn(function))
}

/// A blocking batch function; see [`batch_blocking`].
#[derive(Debug, Clone, Copy)]
pub struct BlockingFn<F>(F);

/// The kind of a batch [`Endpoint`]; see [`batch`].
#[must_use]
pub struct Batched<F, T> {
    function: F,
    layer: BatchLayer<(), ()>,
    /// Whether the code set a schedule other than [`Adaptive`] or [`Fixed`],
    /// which the configuration then leaves alone.
    custom_schedule: bool,
    /// What its clones share: the key of its batcher in an application,
    /// which owns its batchers, one per endpoint, as clones of an endpoint
    /// can serve in several, with their own state and models.
    batcher: Arc<()>,
    marker: PhantomData<fn() -> T>,
}

/// The settings of a batch endpoint.
impl<F, T> Endpoint<Batched<F, T>> {
    /// Sets the [`Schedule`]: by default, [`Adaptive`] with a
    /// [warm-up](super::ScheduleExt::warm_up) of 3 batches.
    pub fn schedule<S>(self, schedule: S) -> Self
    where
        S: Schedule + Clone + Sync,
    {
        self.map(|batched| batched.schedule(schedule))
    }

    /// Sets the largest number of requests in one batch, 32 by default.
    ///
    /// # Panics
    ///
    /// If `max_batch_size` is 0.
    pub fn max_batch_size(self, max_batch_size: usize) -> Self {
        self.map(|batched| batched.with_layer(|layer| layer.max_batch_size(max_batch_size)))
    }

    /// Sets how many requests may wait at once, 1024 by default.
    ///
    /// # Panics
    ///
    /// If `max_queue` is 0.
    pub fn max_queue(self, max_queue: usize) -> Self {
        self.map(|batched| batched.with_layer(|layer| layer.max_queue(max_queue)))
    }
}

impl<F, T> Batched<F, T> {
    fn schedule<S>(self, schedule: S) -> Self
    where
        S: Schedule + Clone + Sync,
    {
        // The schedules the configuration may replace. Keep in sync with
        // those `configure` builds and `batch` defaults to.
        let built_in = [
            TypeId::of::<Adaptive>(),
            TypeId::of::<Fixed>(),
            TypeId::of::<WarmUp<Adaptive>>(),
            TypeId::of::<WarmUp<Fixed>>(),
        ];
        let custom = !built_in.contains(&TypeId::of::<S>());
        let mut batched = self.with_layer(|layer| layer.schedule(schedule));
        batched.custom_schedule = custom;
        batched
    }

    /// Changes the settings. The handler gets a batcher of its own, so
    /// clones made before keep theirs.
    fn with_layer(self, change: impl FnOnce(BatchLayer<(), ()>) -> BatchLayer<(), ()>) -> Self {
        Self {
            layer: change(self.layer),
            batcher: Arc::default(),
            ..self
        }
    }

    /// The handler's batcher in the application of `registry`, which owns
    /// it, started with `state` on its first use there, named after the route
    /// of that first request, and configured for that route.
    fn batcher<S>(
        &self,
        state: &S,
        registry: &Registry,
        route: &str,
        config: Option<&RouterConfig>,
    ) -> Batcher<Queued<F::Input>, F::Output>
    where
        F: BatchFn<T, S>,
        S: Clone + Send + Sync + 'static,
    {
        let endpoint = Arc::as_ptr(&self.batcher) as usize;
        registry.batcher(endpoint, || {
            let layer = self.configure(self.layer.cast().name(route), route, config);
            self.function
                .clone()
                .into_batcher(state.clone(), registry.downgrade(), layer)
        })
    }

    /// Applies the configuration for `route` over the settings from code;
    /// see [`BatchConfig`](crate::config::BatchConfig).
    fn configure<In, Out>(
        &self,
        mut layer: BatchLayer<In, Out>,
        route: &str,
        config: Option<&RouterConfig>,
    ) -> BatchLayer<In, Out> {
        let Some(config) = config else {
            return layer;
        };
        let settings = config.batch_for(route);
        if let Some(max_batch_size) = settings.max_batch_size {
            layer = layer.max_batch_size(max_batch_size.get());
        }
        if let Some(max_queue) = settings.max_queue {
            layer = layer.max_queue(max_queue.get());
        }
        if self.custom_schedule {
            return layer;
        }
        // `warm_up` alone keeps the code's schedule: it only sets the warm-up
        // of a configured one.
        let warm_up = settings.warm_up.unwrap_or(3);
        match (settings.max_wait, settings.max_latency) {
            (Some(max_wait), _) => layer.schedule(Fixed::new(max_wait).warm_up(warm_up)),
            (None, Some(max_latency)) => {
                layer.schedule(Adaptive::new(max_latency).warm_up(warm_up))
            }
            (None, None) => layer,
        }
    }
}

impl<F: Clone, T> Clone for Batched<F, T> {
    fn clone(&self) -> Self {
        Self {
            function: self.function.clone(),
            layer: self.layer.clone(),
            custom_schedule: self.custom_schedule,
            batcher: Arc::clone(&self.batcher),
            marker: PhantomData,
        }
    }
}

impl<F, T> fmt::Debug for Batched<F, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Batched")
            .field("layer", &self.layer)
            .finish_non_exhaustive()
    }
}

/// The [`IntoEndpoint`] marker of a batch endpoint.
#[doc(hidden)]
#[derive(Debug)]
pub struct BatchEndpoint<M, T>(PhantomData<fn() -> (M, T)>);

/// A batch endpoint is documented as one item's request and response: each
/// request is one item.
impl<F, T, S, M> IntoEndpoint<BatchEndpoint<M, T>, S> for Batched<F, T>
where
    F: BatchFn<T, S>,
    F::Input: FromRequest<S, M>,
    F::Output: IntoResponse,
    S: Clone + Send + Sync + 'static,
    T: 'static,
    M: 'static,
{
    fn into_routes(self, path: &str) -> EndpointRoutes<S> {
        EndpointRoutes::handler(post(BatchHandler(self)), path, describe::<F, T, S, M>)
    }
}

/// A batch endpoint's spec: one item's request and reply, the error of a
/// batch failing as a whole, which answers every request of the batch, and
/// the models the function uses.
fn describe<F, T, S, M>(spec: &mut Spec<'_>)
where
    F: BatchFn<T, S>,
    F::Input: FromRequest<S, M>,
    F::Output: IntoResponse,
{
    F::Output::describe(spec);
    F::Input::describe(spec);
    F::describe(spec);
    spec.document(|ctx, operation| {
        let error = openapi::error_response(ctx, "The batch failed, with this error.");
        openapi::merge_response(operation, None, error);
    });
}

/// A batch endpoint as an axum handler.
struct BatchHandler<F, T>(Batched<F, T>);

impl<F: Clone, T> Clone for BatchHandler<F, T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<F, T, S, M> axum::handler::Handler<(M, T), S> for BatchHandler<F, T>
where
    F: BatchFn<T, S>,
    F::Input: FromRequest<S, M>,
    F::Output: IntoResponse,
    S: Clone + Send + Sync + 'static,
    T: 'static,
    M: 'static,
{
    type Future = Pin<Box<dyn Future<Output = Response> + Send>>;

    fn call(self, request: Request, state: S) -> Self::Future {
        Box::pin(async move {
            // The route and configuration are read only to start the batcher.
            let extensions = request.extensions();
            let route = crate::telemetry::route(extensions.get::<MatchedPath>());
            let config = extensions.get::<Arc<RouterConfig>>().map(AsRef::as_ref);
            let Some(registry) = extensions.get::<Registry>() else {
                let error = Error::internal("the application's registry is not set up");
                return axum::response::IntoResponse::into_response(error);
            };
            // A new request is refused while a model the batch uses loads, as
            // at any endpoint; once queued, it waits for the model.
            if extensions.get::<Accepted>().is_none()
                && let Err(error) = F::admit(registry)
            {
                return axum::response::IntoResponse::into_response(error);
            }
            // A task's request runs on the instances its task took.
            let accepted = extensions
                .get::<Accepted>()
                .map(|Accepted(instances)| instances.clone());
            let mut batcher = self.0.batcher(&state, registry, route, config);
            let input = match F::Input::from_request(request, &state).await {
                Ok(input) => input,
                Err(rejection) => return axum::response::IntoResponse::into_response(rejection),
            };
            match batcher.call(Queued { input, accepted }).await {
                Ok(output) => output.into_response(),
                Err(error) => axum::response::IntoResponse::into_response(error),
            }
        })
    }
}

/// A function that runs a batch, as [`batch`] and [`batch_blocking`] take.
///
/// It is an `async fn` taking a [`Batch`], optionally after a [`State`] or a
/// [`Model`], or the same as a blocking `fn` in a [`BlockingFn`].
///
/// `T` tells apart the shapes of function it is implemented for; it is
/// inferred.
pub trait BatchFn<T, S>: Clone + Send + Sync + 'static {
    /// The extractor applied to each request, such as `Json<T>`.
    type Input: Send + 'static;
    /// The response for each request.
    type Output: Send + 'static;

    /// Starts a batcher that runs this function with `state` and the
    /// application's `registry`.
    #[doc(hidden)]
    fn into_batcher(
        self,
        state: S,
        registry: WeakRegistry,
        layer: BatchLayer<Queued<Self::Input>, Self::Output>,
    ) -> Batcher<Queued<Self::Input>, Self::Output>;

    /// Adds the models it uses to the endpoint's spec.
    #[doc(hidden)]
    fn describe(spec: &mut Spec<'_>) {
        let _ = spec;
    }

    /// Whether a new request may join a batch: not while a model it uses
    /// loads, or failed.
    #[doc(hidden)]
    fn admit(registry: &Registry) -> Result<(), Error> {
        let _ = registry;
        Ok(())
    }
}

impl<F, Fut, R, In, S> BatchFn<(Batch<In>,), S> for F
where
    F: Fn(Batch<In>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
    R: BatchOutput + Send + 'static,
    R::Item: Send + 'static,
    In: Send + 'static,
{
    type Input = In;
    type Output = R::Item;

    fn into_batcher(
        self,
        _: S,
        _: WeakRegistry,
        layer: BatchLayer<Queued<In>, R::Item>,
    ) -> Batcher<Queued<In>, R::Item> {
        layer.layer(tower::service_fn(move |inputs: Vec<Queued<In>>| {
            let function = self.clone();
            let inputs = Queued::inputs(inputs);
            async move { Ok::<_, Infallible>(function(Batch(inputs)).await) }
        }))
    }
}

impl<F, Fut, R, In, St, S> BatchFn<(State<St>, Batch<In>), S> for F
where
    F: Fn(State<St>, Batch<In>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
    R: BatchOutput + Send + 'static,
    R::Item: Send + 'static,
    In: Send + 'static,
    St: FromRef<S> + Send + 'static,
    S: Send + Sync + 'static,
{
    type Input = In;
    type Output = R::Item;

    fn into_batcher(
        self,
        state: S,
        _: WeakRegistry,
        layer: BatchLayer<Queued<In>, R::Item>,
    ) -> Batcher<Queued<In>, R::Item> {
        layer.layer(tower::service_fn(move |inputs: Vec<Queued<In>>| {
            let function = self.clone();
            let shared = State(St::from_ref(&state));
            let inputs = Queued::inputs(inputs);
            async move { Ok::<_, Infallible>(function(shared, Batch(inputs)).await) }
        }))
    }
}

impl<F, R, In, S> BatchFn<(Batch<In>,), S> for BlockingFn<F>
where
    F: Fn(Batch<In>) -> R + Clone + Send + Sync + 'static,
    R: BatchOutput + Send + 'static,
    R::Item: Send + 'static,
    In: Send + 'static,
{
    type Input = In;
    type Output = R::Item;

    fn into_batcher(
        self,
        _: S,
        _: WeakRegistry,
        layer: BatchLayer<Queued<In>, R::Item>,
    ) -> Batcher<Queued<In>, R::Item> {
        let function = self.0;
        layer.layer(blocking(move |inputs: Vec<Queued<In>>| {
            function(Batch(Queued::inputs(inputs)))
        }))
    }
}

impl<F, R, In, St, S> BatchFn<(State<St>, Batch<In>), S> for BlockingFn<F>
where
    F: Fn(State<St>, Batch<In>) -> R + Clone + Send + Sync + 'static,
    R: BatchOutput + Send + 'static,
    R::Item: Send + 'static,
    In: Send + 'static,
    St: FromRef<S> + Send + 'static,
    S: Send + Sync + 'static,
{
    type Input = In;
    type Output = R::Item;

    fn into_batcher(
        self,
        state: S,
        _: WeakRegistry,
        layer: BatchLayer<Queued<In>, R::Item>,
    ) -> Batcher<Queued<In>, R::Item> {
        let function = self.0;
        layer.layer(blocking(move |inputs: Vec<Queued<In>>| {
            function(State(St::from_ref(&state)), Batch(Queued::inputs(inputs)))
        }))
    }
}

impl<F, Fut, R, In, M, S> BatchFn<(Model<M>, Batch<In>), S> for F
where
    F: Fn(Model<M>, Batch<In>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
    R: BatchOutput + Send + 'static,
    R::Item: Send + 'static,
    In: Send + 'static,
    M: Load,
    S: Send + Sync + 'static,
{
    type Input = In;
    type Output = R::Item;

    fn into_batcher(
        self,
        _: S,
        registry: WeakRegistry,
        layer: BatchLayer<Queued<In>, R::Item>,
    ) -> Batcher<Queued<In>, R::Item> {
        layer.layer(tower::service_fn(move |inputs: Vec<Queued<In>>| {
            let function = self.clone();
            let registry = registry.clone();
            async move {
                let run = |model, inputs| {
                    let function = function.clone();
                    async move { Ok(function(model, Batch(inputs)).await) }
                };
                Ok::<_, Infallible>(on_instances::<M, _, _, _>(&registry, inputs, run).await)
            }
        }))
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.uses::<M>();
    }

    fn admit(registry: &Registry) -> Result<(), Error> {
        Model::<M>::from_registry(Some(registry)).map(drop)
    }
}

impl<F, R, In, M, S> BatchFn<(Model<M>, Batch<In>), S> for BlockingFn<F>
where
    F: Fn(Model<M>, Batch<In>) -> R + Clone + Send + Sync + 'static,
    R: BatchOutput + Send + 'static,
    R::Item: Send + 'static,
    In: Send + 'static,
    M: Load,
    S: Send + Sync + 'static,
{
    type Input = In;
    type Output = R::Item;

    fn into_batcher(
        self,
        _: S,
        registry: WeakRegistry,
        layer: BatchLayer<Queued<In>, R::Item>,
    ) -> Batcher<Queued<In>, R::Item> {
        let function = self.0;
        let worker =
            blocking(move |(model, inputs): (Model<M>, Vec<In>)| function(model, Batch(inputs)));
        layer.layer(tower::service_fn(move |inputs: Vec<Queued<In>>| {
            let worker = worker.clone();
            let registry = registry.clone();
            async move {
                let run = |model, inputs| {
                    let mut worker = worker.clone();
                    async move { worker.call((model, inputs)).await }
                };
                Ok::<_, Infallible>(on_instances::<M, _, _, _>(&registry, inputs, run).await)
            }
        }))
    }

    fn admit(registry: &Registry) -> Result<(), Error> {
        Model::<M>::from_registry(Some(registry)).map(drop)
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.uses::<M>();
    }
}

/// A request's input as it waits for its batch, with the instances its
/// task took if it is a task's. Public for [`BatchFn`]'s hidden method, but
/// in a private module, so no one outside can name it.
pub struct Queued<In> {
    input: In,
    accepted: Option<Instances>,
}

impl<In> Queued<In> {
    /// The inputs alone, for a function that uses no model.
    fn inputs(queued: Vec<Self>) -> Vec<In> {
        queued.into_iter().map(|queued| queued.input).collect()
    }
}

impl<In> fmt::Debug for Queued<In> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Queued")
            .field("task", &self.accepted.is_some())
            .finish_non_exhaustive()
    }
}

/// Runs a batch of a function of `M` through `run`, once per instance:
/// task requests on the instance their task took, the others on the one
/// that serves now. While it loads, they wait for it after the task batches
/// ran, so they hold no instance a replacement waits for. A task whose
/// model had failed gets its error.
async fn on_instances<M, In, R, Fut>(
    registry: &WeakRegistry,
    queued: Vec<Queued<In>>,
    mut run: impl FnMut(Model<M>, Vec<In>) -> Fut,
) -> Grouped<R::Item>
where
    M: Load,
    R: BatchOutput,
    Fut: Future<Output = Result<R, Error>>,
{
    /// The requests that run on one instance, by their index.
    struct Group<M, In> {
        model: Model<M>,
        indices: Vec<usize>,
        inputs: Vec<In>,
    }

    fn join<M, In>(groups: &mut Vec<Group<M, In>>, model: Model<M>, index: usize, input: In) {
        match groups
            .iter_mut()
            .find(|group| group.model.generation() == model.generation())
        {
            Some(group) => {
                group.indices.push(index);
                group.inputs.push(input);
            }
            None => groups.push(Group {
                model,
                indices: vec![index],
                inputs: vec![input],
            }),
        }
    }

    let mut results: Vec<Option<Result<R::Item, Error>>> =
        std::iter::repeat_with(|| None).take(queued.len()).collect();
    let mut groups = Vec::new();
    let mut others = Vec::new();
    for (index, Queued { input, accepted }) in queued.into_iter().enumerate() {
        match accepted.as_ref().and_then(Instances::get::<M>) {
            Some(Ok(loaded)) => join(&mut groups, Model::of(loaded), index, input),
            Some(Err(error)) => results[index] = Some(Err(error)),
            None => others.push((index, input)),
        }
    }
    // The registry only for this: what waits holds the model, not it.
    let mut waiting = None;
    if !others.is_empty() {
        let registry = registry.upgrade();
        match Model::<M>::now(registry.as_ref()) {
            Some(Ok(model)) => {
                for (index, input) in others {
                    join(&mut groups, model.clone(), index, input);
                }
            }
            Some(Err(error)) => {
                let indices = others.into_iter().map(|(index, _)| index).collect();
                place::<R>(&mut results, indices, Err(error));
            }
            // Their requests were accepted: a model loading is waited for.
            None => waiting = Some((Model::<M>::when_ready(registry.as_ref()), others)),
        }
    }

    for group in groups {
        let outputs = run(group.model, group.inputs).await;
        place(&mut results, group.indices, outputs);
    }
    if let Some((model, others)) = waiting {
        let (indices, inputs): (Vec<_>, Vec<_>) = others.into_iter().unzip();
        let outputs = match model.await {
            Ok(model) => run(model, inputs).await,
            Err(error) => Err(error),
        };
        place(&mut results, indices, outputs);
    }

    Grouped(
        results
            .into_iter()
            .map(|result| result.expect("every request of the batch is answered"))
            .collect(),
    )
}

/// Answers the requests at `indices` with the outputs of their batch.
fn place<R: BatchOutput>(
    results: &mut [Option<Result<R::Item, Error>>],
    indices: Vec<usize>,
    outputs: Result<R, Error>,
) {
    let len = indices.len();
    let outputs = match outputs {
        Ok(outputs) => outputs.into_results(len),
        Err(error) => replicate(error, len),
    };
    for (index, output) in indices.into_iter().zip(outputs) {
        results[index] = Some(output);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::extract::Request;
    use axum::http::{Method, StatusCode};
    use serde_json::Value;
    use twite_core::{Error, Result};

    use crate::batch::test_support::{FullOnly, MS, Sizes};
    use crate::batch::{Batch, Fixed, batch, batch_blocking};
    use crate::config::LoadedConfig;
    use crate::endpoint::IntoEndpoint;
    use crate::extract::{Json, State};
    use crate::{Router, testing};

    /// Doubles each request's number, recording the size of every batch.
    async fn double(
        State(sizes): State<Sizes>,
        Batch(inputs): Batch<Json<u32>>,
    ) -> Batch<Json<u32>> {
        sizes.lock().unwrap().push(inputs.len());
        inputs.into_iter().map(|Json(n)| Json(n * 2)).collect()
    }

    fn post_json(path: &str, body: &str) -> Request {
        testing::request(Method::POST, path, Some(body))
    }

    /// Sends every request at once, and returns the statuses and bodies in
    /// order.
    async fn send_all(app: &axum::Router, requests: Vec<Request>) -> Vec<(StatusCode, Value)> {
        testing::send_all(app, requests)
            .await
            .into_iter()
            .map(|reply| (reply.status, reply.body))
            .collect()
    }

    fn app(sizes: &Sizes) -> axum::Router {
        Router::new()
            .route("/double", batch(double).schedule(Fixed::new(MS * 10)))
            .with_state(Arc::clone(sizes))
            .into()
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_requests_share_a_batch() {
        let sizes = Sizes::default();
        let app = app(&sizes);

        let requests = (1..=3)
            .map(|n| post_json("/double", &n.to_string()))
            .collect();
        let responses = send_all(&app, requests).await;

        assert_eq!(
            responses,
            [
                (StatusCode::OK, Value::from(2)),
                (StatusCode::OK, Value::from(4)),
                (StatusCode::OK, Value::from(6)),
            ],
        );
        assert_eq!(*sizes.lock().unwrap(), [3]);
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_requests_never_join_a_batch() {
        let sizes = Sizes::default();
        let app = app(&sizes);

        let responses = send_all(
            &app,
            vec![post_json("/double", "\"seven\""), post_json("/double", "7")],
        )
        .await;

        assert_eq!(responses[0].0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(responses[1], (StatusCode::OK, Value::from(14)));
        assert_eq!(*sizes.lock().unwrap(), [1]);
    }

    #[tokio::test(start_paused = true)]
    async fn per_item_errors_answer_their_own_request() {
        async fn halve(Batch(inputs): Batch<Json<u32>>) -> Batch<Result<Json<u32>>> {
            inputs
                .into_iter()
                .map(|Json(n)| {
                    if n % 2 == 0 {
                        Ok(Json(n / 2))
                    } else {
                        Err(Error::invalid_input("odd"))
                    }
                })
                .collect()
        }
        let app: axum::Router = Router::new()
            .route("/halve", batch(halve).schedule(Fixed::new(MS * 10)))
            .into();

        let responses = send_all(
            &app,
            vec![post_json("/halve", "4"), post_json("/halve", "3")],
        )
        .await;

        assert_eq!(responses[0], (StatusCode::OK, Value::from(2)));
        assert_eq!(responses[1].0, StatusCode::BAD_REQUEST);
        assert_eq!(responses[1].1["message"], "odd");
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_error_answers_every_request() {
        async fn broken(_: Batch<Json<u32>>) -> Result<Batch<Json<u32>>> {
            Err(Error::unavailable("model unloaded"))
        }
        let app: axum::Router = Router::new()
            .route("/broken", batch(broken).schedule(Fixed::new(MS * 10)))
            .into();

        let responses = send_all(
            &app,
            vec![post_json("/broken", "1"), post_json("/broken", "2")],
        )
        .await;

        for (status, body) in responses {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["kind"], "unavailable");
        }
    }

    // Real time: with the clock paused, tokio would skip ahead to the request
    // timeout while the blocking thread runs.
    #[tokio::test]
    async fn blocking_batch_functions_run_on_their_own_thread() {
        fn double_blocking(
            State(sizes): State<Sizes>,
            Batch(inputs): Batch<Json<u32>>,
        ) -> Batch<Json<u32>> {
            assert_eq!(std::thread::current().name(), Some("twite-blocking"));
            sizes.lock().unwrap().push(inputs.len());
            inputs.into_iter().map(|Json(n)| Json(n * 2)).collect()
        }
        let sizes = Sizes::default();
        let app: axum::Router = Router::new()
            .route(
                "/double",
                batch_blocking(double_blocking).schedule(Fixed::new(MS * 10)),
            )
            .with_state(Arc::clone(&sizes))
            .into();

        let responses = send_all(
            &app,
            vec![post_json("/double", "1"), post_json("/double", "2")],
        )
        .await;

        assert_eq!(
            responses,
            [
                (StatusCode::OK, Value::from(2)),
                (StatusCode::OK, Value::from(4))
            ]
        );
        assert_eq!(*sizes.lock().unwrap(), [2]);
    }

    #[tokio::test(start_paused = true)]
    async fn batch_functions_take_a_model() {
        use crate::extract::Model;
        use crate::model::{Load, MODEL_LOADING};

        struct Factor(u32);

        crate::testing::model_settings!(FactorConfig = "factor");

        impl Load for Factor {
            type Config = FactorConfig;

            async fn load(_: FactorConfig) -> Result<Self, Error> {
                tokio::time::sleep(MS * 100).await;
                Ok(Self(3))
            }
        }

        async fn scale(factor: Model<Factor>, Batch(inputs): Batch<Json<u32>>) -> Batch<Json<u32>> {
            inputs
                .into_iter()
                .map(|Json(n)| Json(n * factor.0))
                .collect()
        }
        let app: axum::Router = Router::new()
            .route("/scale", batch(scale).schedule(Fixed::new(MS * 10)))
            .model::<Factor>()
            .into();

        let reply = testing::post(&app, "/scale", "2").await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body["code"], MODEL_LOADING);

        tokio::time::sleep(MS * 200).await;
        let responses = send_all(
            &app,
            vec![post_json("/scale", "2"), post_json("/scale", "5")],
        )
        .await;
        assert_eq!(
            responses,
            [
                (StatusCode::OK, Value::from(6)),
                (StatusCode::OK, Value::from(15))
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn clones_of_one_endpoint_use_their_own_applications_models() {
        use serde::Deserialize;
        use twite_config::{Config, LoadedConfig};

        use crate::extract::Model;
        use crate::model::{Load, ModelConfig};

        struct Factor(u32);

        #[derive(Clone, Default, Deserialize)]
        struct FactorConfig {
            factor: u32,
        }

        impl Config for FactorConfig {
            const SECTION: &str = "models.factor";
        }

        impl ModelConfig for FactorConfig {
            const NAME: &str = "factor";
        }

        impl Load for Factor {
            type Config = FactorConfig;

            async fn load(config: FactorConfig) -> Result<Self, Error> {
                tokio::task::yield_now().await;
                Ok(Self(config.factor))
            }
        }

        async fn scale(factor: Model<Factor>, Batch(inputs): Batch<Json<u32>>) -> Batch<Json<u32>> {
            inputs
                .into_iter()
                .map(|Json(n)| Json(n * factor.0))
                .collect()
        }

        let endpoint = batch(scale).schedule(Fixed::new(MS * 10));
        let app = |factor: u32| -> axum::Router {
            let config = LoadedConfig::from_toml(&format!("[models.factor]\nfactor = {factor}"));
            Router::new()
                .route("/scale", endpoint.clone())
                .model::<Factor>()
                .config(&config.unwrap())
                .unwrap()
                .into()
        };
        let (three, seven) = (app(3), app(7));
        tokio::time::sleep(MS).await;

        assert_eq!(testing::post(&three, "/scale", "2").await.body, 6);
        assert_eq!(testing::post(&seven, "/scale", "2").await.body, 14);
    }

    /// A test that a task queued in a batch runs on the instance it took,
    /// though a reload swaps in the next before the batch runs, while a
    /// request in the same batch runs on the next; `$batch` makes the
    /// endpoint of a function of the model.
    macro_rules! a_task_keeps_its_instance {
        ($test:ident, $name:literal, $batch:ident, $scale:item) => {
            #[tokio::test(start_paused = true)]
            async fn $test() {
                use serde::Deserialize;
                use twite_config::Config;

                use crate::extract::Model;
                use crate::model::{Load, ModelConfig};
                use crate::task::task;

                struct Factor(u32);

                #[derive(Clone, PartialEq, Deserialize)]
                #[serde(default)]
                struct FactorConfig {
                    factor: u32,
                }

                impl Default for FactorConfig {
                    fn default() -> Self {
                        Self { factor: 3 }
                    }
                }

                impl Config for FactorConfig {
                    const SECTION: &str = concat!("models.", $name);
                }

                impl ModelConfig for FactorConfig {
                    const NAME: &str = $name;
                }

                impl Load for Factor {
                    type Config = FactorConfig;

                    async fn load(config: FactorConfig) -> Result<Self, Error> {
                        tokio::task::yield_now().await;
                        Ok(Self(config.factor))
                    }
                }

                $scale

                // One batcher for both routes, so they share batches.
                let scaling = $batch(scale).schedule(Fixed::new(MS * 100));
                let router = Router::new()
                    .route("/scale", scaling.clone())
                    .route("/task", task(scaling))
                    .model::<Factor>();
                let models = router.models();
                let app = axum::Router::from(router);
                tokio::time::sleep(MS).await;

                let submitted = testing::post(&app, "/task", "2").await;
                assert_eq!(submitted.status, StatusCode::ACCEPTED);
                let location = submitted.headers["location"].to_str().unwrap().to_owned();
                tokio::time::sleep(MS * 10).await;
                // The next instance, before the batch runs.
                let reloaded = models.reload_with::<Factor>(FactorConfig { factor: 7 });
                assert_eq!(reloaded.await.unwrap().generation, 2);

                let reply = testing::post(&app, "/scale", "5").await;
                assert_eq!(reply.body, 35, "a request runs on the next one");
                let result = testing::get(&app, &format!("{location}/result")).await;
                assert_eq!(result.status, StatusCode::OK, "{:?}", result.body);
                assert_eq!(result.body, 6, "the task runs on the one it took");

                // A replacement waits for the instance a queued task took,
                // which it runs on rather than wait for the replacement.
                let submitted = testing::post(&app, "/task", "2").await;
                let location = submitted.headers["location"].to_str().unwrap().to_owned();
                tokio::time::sleep(MS * 10).await;
                let replaced = models.replace_with::<Factor>(FactorConfig { factor: 9 });
                assert_eq!(replaced.await.unwrap().generation, 3);
                let result = testing::get(&app, &format!("{location}/result")).await;
                assert_eq!(result.body, 14, "{:?}", result.body);
            }
        };
    }

    a_task_keeps_its_instance!(
        a_queued_task_runs_on_the_instance_it_took,
        "factor_async",
        batch,
        async fn scale(factor: Model<Factor>, Batch(inputs): Batch<Json<u32>>) -> Batch<Json<u32>> {
            inputs
                .into_iter()
                .map(|Json(n)| Json(n * factor.0))
                .collect()
        }
    );

    a_task_keeps_its_instance!(
        a_queued_blocking_task_runs_on_the_instance_it_took,
        "factor_blocking",
        batch_blocking,
        #[expect(
            clippy::needless_pass_by_value,
            reason = "a blocking batch function takes its model"
        )]
        fn scale(factor: Model<Factor>, Batch(inputs): Batch<Json<u32>>) -> Batch<Json<u32>> {
            inputs
                .into_iter()
                .map(|Json(n)| Json(n * factor.0))
                .collect()
        }
    );

    #[tokio::test(start_paused = true)]
    async fn dropping_the_application_frees_its_batchers_and_models() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::extract::Model;
        use crate::model::Load;

        static FREED: AtomicUsize = AtomicUsize::new(0);

        struct Factor;

        impl Drop for Factor {
            fn drop(&mut self) {
                FREED.fetch_add(1, Ordering::SeqCst);
            }
        }

        crate::testing::model_settings!(FactorConfig = "factor");

        impl Load for Factor {
            type Config = FactorConfig;

            async fn load(_: FactorConfig) -> Result<Self, Error> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        async fn scale(_: Model<Factor>, Batch(inputs): Batch<Json<u32>>) -> Batch<Json<u32>> {
            inputs.into_iter().collect()
        }

        // An endpoint kept past the application, as a template.
        let endpoint = batch(scale).schedule(Fixed::new(MS * 10));
        let app: axum::Router = Router::new()
            .route("/scale", endpoint.clone())
            .model::<Factor>()
            .into();
        tokio::time::sleep(MS).await;
        assert_eq!(testing::post(&app, "/scale", "2").await.body, 2);

        drop(app);
        tokio::time::sleep(MS * 100).await;
        assert_eq!(FREED.load(Ordering::SeqCst), 1, "the model is freed");
        drop(endpoint);
    }

    #[tokio::test(start_paused = true)]
    async fn state_holding_the_models_does_not_keep_the_application() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::model::{Load, Models};

        static FREED: AtomicUsize = AtomicUsize::new(0);

        struct Kept;

        impl Drop for Kept {
            fn drop(&mut self) {
                FREED.fetch_add(1, Ordering::SeqCst);
            }
        }

        crate::testing::model_settings!(KeptConfig = "kept");

        impl Load for Kept {
            type Config = KeptConfig;

            async fn load(_: KeptConfig) -> Result<Self, Error> {
                tokio::task::yield_now().await;
                Ok(Self)
            }
        }

        // The batcher keeps the state, which holds the models.
        async fn echo(
            State(_): State<Models>,
            Batch(inputs): Batch<Json<u32>>,
        ) -> Batch<Json<u32>> {
            inputs.into_iter().collect()
        }

        let router = Router::new()
            .route("/echo", batch(echo).schedule(Fixed::new(MS * 10)))
            .model::<Kept>();
        let models = router.models();
        let app: axum::Router = router.with_state(models).into();
        tokio::time::sleep(MS).await;
        assert_eq!(testing::post(&app, "/echo", "2").await.body, 2);

        drop(app);
        tokio::time::sleep(MS * 100).await;
        assert_eq!(FREED.load(Ordering::SeqCst), 1, "the model is freed");
    }

    #[tokio::test(start_paused = true)]
    async fn each_app_has_its_own_batcher_and_state() {
        let (first, second) = (Sizes::default(), Sizes::default());
        let (first_app, second_app) = (app(&first), app(&second));

        testing::post(&first_app, "/double", "1").await;
        send_all(
            &second_app,
            vec![post_json("/double", "1"), post_json("/double", "2")],
        )
        .await;

        assert_eq!(*first.lock().unwrap(), [1]);
        assert_eq!(*second.lock().unwrap(), [2]);
    }

    #[tokio::test(start_paused = true)]
    async fn one_handler_value_shares_its_batcher_between_routes() {
        let sizes = Sizes::default();
        let handler = batch(double).schedule(Fixed::new(MS * 10));
        let app: axum::Router = Router::new()
            .route("/a", handler.clone())
            .route("/b", handler)
            .with_state(Arc::clone(&sizes))
            .into();

        send_all(&app, vec![post_json("/a", "1"), post_json("/b", "2")]).await;

        assert_eq!(*sizes.lock().unwrap(), [2]);
    }

    /// Sends `count` requests at once to the batch endpoint `endpoint` at `/b`,
    /// served with `config`, and returns the batch sizes.
    async fn batch_sizes<E, M>(endpoint: E, config: &str, count: u32) -> Vec<usize>
    where
        E: IntoEndpoint<M, Sizes>,
    {
        let sizes = Sizes::default();
        let app = axum::Router::from(
            Router::new()
                .route("/b", endpoint)
                .with_state(Arc::clone(&sizes))
                .config(&LoadedConfig::from_toml(config).unwrap())
                .unwrap(),
        );

        let requests = (0..count)
            .map(|n| post_json("/b", &n.to_string()))
            .collect();
        let responses = send_all(&app, requests).await;
        assert!(responses.iter().all(|(status, _)| status.is_success()));
        sizes.lock().unwrap().clone()
    }

    #[tokio::test(start_paused = true)]
    async fn configured_sizes_override_the_code() {
        let sizes = batch_sizes(
            batch(double).schedule(Fixed::new(MS * 10)),
            "[routes.\"/b\".batch]\nmax_batch_size = 2",
            3,
        )
        .await;

        assert_eq!(sizes, [2, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_configured_schedule_replaces_the_code_one() {
        // The code's default warm-up would run batches of 1 and 2; a fixed
        // schedule without warm-up takes all three in one.
        let sizes = batch_sizes(batch(double), "[batch]\nmax_wait = \"5ms\"\nwarm_up = 0", 3).await;

        assert_eq!(sizes, [3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_configured_warm_up_alone_keeps_the_code_schedule() {
        // Still `Fixed`, so the three requests share one batch.
        let sizes = batch_sizes(
            batch(double).schedule(Fixed::new(MS * 10)),
            "[batch]\nwarm_up = 5",
            3,
        )
        .await;

        assert_eq!(sizes, [3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_custom_schedule_keeps_its_own_but_takes_configured_sizes() {
        let sizes = batch_sizes(
            batch(double).schedule(FullOnly),
            "[batch]\nmax_wait = \"5ms\"\nmax_batch_size = 2",
            4,
        )
        .await;

        assert_eq!(sizes, [2, 2]);
    }
}
