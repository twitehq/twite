#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

//! # Loading
//!
//! [`Config::load`] starts from the defaults, then applies, each over the
//! last:
//!
//! 1. `twite.toml` in the working directory, if there is one, or the file named
//!    by `TWITE_CONFIG`, which must exist;
//! 2. environment variables starting with `TWITE_`, with `__` between levels:
//!    `TWITE_SERVER__TIMEOUT=30s` sets `server.timeout`.
//!
//! ```toml
//! [server]
//! address = "0.0.0.0:3000"
//! timeout = "60s"
//! max_concurrency = 64
//! prometheus = true
//!
//! [tasks]
//! max_running = 4
//! max_request_size = 2097152  # bytes
//! ttl = "24h"
//!
//! [batch]                      # every batch endpoint
//! max_batch_size = 32
//! max_latency = "1s"           # an `Adaptive` schedule; or `max_wait` for `Fixed`
//!
//! [batch.routes."/embed"]      # one endpoint, over the above
//! max_latency = "50ms"
//! ```
//!
//! Durations are written as `"60s"`, `"1h 30m"`, `"50ms"` or ISO 8601, or as a
//! number of seconds. Unknown keys are errors, so a misspelled setting is not
//! silently ignored.
//!
//! `Server::config` in `twite` applies it. Settings in the configuration
//! override the ones in code, so a deployment can be tuned without
//! rebuilding; see [`BatchConfig`] for batch endpoints.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use config_rs::{Environment, File, FileFormat};
use serde::{Deserialize, Serialize};

/// The environment variable naming the configuration file.
pub const CONFIG_FILE_VAR: &str = "TWITE_CONFIG";

/// The configuration file read when [`CONFIG_FILE_VAR`] is not set, if it
/// exists.
pub const DEFAULT_CONFIG_FILE: &str = "twite.toml";

/// The prefix of the environment variables that override settings.
const ENV_PREFIX: &str = "TWITE";

/// The sections environment variables may set. Other `TWITE_` variables
/// belong to the application and are left alone.
const SECTIONS: [&str; 3] = ["server", "tasks", "batch"];

/// A service's settings; see the [module documentation](self).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
    /// How the server listens and limits requests.
    pub server: ServerConfig,
    /// The task store.
    pub tasks: TasksConfig,
    /// Batch endpoints.
    pub batch: BatchConfig,
}

/// The `[server]` settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ServerConfig {
    /// The address `Server::run` listens on.
    pub address: String,
    /// How long a request may take before it is answered with a timeout
    /// error.
    #[serde(with = "duration")]
    pub timeout: Duration,
    /// How many requests may be handled at once, or no limit.
    pub max_concurrency: Option<NonZeroUsize>,
    /// Whether to serve metrics at `/metrics`, with the `prometheus` feature.
    pub prometheus: bool,
}

impl ServerConfig {
    /// The address listened on unless set.
    pub const DEFAULT_ADDRESS: &str = "0.0.0.0:3000";
    /// How long a request may take unless set.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(1);
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            address: Self::DEFAULT_ADDRESS.to_owned(),
            timeout: Self::DEFAULT_TIMEOUT,
            max_concurrency: None,
            prometheus: false,
        }
    }
}

/// The `[tasks]` settings, for the task store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct TasksConfig {
    /// How many tasks may run at once, or no limit.
    pub max_running: Option<NonZeroUsize>,
    /// The largest request body a task accepts, in bytes.
    pub max_request_size: usize,
    /// How long finished tasks are kept.
    #[serde(with = "duration")]
    pub ttl: Duration,
}

impl TasksConfig {
    /// The largest request body a task accepts unless set: 2 MiB, as
    /// axum's default body limit.
    pub const DEFAULT_MAX_REQUEST_SIZE: usize = 2 * 1024 * 1024;
    /// How long finished tasks are kept unless set.
    pub const DEFAULT_TTL: Duration = Duration::from_hours(24);
}

impl Default for TasksConfig {
    fn default() -> Self {
        Self {
            max_running: None,
            max_request_size: Self::DEFAULT_MAX_REQUEST_SIZE,
            ttl: Self::DEFAULT_TTL,
        }
    }
}

/// The `[batch]` settings: defaults for every batch endpoint, and
/// `[batch.routes."/path"]` sections for one endpoint each.
///
/// Settings left out keep what the code set. A schedule setting replaces the
/// schedule set in code: `max_latency` makes it `Adaptive`, `max_wait`
/// `Fixed`, and either gets a warm-up of `warm_up` batches, 3 unless set.
/// `warm_up` alone changes nothing. An endpoint whose code sets a custom
/// schedule keeps it; only its sizes are configured.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct BatchConfig {
    /// The largest number of requests in one batch.
    pub max_batch_size: Option<NonZeroUsize>,
    /// How many requests may wait at once.
    pub max_queue: Option<NonZeroUsize>,
    /// An adaptive schedule with this maximum latency.
    #[serde(with = "optional_duration")]
    pub max_latency: Option<Duration>,
    /// A fixed schedule with this maximum wait.
    #[serde(with = "optional_duration")]
    pub max_wait: Option<Duration>,
    /// How many warm-up batches a schedule set by `max_latency` or
    /// `max_wait` runs. Alone, it changes nothing.
    pub warm_up: Option<usize>,
    /// Settings for single endpoints, by route, over the ones above.
    pub routes: BTreeMap<String, BatchSettings>,
}

/// The settings of one batch endpoint, in `[batch.routes."/path"]`; see
/// [`BatchConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct BatchSettings {
    /// The largest number of requests in one batch.
    pub max_batch_size: Option<NonZeroUsize>,
    /// How many requests may wait at once.
    pub max_queue: Option<NonZeroUsize>,
    /// An adaptive schedule with this maximum latency.
    #[serde(with = "optional_duration")]
    pub max_latency: Option<Duration>,
    /// A fixed schedule with this maximum wait.
    #[serde(with = "optional_duration")]
    pub max_wait: Option<Duration>,
    /// How many warm-up batches a schedule set by `max_latency` or
    /// `max_wait` runs. Alone, it changes nothing.
    pub warm_up: Option<usize>,
}

impl BatchSettings {
    /// Whether these settings set a schedule: `max_latency` or `max_wait`.
    /// `warm_up` only sets the warm-up of such a schedule.
    #[must_use]
    pub fn sets_schedule(&self) -> bool {
        self.max_latency.is_some() || self.max_wait.is_some()
    }
}

impl BatchConfig {
    /// The settings for the endpoint at `route`: its section over the
    /// defaults. A route's schedule setting replaces the defaults' one, so
    /// `max_wait` there wins over a default `max_latency`.
    #[must_use]
    pub fn for_route(&self, route: &str) -> BatchSettings {
        let defaults = BatchSettings {
            max_batch_size: self.max_batch_size,
            max_queue: self.max_queue,
            max_latency: self.max_latency,
            max_wait: self.max_wait,
            warm_up: self.warm_up,
        };
        let Some(own) = self.routes.get(route) else {
            return defaults;
        };
        let own_schedule = own.max_latency.is_some() || own.max_wait.is_some();
        BatchSettings {
            max_batch_size: own.max_batch_size.or(defaults.max_batch_size),
            max_queue: own.max_queue.or(defaults.max_queue),
            max_latency: if own_schedule {
                own.max_latency
            } else {
                defaults.max_latency
            },
            max_wait: if own_schedule {
                own.max_wait
            } else {
                defaults.max_wait
            },
            warm_up: own.warm_up.or(defaults.warm_up),
        }
    }
}

impl Config {
    /// Loads the configuration: the defaults, then the configuration file,
    /// then `TWITE_` environment variables; see the [module
    /// documentation](self).
    ///
    /// # Errors
    ///
    /// If `TWITE_CONFIG` names a file that does not exist, a file or variable
    /// does not parse, a key is unknown, or a setting is invalid.
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(std::env::vars())
    }

    /// Parses a configuration from TOML, over the defaults. Environment
    /// variables are not read.
    ///
    /// # Errors
    ///
    /// If the TOML does not parse, a key is unknown, or a setting is invalid.
    pub fn from_toml(toml: &str) -> Result<Self, ConfigError> {
        let config: Self = config_rs::Config::builder()
            .add_source(File::from_str(toml, FileFormat::Toml))
            .build()?
            .try_deserialize()?;
        config.validate()
    }

    /// Loads the configuration with `env` as the environment variables.
    fn load_from(env: impl IntoIterator<Item = (String, String)>) -> Result<Self, ConfigError> {
        let mut file = None;
        let mut overrides = config_rs::Map::new();
        for (name, value) in env {
            if name == CONFIG_FILE_VAR {
                file = Some(PathBuf::from(value));
            } else if is_setting(&name) {
                overrides.insert(name, value);
            }
        }

        let explicit = file.is_some();
        let path = file.unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILE));
        let config: Self = config_rs::Config::builder()
            .add_source(File::from(path).format(FileFormat::Toml).required(explicit))
            .add_source(
                Environment::with_prefix(ENV_PREFIX)
                    .prefix_separator("_")
                    .separator("__")
                    .try_parsing(true)
                    .source(Some(overrides)),
            )
            .build()?
            .try_deserialize()?;
        config.validate()
    }

    /// Checks the settings no single key can check alone.
    fn validate(self) -> Result<Self, ConfigError> {
        let defaults = std::iter::once(("batch".to_owned(), self.batch.for_route("")));
        let routes = self
            .batch
            .routes
            .iter()
            .map(|(route, settings)| (format!("batch.routes.\"{route}\""), settings.clone()));
        for (section, settings) in defaults.chain(routes) {
            if settings.max_latency.is_some() && settings.max_wait.is_some() {
                return Err(ConfigError {
                    message: format!(
                        "{section} sets both max_latency and max_wait: an endpoint has one schedule"
                    ),
                });
            }
        }
        Ok(self)
    }
}

/// Whether an environment variable sets a setting: `TWITE_` followed by one of
/// the [`SECTIONS`] and `__`, such as `TWITE_SERVER__TIMEOUT`.
fn is_setting(name: &str) -> bool {
    name.strip_prefix(ENV_PREFIX)
        .and_then(|rest| rest.strip_prefix('_'))
        .and_then(|rest| rest.split_once("__"))
        .is_some_and(|(section, _)| {
            SECTIONS
                .iter()
                .any(|known| section.eq_ignore_ascii_case(known))
        })
}

/// A configuration that could not be loaded; its message says which file,
/// variable or key is at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid configuration: {}", self.message)
    }
}

impl std::error::Error for ConfigError {}

impl From<config_rs::ConfigError> for ConfigError {
    fn from(error: config_rs::ConfigError) -> Self {
        Self {
            message: error.to_string(),
        }
    }
}

/// Durations as `"60s"`, `"1h 30m"`, ISO 8601 or a number of seconds.
mod duration {
    use std::fmt;
    use std::time::Duration;

    use jiff::SignedDuration;
    use serde::de::{self, Visitor};
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        value: &Duration,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let friendly = SignedDuration::try_from(*value)
            .map(|duration| format!("{duration:#}"))
            .map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&friendly)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Duration, D::Error> {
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

/// [`duration`] for optional settings.
mod optional_duration {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    #[expect(
        clippy::ref_option,
        reason = "serde's `with` passes the field by reference"
    )]
    pub(super) fn serialize<S: Serializer>(
        value: &Option<Duration>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => super::duration::serialize(value, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Duration>, D::Error> {
        #[derive(Deserialize)]
        struct Wrapper(#[serde(with = "super::duration")] Duration);

        Ok(Option::<Wrapper>::deserialize(deserializer)?.map(|Wrapper(duration)| duration))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::{BatchSettings, Config, DEFAULT_CONFIG_FILE, ServerConfig, TasksConfig};

    const MS: Duration = Duration::from_millis(1);

    fn env(vars: &[(&str, &str)]) -> Vec<(String, String)> {
        vars.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// Writes a configuration file that is removed when dropped.
    struct TempFile(std::path::PathBuf);

    impl TempFile {
        fn new(toml: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let name = format!(
                "twite-config-{}-{}.toml",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            std::fs::write(&path, toml).unwrap();
            Self(path)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).ok();
        }
    }

    #[test]
    fn the_defaults_are_the_code_defaults() {
        let config = Config::default();

        assert_eq!(config.server.address, ServerConfig::DEFAULT_ADDRESS);
        assert_eq!(config.server.timeout, ServerConfig::DEFAULT_TIMEOUT);
        assert_eq!(config.tasks.ttl, TasksConfig::DEFAULT_TTL);
        assert_eq!(Config::from_toml("").unwrap(), config);
    }

    #[test]
    fn parses_friendly_and_iso_durations_and_seconds() {
        let config = Config::from_toml(
            r#"
            [server]
            timeout = "1h 30m"
            [tasks]
            ttl = "PT2H"
            [batch]
            max_latency = 2
            [batch.routes."/embed"]
            max_wait = "50ms"
            "#,
        )
        .unwrap();

        assert_eq!(config.server.timeout, Duration::from_mins(90));
        assert_eq!(config.tasks.ttl, Duration::from_hours(2));
        assert_eq!(config.batch.max_latency, Some(Duration::from_secs(2)));
        assert_eq!(config.batch.routes["/embed"].max_wait, Some(MS * 50));
    }

    #[test]
    fn mistakes_are_errors_naming_the_setting() {
        let unknown = Config::from_toml("[server]\ntimeuot = \"1s\"")
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("timeuot"), "{unknown}");

        let negative = Config::from_toml("[server]\ntimeout = \"-5s\"")
            .unwrap_err()
            .to_string();
        assert!(negative.contains("negative"), "{negative}");

        let both =
            Config::from_toml("[batch.routes.\"/x\"]\nmax_latency = \"1s\"\nmax_wait = \"1s\"")
                .unwrap_err()
                .to_string();
        assert!(both.contains("both max_latency and max_wait"), "{both}");

        let zero = Config::from_toml("[tasks]\nmax_running = 0")
            .unwrap_err()
            .to_string();
        assert!(zero.contains("nonzero"), "{zero}");
    }

    #[test]
    fn the_environment_overrides_the_file() {
        let file = TempFile::new("[server]\ntimeout = \"10s\"\naddress = \"127.0.0.1:4000\"");
        let path = file.0.to_str().unwrap();

        let config = Config::load_from(env(&[
            ("TWITE_CONFIG", path),
            ("TWITE_SERVER__TIMEOUT", "30s"),
            ("TWITE_TASKS__MAX_RUNNING", "8"),
            // The application's own variables, not settings.
            ("TWITE_LOG", "debug"),
            ("TWITE_API__KEY", "secret"),
            ("UNRELATED", "ignored"),
        ]))
        .unwrap();

        assert_eq!(config.server.timeout, Duration::from_secs(30));
        assert_eq!(config.server.address, "127.0.0.1:4000");
        assert_eq!(config.tasks.max_running, NonZeroUsize::new(8));
    }

    #[test]
    fn a_named_file_must_exist_but_the_default_one_need_not() {
        assert!(Config::load_from(env(&[("TWITE_CONFIG", "/no/such/twite.toml")])).is_err());

        assert!(!std::path::Path::new(DEFAULT_CONFIG_FILE).exists());
        assert_eq!(Config::load_from(env(&[])).unwrap(), Config::default());
    }

    #[test]
    fn a_routes_schedule_replaces_the_defaults_one() {
        let config = Config::from_toml(
            r#"
            [batch]
            max_batch_size = 16
            max_latency = "1s"
            [batch.routes."/fixed"]
            max_wait = "5ms"
            "#,
        )
        .unwrap();

        let settings = config.batch.for_route("/fixed");
        assert_eq!(
            (
                settings.max_batch_size,
                settings.max_latency,
                settings.max_wait
            ),
            (NonZeroUsize::new(16), None, Some(MS * 5)),
        );
        assert_eq!(
            config.batch.for_route("/other").max_latency,
            Some(Duration::from_secs(1))
        );
        assert!(!BatchSettings::default().sets_schedule());
        let warm_up_only = Config::from_toml("[batch]\nwarm_up = 5").unwrap();
        assert!(!warm_up_only.batch.for_route("/x").sets_schedule());
    }
}
