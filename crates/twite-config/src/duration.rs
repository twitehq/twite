//! Durations as `"60s"`, `"1h 30m"`, ISO 8601 or a number of seconds.

use std::fmt;
use std::time::Duration;

use jiff::SignedDuration;
use serde::de::{self, Visitor};
use serde::{Deserializer, Serializer};

/// Serializes the value, for `#[serde(with = ..)]`.
///
/// # Errors
///
/// If the serializer fails, or the value has no representation.
pub fn serialize<S: Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    let friendly = SignedDuration::try_from(*value)
        .map(|duration| format!("{duration:#}"))
        .map_err(serde::ser::Error::custom)?;
    serializer.serialize_str(&friendly)
}

/// Deserializes the value, for `#[serde(with = ..)]`.
///
/// # Errors
///
/// If the input is not a valid value.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    deserializer.deserialize_any(DurationVisitor)
}

struct DurationVisitor;

impl Visitor<'_> for DurationVisitor {
    type Value = Duration;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(r#"a duration such as "60s", "1h 30m" or a number of seconds"#)
    }

    fn visit_u64<E: de::Error>(self, seconds: u64) -> Result<Duration, E> {
        Ok(Duration::from_secs(seconds))
    }

    fn visit_i64<E: de::Error>(self, seconds: i64) -> Result<Duration, E> {
        u64::try_from(seconds)
            .map(Duration::from_secs)
            .map_err(|_| E::custom("a duration cannot be negative"))
    }

    fn visit_f64<E: de::Error>(self, seconds: f64) -> Result<Duration, E> {
        Duration::try_from_secs_f64(seconds).map_err(|_| E::custom("a duration cannot be negative"))
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Duration, E> {
        let duration: SignedDuration = text
            .parse()
            .map_err(|error| E::custom(format!("invalid duration {text:?}: {error}")))?;
        Duration::try_from(duration)
            .map_err(|_| E::custom(format!("invalid duration {text:?}: it is negative")))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde::Deserialize;

    use crate::LoadedConfig;

    #[derive(Debug, Default, Deserialize)]
    struct Settings {
        #[serde(with = "super")]
        timeout: Duration,
    }

    fn timeout(value: &str) -> Duration {
        LoadedConfig::from_toml(&format!("[s]\ntimeout = {value}"))
            .unwrap()
            .section::<Settings>("s")
            .unwrap()
            .timeout
    }

    #[test]
    fn durations_are_friendly_iso_or_seconds() {
        assert_eq!(timeout("\"1h 30m\""), Duration::from_mins(90));
        assert_eq!(timeout("\"PT2H\""), Duration::from_hours(2));
        assert_eq!(timeout("2"), Duration::from_secs(2));
    }
}
