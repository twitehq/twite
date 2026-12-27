//! [`ConfigError`], and [`ConfigErrorKind`], what went wrong.

use std::fmt;

/// A configuration that could not be loaded or read.
///
/// Its message says which setting is at fault, and where it came from; its
/// [kind](Self::kind) tells the cases apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    kind: ConfigErrorKind,
    message: String,
}

/// What went wrong loading or reading a configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigErrorKind {
    /// `TWITE_CONFIG` names a file that does not exist.
    FileNotFound,
    /// The configuration file is not a file, such as a directory or a link
    /// to nothing.
    NotAFile,
    /// The configuration file could not be read.
    Unreadable,
    /// The configuration does not parse, such as a file that is not UTF-8
    /// TOML, or a section does not read, such as without a required setting.
    Invalid,
    /// What a reader of the settings found wrong, with [`ConfigError::new`].
    Other,
}

impl ConfigError {
    /// An error with a message saying what is wrong, such as two settings
    /// that cannot go together: of the kind [`Other`](ConfigErrorKind::Other).
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self::of(ConfigErrorKind::Other, message)
    }

    /// An error of `kind`, with its message.
    pub(crate) fn of(kind: ConfigErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// What went wrong, to tell the cases apart.
    #[must_use]
    pub fn kind(&self) -> ConfigErrorKind {
        self.kind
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
        Self::of(ConfigErrorKind::Invalid, messages.join("; "))
    }
}
