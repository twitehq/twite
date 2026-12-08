# Migrations

The schema of the task store, as [diesel] migrations embedded in the crate and
run when a store opens. Each backend has its own directory; only `sqlite/`
exists so far.

## Format

- One directory per migration, as the [diesel CLI] names it: the UTC time it
  was made, then a short name, such as `2026-12-08-220102-0000_task_store/`.
  Migrations run in that order.
- Each holds an `up.sql` only. Migrations are never reverted: a change is a
  new migration, so there is no `down.sql`.
- A migration is never edited once released, since databases that already
  ran it would not run it again.
- Each file starts with a comment saying what it adds, and every table and
  index is commented: how its values are stored, and what queries it serves.

Twite owns the `twite_` tables. diesel records the migrations it ran in its
`__diesel_schema_migrations` table, so an application using diesel on the
same database shares that history; the timestamped versions keep them apart.

## Adding one

1. In `crates/twite-sqlite`, run `diesel migration generate --no-down <name>`.
   `diesel.toml` points the CLI at `migrations/sqlite`.
2. Write the migration's `up.sql`.
3. Update `src/schema.rs` to match, and the row types in `src/row.rs`.
4. Run `cargo test -p twite-sqlite`: the store conformance tests run every
   migration on a new database.

`build.rs` makes cargo rebuild the crate when a migration is added or
removed, as `embed_migrations!` only tracks the files it already embeds.

[diesel]: https://diesel.rs
[diesel CLI]: https://diesel.rs/guides/configuring-diesel-cli
