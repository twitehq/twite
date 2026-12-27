# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Workspace scaffolding: the `twite`, `twite-core`, `twite-config`,
  `twite-runtime`, `twite-macros`, `twite-sqlite` and `twite-cli` crates, CI,
  security and release workflows, and the book.
- Examples, one feature each: `hello`, `models`, `batching`, `tasks`,
  `streaming`, `uploads`, `openapi` and `config`.
- `twite-macros`: `#[derive(FromMultipart)]`, re-exported by
  `twite-runtime` with the `macros` feature, with serde-style attributes:
  `rename`, `limit = "50 MiB"`, `content_type = "image/*"` and `default` on
  fields, `rename_all`, `deny_unknown_fields` and `crate` on the struct; a
  part's limit is in its schema, as bytes (`x-twite-max-bytes`), with its
  `413`. `twite` turns on `multipart` and `macros` by default.
- `twite-core`: the `Error` type (kind, code and message, serializable), its
  `ErrorKind` and a `Result` alias. With the `axum` feature, `Error` implements
  `IntoResponse` and converts from axum's extractor rejections, and with the
  `multipart` feature from its multipart ones. With the `openapi` feature,
  its schema and its OpenAPI responses.
  `check::Check`, what health probes watch, with its `check::CheckStatus`:
  starting, up or failed; `check::from_fn` makes one from a closure.
- `twite-sqlite`: `SqliteStore`, a task store in a SQLite database through
  diesel, with its table made by embedded migrations, so tasks survive
  restarts, opened at a path or with `SqliteStore::from_config` from
  the `[sqlite]` section. `twite` re-exports it as `twite::sqlite` with the
  `sqlite` feature.
- `twite-config`: `LoadedConfig`, a service's settings as a document of
  sections, loaded with figment by `LoadedConfig::load` from `twite.toml` or
  the file named by `TWITE_CONFIG`, then `TWITE_` environment variables
  (`TWITE_SERVER__TIMEOUT=30s`); a file that does not parse is an error
  when loaded. A section's settings are a `Config`, a
  type that names its section (`ServerConfig` is `[server]`), read with
  `LoadedConfig::get`; without its section it is read from an empty one, so
  required settings are errors and `#[serde(default)]` ones take defaults; `#[derive(Config)]`, with the `macros` feature, names
  it after the type; a section under a value that is not a table, such as
  `models = 1`, is an error. Components and the application read theirs
  alike; errors (`ConfigError`) name the setting and where it came from, and
  `ConfigErrorKind` tells a named file missing, a path that is not a file, a
  file that cannot be read, an invalid configuration and a reader's own error
  apart. `duration` and `size` serde
  helpers read `"60s"` or `"1h 30m"`, and `"100 MiB"`.
- `twite`: the facade. Each item has one import path: `Router`, `serve`,
  `Error` and the modules at the root, and one `health` module for the
  probes and the checks they watch.
- `twite-runtime`:
  - `config`: the sections the runtime reads, `ServerConfig`, `RouteConfig`,
    `BatchConfig` and `TasksConfig`, with unknown keys and conflicting
    schedules as errors;
  - `Router`: a service's endpoints. `route(path, handler)` makes
    `handler` answer `POST` on `path`; anything else axum can do goes in an
    `axum::Router` merged or nested in. Unknown paths and methods are
    answered with twite errors. The outermost router is the application:
    `tasks(..)` sets its `Tasks` (in memory by default), `limits(..)` its
    default `endpoint::Limits` (a 60-second timeout and a 2 MiB body size
    limit unless set, and an optional concurrency limit), and `config(..)`
    applies `[server]` over those limits, and route and batch overrides;
    merging or nesting a router with these settings panics. Converting it
    into an `axum::Router` builds the whole application, and resumes the
    pending tasks a durable store kept;
  - `extract`: the closed set of extractors an endpoint takes, behind the
    sealed `FromRequestParts` and `FromRequest`, named as axum's: bodies
    `Json<T>`, `Text` and `Binary`, the last argument; `Path<T>`,
    `Query<T>`, `State<T>` (through `FromRef`), `Model<M>`, and `Local<T>`,
    a value a tower layer put in the request's extensions. Every rejection
    is a twite `Error`;
  - `response`: the sealed `IntoResponse`, what an endpoint answers: `200
    OK` with `Json<T>`, `Text`, `Binary`, `()` or a stream, or an `Error`,
    whose kind gives the status. Anything else is a plain axum route;
  - `handler`: `Handler`, an endpoint's handler, an async function of
    twite's extractors, the body last, and a reply, which twite runs as an
    axum handler; and the `not_found` and `method_not_allowed` fallbacks;
  - `openapi`: the application's OpenAPI 3.1 document, made from its
    endpoints' extractors and replies, whose JSON types derive
    `schemars::JsonSchema`. `Router::openapi(OpenApi::new(..))`, an
    application setting, serves it at `/openapi.json` and, with a UI feature,
    a page to browse it at `/docs` (`docs_path(..)`, or `without_docs()`):
    `scalar`, `swagger` or `redoc`, each
    built into the binary, none by default, and only one at a time, which
    the application picks (builds with every feature, such as docs.rs's,
    set `--cfg twite_any_ui`).
    Batch endpoints document one item, task endpoints their `202 Accepted`
    answer, task routes and the `Prefer` and `Idempotency-Key` headers, and
    every endpoint the errors of its limits and an internal error. Path
    parameters follow the route: wildcards, escaped braces, and only the
    captured fields. Its server is the application's root, relative to the
    document, so paths resolve under a prefix it is served at;
    `summary`, `description` and `tag` set an endpoint's text. Multipart
    forms get their schema from `#[derive(FromMultipart)]`;
  - `middleware`: `handle_error` for middleware errors (timeouts, load
    shedding), `CatchPanicLayer` for panics, and `Layers`, the usual layers
    of an application: `TelemetryLayer` around `CatchPanicLayer`;
  - `batch`: `batch(f)` and `batch_blocking(f)` turn a batch function
    (`Batch<In>`, optionally after `State<T>`, to `Batch<Out>`) into an
    endpoint that batches concurrent requests, its batcher owned by the
    application, so dropping the application stops it; `BatchLayer` does the same
    for any `Service<Vec<In>>`, giving a `Batcher`. A `Schedule` decides
    when batches run: `Adaptive` (the default) learns batch latency and
    rejects requests that cannot meet a maximum latency, `Fixed` waits a
    fixed time, and custom schedules implement the trait.
    `ScheduleExt::warm_up(n)` runs the first `n` batches without waiting or
    rejecting, while the model initializes and the schedule learns;
  - `task`: `task(handler)` turns any endpoint, including a batched one,
    into a task: it answers `202 Accepted` with the task's id, `Location`
    and `Retry-After`, and runs the handler in the background, for at most
    the route's `timeout` or `Tasks::timeout`. Under the endpoint's path,
    `GET .../tasks/{id}` (with `?wait=N` to long-poll),
    `GET .../tasks/{id}/result`, `POST .../tasks/{id}/cancel`,
    `POST .../tasks/{id}/retry` and `DELETE .../tasks/{id}` report on,
    return the stored response of, cancel, retry and remove its tasks.
    They share the endpoint's middleware and nesting, and answer only for
    tasks submitted at the same path, path parameters included. `Prefer: wait=N` answers with the result if
    the task finishes in time, and `Idempotency-Key` submits a task once.
    A task keeps its request without sensitive headers; a retry, or a
    pending task resumed after a restart, goes through the router and its
    middleware again. `Tasks` runs them, with `max_running`, a time to
    live, a result size limit and a wait limit, and keeps them in a
    `TaskStore`: `MemoryStore` by default, or `twite-sqlite`'s
    `SqliteStore`, which survives restarts; a store finds a route's task by
    its idempotency key (`by_key`). The store conformance tests are
    public with the `test-util` feature;
  - `telemetry`: request ids (`x-request-id`), a `request` tracing span per
    request with its method, route, request id, status and latency, and
    metrics recorded through the `metrics` facade: HTTP request duration
    and active requests (OpenTelemetry names), batch size, queue wait,
    duration and rejections, and task counts and durations;
  - `model::Load` and `Router::model::<M>()`: a model implements `Load`:
    its settings, a `ModelConfig` that names the model and is read from
    `[models.<name>]` (`#[derive(Config)]` with `#[config(model)]`; a
    name of lowercase ASCII letters, digits and `_`, without `__`, which
    environment variables reach), how it
    loads, and how it warms up; the application registers it by type. Registered
    models load in the background when the application is built, and reach
    handlers and batch functions through the `Model<M>` extractor, with no
    state wiring. Building the application panics, before any model starts,
    if an endpoint uses a model nobody registers, a model's settings do not
    read, or `[models]` names an unregistered model. Until a model is ready,
    requests get `model_loading`, and if it fails, `model_failed`, with the
    cause logged once. `model::Models`, from `Router::models()` or as
    an extractor, swaps a model's weights without downtime:
    `reload::<M>()`, with the current settings, and
    `reload_with::<M>(settings)` load a new instance
    with the optional `Load::reload` (a full `load` by default) while the
    current one serves, warm it up and switch; running requests finish on
    their instance, which is freed on a blocking thread after the last;
    a failed reload keeps the current one, and the next waits, within the
    request timeout, for the instance it rejected to be freed
    (`model_still_in_use` otherwise, and `model_not_freed` if its destructor
    panicked); one reload runs at a time
    (`409 model_reloading`). `replace::<M>()` and `replace_with::<M>(settings)`,
    where memory does not hold two instances, drain the current one within
    the request timeout (`model_still_in_use` if it does not drain, and it
    serves on), free it, then load the next, answering new requests `503`
    meanwhile, while work already accepted waits for the model: a task,
    queued or recovered at start-up, stays pending, holding no slot, until
    the models its route uses loaded, then runs on those instances, in a
    batch too (or fails at once if one had failed), its
    timeout starting then (new tasks and retries are refused `503`, while a
    submission sent again with its `Idempotency-Key` gets its task), and a
    request already in a batch waits
    within its time (a batch no caller waits for does not run); a
    failed load brings the previous settings back once the instance it
    rejected is freed, in time, and fails the model otherwise. A replacement also
    waits for instances earlier reloads swapped out, which requests may still
    hold, until their destructors finish, and is refused
    (`model_not_freed`) once one panicked. `reload_if_changed` and
    `replace_if_changed` swap only for changed settings, such as on `SIGHUP`
    (or, for a model that failed to load, any settings, to recover it)
    (see the `models` example); `settings::<M>()` gives the current ones.
    `Model::generation` numbers the instances, and
    the `twite.model.generation` (0 while none serves) and
    `twite.model.reloads` metrics follow them;
  - `response::sse::Sse<T>` (Server-Sent Events, with `sse::Event` and
    `sse::End`) and `response::ndjson::Ndjson<T>` (newline-delimited JSON) responses
    from a stream of results of `T`. An error before the first item is an ordinary error
    response; an error after it ends the stream with an error message
    (`event: error`, or an `{"error": …}` line). SSE streams end with a
    configurable `End` marker (`event: done` by default) and send
    keep-alive comments; `Sse::events` takes `Event`s with names and ids. HTTP metrics measure requests until their body is sent;
  - `extract::multipart` (the `multipart` feature): `Multipart<T>` reads a
    `multipart/form-data` request into a `FromMultipart` type, field by
    field with `FromField` (text, numbers, `Bytes`, `Json<T>`, and files as
    `File`, in memory, or `TempFile`, streamed to a temporary file deleted
    on drop); `Option` fields may be missing and `Vec` fields collect
    repeated parts. Field errors name the field (`missing_field`,
    `invalid_field`, `duplicate_field`, `unknown_field`), parts over their
    limit are 413 and of an unaccepted content type 415. `File` and
    `TempFile` also take the whole request body. `Multipart<Fields>` reads
    the parts by hand;
  - `endpoint`: what `Router::route` takes. A handler function, or an
    `Endpoint<K>` made by `batch(f)` or `task(e)`, with kind-specific
    settings (`batch(f).max_batch_size(64)`) and limits of its own: a
    timeout, a body size limit and a concurrency limit
    (`task(f).timeout(..)`; `EndpointExt` for handler functions,
    `transcribe.timeout(..)`). An endpoint enforces its limits itself, also
    in a router converted into an `axum::Router`; the application fills in
    its defaults, and the configuration's `[routes."/path"]` take
    precedence;
    configured paths with no endpoint are rejected at startup. `KIB`,
    `MIB` and `GIB` for sizes;
  - `health::Probes` and `Router::health`: the liveness and readiness
    probes, `/livez` and `/readyz` (paths configurable). Both watch every
    registered model: readiness waits for it to be ready, liveness fails
    once it failed to load, so that a supervisor, such as Kubernetes,
    restarts the process; twite does not exit on its own.
    `readiness(check)` adds a check readiness waits for, failing while it
    is starting or failed; `liveness(check)` one liveness watches, failing
    once it failed;
  - `serve(listener, app)`: `axum::serve` with a graceful shutdown on
    Ctrl+C or `SIGTERM` (`shutdown_signal`), or on a signal of its own;
  - `telemetry::TelemetryLayer`: request ids, spans and HTTP metrics.
    With the `prometheus` feature (on by default in `twite`),
    `telemetry::Prometheus::install` installs a recorder and `routes()`
    serves `/metrics`.

[Unreleased]: https://github.com/twitehq/twite/commits/main
