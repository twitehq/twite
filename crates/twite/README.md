# Twite

[![Build Status][action-badge]][action-url]
[![Crate Docs][docs-badge]][docs-url]
[![Crate Version][crates-badge]][crates-url]
[![Book][book-badge]][book-url]

**Check out other `twite` projects [here](https://github.com/twitehq).**

[action-badge]: https://img.shields.io/github/actions/workflow/status/twitehq/twite/build.yml?branch=main&label=build&logo=github&style=flat-square
[action-url]: https://github.com/twitehq/twite/actions/workflows/build.yml
[crates-badge]: https://img.shields.io/crates/v/twite.svg?logo=rust&style=flat-square
[crates-url]: https://crates.io/crates/twite
[docs-badge]: https://img.shields.io/docsrs/twite?logo=Docs.rs&style=flat-square
[docs-url]: http://docs.rs/twite
[book-badge]: https://img.shields.io/badge/book-guide-blue?logo=mdbook&style=flat-square
[book-url]: https://twitehq.github.io/twite

The model serving framework for Rust, built on [axum][tokio-rs/axum].

[tokio-rs/axum]: https://github.com/tokio-rs/axum/

> **Early development.** Public APIs will change without notice between
> releases.

## Overview

- **Plain axum**: endpoints are async functions taking extractors; anything
  else axum does merges in, and a router converts back into an
  `axum::Router`.
- **Adaptive batching**: requests to a batch endpoint are grouped into batches
  sized to meet a latency target.
- **Any model**: bring your own inference code, such as ONNX Runtime through
  `ort` or Candle, for LLMs and non-LLM models alike.
- **Background tasks**: long-running endpoints answer at once, and clients
  follow, wait for, cancel or retry their tasks.
- **Observability**: liveness and readiness probes, Prometheus metrics and
  structured logs.

## Contributing

See [CONTRIBUTING.md](https://github.com/twitehq/twite/blob/main/CONTRIBUTING.md)
for development setup and guidelines.

## License

MIT License, see [LICENSE](https://github.com/twitehq/twite/blob/main/LICENSE).
