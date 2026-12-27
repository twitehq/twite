//! `#[derive(FromMultipart)]`.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::ext::IdentExt as _;
use syn::meta::ParseNestedMeta;
use syn::{
    Data, DeriveInput, Expr, ExprArray, ExprLit, GenericArgument, Ident, Lit, LitStr, Path,
    PathArguments, Type, parse_quote,
};

pub(crate) fn expand(input: &DeriveInput) -> syn::Result<TokenStream> {
    let container = Container::parse(input)?;
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`FromMultipart` can only be derived for structs",
        ));
    };
    let syn::Fields::Named(named) = &data.fields else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`FromMultipart` can only be derived for structs with named fields",
        ));
    };
    let fields = named
        .named
        .iter()
        .map(|field| Field::parse(field, &container))
        .collect::<syn::Result<Vec<_>>>()?;
    for (index, field) in fields.iter().enumerate() {
        if fields[..index].iter().any(|other| other.part == field.part) {
            return Err(syn::Error::new_spanned(
                &field.ident,
                format!("another field already reads the part `{}`", field.part),
            ));
        }
    }

    let krate = &container.krate;
    let private = quote!(#krate::extract::multipart::__private);
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();

    let slots = fields.iter().map(Field::slot);
    let unknown = if container.deny_unknown_fields {
        quote!(name => return ::core::result::Result::Err(#private::unknown(name)),)
    } else {
        quote!(_ => {})
    };
    let reads = fields.iter().map(|field| field.read(&private));
    let values = fields.iter().map(|field| field.value(&private));
    let parts = fields.iter().map(|field| field.schema(&private));
    let deny_unknown_fields = container.deny_unknown_fields;
    let content_types = fields.iter().map(|field| field.content_types(&private));

    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #private::FromMultipart for #name #type_generics #where_clause {
            async fn from_multipart(
                mut fields: #private::Fields,
            ) -> #private::Result<Self> {
                #(#slots)*
                while let ::core::option::Option::Some(field) = fields.next_field().await? {
                    match field.name() {
                        #(#reads)*
                        #unknown
                    }
                }
                ::core::result::Result::Ok(Self { #(#values),* })
            }

            fn schema(
                generator: &mut #private::SchemaGenerator,
            ) -> #private::Schema {
                #private::form(::std::vec![#(#parts),*], #deny_unknown_fields)
            }

            fn content_types() -> ::std::vec::Vec<#private::PartContentTypes> {
                let parts: [::core::option::Option<#private::PartContentTypes>; _] =
                    [#(#content_types),*];
                parts.into_iter().flatten().collect()
            }
        }
    })
}

/// The struct's attributes.
struct Container {
    rename_all: Option<Case>,
    deny_unknown_fields: bool,
    krate: Path,
}

impl Container {
    fn parse(input: &DeriveInput) -> syn::Result<Self> {
        let mut container = Self {
            rename_all: None,
            deny_unknown_fields: false,
            krate: parse_quote!(::twite),
        };
        for attribute in &input.attrs {
            if !attribute.path().is_ident("multipart") {
                continue;
            }
            attribute.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename_all") {
                    let value: LitStr = meta.value()?.parse()?;
                    container.rename_all = Some(Case::parse(&value)?);
                } else if meta.path.is_ident("deny_unknown_fields") {
                    container.deny_unknown_fields = true;
                } else if meta.path.is_ident("crate") {
                    let value: LitStr = meta.value()?.parse()?;
                    container.krate = value.parse()?;
                } else {
                    return Err(
                        meta.error("expected `rename_all`, `deny_unknown_fields` or `crate`")
                    );
                }
                Ok(())
            })?;
        }
        Ok(container)
    }
}

/// How a field's type takes parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// Exactly one part.
    Required,
    /// `Option<T>`: at most one part.
    Optional,
    /// `Vec<T>`: any number of parts.
    Repeated,
}

/// A field and its attributes.
struct Field {
    ident: Ident,
    /// The local variable the field is read into.
    slot: Ident,
    /// The type each part is read as.
    inner: Type,
    shape: Shape,
    part: String,
    limit: Option<usize>,
    content_types: Vec<LitStr>,
    default: bool,
}

impl Field {
    fn parse(field: &syn::Field, container: &Container) -> syn::Result<Self> {
        let ident = field.ident.clone().expect("named fields have names");
        let (shape, inner) = shape(&field.ty);
        let name = ident.unraw().to_string();
        let mut parsed = Self {
            slot: format_ident!("__{}", name),
            part: container
                .rename_all
                .map_or_else(|| name.clone(), |case| case.apply(&name)),
            ident,
            inner,
            shape,
            limit: None,
            content_types: Vec::new(),
            default: false,
        };
        for attribute in &field.attrs {
            if !attribute.path().is_ident("multipart") {
                continue;
            }
            attribute.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename") {
                    parsed.part = meta.value()?.parse::<LitStr>()?.value();
                } else if meta.path.is_ident("limit") {
                    parsed.limit = Some(parse_limit(&meta)?);
                } else if meta.path.is_ident("content_type") {
                    parsed.content_types = parse_content_types(&meta)?;
                } else if meta.path.is_ident("default") {
                    if shape != Shape::Required {
                        return Err(
                            meta.error("`Option` and `Vec` fields are already empty when missing")
                        );
                    }
                    parsed.default = true;
                } else {
                    return Err(
                        meta.error("expected `rename`, `limit`, `content_type` or `default`")
                    );
                }
                Ok(())
            })?;
        }
        Ok(parsed)
    }

    /// Declares the local variable the field is read into.
    fn slot(&self) -> TokenStream {
        let slot = &self.slot;
        let inner = &self.inner;
        match self.shape {
            Shape::Repeated => {
                quote!(let mut #slot: ::std::vec::Vec<#inner> = ::std::vec::Vec::new();)
            }
            Shape::Required | Shape::Optional => quote! {
                let mut #slot: ::core::option::Option<#inner> = ::core::option::Option::None;
            },
        }
    }

    /// Reads a part into the field's variable: the match arm for the part's
    /// name.
    fn read(&self, private: &TokenStream) -> TokenStream {
        let slot = &self.slot;
        let part = &self.part;
        let inner = &self.inner;
        let limit = self
            .limit
            .map(|limit| quote!(let field = field.limit(#limit);));
        let content_type = (!self.content_types.is_empty()).then(|| {
            let accepted = &self.content_types;
            quote!(field.require_content_type(&[#(#accepted),*])?;)
        });
        let read = quote!(<#inner as #private::FromField>::from_field(field).await?);
        let store = match self.shape {
            Shape::Repeated => quote!(#slot.push(#read);),
            Shape::Required | Shape::Optional => quote! {
                if #slot.is_some() {
                    return ::core::result::Result::Err(#private::duplicate(#part));
                }
                #slot = ::core::option::Option::Some(#read);
            },
        };
        quote!(::core::option::Option::Some(#part) => { #limit #content_type #store })
    }

    /// The field's part in the form's schema.
    fn schema(&self, private: &TokenStream) -> TokenStream {
        let part = &self.part;
        let inner = &self.inner;
        let required = self.shape == Shape::Required && !self.default;
        let repeated = self.shape == Shape::Repeated;
        let limit = if let Some(limit) = self.limit {
            quote!(::core::option::Option::Some(#limit))
        } else {
            quote!(::core::option::Option::None)
        };
        quote! {
            #private::Part {
                name: #part,
                schema: <#inner as #private::FromField>::schema(generator),
                required: #required,
                repeated: #repeated,
                limit: #limit,
            }
        }
    }

    /// The part's content types: the ones it accepts, or the one its type
    /// is read as.
    fn content_types(&self, private: &TokenStream) -> TokenStream {
        let part = &self.part;
        let inner = &self.inner;
        let accepted = &self.content_types;
        quote! {
            #private::part_content_types(
                #part,
                &[#(#accepted),*],
                <#inner as #private::FromField>::content_type(),
            )
        }
    }

    /// The field in the struct expression, from its variable.
    fn value(&self, private: &TokenStream) -> TokenStream {
        let ident = &self.ident;
        let slot = &self.slot;
        let part = &self.part;
        match (self.shape, self.default) {
            (Shape::Required, false) => {
                quote!(#ident: #slot.ok_or_else(|| #private::missing(#part))?)
            }
            (Shape::Required, true) => quote!(#ident: #slot.unwrap_or_default()),
            (Shape::Optional | Shape::Repeated, _) => quote!(#ident: #slot),
        }
    }
}

/// The shape of a field's type, and the type of each part: `T` for
/// `Option<T>` and `Vec<T>`.
fn shape(ty: &Type) -> (Shape, Type) {
    if let Type::Path(path) = ty
        && path.qself.is_none()
        && let Some(last) = path.path.segments.last()
        && let PathArguments::AngleBracketed(arguments) = &last.arguments
        && arguments.args.len() == 1
        && let Some(GenericArgument::Type(inner)) = arguments.args.first()
    {
        if last.ident == "Option" {
            return (Shape::Optional, inner.clone());
        }
        if last.ident == "Vec" {
            return (Shape::Repeated, inner.clone());
        }
    }
    (Shape::Required, ty.clone())
}

/// `limit = "50 MiB"` or `limit = 1024`.
fn parse_limit(meta: &ParseNestedMeta<'_>) -> syn::Result<usize> {
    let lit: Lit = meta.value()?.parse()?;
    let bytes = match &lit {
        Lit::Int(int) => int.base10_parse::<u64>()?,
        Lit::Str(text) => parse_size(&text.value()).ok_or_else(|| {
            syn::Error::new_spanned(
                text,
                "expected a size such as \"512 KiB\", in B, KB, KiB, MB, MiB, GB or GiB",
            )
        })?,
        other => return Err(syn::Error::new_spanned(other, "expected a size")),
    };
    usize::try_from(bytes).map_err(|_| syn::Error::new_spanned(&lit, "the size is too large"))
}

/// A size such as `"50 MiB"`, in bytes.
fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '_')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: u64 = number.replace('_', "").parse().ok()?;
    let multiplier: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1_000,
        "kib" => 1 << 10,
        "mb" => 1_000_000,
        "mib" => 1 << 20,
        "gb" => 1_000_000_000,
        "gib" => 1 << 30,
        _ => return None,
    };
    number.checked_mul(multiplier)
}

/// `content_type = "image/*"` or `content_type = ["image/png", "image/jpeg"]`.
fn parse_content_types(meta: &ParseNestedMeta<'_>) -> syn::Result<Vec<LitStr>> {
    let expr: Expr = meta.value()?.parse()?;
    let literals = match expr {
        Expr::Lit(ExprLit {
            lit: Lit::Str(text),
            ..
        }) => vec![text],
        Expr::Array(ExprArray { elems, .. }) if !elems.is_empty() => elems
            .into_iter()
            .map(|elem| match elem {
                Expr::Lit(ExprLit {
                    lit: Lit::Str(text),
                    ..
                }) => Ok(text),
                other => Err(syn::Error::new_spanned(other, "expected a content type")),
            })
            .collect::<syn::Result<_>>()?,
        other => {
            return Err(syn::Error::new_spanned(
                other,
                "expected a content type, or a list of them",
            ));
        }
    };
    for literal in &literals {
        if !is_content_type_pattern(&literal.value()) {
            return Err(syn::Error::new_spanned(
                literal,
                "expected a content type such as \"image/png\", \"image/*\" or \"*/*\"",
            ));
        }
    }
    Ok(literals)
}

/// Whether `text` is `type/subtype`, `type/*` or `*/*`.
fn is_content_type_pattern(text: &str) -> bool {
    let token = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "!#$&-^_.+".contains(c))
    };
    match text.split_once('/') {
        Some(("*", "*")) => true,
        Some((kind, "*")) => token(kind),
        Some((kind, subtype)) => token(kind) && token(subtype),
        None => false,
    }
}

/// A `rename_all` case, as serde names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Lower,
    Upper,
    Pascal,
    Camel,
    Snake,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl Case {
    fn parse(value: &LitStr) -> syn::Result<Self> {
        Ok(match value.value().as_str() {
            "lowercase" => Self::Lower,
            "UPPERCASE" => Self::Upper,
            "PascalCase" => Self::Pascal,
            "camelCase" => Self::Camel,
            "snake_case" => Self::Snake,
            "SCREAMING_SNAKE_CASE" => Self::ScreamingSnake,
            "kebab-case" => Self::Kebab,
            "SCREAMING-KEBAB-CASE" => Self::ScreamingKebab,
            _ => {
                return Err(syn::Error::new_spanned(
                    value,
                    "expected one of \"lowercase\", \"UPPERCASE\", \"PascalCase\", \
                     \"camelCase\", \"snake_case\", \"SCREAMING_SNAKE_CASE\", \
                     \"kebab-case\" or \"SCREAMING-KEBAB-CASE\"",
                ));
            }
        })
    }

    /// Renames a `snake_case` field name.
    fn apply(self, field: &str) -> String {
        let pascal = || {
            field
                .split('_')
                .map(|word| {
                    let mut chars = word.chars();
                    chars.next().map_or_else(String::new, |first| {
                        first.to_ascii_uppercase().to_string() + chars.as_str()
                    })
                })
                .collect::<String>()
        };
        match self {
            Self::Lower | Self::Snake => field.to_owned(),
            Self::Upper | Self::ScreamingSnake => field.to_ascii_uppercase(),
            Self::Pascal => pascal(),
            Self::Camel => {
                let pascal = pascal();
                let mut chars = pascal.chars();
                chars.next().map_or_else(String::new, |first| {
                    first.to_ascii_lowercase().to_string() + chars.as_str()
                })
            }
            Self::Kebab => field.replace('_', "-"),
            Self::ScreamingKebab => field.replace('_', "-").to_ascii_uppercase(),
        }
    }
}

#[cfg(test)]
mod tests {
    use syn::{DeriveInput, parse_quote};

    use super::{Case, expand, is_content_type_pattern, parse_size};

    fn error(input: &DeriveInput) -> String {
        expand(input).unwrap_err().to_string()
    }

    #[test]
    fn sizes_parse_with_units() {
        assert_eq!(parse_size("1024"), Some(1024));
        assert_eq!(parse_size("50 MiB"), Some(50 << 20));
        assert_eq!(parse_size("512KB"), Some(512_000));
        assert_eq!(parse_size("1 gib"), Some(1 << 30));
        assert_eq!(parse_size("1_000 B"), Some(1000));
        assert_eq!(parse_size("5 MiBs"), None);
        assert_eq!(parse_size("MiB"), None);
        assert_eq!(parse_size("99999999999999 GiB"), None);
    }

    #[test]
    fn content_type_patterns() {
        for valid in ["image/png", "image/*", "*/*", "application/vnd.api+json"] {
            assert!(is_content_type_pattern(valid), "{valid}");
        }
        for invalid in ["image", "*/png", "image/", "/png", "image/png; q=1"] {
            assert!(!is_content_type_pattern(invalid), "{invalid}");
        }
    }

    #[test]
    fn cases_rename_snake_case_fields() {
        let rename = |case| Case::apply(case, "audio_file_url");
        assert_eq!(rename(Case::Lower), "audio_file_url");
        assert_eq!(rename(Case::Upper), "AUDIO_FILE_URL");
        assert_eq!(rename(Case::Pascal), "AudioFileUrl");
        assert_eq!(rename(Case::Camel), "audioFileUrl");
        assert_eq!(rename(Case::Kebab), "audio-file-url");
        assert_eq!(rename(Case::ScreamingKebab), "AUDIO-FILE-URL");
    }

    #[test]
    fn mistakes_are_compile_errors() {
        let enumeration: DeriveInput = parse_quote!(
            enum Form {}
        );
        assert!(error(&enumeration).contains("only be derived for structs"));

        let tuple: DeriveInput = parse_quote!(
            struct Form(String);
        );
        assert!(error(&tuple).contains("named fields"));

        let unit: DeriveInput = parse_quote!(
            struct Form {
                #[multipart(limit = "5 parsecs")]
                audio: Vec<u8>,
            }
        );
        assert!(error(&unit).contains("expected a size"));

        let content_type: DeriveInput = parse_quote!(
            struct Form {
                #[multipart(content_type = "audio")]
                audio: File,
            }
        );
        assert!(error(&content_type).contains("expected a content type"));

        let same_part: DeriveInput = parse_quote!(
            struct Form {
                image: File,
                #[multipart(rename = "image")]
                picture: File,
            }
        );
        assert!(error(&same_part).contains("already reads the part `image`"));

        let default_option: DeriveInput = parse_quote!(
            struct Form {
                #[multipart(default)]
                language: Option<String>,
            }
        );
        assert!(error(&default_option).contains("already empty"));

        let unknown: DeriveInput = parse_quote!(
            #[multipart(rename_al = "camelCase")]
            struct Form {
                language: String,
            }
        );
        assert!(error(&unknown).contains("expected `rename_all`"));
    }
}
