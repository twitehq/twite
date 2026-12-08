#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

//! # Loading
//!
//! [`Config::load`] reads, each over the last:
//!
//! 1. `twite.toml` in the working directory, if there is one, or the file named
//!    by `TWITE_CONFIG`, which must exist;
//! 2. environment variables starting with `TWITE_`, with `__` between levels:
//!    `TWITE_SERVER__TIMEOUT=30s` sets `server.timeout`.
//!
//! A [`Config`] is the document: what it means is up to each section's
//! reader. A component reads its own section into its own type with
//! [`Config::section`], and so can an application:
//!
//! ```
//! use serde::Deserialize;
//! use twite_config::Config;
//!
//! #[derive(Debug, Default, Deserialize)]
//! #[serde(default, deny_unknown_fields)]
//! struct Embedder {
//!     batch_size: usize,
//!     #[serde(with = "twite_config::duration")]
//!     warm_up: std::time::Duration,
//! }
//!
//! let config = Config::from_toml(
//!     r#"
//!     [embedder]
//!     batch_size = 16
//!     warm_up = "30s"
//!     "#,
//! )
//! .unwrap();
//! let embedder: Embedder = config.section("embedder").unwrap();
//! assert_eq!(embedder.batch_size, 16);
//! ```
//!
//! Errors name the setting and where it came from, the file or the
//! environment variable. Durations are written as `"60s"`, `"1h 30m"`,
//! `"50ms"` or ISO 8601, or as a number of seconds, with [`duration`]; sizes
//! as `"100 MiB"`, `"512 KB"` or a number of bytes, with [`size`].

use std::fmt;
use std::path::PathBuf;

use figment::Figment;
use figment::providers::{Env, Format as _, Toml};
use serde::de::DeserializeOwned;

/// The environment variable naming the configuration file.
pub const CONFIG_FILE_VAR: &str = "TWITE_CONFIG";

/// The configuration file read when [`CONFIG_FILE_VAR`] is not set, if it
/// exists.
pub const DEFAULT_CONFIG_FILE: &str = "twite.toml";

/// The prefix of the environment variables that set settings.
const ENV_PREFIX: &str = "TWITE_";

/// A service's settings: a document of sections, each read by its owner.
///
/// See the [module documentation](self).
#[derive(Debug, Clone, Default)]
pub struct Config {
    figment: Figment,
}

impl Config {
    /// Loads the configuration: the configuration file, then `TWITE_`
    /// environment variables; see the [module documentation](self).
    ///
    /// # Errors
    ///
    /// If `TWITE_CONFIG` names a file that does not exist.
    pub fn load() -> Result<Self, ConfigError> {
        let file = std::env::var_os(CONFIG_FILE_VAR).map(PathBuf::from);
        let toml = match file {
            Some(path) if !path.is_file() => {
                return Err(ConfigError::new(format!(
                    "{CONFIG_FILE_VAR} names {}, which is not a file",
                    path.display()
                )));
            }
            Some(path) => Toml::file_exact(path),
            None => Toml::file_exact(DEFAULT_CONFIG_FILE),
        };
        Ok(Self {
            figment: Figment::new().merge(toml).merge(environment()),
        })
    }

    /// A configuration from TOML. Environment variables are not read.
    ///
    /// # Errors
    ///
    /// If the TOML does not parse.
    pub fn from_toml(toml: &str) -> Result<Self, ConfigError> {
        let figment = Figment::new().merge(Toml::string(toml));
        // Parse now, so that a syntax error is reported here.
        figment
            .extract::<figment::value::Dict>()
            .map_err(ConfigError::from)?;
        Ok(Self { figment })
    }

    /// Reads the section `name` into `T`, or `T::default()` if there is no
    /// such section. Settings the section leaves out are up to `T`, such as
    /// its defaults with `#[serde(default)]`.
    ///
    /// # Errors
    ///
    /// If the section does not deserialize into `T`: the error names the
    /// setting and where it came from.
    pub fn section<T>(&self, name: &str) -> Result<T, ConfigError>
    where
        T: DeserializeOwned + Default,
    {
        if self.figment.contains(name) {
            self.figment.extract_inner(name).map_err(ConfigError::from)
        } else {
            Ok(T::default())
        }
    }

    /// Whether the configuration has the section `name`.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.figment.contains(name)
    }
}

/// The `TWITE_` environment variables, but `TWITE_CONFIG`, as settings.
fn environment() -> Env {
    Env::prefixed(ENV_PREFIX).split("__").ignore(&["config"])
}

/// A configuration that could not be loaded or read.
///
/// Its message says which setting is at fault, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    message: String,
}

impl ConfigError {
    /// An error with a message saying what is wrong, such as two settings
    /// that cannot go together.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid configuration: {}", self.message)
    }
}

impl std::error::Error for ConfigError {}

impl From<figment::Error> for ConfigError {
    fn from(error: figment::Error) -> Self {
        let messages: Vec<String> = error.into_iter().map(|error| error.to_string()).collect();
        Self::new(messages.join("; "))
    }
}

/// Durations as `"60s"`, `"1h 30m"`, ISO 8601 or a number of seconds.
pub mod duration {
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
            Duration::try_from_secs_f64(seconds)
                .map_err(|_| E::custom("a duration cannot be negative"))
        }

        fn visit_str<E: de::Error>(self, text: &str) -> Result<Duration, E> {
            let duration: SignedDuration = text
                .parse()
                .map_err(|error| E::custom(format!("invalid duration {text:?}: {error}")))?;
            Duration::try_from(duration)
                .map_err(|_| E::custom(format!("invalid duration {text:?}: it is negative")))
        }
    }
}

/// [`duration`] for optional settings, `None` when left out.
pub mod optional_duration {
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
            Some(value) => super::duration::serialize(value, serializer),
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
        struct Wrapper(#[serde(with = "super::duration")] Duration);

        Ok(Option::<Wrapper>::deserialize(deserializer)?.map(|Wrapper(duration)| duration))
    }
}

/// Sizes as `"100 MiB"`, `"512 KB"` or a number of bytes.
pub mod size {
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
}

/// [`size`] for optional settings, `None` when left out.
pub mod optional_size {
    use serde::{Deserialize, Deserializer, Serializer};

    /// Serializes the value, for `#[serde(with = ..)]`.
    ///
    /// # Errors
    ///
    /// If the serializer fails, or the value has no representation.
    pub fn serialize<S: Serializer>(
        value: &Option<usize>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => super::size::serialize(value, serializer),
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
    ) -> Result<Option<usize>, D::Error> {
        #[derive(Deserialize)]
        struct Wrapper(#[serde(with = "super::size")] usize);

        Ok(Option::<Wrapper>::deserialize(deserializer)?.map(|Wrapper(size)| size))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use figment::Jail;
    use serde::Deserialize;

    use super::{Config, DEFAULT_CONFIG_FILE};

    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct Server {
        address: String,
        #[serde(with = "super::duration")]
        timeout: Duration,
        #[serde(with = "super::optional_size")]
        max_body_size: Option<usize>,
    }

    impl Default for Server {
        fn default() -> Self {
            Self {
                address: "0.0.0.0:3000".to_owned(),
                timeout: Duration::from_mins(1),
                max_body_size: None,
            }
        }
    }

    #[test]
    fn missing_sections_and_settings_are_the_defaults() {
        let config = Config::from_toml("[server]\naddress = \"127.0.0.1:4000\"").unwrap();

        let server: Server = config.section("server").unwrap();
        assert_eq!(server.address, "127.0.0.1:4000");
        assert_eq!(server.timeout, Duration::from_mins(1));
        assert!(config.contains("server"));
        assert!(!config.contains("tasks"));
        assert_eq!(
            Config::default().section::<Server>("server").unwrap(),
            Server::default()
        );
    }

    #[test]
    fn parses_friendly_and_iso_durations_seconds_and_sizes() {
        let section = |toml: &str| {
            Config::from_toml(&format!("[server]\n{toml}"))
                .unwrap()
                .section::<Server>("server")
                .unwrap()
        };

        assert_eq!(
            section("timeout = \"1h 30m\"").timeout,
            Duration::from_mins(90)
        );
        assert_eq!(
            section("timeout = \"PT2H\"").timeout,
            Duration::from_hours(2)
        );
        assert_eq!(section("timeout = 2").timeout, Duration::from_secs(2));
        assert_eq!(
            section("max_body_size = \"2 MiB\"").max_body_size,
            Some(2 * 1024 * 1024)
        );
        assert_eq!(section("max_body_size = 64").max_body_size, Some(64));
    }

    #[test]
    fn mistakes_are_errors_naming_the_setting() {
        let read = |toml: &str| {
            Config::from_toml(toml)
                .unwrap()
                .section::<Server>("server")
                .unwrap_err()
                .to_string()
        };

        let unknown = read("[server]\ntimeuot = \"1s\"");
        assert!(unknown.contains("timeuot"), "{unknown}");
        let negative = read("[server]\ntimeout = \"-5s\"");
        assert!(negative.contains("negative"), "{negative}");
        let size = read("[server]\nmax_body_size = \"2 megs\"");
        assert!(size.contains("invalid size"), "{size}");

        assert!(Config::from_toml("[server\n").is_err());
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "figment's `Jail` takes a closure returning its own error"
    )]
    fn the_environment_overrides_the_file_and_is_named_in_errors() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "settings.toml",
                "[server]\ntimeout = \"10s\"\naddress = \"127.0.0.1:4000\"",
            )?;
            jail.set_env("TWITE_CONFIG", "settings.toml");
            jail.set_env("TWITE_SERVER__TIMEOUT", "30s");
            // The application's own variables, not read unless asked for.
            jail.set_env("TWITE_LOG", "debug");

            let config = Config::load().unwrap();
            let server: Server = config.section("server").unwrap();
            assert_eq!(server.timeout, Duration::from_secs(30));
            assert_eq!(server.address, "127.0.0.1:4000");

            jail.set_env("TWITE_SERVER__TIMEOUT", "soon");
            let error = Config::load()
                .unwrap()
                .section::<Server>("server")
                .unwrap_err()
                .to_string();
            assert!(error.contains("`TWITE_` environment"), "{error}");
            Ok(())
        });
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "figment's `Jail` takes a closure returning its own error"
    )]
    fn a_named_file_must_exist_but_the_default_one_need_not() {
        Jail::expect_with(|jail| {
            assert!(!std::path::Path::new(DEFAULT_CONFIG_FILE).exists());
            assert!(!Config::load().unwrap().contains("server"));

            jail.set_env("TWITE_CONFIG", "/no/such/twite.toml");
            assert!(Config::load().is_err());
            Ok(())
        });
    }

    #[test]
    fn sizes_take_units_in_any_case() {
        use super::size::parse;

        assert_eq!(parse("2 MiB"), Some(2 * 1024 * 1024));
        assert_eq!(parse("2mb"), Some(2_000_000));
        assert_eq!(parse("1_024"), Some(1024));
        assert_eq!(parse("10 B"), Some(10));
        assert_eq!(parse("1.5 MiB"), None);
        assert_eq!(parse("MiB"), None);
        assert_eq!(parse("2 MiBs"), None);
    }
}
