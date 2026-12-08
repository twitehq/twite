#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

pub mod batch;
pub mod endpoint;
pub mod extract;
pub mod handler;
pub mod health;
pub mod middleware;
pub mod prelude;
pub mod response;
pub mod routing;
pub mod serve;
pub mod task;
pub mod telemetry;

#[cfg(test)]
mod testing;

pub use crate::routing::Router;
pub use crate::serve::{serve, shutdown_signal};
