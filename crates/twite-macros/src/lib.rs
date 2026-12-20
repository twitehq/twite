#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

mod config;
mod multipart;

use proc_macro::TokenStream;
use syn::{DeriveInput, parse_macro_input};

/// Derives `FromMultipart`, to read a struct from a multipart form.
///
/// Read it with `Multipart<T>`.
///
/// ```ignore
/// #[derive(FromMultipart)]
/// struct Transcribe {
///     #[multipart(limit = "50 MiB", content_type = "audio/*")]
///     audio: TempFile,
///     language: Option<String>,
/// }
/// ```
///
/// Each field is read from the part of the same name. The attributes are
/// listed in the documentation of `twite::extract::multipart`.
#[proc_macro_derive(FromMultipart, attributes(multipart))]
pub fn derive_from_multipart(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    multipart::expand(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derives `Config`, to read a struct from its section of the
/// configuration.
///
/// ```ignore
/// #[derive(Deserialize, Config)]
/// struct ServerConfig { .. }            // [server]
///
/// #[derive(Deserialize, Config)]
/// #[config(model)]
/// struct EmbedderConfig { .. }          // [models.embedder], a model's
/// ```
///
/// The section is named after the type, in snake case, without a `Config`
/// suffix. `#[config(section = "..")]` names it; `#[config(model)]` makes it
/// a model's settings, `[models.<name>]`, which also implements
/// `ModelConfig`, and `#[config(model = "..")]` names that model: of
/// lowercase ASCII letters, digits and `_`, without `__`, so that
/// environment variables reach it.
#[proc_macro_derive(Config, attributes(config))]
pub fn derive_config(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    config::expand(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
