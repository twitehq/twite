# twite-config

[![Build Status][action-badge]][action-url]
[![Crate Docs][docs-badge]][docs-url]
[![Crate Version][crates-badge]][crates-url]

**Check out other `twite` projects [here](https://github.com/twitehq).**

[action-badge]: https://img.shields.io/github/actions/workflow/status/twitehq/twite/build.yml?branch=main&label=build&logo=github&style=flat-square
[action-url]: https://github.com/twitehq/twite/actions/workflows/build.yml
[crates-badge]: https://img.shields.io/crates/v/twite-config.svg?logo=rust&style=flat-square
[crates-url]: https://crates.io/crates/twite-config
[docs-badge]: https://img.shields.io/docsrs/twite-config?logo=Docs.rs&style=flat-square
[docs-url]: http://docs.rs/twite-config

Configuration for Twite: a service's settings, from a TOML file and `TWITE_`
environment variables, as a document each component reads its own section
of.

> **Early development.** Public APIs will change without notice between
> releases.

## Installation

This crate is not used directly. `twite` re-exports it as `twite::config`:

```toml
[dependencies]
twite = "0.1"
```

## Contributing

See [CONTRIBUTING.md](https://github.com/twitehq/twite/blob/main/CONTRIBUTING.md)
for development setup and guidelines.

## License

MIT License, see [LICENSE](https://github.com/twitehq/twite/blob/main/LICENSE).
