//! [`Blocking`]: a service that runs a blocking function on a thread of its
//! own.

use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::mpsc;
use std::task::{Context, Poll};

use tokio::sync::oneshot;
use tower::Service;
use twite_core::{Error, Result};

type Job<Req, Out> = (Req, oneshot::Sender<Result<Out>>);

/// Creates a [`Blocking`] service that runs `function` on a thread of its own.
///
/// Model code is often blocking, such as a call into ONNX Runtime or burn,
/// and would stall the async runtime if called from a task. Some of it, such
/// as GPU contexts, also expects to stay on one thread. Wrapped in a
/// [`BatchLayer`](super::BatchLayer), the function gets whole batches; for
/// HTTP endpoints, [`batch_blocking`](super::batch_blocking) does this for
/// you:
///
/// ```
/// use std::time::Duration;
///
/// use tower::{Layer as _, ServiceExt as _};
/// use twite_runtime::batch::{self, BatchLayer, Batcher, Fixed};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> twite_core::Result<()> {
/// let lengths: Batcher<String, usize> = BatchLayer::new(Fixed::new(
///     Duration::from_millis(5),
/// ))
/// .layer(batch::blocking(|texts: Vec<String>| {
///     texts.iter().map(String::len).collect::<Vec<_>>()
/// }));
///
/// assert_eq!(lengths.oneshot("twite".to_owned()).await?, 5);
/// # Ok(())
/// # }
/// ```
///
/// Calls run one at a time, in order. A panic in `function` fails only its
/// call, with an [`Internal`](twite_core::ErrorKind::Internal) error. The
/// thread stops once every clone of the service is dropped.
///
/// # Panics
///
/// If the thread cannot be spawned.
pub fn blocking<Req, Out, F>(mut function: F) -> Blocking<Req, Out>
where
    Req: Send + 'static,
    Out: Send + 'static,
    F: FnMut(Req) -> Out + Send + 'static,
{
    let (jobs, receive) = mpsc::channel::<Job<Req, Out>>();
    std::thread::Builder::new()
        .name("twite-blocking".to_owned())
        .spawn(move || {
            while let Ok((request, done)) = receive.recv() {
                let result = std::panic::catch_unwind(AssertUnwindSafe(|| function(request)))
                    .map_err(|panic| Error::from_panic(&*panic));
                done.send(result).ok();
            }
        })
        .expect("failed to spawn the blocking thread");

    Blocking { jobs }
}

/// A service that runs a blocking function on a thread of its own.
///
/// See [`blocking`].
pub struct Blocking<Req, Out> {
    jobs: mpsc::Sender<Job<Req, Out>>,
}

impl<Req, Out> Service<Req> for Blocking<Req, Out>
where
    Req: Send + 'static,
    Out: Send + 'static,
{
    type Error = Error;
    type Future = Pin<Box<dyn Future<Output = Result<Out>> + Send>>;
    type Response = Out;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Req) -> Self::Future {
        let (done, result) = oneshot::channel();
        // A failed send drops `done`, so `result` fails too.
        self.jobs.send((request, done)).ok();
        Box::pin(async move {
            result
                .await
                .unwrap_or_else(|_| Err(Error::internal("the blocking thread stopped")))
        })
    }
}

impl<Req, Out> Clone for Blocking<Req, Out> {
    fn clone(&self) -> Self {
        Self {
            jobs: self.jobs.clone(),
        }
    }
}

impl<Req, Out> fmt::Debug for Blocking<Req, Out> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Blocking").finish_non_exhaustive()
    }
}
