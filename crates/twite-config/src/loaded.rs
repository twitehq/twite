//! [`LoadedConfig`]: the configuration file and environment, loaded.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use figment::providers::{Data, Env, Format as _, Serialized, Toml};
use figment::value::{Dict, Map};
use figment::{Figment, Metadata, Profile, Provider};
use serde::de::DeserializeOwned;

use crate::{Config, ConfigError, ConfigErrorKind};

/// The environment variable naming the configuration file.
pub const CONFIG_FILE_VAR: &str = "TWITE_CONFIG";

/// The configuration file read when [`CONFIG_FILE_VAR`] is not set, if it
/// exists.
pub const DEFAULT_CONFIG_FILE: &str = "twite.toml";

/// The prefix of the environment variables that set settings.
const ENV_PREFIX: &str = "TWITE_";

/// A service's settings: a document of sections, each read by its owner.
///
/// See the [crate documentation](crate).
#[derive(Debug, Clone, Default)]
pub struct LoadedConfig {
    figment: Figment,
}

impl LoadedConfig {
    /// Loads the configuration: the configuration file, then `TWITE_`
    /// environment variables; see the [crate documentation](crate).
    ///
    /// # Errors
    ///
    /// If `TWITE_CONFIG` names a file that does not exist, or if the file,
    /// named or the default one, is not a file, such as a directory or a
    /// link to nothing, cannot be read, or does not parse.
    pub fn load() -> Result<Self, ConfigError> {
        let file = match std::env::var_os(CONFIG_FILE_VAR).map(PathBuf::from) {
            Some(path) => Some(file(&path)?.ok_or_else(|| {
                ConfigError::of(
                    ConfigErrorKind::FileNotFound,
                    format!(
                        "{CONFIG_FILE_VAR} names {}, which does not exist",
                        path.display()
                    ),
                )
            })?),
            // The default file is read only if there is one.
            None => file(Path::new(DEFAULT_CONFIG_FILE))?,
        };
        let mut figment = Figment::new();
        if let Some(file) = file {
            figment = figment.merge(TomlFile::read(file)?);
        }
        let figment = figment.merge(environment());
        // Read now, so that a file that does not parse is an error here, not
        // sections silently missing, and so their defaults, later.
        figment
            .extract::<figment::value::Dict>()
            .map_err(ConfigError::from)?;
        Ok(Self { figment })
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

    /// Reads the settings `T` from its [section](Config::SECTION).
    ///
    /// Without the section, `T` is read from an empty one: settings with
    /// defaults, such as with `#[serde(default)]`, take them, and required
    /// ones are errors.
    ///
    /// # Errors
    ///
    /// If the section does not deserialize into `T`, such as without a
    /// required setting: the error names the setting and where it came from;
    /// and if a section it is under is not a table, such as `models = 1`
    /// for `[models.embedder]`.
    pub fn get<T: Config>(&self) -> Result<T, ConfigError> {
        self.section(T::SECTION)
    }

    /// Reads the section `name` into `T`, for a type that is not a
    /// [`Config`], such as a map; as [`get`](Self::get), an empty section
    /// without one.
    ///
    /// # Errors
    ///
    /// If the section does not deserialize into `T`: the error names the
    /// setting and where it came from; and if a section it is under is not a
    /// table.
    pub fn section<T: DeserializeOwned>(&self, name: &str) -> Result<T, ConfigError> {
        if self.figment.contains(name) {
            return self.figment.extract_inner(name).map_err(ConfigError::from);
        }
        // Missing, unless under a value that is not a table, which has no
        // sections: an error, not the defaults.
        for (end, _) in name.match_indices('.') {
            let parent = &name[..end];
            let Ok(value) = self.figment.find_value(parent) else {
                break;
            };
            if value.as_dict().is_none() {
                let from = self
                    .figment
                    .find_metadata(parent)
                    .map(|metadata| format!(", in {}", metadata.name))
                    .unwrap_or_default();
                return Err(ConfigError::of(
                    ConfigErrorKind::Invalid,
                    format!("`{parent}` is not a table, so it has no section [{name}]{from}"),
                ));
            }
        }
        // Without the section, an empty one: its errors are of the section
        // missing, not of where an empty one would come from.
        Figment::from(Serialized::default(name, Dict::new()))
            .extract_inner(name)
            .map_err(|error| {
                let reasons: Vec<String> = error
                    .into_iter()
                    .map(|error| error.kind.to_string())
                    .collect();
                ConfigError::of(
                    ConfigErrorKind::Invalid,
                    format!("the section [{name}] is missing: {}", reasons.join("; ")),
                )
            })
    }

    /// Whether the configuration has the section `name`.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.figment.contains(name)
    }
}

/// The configuration file at `path`, or `None` if nothing is there: what is
/// there, but not a file to read, such as a directory or a link to nothing,
/// is an error.
fn file(path: &Path) -> Result<Option<PathBuf>, ConfigError> {
    let invalid = |kind, why: String| ConfigError::of(kind, format!("{} {why}", path.display()));
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(path.to_owned())),
        Ok(_) => Err(invalid(
            ConfigErrorKind::NotAFile,
            "is not a file".to_owned(),
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                _ => Err(invalid(
                    ConfigErrorKind::NotAFile,
                    "is a link to nothing".to_owned(),
                )),
            }
        }
        Err(error) => Err(invalid(
            ConfigErrorKind::Unreadable,
            format!("cannot be read: {error}"),
        )),
    }
}

/// A configuration file's TOML, read here, so that a file that cannot be
/// read is told apart from one that does not parse: named after the file,
/// as figment names its own.
struct TomlFile {
    path: PathBuf,
    toml: Data<Toml>,
}

impl TomlFile {
    /// Reads the file at `path`.
    fn read(path: PathBuf) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(&path).map_err(|error| {
            let (kind, why) = match error.kind() {
                ErrorKind::InvalidData => (ConfigErrorKind::Invalid, "is not UTF-8".to_owned()),
                _ => (
                    ConfigErrorKind::Unreadable,
                    format!("cannot be read: {error}"),
                ),
            };
            ConfigError::of(kind, format!("{} {why}", path.display()))
        })?;
        Ok(Self {
            toml: Toml::string(&text),
            path,
        })
    }
}

impl Provider for TomlFile {
    fn metadata(&self) -> Metadata {
        Metadata::from("TOML file", self.path.as_path())
    }

    fn data(&self) -> Result<Map<Profile, Dict>, figment::Error> {
        self.toml.data()
    }
}

/// The `TWITE_` environment variables, but `TWITE_CONFIG`, as settings.
fn environment() -> Env {
    Env::prefixed(ENV_PREFIX).split("__").ignore(&["config"])
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use figment::Jail;
    use serde::Deserialize;

    use super::{DEFAULT_CONFIG_FILE, LoadedConfig};
    use crate::{Config, ConfigErrorKind};

    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct Server {
        address: String,
        #[serde(with = "crate::duration")]
        timeout: Duration,
        #[serde(with = "crate::optional_size")]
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

    impl Config for Server {
        const SECTION: &str = "server";
    }

    #[test]
    fn missing_sections_and_settings_are_the_defaults() {
        let config = LoadedConfig::from_toml("[server]\naddress = \"127.0.0.1:4000\"").unwrap();

        let server: Server = config.get().unwrap();
        assert_eq!(server.address, "127.0.0.1:4000");
        assert_eq!(server.timeout, Duration::from_mins(1));
        assert!(config.contains("server"));
        assert!(!config.contains("tasks"));
        assert_eq!(
            LoadedConfig::default().get::<Server>().unwrap(),
            Server::default()
        );
    }

    #[test]
    fn required_settings_are_errors_without_their_section() {
        #[derive(Debug, Deserialize)]
        struct Embedder {
            weights: String,
            batch_size: Option<usize>,
        }

        impl Config for Embedder {
            const SECTION: &str = "models.embedder";
        }

        let error = LoadedConfig::default()
            .get::<Embedder>()
            .unwrap_err()
            .to_string();
        assert!(error.contains("missing field `weights`"), "{error}");
        assert!(
            error.contains("the section [models.embedder] is missing"),
            "{error}"
        );
        assert!(
            !error.contains(".rs"),
            "no source of the empty section: {error}"
        );

        let config = LoadedConfig::from_toml("[models.embedder]\nweights = \"e.bin\"").unwrap();
        let embedder: Embedder = config.get().unwrap();
        assert_eq!(embedder.weights, "e.bin");
        assert_eq!(embedder.batch_size, None);

        let empty: BTreeMap<String, String> = LoadedConfig::default().section("routes").unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn a_section_under_a_value_that_is_not_a_table_is_an_error() {
        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        struct Embedder {
            batch_size: Option<usize>,
        }

        impl Config for Embedder {
            const SECTION: &str = "models.embedder";
        }

        let error = LoadedConfig::from_toml("models = 1")
            .unwrap()
            .get::<Embedder>()
            .unwrap_err();
        assert_eq!(error.kind(), ConfigErrorKind::Invalid);
        let message = error.to_string();
        assert!(
            message.contains("`models` is not a table, so it has no section [models.embedder]"),
            "{message}"
        );
        // A table without it has the defaults.
        let config = LoadedConfig::from_toml(
            "[models]
other = {}",
        )
        .unwrap();
        assert!(config.get::<Embedder>().is_ok());
    }

    #[test]
    fn mistakes_are_errors_naming_the_setting() {
        let read = |toml: &str| {
            LoadedConfig::from_toml(toml)
                .unwrap()
                .get::<Server>()
                .unwrap_err()
                .to_string()
        };

        let unknown = read("[server]\ntimeuot = \"1s\"");
        assert!(unknown.contains("timeuot"), "{unknown}");
        let negative = read("[server]\ntimeout = \"-5s\"");
        assert!(negative.contains("negative"), "{negative}");
        let size = read("[server]\nmax_body_size = \"2 megs\"");
        assert!(size.contains("invalid size"), "{size}");

        assert!(LoadedConfig::from_toml("[server\n").is_err());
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

            let config = LoadedConfig::load().unwrap();
            let server: Server = config.get().unwrap();
            assert_eq!(server.timeout, Duration::from_secs(30));
            assert_eq!(server.address, "127.0.0.1:4000");

            jail.set_env("TWITE_SERVER__TIMEOUT", "soon");
            let error = LoadedConfig::load()
                .unwrap()
                .get::<Server>()
                .unwrap_err()
                .to_string();
            assert!(error.contains("`TWITE_` environment"), "{error}");

            // A setting of the file is named after it.
            jail.set_env("TWITE_SERVER__TIMEOUT", "30s");
            jail.create_file("settings.toml", "[server]\nmax_body_size = \"lots\"")?;
            let error = LoadedConfig::load()
                .unwrap()
                .get::<Server>()
                .unwrap_err()
                .to_string();
            assert!(error.contains("settings.toml"), "{error}");
            Ok(())
        });
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "figment's `Jail` takes a closure returning its own error"
    )]
    fn a_file_that_cannot_be_read_is_told_apart_from_one_that_does_not_parse() {
        Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("TWITE_CONFIG", "settings.toml");
            std::fs::write("settings.toml", [0xff, 0xfe]).unwrap();
            let error = LoadedConfig::load().unwrap_err();
            assert_eq!(error.kind(), ConfigErrorKind::Invalid);
            assert!(error.to_string().contains("is not UTF-8"), "{error}");

            // A file, whose contents cannot be read.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                jail.create_file("settings.toml", "[server]")?;
                let unreadable = std::fs::Permissions::from_mode(0o000);
                std::fs::set_permissions("settings.toml", unreadable).unwrap();
                // Unless permissions are not enforced, as for root.
                if std::fs::read("settings.toml").is_err() {
                    let error = LoadedConfig::load().unwrap_err();
                    assert_eq!(error.kind(), ConfigErrorKind::Unreadable);
                    assert!(error.to_string().contains("cannot be read"), "{error}");
                }
                std::fs::set_permissions("settings.toml", std::fs::Permissions::from_mode(0o644))
                    .unwrap();
            }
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
            // Not read from the environment the test runs in.
            jail.clear_env();
            assert!(!std::path::Path::new(DEFAULT_CONFIG_FILE).exists());
            let config = LoadedConfig::load().unwrap();
            assert!(!config.contains("server"));
            // Sections read without the file, as their defaults.
            assert_eq!(config.get::<Server>().unwrap(), Server::default());

            jail.set_env("TWITE_CONFIG", "/no/such/twite.toml");
            let error = LoadedConfig::load().unwrap_err();
            assert_eq!(error.kind(), ConfigErrorKind::FileNotFound);

            // A file that does not parse is an error, not missing sections.
            jail.create_file("broken.toml", "[models.sentiment\npositive = []")?;
            jail.set_env("TWITE_CONFIG", "broken.toml");
            let error = LoadedConfig::load().unwrap_err();
            assert_eq!(error.kind(), ConfigErrorKind::Invalid);

            // A default one that is not a file is an error, not missing.
            jail.clear_env();
            std::fs::create_dir(DEFAULT_CONFIG_FILE).unwrap();
            let error = LoadedConfig::load().unwrap_err();
            assert_eq!(error.kind(), ConfigErrorKind::NotAFile);
            assert!(error.to_string().contains("is not a file"), "{error}");
            std::fs::remove_dir(DEFAULT_CONFIG_FILE).unwrap();

            // Nor one that links to nothing.
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink("gone.toml", DEFAULT_CONFIG_FILE).unwrap();
                let error = LoadedConfig::load().unwrap_err();
                assert_eq!(error.kind(), ConfigErrorKind::NotAFile);
                assert!(error.to_string().contains("a link to nothing"), "{error}");
            }
            Ok(())
        });
    }
}
