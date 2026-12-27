//! [`serve`]: `axum::serve`, shutting down gracefully on Ctrl+C or
//! `SIGTERM`.

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::{fmt, io};

use tokio::net::TcpListener;

/// A signal that starts a graceful shutdown.
type Shutdown = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Serves an application on a listener until it shuts down.
///
/// It shuts down on Ctrl+C or `SIGTERM`, unless set with
/// [`with_graceful_shutdown`](Serve::with_graceful_shutdown): it stops
/// accepting connections, and returns once the requests in progress are done.
///
/// `app` is a [`Router`](crate::Router), converted into the whole
/// application, or an [`axum::Router`].
///
/// ```no_run
/// use tokio::net::TcpListener;
/// use twite_runtime::config::{LoadedConfig, ServerConfig};
/// use twite_runtime::extract::Text;
/// use twite_runtime::health::Probes;
/// use twite_runtime::{Router, middleware};
///
/// # async fn run() -> std::io::Result<()> {
/// let config = LoadedConfig::load().expect("a valid configuration");
/// let server: ServerConfig = config.get().expect("valid server settings");
/// let listener = TcpListener::bind(&server.address).await?;
/// let app = Router::new()
///     .route("/hello", || async { Text::from("hello") })
///     .health(Probes::new())
///     .config(&config)
///     .expect("valid router settings")
///     .layer(middleware::Layers::new());
///
/// twite_runtime::serve(listener, app).await
/// # }
/// ```
pub fn serve(listener: TcpListener, app: impl Into<axum::Router>) -> Serve {
    Serve {
        listener,
        app: app.into(),
        shutdown: None,
    }
}

/// An application being served by [`serve`]: await it to run it.
#[must_use = "an application is served only when awaited"]
pub struct Serve {
    listener: TcpListener,
    app: axum::Router,
    shutdown: Option<Shutdown>,
}

impl Serve {
    /// Sets the signal that starts a graceful shutdown, replacing Ctrl+C and
    /// `SIGTERM`.
    pub fn with_graceful_shutdown(
        mut self,
        signal: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        self.shutdown = Some(Box::pin(signal));
        self
    }

    async fn run(self) -> io::Result<()> {
        let shutdown = self.shutdown.unwrap_or_else(|| Box::pin(shutdown_signal()));
        tracing::info!(addr = %self.listener.local_addr()?, "listening");
        axum::serve(self.listener, self.app)
            .with_graceful_shutdown(shutdown)
            .await?;
        tracing::info!("stopped");
        Ok(())
    }
}

impl IntoFuture for Serve {
    type IntoFuture = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;
    type Output = io::Result<()>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}

impl fmt::Debug for Serve {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Serve")
            .field("listener", &self.listener)
            .finish_non_exhaustive()
    }
}

/// Completes on Ctrl+C or, on Unix, `SIGTERM`.
///
/// It is the shutdown signal of [`serve`], and works for
/// `axum::serve(..).with_graceful_shutdown(..)` too.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}

#[cfg(test)]
mod tests {
    use std::future::IntoFuture as _;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    use crate::Router;
    use crate::extract::Text;

    #[tokio::test]
    async fn serves_over_tcp_and_shuts_down_gracefully() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let app = Router::new().route("/hello", || async { Text::from("hello") });
        let server = tokio::spawn(
            super::serve(listener, app)
                .with_graceful_shutdown(async {
                    stopped.await.ok();
                })
                .into_future(),
        );

        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                b"POST /hello HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("hello"), "{response}");

        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }
}
