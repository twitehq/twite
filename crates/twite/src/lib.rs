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

#[doc(inline)]
pub use twite_core::{Error, ErrorKind, Result};
#[doc(inline)]
pub use twite_runtime::{
    Router, Serve, batch, config, endpoint, extract, handler, middleware, model, openapi, response,
    serve, shutdown_signal, task, telemetry,
};

pub mod health {
    //! Health probes for liveness and readiness, and the [`Check`]s they watch.
    //!
    //! [`Probes`] serves [`LIVEZ`] and [`READYZ`] over the application's
    //! models, and checks such as ones made with [`from_fn`].

    #[doc(inline)]
    pub use twite_core::check::{Check, CheckStatus, FromFn, from_fn};
    #[doc(inline)]
    pub use twite_runtime::health::{LIVEZ, NOT_LIVE, NOT_READY, Probes, READYZ};
}
/// A SQLite task store, so tasks survive restarts.
#[cfg(feature = "sqlite")]
#[cfg_attr(docsrs, doc(cfg(feature = "sqlite")))]
#[doc(no_inline)]
pub use twite_sqlite as sqlite;
