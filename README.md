<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/logo-text-dark.png" />
  <img src=".github/assets/logo-text.png" alt="Twite" width="332" height="120" />
</picture>

**The model serving framework for Rust.**

Declare a service with typed methods, and get an HTTP server with adaptive
batching, async tasks, health checks and metrics, built on axum.

[![Build](https://img.shields.io/github/actions/workflow/status/twitehq/twite/build.yml?branch=main&label=build&style=flat-square)](https://github.com/twitehq/twite/actions/workflows/build.yml)
[![Security](https://img.shields.io/github/actions/workflow/status/twitehq/twite/security.yml?branch=main&label=security&style=flat-square)](https://github.com/twitehq/twite/actions/workflows/security.yml)
[![Crates.io](https://img.shields.io/crates/v/twite.svg?style=flat-square)](https://crates.io/crates/twite)
[![Docs](https://img.shields.io/docsrs/twite?style=flat-square)](https://docs.rs/twite)

[**The Twite Book**](https://twitehq.github.io/twite) · [**docs.rs/twite**](https://docs.rs/twite) · [**crates.io/crates/twite**](https://crates.io/crates/twite) · [**github.com/twitehq**](https://github.com/twitehq)

</div>

> [!WARNING]
> **Early development.** Nothing is implemented yet, and public APIs will
> change without notice between releases.

## Features

- **Typed services**: declare a service and its methods; Twite generates the HTTP routes, request parsing and response encoding.
- **Adaptive batching**: requests to a batchable method are grouped into batches sized to meet a latency target.
- **Any model**: bring your own inference code, such as ONNX Runtime through `ort` or Candle, for LLMs and non-LLM models alike.
- **Async tasks**: long-running methods can be submitted as jobs and polled for status and results.
- **Observability**: health and readiness probes, Prometheus metrics and structured logs.

## Requirements

- **Rust + Cargo**: 1.99+, Edition 2024

## Crates

| Crate | Description |
|---|---|
| [`twite`](crates/twite) | The framework |
| [`twite-macros`](crates/twite-macros) | Procedural macros, re-exported by `twite` with the `macros` feature |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup and guidelines.

## License

MIT License, see [LICENSE](LICENSE).
