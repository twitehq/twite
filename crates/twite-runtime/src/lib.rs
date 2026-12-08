#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

pub mod batch;
pub mod extract;
pub mod handler;
pub mod middleware;
pub mod routing;
pub mod server;
pub mod task;
pub mod telemetry;

#[cfg(test)]
mod testing;

pub use crate::routing::Router;
pub use crate::server::Server;
