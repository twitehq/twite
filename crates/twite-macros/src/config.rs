//! `#[derive(Config)]`.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{DeriveInput, LitStr, Path, parse_quote};

pub(crate) fn expand(input: &DeriveInput) -> syn::Result<TokenStream> {
    let container = Container::parse(input)?;
    let krate = &container.krate;
    let name = &input.ident;
    // `Config` requires deserializing: said for generic settings, whose
    // `Deserialize` holds only for some parameters.
    let mut generics = input.generics.clone();
    generics
        .make_where_clause()
        .predicates
        .push(parse_quote!(Self: ::serde::de::DeserializeOwned));
    let (impl_generics, type_generics, where_clause) = generics.split_for_impl();

    let default = default_name(&name.to_string());
    let (section, model) = match container.kind {
        Kind::Section(Some(section)) => (section, None),
        Kind::Section(None) => (default, None),
        Kind::Model(model) => {
            let model = model.unwrap_or(default);
            (format!("models.{model}"), Some(model))
        }
    };
    // A key of `[models]` that environment variables reach too, which are
    // lowercased and split at `__`.
    if let Some(model) = &model
        && (model.is_empty()
            || model.contains("__")
            || !model
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
    {
        return Err(syn::Error::new_spanned(
            name,
            format!(
                "invalid model name `{model}`: name it with `#[config(model = \"..\")]`, of \
                 lowercase ASCII letters, digits and `_`, without `__`"
            ),
        ));
    }
    if section.is_empty() || section.split('.').any(str::is_empty) {
        return Err(syn::Error::new_spanned(
            name,
            format!(
                "invalid section `{section}`: name it with `#[config(section = \"..\")]`, of keys \
                 separated by `.`"
            ),
        ));
    }

    let model = model.map(|model| {
        quote! {
            #[automatically_derived]
            impl #impl_generics #krate::model::ModelConfig for #name #type_generics #where_clause {
                const NAME: &str = #model;
            }
        }
    });
    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #krate::config::Config for #name #type_generics #where_clause {
            const SECTION: &str = #section;
        }

        #model
    })
}

/// Which section the settings are.
enum Kind {
    /// A section of its own, named or after the type.
    Section(Option<String>),
    /// A model's, `[models.<name>]`, named or after the type.
    Model(Option<String>),
}

/// The struct's attributes.
struct Container {
    kind: Kind,
    krate: Path,
}

impl Container {
    fn parse(input: &DeriveInput) -> syn::Result<Self> {
        let mut container = Self {
            kind: Kind::Section(None),
            krate: parse_quote!(::twite),
        };
        let mut named = false;
        for attribute in &input.attrs {
            if !attribute.path().is_ident("config") {
                continue;
            }
            attribute.parse_nested_meta(|meta| {
                if meta.path.is_ident("section") || meta.path.is_ident("model") {
                    if named {
                        return Err(meta.error("set only one of `section` and `model`"));
                    }
                    named = true;
                    let value = if meta.input.peek(syn::Token![=]) {
                        let value: LitStr = meta.value()?.parse()?;
                        Some(value.value())
                    } else {
                        None
                    };
                    if meta.path.is_ident("model") {
                        container.kind = Kind::Model(value);
                    } else if value.is_some() {
                        container.kind = Kind::Section(value);
                    } else {
                        return Err(meta.error("expected `section = \"..\"`"));
                    }
                } else if meta.path.is_ident("crate") {
                    let value: LitStr = meta.value()?.parse()?;
                    container.krate = value.parse()?;
                } else {
                    return Err(meta.error("expected `section`, `model` or `crate`"));
                }
                Ok(())
            })?;
        }
        Ok(container)
    }
}

/// The section a type is named for: its name in snake case, without a
/// `Config` suffix, so `EmbedderConfig` is `embedder` and `HttpServer`
/// `http_server`.
fn default_name(type_name: &str) -> String {
    let name = type_name.strip_suffix("Config").unwrap_or(type_name);
    let chars: Vec<char> = name.chars().collect();
    let mut snake = String::with_capacity(name.len() + 4);
    for (index, &char) in chars.iter().enumerate() {
        if char.is_uppercase() {
            let previous = index.checked_sub(1).map(|index| chars[index]);
            let next = chars.get(index + 1);
            // A word starts after a lowercase letter or a digit, and at the
            // last capital of an acronym: `HTTPServer` is `http_server`.
            let starts_word = previous.is_some_and(|previous| {
                previous.is_lowercase()
                    || previous.is_ascii_digit()
                    || (previous.is_uppercase() && next.is_some_and(|next| next.is_lowercase()))
            });
            if starts_word {
                snake.push('_');
            }
            snake.extend(char.to_lowercase());
        } else {
            snake.push(char);
        }
    }
    snake
}

#[cfg(test)]
mod tests {
    use syn::{DeriveInput, parse_quote};

    use super::{default_name, expand};

    #[test]
    fn names_are_checked() {
        let error_of = |input: DeriveInput| expand(&input).unwrap_err().to_string();
        assert!(
            error_of(parse_quote! { #[config(model = "")] struct A; })
                .contains("invalid model name ``")
        );
        for name in ["a.b", "Echo", "a__b", "text-embedder", "é"] {
            let input: DeriveInput = parse_quote! { #[config(model = #name)] struct A; };
            assert!(
                error_of(input).contains(&format!("invalid model name `{name}`")),
                "{name}"
            );
        }
        assert!(
            error_of(parse_quote! { #[config(section = "a..b")] struct A; })
                .contains("invalid section `a..b`")
        );
        assert!(error_of(parse_quote! { struct Config; }).contains("invalid section ``"));
        assert!(
            error_of(parse_quote! { #[config(model, section = "x")] struct A; })
                .contains("only one of")
        );

        let tokens = expand(&parse_quote! { struct CacheConfig<T> { value: T } })
            .unwrap()
            .to_string();
        assert!(
            tokens.contains("Self : :: serde :: de :: DeserializeOwned"),
            "{tokens}"
        );

        let tokens = expand(&parse_quote! { #[config(model)] struct EmbedderConfig {} })
            .unwrap()
            .to_string();
        assert!(tokens.contains(r#""models.embedder""#), "{tokens}");
        assert!(tokens.contains(r#""embedder""#), "{tokens}");
    }

    #[test]
    fn sections_are_named_after_the_type_in_snake_case() {
        assert_eq!(default_name("EmbedderConfig"), "embedder");
        assert_eq!(default_name("Server"), "server");
        assert_eq!(default_name("HttpServerConfig"), "http_server");
        assert_eq!(default_name("HTTPServer"), "http_server");
        assert_eq!(default_name("Whisper2Config"), "whisper2");
        assert_eq!(default_name("Config"), "");
    }
}
