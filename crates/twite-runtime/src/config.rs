//! Configuration: the sections the runtime reads, and loading them.
//!
//! `[server]`, `[routes]` and `[batch]` are applied with
//! [`Router::config`](crate::Router::config), and `[tasks]` is read by
//! [`Tasks::from_config`](crate::task::Tasks::from_config).
//!
//! ```toml
//! [server]
//! address = "0.0.0.0:3000"
//! timeout = "60s"
//! max_concurrency = 64
//! max_body_size = "2 MiB"
//!
//! [tasks]
//! max_running = 4
//! ttl = "24h"
//! timeout = "2h"               # how long a task may run; a route's `timeout` wins
//! max_result_size = "64 MiB"
//!
//! [batch]                      # every batch endpoint
//! max_batch_size = 32
//! max_latency = "1s"           # an `Adaptive` schedule; or `max_wait` for `Fixed`
//!
//! [routes."/transcribe"]       # one route, over `[server]`
//! timeout = "5m"
//! max_body_size = "100 MiB"
//! max_concurrency = 4
//!
//! [routes."/embed".batch]      # one batch endpoint, over `[batch]`
//! max_latency = "50ms"
//! ```
//!
//! Settings in the configuration override the ones in code, so a deployment
//! can be tuned without rebuilding. Unknown keys are errors, so a misspelled
//! setting is not silently ignored.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::time::Duration;

use serde::{Deserialize, Serialize};
pub use twite_config::{
    CONFIG_FILE_VAR, Config, ConfigError, DEFAULT_CONFIG_FILE, duration, optional_duration,
    optional_size, size,
};

/// The `[server]` section: the address and the application's limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ServerConfig {
    /// The address to listen on: the application binds it, such as with
    /// `TcpListener::bind(&config.server.address)`.
    pub address: String,
    /// How long a request may take before it is answered with a timeout
    /// error. It replaces the outermost router's
    /// [`Limits`](crate::endpoint::Limits), or else
    /// [`DEFAULT_TIMEOUT`](Self::DEFAULT_TIMEOUT).
    #[serde(with = "twite_config::optional_duration")]
    pub timeout: Option<Duration>,
    /// How many requests may be handled at once. It replaces the outermost
    /// router's [`Limits`](crate::endpoint::Limits), or else there is no
    /// limit.
    pub max_concurrency: Option<NonZeroUsize>,
    /// The largest request body accepted, in bytes. It replaces the
    /// outermost router's [`Limits`](crate::endpoint::Limits), or else
    /// [`DEFAULT_MAX_BODY_SIZE`](Self::DEFAULT_MAX_BODY_SIZE).
    #[serde(with = "twite_config::optional_size")]
    pub max_body_size: Option<usize>,
}

impl ServerConfig {
    /// The address listened on unless set.
    pub const DEFAULT_ADDRESS: &str = "0.0.0.0:3000";
    /// The largest request body accepted unless set, in code or here: 2 MiB.
    pub const DEFAULT_MAX_BODY_SIZE: usize = 2 * 1024 * 1024;
    /// How long a request may take unless set, in code or here: a minute.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(1);
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            address: Self::DEFAULT_ADDRESS.to_owned(),
            timeout: None,
            max_concurrency: None,
            max_body_size: None,
        }
    }
}

/// The `[batch]` section: defaults for every batch endpoint.
///
/// `[routes."/path".batch]` sections replace them for one endpoint each.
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
    #[serde(with = "twite_config::optional_duration")]
    pub max_latency: Option<Duration>,
    /// A fixed schedule with this maximum wait.
    #[serde(with = "twite_config::optional_duration")]
    pub max_wait: Option<Duration>,
    /// How many warm-up batches a schedule set by `max_latency` or
    /// `max_wait` runs. Alone, it changes nothing.
    pub warm_up: Option<usize>,
}

/// The `[routes."/path".batch]` settings of one batch endpoint.
///
/// See [`BatchConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct BatchSettings {
    /// The largest number of requests in one batch.
    pub max_batch_size: Option<NonZeroUsize>,
    /// How many requests may wait at once.
    pub max_queue: Option<NonZeroUsize>,
    /// An adaptive schedule with this maximum latency.
    #[serde(with = "twite_config::optional_duration")]
    pub max_latency: Option<Duration>,
    /// A fixed schedule with this maximum wait.
    #[serde(with = "twite_config::optional_duration")]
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

/// The `[routes."/path"]` settings of one route.
///
/// A route is keyed by its path as declared, such as `"/users/{id}"`, with
/// nested routers' prefixes. Settings left out keep what the code set for the
/// route, or else the `[server]` and `[batch]` ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct RouteConfig {
    /// How long a request may take before it is answered with a timeout
    /// error.
    #[serde(with = "twite_config::optional_duration")]
    pub timeout: Option<Duration>,
    /// How many requests to this route may be handled at once. The server's
    /// `max_concurrency` still counts them.
    pub max_concurrency: Option<NonZeroUsize>,
    /// The largest request body accepted, in bytes.
    #[serde(with = "twite_config::optional_size")]
    pub max_body_size: Option<usize>,
    /// The route's batch settings, if it is a batch endpoint.
    pub batch: BatchSettings,
}

/// The `[tasks]` settings, which
/// [`Tasks::from_config`](crate::task::Tasks::from_config) reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct TasksConfig {
    /// How many tasks may run at once, or no limit.
    pub max_running: Option<NonZeroUsize>,
    /// How long finished tasks are kept.
    #[serde(with = "twite_config::duration")]
    pub ttl: Duration,
    /// How long a task may run before it fails, unless its route sets a
    /// `timeout` of its own, or no limit.
    #[serde(with = "twite_config::optional_duration")]
    pub timeout: Option<Duration>,
    /// The largest response a task keeps, in bytes; a larger one fails the
    /// task.
    #[serde(with = "twite_config::size")]
    pub max_result_size: usize,
    /// The longest a client may wait for a task to finish, with
    /// `GET .../tasks/{id}?wait=` or `Prefer: wait=`.
    #[serde(with = "twite_config::duration")]
    pub max_wait: Duration,
    /// Request headers not kept with a task, compared without case, such as
    /// credentials. A retry takes them from the retry request.
    pub sensitive_headers: Vec<String>,
}

impl TasksConfig {
    /// The largest response a task keeps unless set: 64 MiB.
    pub const DEFAULT_MAX_RESULT_SIZE: usize = 64 * 1024 * 1024;
    /// The longest wait for a task unless set: under the server's default
    /// timeout, which also covers `Prefer: wait=`.
    pub const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(30);
    /// The request headers not kept with a task unless set.
    pub const DEFAULT_SENSITIVE_HEADERS: [&str; 4] = [
        "authorization",
        "proxy-authorization",
        "cookie",
        "x-api-key",
    ];
    /// How long finished tasks are kept unless set.
    pub const DEFAULT_TTL: Duration = Duration::from_hours(24);
}

impl Default for TasksConfig {
    fn default() -> Self {
        Self {
            max_running: None,
            ttl: Self::DEFAULT_TTL,
            timeout: None,
            max_result_size: Self::DEFAULT_MAX_RESULT_SIZE,
            max_wait: Self::DEFAULT_MAX_WAIT,
            sensitive_headers: Self::DEFAULT_SENSITIVE_HEADERS.map(str::to_owned).to_vec(),
        }
    }
}

/// The `[routes]` section: settings for single routes, by path.
pub type RoutesConfig = BTreeMap<String, RouteConfig>;

/// What [`Router::config`](crate::Router::config) reads: `[server]`,
/// `[routes]` and `[batch]`. Endpoints and batch endpoints read it, from the
/// request's extensions, as they run.
#[derive(Debug, Clone, Default)]
pub(crate) struct RouterConfig {
    pub(crate) server: ServerConfig,
    pub(crate) routes: RoutesConfig,
    pub(crate) batch: BatchConfig,
}

impl RouterConfig {
    /// Reads the sections, and checks the settings no single key can check
    /// alone.
    pub(crate) fn read(config: &Config) -> Result<Self, ConfigError> {
        let read = Self {
            server: config.section("server")?,
            routes: config.section("routes")?,
            batch: config.section("batch")?,
        };
        let defaults = std::iter::once(("batch".to_owned(), read.batch_for("")));
        let routes = read
            .routes
            .iter()
            .map(|(route, settings)| (format!("routes.\"{route}\".batch"), settings.batch.clone()));
        for (section, settings) in defaults.chain(routes) {
            if settings.max_latency.is_some() && settings.max_wait.is_some() {
                return Err(ConfigError::new(format!(
                    "{section} sets both max_latency and max_wait: an endpoint has one schedule"
                )));
            }
        }
        Ok(read)
    }

    /// The batch settings for the endpoint at `route`: its
    /// `[routes."/path".batch]` section over `[batch]`. A route's schedule
    /// setting replaces the defaults' one, so `max_wait` there wins over a
    /// default `max_latency`.
    #[must_use]
    pub fn batch_for(&self, route: &str) -> BatchSettings {
        let defaults = &self.batch;
        let defaults = BatchSettings {
            max_batch_size: defaults.max_batch_size,
            max_queue: defaults.max_queue,
            max_latency: defaults.max_latency,
            max_wait: defaults.max_wait,
            warm_up: defaults.warm_up,
        };
        let Some(own) = self.routes.get(route).map(|route| &route.batch) else {
            return defaults;
        };
        let own_schedule = own.sets_schedule();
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

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::time::Duration;

    use super::{BatchSettings, Config, RouterConfig};

    const MS: Duration = Duration::from_millis(1);

    fn read(toml: &str) -> RouterConfig {
        RouterConfig::read(&Config::from_toml(toml).unwrap()).unwrap()
    }

    #[test]
    fn a_routes_schedule_replaces_the_defaults_one() {
        let config = read(
            r#"
            [batch]
            max_batch_size = 16
            max_latency = "1s"
            [routes."/fixed".batch]
            max_wait = "5ms"
            "#,
        );

        let settings = config.batch_for("/fixed");
        assert_eq!(
            (
                settings.max_batch_size,
                settings.max_latency,
                settings.max_wait
            ),
            (NonZeroUsize::new(16), None, Some(MS * 5)),
        );
        assert_eq!(
            config.batch_for("/other").max_latency,
            Some(Duration::from_secs(1))
        );
        assert!(!BatchSettings::default().sets_schedule());
        assert!(!read("[batch]\nwarm_up = 5").batch_for("/x").sets_schedule());
    }

    #[test]
    fn routes_set_their_own_limits() {
        let config = read(
            r#"
            [server]
            max_body_size = "512 KiB"
            [routes."/transcribe"]
            timeout = "5m"
            max_body_size = "100 MiB"
            max_concurrency = 4
            "#,
        );

        assert_eq!(config.server.max_body_size, Some(512 * 1024));
        let route = &config.routes["/transcribe"];
        assert_eq!(route.timeout, Some(Duration::from_mins(5)));
        assert_eq!(route.max_body_size, Some(100 * 1024 * 1024));
        assert_eq!(route.max_concurrency, NonZeroUsize::new(4));
    }

    #[test]
    fn mistakes_are_errors() {
        let error = |toml: &str| {
            RouterConfig::read(&Config::from_toml(toml).unwrap())
                .unwrap_err()
                .to_string()
        };

        let both = error("[routes.\"/x\".batch]\nmax_latency = \"1s\"\nmax_wait = \"1s\"");
        assert!(both.contains("both max_latency and max_wait"), "{both}");
        let zero = error("[server]\nmax_concurrency = 0");
        assert!(zero.contains("nonzero") || zero.contains("zero"), "{zero}");
        let unknown = error("[server]\ntimeuot = \"1s\"");
        assert!(unknown.contains("timeuot"), "{unknown}");
    }
}
