//! [`Layers`]: the usual layers of an application.

use tower::Layer;

use super::{CatchPanic, CatchPanicLayer};
use crate::telemetry::TelemetryLayer;

/// The usual layers of an application: telemetry and a panic handler.
///
/// [`TelemetryLayer`] wraps [`CatchPanicLayer`], so that panics are traced
/// and counted like any other error.
#[derive(Debug, Clone, Copy, Default)]
#[must_use]
pub struct Layers;

impl Layers {
    /// The layers.
    pub const fn new() -> Self {
        Self
    }
}

impl<S> Layer<S> for Layers
where
    TelemetryLayer: Layer<CatchPanic<S>>,
{
    type Service = <TelemetryLayer as Layer<CatchPanic<S>>>::Service;

    fn layer(&self, inner: S) -> Self::Service {
        TelemetryLayer::new().layer(CatchPanicLayer::new().layer(inner))
    }
}
