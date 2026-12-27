//! Sizes as `"100 MiB"`, `"512 KB"` or a number of bytes.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserializer, Serializer};

/// The units a size may be written in, and their sizes in bytes.
const UNITS: [(&str, u64); 7] = [
    ("b", 1),
    ("kb", 1000),
    ("kib", 1 << 10),
    ("mb", 1000 * 1000),
    ("mib", 1 << 20),
    ("gb", 1000 * 1000 * 1000),
    ("gib", 1 << 30),
];

/// Serializes the value, for `#[serde(with = ..)]`.
///
/// # Errors
///
/// If the serializer fails, or the value has no representation.
pub fn serialize<S: Serializer>(value: &usize, serializer: S) -> Result<S::Ok, S::Error> {
    let bytes = u64::try_from(*value).map_err(serde::ser::Error::custom)?;
    serializer.serialize_u64(bytes)
}

/// Deserializes the value, for `#[serde(with = ..)]`.
///
/// # Errors
///
/// If the input is not a valid value.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<usize, D::Error> {
    deserializer.deserialize_any(SizeVisitor)
}

struct SizeVisitor;

impl Visitor<'_> for SizeVisitor {
    type Value = usize;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(r#"a size such as "100 MiB", "512 KB" or a number of bytes"#)
    }

    fn visit_u64<E: de::Error>(self, bytes: u64) -> Result<usize, E> {
        usize::try_from(bytes).map_err(|_| E::custom("the size is too large"))
    }

    fn visit_i64<E: de::Error>(self, bytes: i64) -> Result<usize, E> {
        usize::try_from(bytes).map_err(|_| E::custom("a size cannot be negative"))
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<usize, E> {
        parse(text).ok_or_else(|| {
            E::custom(format!(
                "invalid size {text:?}: expected a number of bytes and a unit such as \"100 MiB\""
            ))
        })
    }
}

/// Parses a size: a whole number, optionally followed by a unit.
///
/// The units are `B`, `KB`, `KiB`, `MB`, `MiB`, `GB` and `GiB`, in any
/// case.
#[must_use]
pub fn parse(text: &str) -> Option<usize> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '_')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: u64 = number.replace('_', "").parse().ok()?;
    let unit = unit.trim();
    let multiplier = if unit.is_empty() {
        1
    } else {
        UNITS
            .iter()
            .find(|(name, _)| unit.eq_ignore_ascii_case(name))?
            .1
    };
    usize::try_from(number.checked_mul(multiplier)?).ok()
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn sizes_take_units_in_any_case() {
        assert_eq!(parse("2 MiB"), Some(2 * 1024 * 1024));
        assert_eq!(parse("2mb"), Some(2_000_000));
        assert_eq!(parse("1_024"), Some(1024));
        assert_eq!(parse("10 B"), Some(10));
        assert_eq!(parse("1.5 MiB"), None);
        assert_eq!(parse("MiB"), None);
        assert_eq!(parse("2 MiBs"), None);
    }
}
