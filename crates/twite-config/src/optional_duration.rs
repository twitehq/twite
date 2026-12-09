//! [`duration`](crate::duration) for optional settings, `None` when left out.

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serializer};

/// Serializes the value, for `#[serde(with = ..)]`.
///
/// # Errors
///
/// If the serializer fails, or the value has no representation.
pub fn serialize<S: Serializer>(
    value: &Option<Duration>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => crate::duration::serialize(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// Deserializes the value, for `#[serde(with = ..)]`.
///
/// # Errors
///
/// If the input is not a valid value.
pub fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Duration>, D::Error> {
    #[derive(Deserialize)]
    struct Wrapper(#[serde(with = "crate::duration")] Duration);

    Ok(Option::<Wrapper>::deserialize(deserializer)?.map(|Wrapper(duration)| duration))
}
