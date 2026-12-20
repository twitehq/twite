//! [`Config`]: a section's settings.

use serde::de::DeserializeOwned;

/// A section's settings: a type that names its section, read with
/// [`LoadedConfig::get`](crate::LoadedConfig::get).
///
/// Without the section, it is read from an empty one: settings with defaults,
/// such as with `#[serde(default)]`, take them, and required ones are
/// errors. twite's derive macro, `#[derive(Config)]`, names the section after
/// the type.
pub trait Config: DeserializeOwned {
    /// The section's key: `server` for `[server]`, `models.embedder` for
    /// `[models.embedder]`.
    const SECTION: &str;
}
