use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use http::Request;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::{BoxError, Error, Proxy};

/// An accepted bidirectional byte stream.
pub trait AsyncIo: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T> AsyncIo for T where T: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

/// Type-erased stream returned by an injected [`Listener`].
pub type BoxIo = Box<dyn AsyncIo>;

/// A listener used by [`Proxy::serve`]. Production wraps
/// [`tokio::net::TcpListener`]; tests can inject a listener that opens no
/// socket.
#[async_trait]
pub trait Listener: Send + Sync + 'static {
    async fn accept(&self) -> io::Result<(BoxIo, SocketAddr)>;
}

/// Binds one TCP address. [`TcpBinder`] is the production implementation;
/// tests pass one that opens no socket.
#[async_trait]
pub trait Binder: Send + Sync {
    async fn bind(&self, address: String) -> io::Result<Box<dyn Listener>>;
}

/// Binds real TCP sockets.
pub struct TcpBinder;

#[async_trait]
impl Binder for TcpBinder {
    async fn bind(&self, address: String) -> io::Result<Box<dyn Listener>> {
        let listener = TcpListener::bind(address).await?;
        Ok(Box::new(TcpListenerAdapter(listener)))
    }
}

struct TcpListenerAdapter(TcpListener);

#[async_trait]
impl Listener for TcpListenerAdapter {
    async fn accept(&self) -> io::Result<(BoxIo, SocketAddr)> {
        let (stream, peer) = self.0.accept().await?;
        Ok((Box::new(stream), peer))
    }
}

impl Proxy {
    /// Binds every proxy port on `bind_host` (`None`: every interface) and serves plain HTTP on all
    /// of them. A TLS terminator in front of Bento owns the certificate
    /// (SPEC 11.1). Binding is all-or-nothing. The method returns after `shutdown`
    /// resolves or a listener fails, allowing active connections up to five
    /// seconds to finish gracefully. An intentional shutdown returns
    /// [`Error::Shutdown`].
    pub async fn serve<F>(
        self: Arc<Self>,
        bind_host: Option<IpAddr>,
        binder: Arc<dyn Binder>,
        shutdown: F,
    ) -> Result<(), Error>
    where
        F: Future<Output = ()> + Send,
    {
        let listeners = listen_all(bind_host, &self.ports(), binder.as_ref()).await?;
        let cancel = CancellationToken::new();
        let (accepted_tx, mut accepted_rx) = mpsc::channel::<Accepted>(256);
        let (error_tx, mut error_rx) = mpsc::channel::<(u16, io::Error)>(1);
        let mut acceptors = JoinSet::new();

        for (port, listener) in listeners {
            let accepted_tx = accepted_tx.clone();
            let error_tx = error_tx.clone();
            let cancel = cancel.clone();
            acceptors.spawn(async move {
                loop {
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        result = listener.accept() => match result {
                            Ok((stream, peer)) => {
                                if accepted_tx.send(Accepted { port, stream, peer }).await.is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                let _ = error_tx.send((port, error)).await;
                                break;
                            }
                        },
                    }
                }
            });
        }
        drop(accepted_tx);
        drop(error_tx);

        tokio::pin!(shutdown);
        let mut connections = JoinSet::new();
        let result = loop {
            tokio::select! {
                () = &mut shutdown => break Err(Error::Shutdown),
                Some((port, source)) = error_rx.recv() => break Err(Error::Serve { port, source }),
                Some(accepted) = accepted_rx.recv() => {
                    let proxy = self.clone();
                    let cancel = cancel.clone();
                    connections.spawn(async move {
                        serve_connection(proxy, accepted, cancel).await;
                    });
                }
                else => break Ok(()),
            }
        };

        cancel.cancel();
        acceptors.abort_all();
        while acceptors.join_next().await.is_some() {}
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while connections.join_next().await.is_some() {}
        })
        .await;
        connections.abort_all();
        result
    }
}

struct Accepted {
    port: u16,
    stream: BoxIo,
    peer: SocketAddr,
}

pub(crate) async fn listen_all(
    bind_host: Option<IpAddr>,
    ports: &[u16],
    binder: &dyn Binder,
) -> Result<Vec<(u16, Box<dyn Listener>)>, Error> {
    let mut listeners = Vec::with_capacity(ports.len());
    for &port in ports {
        let address = format_address(bind_host, port);
        match binder.bind(address).await {
            Ok(listener) => listeners.push((port, listener)),
            Err(source) => {
                // Dropping the vector closes every successfully bound
                // listener before the error is returned.
                drop(listeners);
                return Err(Error::Bind { port, source });
            }
        }
    }
    Ok(listeners)
}

fn format_address(bind_host: Option<IpAddr>, port: u16) -> String {
    match bind_host {
        None => format!(":{port}"),
        Some(IpAddr::V6(host)) => format!("[{host}]:{port}"),
        Some(host) => format!("{host}:{port}"),
    }
}

async fn serve_connection(proxy: Arc<Proxy>, accepted: Accepted, cancel: CancellationToken) {
    let Accepted { port, stream, peer } = accepted;
    let tunnels = cancel.clone();
    let service = service_fn(move |request: Request<Incoming>| {
        let proxy = proxy.clone();
        let tunnels = tunnels.clone();
        async move {
            let mut request = request.map(|body| {
                body.map_err(|error| -> BoxError { Box::new(error) })
                    .boxed()
            });
            // Upgraded tunnels end with the listener (SPEC 11.2).
            request.extensions_mut().insert(crate::Shutdown(tunnels));
            Ok::<_, std::convert::Infallible>(
                // The listener is plain HTTP, so the hop from the front
                // proxy is never TLS (SPEC 11.1).
                proxy.handle_connection(request, port, peer, false).await,
            )
        }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10));
    let connection = builder
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    tokio::pin!(connection);
    tokio::select! {
        _ = &mut connection => {}
        () = cancel.cancelled() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}
