#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

pub mod check;
mod error;

pub use crate::check::Check;
pub use crate::error::{Error, ErrorKind, Result};
