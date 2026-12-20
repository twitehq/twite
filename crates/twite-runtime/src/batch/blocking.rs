//! [`Blocking`]: a service that runs a blocking function on a thread of its
//! own.

use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, mpsc};
use std::task::{Context, Poll};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tower::Service;
use twite_core::{Error, Result};

/// A call's request, where its result goes, and the thread's permit, given
/// back once it ran.
type Job<Req, Out> = (Req, oneshot::Sender<Result<Out>>, OwnedSemaphorePermit);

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
/// A call goes to the thread once the one before it finished, so that calls
/// whose futures were dropped do not pile up: one dropped before then never
/// runs, and one dropped after runs to the end, as the thread cannot stop
/// it, with the next call waiting for it.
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
            while let Ok((request, done, _permit)) = receive.recv() {
                let result = std::panic::catch_unwind(AssertUnwindSafe(|| function(request)))
                    .map_err(|panic| Error::from_panic(&*panic));
                done.send(result).ok();
            }
        })
        .expect("failed to spawn the blocking thread");

    Blocking {
        jobs,
        idle: Arc::new(Semaphore::new(1)),
    }
}

/// A service that runs a blocking function on a thread of its own.
///
/// See [`blocking`].
pub struct Blocking<Req, Out> {
    jobs: mpsc::Sender<Job<Req, Out>>,
    /// The thread's one permit, which a call takes to go to it.
    idle: Arc<Semaphore>,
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
        let jobs = self.jobs.clone();
        let idle = Arc::clone(&self.idle);
        Box::pin(async move {
            let stopped = || Error::internal("the blocking thread stopped");
            // Waited for here, where dropping the future stops the call.
            let permit = idle.acquire_owned().await.map_err(|_| stopped())?;
            let (done, result) = oneshot::channel();
            // A failed send drops `done`, so `result` fails too.
            jobs.send((request, done, permit)).ok();
            result.await.unwrap_or_else(|_| Err(stopped()))
        })
    }
}

impl<Req, Out> Clone for Blocking<Req, Out> {
    fn clone(&self) -> Self {
        Self {
            jobs: self.jobs.clone(),
            idle: Arc::clone(&self.idle),
        }
    }
}

impl<Req, Out> fmt::Debug for Blocking<Req, Out> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Blocking").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use tower::ServiceExt as _;

    use super::blocking;

    #[tokio::test]
    async fn a_call_dropped_before_the_thread_is_free_never_runs() {
        let ran = Arc::new(AtomicUsize::new(0));
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let service = blocking({
            let ran = Arc::clone(&ran);
            move |n: u32| {
                ran.fetch_add(1, Ordering::SeqCst);
                // Bounded, so a call that should not run cannot hang it.
                gate.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(1))
                    .ok();
                n
            }
        });

        let first = tokio::spawn(service.clone().oneshot(1));
        while ran.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // Its caller gone while the first runs, as a batch whose callers
        // all ran out of time.
        let dropped = tokio::spawn(service.clone().oneshot(2));
        tokio::time::sleep(Duration::from_millis(10)).await;
        dropped.abort();
        assert!(dropped.await.unwrap_err().is_cancelled());

        release.send(()).unwrap();
        assert_eq!(first.await.unwrap().unwrap(), 1);
        release.send(()).unwrap();
        assert_eq!(service.oneshot(3).await.unwrap(), 3);
        assert_eq!(ran.load(Ordering::SeqCst), 2, "the dropped call ran");
    }
}
