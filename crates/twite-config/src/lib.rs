#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

//! # Loading
//!
//! [`LoadedConfig::load`] reads, each over the last:
//!
//! 1. `twite.toml` in the working directory, if there is one, or the file named
//!    by `TWITE_CONFIG`, which must exist;
//! 2. environment variables starting with `TWITE_`, with `__` between levels:
//!    `TWITE_SERVER__TIMEOUT=30s` sets `server.timeout`.
//!
//! A [`LoadedConfig`] is the document: what it means is up to each section's
//! reader. A component's settings are a [`Config`], a type that names its
//! section, read with [`LoadedConfig::get`]; and so are an application's:
//!
//! ```
//! use serde::Deserialize;
//! use twite_config::{Config, LoadedConfig};
//!
//! #[derive(Debug, Default, Deserialize)]
//! #[serde(default, deny_unknown_fields)]
//! struct EmbedderConfig {
//!     batch_size: usize,
//!     #[serde(with = "twite_config::duration")]
//!     warm_up: std::time::Duration,
//! }
//!
//! impl Config for EmbedderConfig {
//!     const SECTION: &str = "embedder";
//! }
//!
//! let config = LoadedConfig::from_toml(
//!     r#"
//!     [embedder]
//!     batch_size = 16
//!     warm_up = "30s"
//!     "#,
//! )
//! .unwrap();
//! let embedder: EmbedderConfig = config.get().unwrap();
//! assert_eq!(embedder.batch_size, 16);
//! ```
//!
//! Errors name the setting and where it came from, the file or the
//! environment variable. Durations are written as `"60s"`, `"1h 30m"`,
//! `"50ms"` or ISO 8601, or as a number of seconds, with [`duration`]; sizes
//! as `"100 MiB"`, `"512 KB"` or a number of bytes, with [`size`].

mod config;
mod error;
mod loaded;

pub mod duration;
pub mod optional_duration;
pub mod optional_size;
pub mod size;

pub use crate::config::Config;
pub use crate::error::{ConfigError, ConfigErrorKind};
pub use crate::loaded::{CONFIG_FILE_VAR, DEFAULT_CONFIG_FILE, LoadedConfig};
