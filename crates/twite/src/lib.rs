#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

/// The book's chapters, so `cargo test` compiles and runs their examples as
/// doctests. Add every chapter in `book/src/SUMMARY.md` here.
#[cfg(doctest)]
mod book {
    #[doc = include_str!("../../../book/src/introduction.md")]
    struct Introduction;
}

/// Configuration from a TOML file and environment variables.
#[doc(no_inline)]
pub use twite_config as config;
#[doc(inline)]
pub use twite_config::Config;
#[doc(inline)]
pub use twite_core::*;
#[doc(inline)]
pub use twite_runtime::extract::Json;
#[doc(inline)]
pub use twite_runtime::{
    Router, batch, endpoint, extract, handler, health, middleware, prelude, response, routing,
    serve, shutdown_signal, task, telemetry,
};
