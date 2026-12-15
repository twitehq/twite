//! [`size`](crate::size) for optional settings, `None` when left out.
//!
//! A field left out is `None` only with `default` too, as serde asks of a
//! field with `with`:
//!
//! ```
//! # use serde::Deserialize;
//! #[derive(Deserialize)]
//! struct Settings {
//!     #[serde(default, with = "twite_config::optional_size")]
//!     limit: Option<usize>,
//! }
//!
//! let settings: Settings = figment::Figment::new().extract().unwrap();
//! assert!(settings.limit.is_none());
//! ```

use serde::{Deserialize, Deserializer, Serializer};

/// Serializes the value, for `#[serde(with = ..)]`.
///
/// # Errors
///
/// If the serializer fails, or the value has no representation.
pub fn serialize<S: Serializer>(value: &Option<usize>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => crate::size::serialize(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// Deserializes the value, for `#[serde(with = ..)]`.
///
/// # Errors
///
/// If the input is not a valid value.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<usize>, D::Error> {
    #[derive(Deserialize)]
    struct Wrapper(#[serde(with = "crate::size")] usize);

    Ok(Option::<Wrapper>::deserialize(deserializer)?.map(|Wrapper(size)| size))
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use crate::LoadedConfig;

    #[derive(Debug, Default, Deserialize)]
    #[serde(default)]
    struct Settings {
        #[serde(with = "super")]
        max_body_size: Option<usize>,
    }

    fn read(toml: &str) -> Option<usize> {
        LoadedConfig::from_toml(&format!("[s]\n{toml}"))
            .unwrap()
            .section::<Settings>("s")
            .unwrap()
            .max_body_size
    }

    #[test]
    fn optional_sizes_are_none_when_left_out() {
        assert_eq!(read("max_body_size = \"2 MiB\""), Some(2 * 1024 * 1024));
        assert_eq!(read("max_body_size = 64"), Some(64));
        assert_eq!(read(""), None);
    }
}
