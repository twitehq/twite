# twite-macros

[![Build Status][action-badge]][action-url]
[![Crate Docs][docs-badge]][docs-url]
[![Crate Version][crates-badge]][crates-url]

**Check out other `twite` projects [here](https://github.com/twitehq).**

[action-badge]: https://img.shields.io/github/actions/workflow/status/twitehq/twite/build.yml?branch=main&label=build&logo=github&style=flat-square
[action-url]: https://github.com/twitehq/twite/actions/workflows/build.yml
[crates-badge]: https://img.shields.io/crates/v/twite-macros.svg?logo=rust&style=flat-square
[crates-url]: https://crates.io/crates/twite-macros
[docs-badge]: https://img.shields.io/docsrs/twite-macros?logo=Docs.rs&style=flat-square
[docs-url]: http://docs.rs/twite-macros

Procedural macros for Twite: `#[derive(FromMultipart)]`, which reads a
struct from a `multipart/form-data` request, and `#[derive(Config)]`, which
names a struct's section of the configuration.

## Installation

This crate is not used directly. The `macros` feature of `twite`, on by
default, re-exports its macros as `twite::extract::multipart::FromMultipart` and
`twite::config::Config`:

```toml
[dependencies]
twite = { version = "0.1" }
```

## Contributing

See [CONTRIBUTING.md](https://github.com/twitehq/twite/blob/main/CONTRIBUTING.md)
for development setup and guidelines.

## License

MIT License, see [LICENSE](https://github.com/twitehq/twite/blob/main/LICENSE).
