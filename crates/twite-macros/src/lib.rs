#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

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
