#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

mod abort;
pub mod batch;
pub mod config;
pub mod endpoint;
pub mod extract;
pub mod handler;
pub mod health;
pub mod middleware;
pub mod model;
pub mod openapi;
pub mod response;
mod routing;
mod sealed;
mod serve;
pub mod task;
pub mod telemetry;

#[cfg(test)]
mod testing;

pub use crate::routing::Router;
pub use crate::serve::{Serve, serve, shutdown_signal};
