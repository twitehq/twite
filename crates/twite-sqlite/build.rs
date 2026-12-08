//! Rebuilds when a migration is added or removed, as `embed_migrations!` only
//! tracks the files it already embeds.

fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
