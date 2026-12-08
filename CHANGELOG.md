# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Workspace scaffolding: the `twite`, `twite-core`, `twite-config`,
  `twite-runtime`, `twite-macros` and `twite-cli` crates, CI, security and
  release workflows, and the book.
- `twite-core`: the `Error` type (kind, code and message, serializable), its
  `ErrorKind` and a `Result` alias. With the `axum` feature, `Error` implements
  `IntoResponse` and converts from axum's extractor rejections.
- `twite-config`: `Config`, a service's settings (server, tasks, and batch
  endpoints by default and by route), loaded by `Config::load` from
  `twite.toml` or the file named by `TWITE_CONFIG`, then `TWITE_`
  environment variables for its sections (`TWITE_SERVER__TIMEOUT=30s`);
  other `TWITE_` variables are left to the application. Durations read as
  `"60s"` or `"1h 30m"`; limits are non-zero; unknown keys and invalid
  combinations are errors.
- `twite-runtime`:
  - `routing::Router`: a service's endpoints. `route(path, handler)` makes
    `handler` answer `POST` on `path`; anything else axum can do goes in an
    `axum::Router` merged or nested in, and a twite router converts into an
    axum one. Unknown paths and methods are answered with twite errors;
  - `extract`: `Json`, `Path` and `Query` whose rejection is a Twite error;
  - `handler`: the `not_found` and `method_not_allowed` fallbacks;
  - `middleware`: `handle_error` for middleware errors (timeouts, load
    shedding) and `handle_panic` for panics;
  - `batch`: `batch(f)` and `batch_blocking(f)` turn a batch function
    (`Batch<In>`, optionally after `State<T>`, to `Batch<Out>`) into an
    endpoint that batches concurrent requests; `BatchLayer` does the same
    for any `Service<Vec<In>>`, giving a `Batcher`. A `Schedule` decides
    when batches run: `Adaptive` (the default) learns batch latency and
    rejects requests that cannot meet a maximum latency, `Fixed` waits a
    fixed time, and custom schedules implement the trait.
    `ScheduleExt::warm_up(n)` runs the first `n` batches without waiting or
    rejecting, while the model initializes and the schedule learns;
  - `task`: `task(handler)` turns any endpoint, including a batched one,
    into a task: it answers `202 Accepted` with the task's id and runs the
    handler in the background. `GET /tasks/{id}`, `GET /tasks/{id}/result`
    and `DELETE /tasks/{id}` report on, return the stored response of, and
    cancel tasks; cancelling stops the handler. `Tasks` keeps them in memory,
    with an optional `max_running` limit and a time to live;
  - `telemetry`: request ids (`x-request-id`), a `request` tracing span per
    request with its method, route, request id, status and latency, and
    metrics recorded through the `metrics` facade: HTTP request duration
    and active requests (OpenTelemetry names), batch size, queue wait,
    duration and rejections, and task counts and durations;
  - `server::Server`, which adds a request timeout, an optional global
    concurrency limit, `/livez` and `/readyz`, the task routes, request ids,
    spans and metrics, panic handling and graceful shutdown, which marks
    unfinished tasks as interrupted. With the `prometheus` feature (on by
    default in `twite`), `Server::prometheus` serves the metrics at
    `/metrics`. `Server::config` applies a `Config`, whose batch settings
    override the ones in code, and `Server::run` listens on its address.

[Unreleased]: https://github.com/twitehq/twite/commits/main
