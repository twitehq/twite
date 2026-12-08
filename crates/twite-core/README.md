# twite-core

[![Build Status][action-badge]][action-url]
[![Crate Docs][docs-badge]][docs-url]
[![Crate Version][crates-badge]][crates-url]

**Check out other `twite` projects [here](https://github.com/twitehq).**

[action-badge]: https://img.shields.io/github/actions/workflow/status/twitehq/twite/build.yml?branch=main&label=build&logo=github&style=flat-square
[action-url]: https://github.com/twitehq/twite/actions/workflows/build.yml
[crates-badge]: https://img.shields.io/crates/v/twite-core.svg?logo=rust&style=flat-square
[crates-url]: https://crates.io/crates/twite-core
[docs-badge]: https://img.shields.io/docsrs/twite-core?logo=Docs.rs&style=flat-square
[docs-url]: http://docs.rs/twite-core

Core types of Twite, shared by its other crates and by integrations with
model libraries such as burn, Candle or ONNX Runtime:

- `Error`, `ErrorKind` and `Result`: an error that can be sent to a client,
  as JSON with a kind, a machine-readable code and a message.
- `check::Check` and `check::CheckStatus`: something the health probes watch,
  such as a model being loaded, which an integration can implement.

By default it depends on `serde` only. The `axum` feature, which `twite`
enables, adds `IntoResponse` for `Error` and conversions from axum's extractor
rejections.

> **Early development.** Public APIs will change without notice between
> releases.

## Installation

Applications use `twite`, which re-exports this crate. Integrations depend
on it directly:

```toml
[dependencies]
twite-core = "0.1"
```

## Contributing

See [CONTRIBUTING.md](https://github.com/twitehq/twite/blob/main/CONTRIBUTING.md)
for development setup and guidelines.

## License

MIT License, see [LICENSE](https://github.com/twitehq/twite/blob/main/LICENSE).
