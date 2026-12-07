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

/// Procedural macros for declaring services.
#[cfg(feature = "macros")]
#[cfg_attr(docsrs, doc(cfg(feature = "macros")))]
#[doc(no_inline)]
pub use twite_macros as macros;
