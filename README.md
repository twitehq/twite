<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/logo-text-dark.png" />
  <img src=".github/assets/logo-text.png" alt="Twite" width="332" height="120" />
</picture>

**The model serving framework for Rust.**

Write handlers as plain async functions, and get endpoints with adaptive
batching, background tasks, health probes and metrics, built on axum.

[![Build](https://img.shields.io/github/actions/workflow/status/twitehq/twite/build.yml?branch=main&label=build&style=flat-square)](https://github.com/twitehq/twite/actions/workflows/build.yml)
[![Security](https://img.shields.io/github/actions/workflow/status/twitehq/twite/security.yml?branch=main&label=security&style=flat-square)](https://github.com/twitehq/twite/actions/workflows/security.yml)
[![Crates.io](https://img.shields.io/crates/v/twite.svg?style=flat-square)](https://crates.io/crates/twite)
[![Docs](https://img.shields.io/docsrs/twite?style=flat-square)](https://docs.rs/twite)

[**The Twite Book**](https://twitehq.github.io/twite) · [**docs.rs/twite**](https://docs.rs/twite) · [**crates.io/crates/twite**](https://crates.io/crates/twite) · [**github.com/twitehq**](https://github.com/twitehq)

</div>

> [!WARNING]
> **Early development.** Public APIs will change without notice between
> releases.

## Features

- **Plain axum**: endpoints are async functions taking extractors; anything else axum does merges in, and a router converts back into an `axum::Router`.
- **Adaptive batching**: requests to a batch endpoint are grouped into batches sized to meet a latency target.
- **Any model**: bring your own inference code, such as ONNX Runtime through `ort` or Candle, for LLMs and non-LLM models alike; models load in the background.
- **Background tasks**: long-running endpoints answer at once, and clients follow, wait for, cancel or retry their tasks; with `twite-sqlite`, tasks survive restarts.
- **Streaming and uploads**: Server-Sent Events and newline-delimited JSON responses, and multipart uploads read into typed structs.
- **OpenAPI**: an OpenAPI 3.1 document made from the endpoints' types, with no annotations, and a page to browse it.
- **Limits per endpoint**: a timeout, a body size limit and a concurrency limit each, overridable from configuration.
- **Observability**: liveness and readiness probes, Prometheus metrics and structured logs.

## Examples

See [`examples/`](examples) for small services, one feature each:
`cargo run -p example-hello`.

## Requirements

- **Rust + Cargo**: 1.99+, Edition 2024

## Crates

| Crate | Description |
|---|---|
| [`twite`](crates/twite) | The framework |
| [`twite-core`](crates/twite-core) | Core types such as `Error` and `Check`, re-exported by `twite`; what model-library integrations depend on |
| [`twite-runtime`](crates/twite-runtime) | Serving runtime (endpoints, batching, tasks, health, metrics), re-exported by `twite` as `twite::Router`, `twite::extract` and so on |
| [`twite-config`](crates/twite-config) | Configuration from a TOML file and `TWITE_` environment variables, re-exported in `twite::config` |
| [`twite-sqlite`](crates/twite-sqlite) | A SQLite task store, so tasks survive restarts, re-exported as `twite::sqlite` with the `sqlite` feature |
| [`twite-macros`](crates/twite-macros) | Procedural macros, `#[derive(FromMultipart)]` and `#[derive(Config)]`, re-exported with the `macros` feature |
| [`twite-cli`](crates/twite-cli) | The `twite` command-line tool |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup and guidelines.

## License

MIT License, see [LICENSE](LICENSE).
