# twite-sqlite

[![Build Status][action-badge]][action-url]
[![Crate Docs][docs-badge]][docs-url]
[![Crate Version][crates-badge]][crates-url]

**Check out other `twite` projects [here](https://github.com/twitehq).**

[action-badge]: https://img.shields.io/github/actions/workflow/status/twitehq/twite/build.yml?branch=main&label=build&logo=github&style=flat-square
[action-url]: https://github.com/twitehq/twite/actions/workflows/build.yml
[crates-badge]: https://img.shields.io/crates/v/twite-sqlite.svg?logo=rust&style=flat-square
[crates-url]: https://crates.io/crates/twite-sqlite
[docs-badge]: https://img.shields.io/docsrs/twite-sqlite?logo=Docs.rs&style=flat-square
[docs-url]: http://docs.rs/twite-sqlite

A SQLite task store for Twite: tasks kept in a database file survive
restarts. Pending tasks run again when the application is built, and the ones
that were running fail with the code `task_interrupted`.

> **Early development.** Public APIs will change without notice between
> releases.

## Installation

Enable the `sqlite` feature of `twite`, which re-exports this crate as
`twite::sqlite`:

```toml
[dependencies]
twite = { version = "0.1", features = ["sqlite"] }
```

## Usage

Give the router `Tasks` kept in a `SqliteStore`, opened at a path or from the
configuration's `[sqlite]` section:

```rust,ignore
use twite::sqlite::SqliteStore;
use twite::task::Tasks;

let config = twite::config::LoadedConfig::load()?;
let tasks = Tasks::from_config(&config)?.store(SqliteStore::from_config(&config)?);
// or: Tasks::new().store(SqliteStore::open("tasks.db")?)

let app = router.tasks(tasks);
```

## Contributing

See [CONTRIBUTING.md](https://github.com/twitehq/twite/blob/main/CONTRIBUTING.md)
for development setup and guidelines.

## License

MIT License, see [LICENSE](https://github.com/twitehq/twite/blob/main/LICENSE).
