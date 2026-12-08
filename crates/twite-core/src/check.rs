//! [`Check`]s: what a service's health probes watch, such as a model being
//! loaded.
//!
//! A readiness probe passes once every check it watches is
//! [`Up`](CheckStatus::Up), and a liveness probe fails once one is
//! [`Failed`](CheckStatus::Failed): the same status, read two ways. Which probe
//! watches which check is the service's choice.

use std::fmt;

/// Something the health probes watch, such as a model being loaded.
///
/// See the [module documentation](self).
///
/// `status` is called on every probe, so it should be cheap: a check that
/// needs I/O, such as reaching a database, is better done in the
/// background, with `status` reading its last result.
pub trait Check: Send + Sync {
    /// Its name, to say what is starting or failed, such as a model's type.
    fn name(&self) -> &str;

    /// Where it is.
    fn status(&self) -> CheckStatus;
}

/// Where a [`Check`] is: starting, up, or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckStatus {
    /// It is starting, such as a model still loading: not ready, but alive.
    Starting,
    /// It is up.
    Up,
    /// It failed, such as a model that could not be loaded: neither ready
    /// nor alive.
    Failed,
}

impl CheckStatus {
    /// The status's name: `"starting"`, `"up"` or `"failed"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Up => "up",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for CheckStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A check named `name` whose status `status` gives:
///
/// ```
/// use std::sync::Arc;
/// use std::sync::atomic::{AtomicBool, Ordering};
///
/// use twite_core::check::{self, Check, CheckStatus};
///
/// let warm = Arc::new(AtomicBool::new(false));
/// let cache = check::from_fn("cache", {
///     let warm = Arc::clone(&warm);
///     move || {
///         if warm.load(Ordering::Relaxed) {
///             CheckStatus::Up
///         } else {
///             CheckStatus::Starting
///         }
///     }
/// });
///
/// assert_eq!(cache.status(), CheckStatus::Starting);
/// warm.store(true, Ordering::Relaxed);
/// assert_eq!(cache.status(), CheckStatus::Up);
/// ```
pub fn from_fn<F>(name: impl Into<String>, status: F) -> FromFn<F>
where
    F: Fn() -> CheckStatus + Send + Sync,
{
    FromFn {
        name: name.into(),
        status,
    }
}

/// A check made with [`from_fn`], from a name and a status function.
#[derive(Clone)]
pub struct FromFn<F> {
    name: String,
    status: F,
}

impl<F> Check for FromFn<F>
where
    F: Fn() -> CheckStatus + Send + Sync,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn status(&self) -> CheckStatus {
        (self.status)()
    }
}

impl<F> fmt::Debug for FromFn<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FromFn")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// A shared check is a check.
impl<C: Check + ?Sized> Check for std::sync::Arc<C> {
    fn name(&self) -> &str {
        (**self).name()
    }

    fn status(&self) -> CheckStatus {
        (**self).status()
    }
}
