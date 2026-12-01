//! The HTTP proxy (SPEC 3, 11.2): plain HTTP behind a TLS terminator, routing
//! by hostname to instances and the base domain to the control plane. It reads
//! the database and asks the control plane to authorize sessions.

use std::convert::Infallible;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use http::{Response, StatusCode, Uri};
use http_body_util::{BodyExt, Empty};

use crate::adapters::{ProxySource, RemoteSession};
use crate::setup::{App, bind_host, control_url, main_port, shutdown_signal};

pub(crate) async fn run_proxy(config: &Path, _args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let result = proxy_inner(&app).await;
    app.close().await;
    result
}

async fn proxy_inner(app: &App) -> Result<()> {
    // Plain HTTP; the TLS terminator owns the certificate (SPEC 11.1).
    if serves_publicly(&app.cfg.listen.https) {
        tracing::warn!(
            listen = %app.cfg.listen.https,
            "the proxy serves plain HTTP on an address that is not loopback; bind listen.https privately behind the TLS terminator (SPEC 11.1)"
        );
    }
    let control = control_url(&app.cfg.listen.http)?;
    let source = Arc::new(ProxySource(app.store.clone()));
    let sessions = Arc::new(RemoteSession {
        base: control.clone(),
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?,
    });
    let proxy = Arc::new(bento_proxy::Proxy::new(bento_proxy::ProxyConfig {
        base_domain: app.cfg.base_domain.clone(),
        instance_domain: Some(app.cfg.instance_domain.clone()).filter(|domain| !domain.is_empty()),
        instances: source.clone(),
        sessions: Some(sessions),
        control: Some(control_proxy(&control)?),
        login_url: None,
        transport: bento_proxy::http_transport(),
        last_seen: Some(source),
        tunnel_interval: bento_proxy::TUNNEL_REVALIDATE_INTERVAL,
        main_port: main_port(&app.cfg.listen.https)?,
        high_ports: app.cfg.listen.proxy_port_min..=app.cfg.listen.proxy_port_max,
    })?);
    let ports = proxy.ports();
    let bind = bind_host(&app.cfg.listen.https)?;
    tracing::info!(
        bind = %bind.map_or_else(|| "*".to_string(), |host| host.to_string()),
        main_port = ports[0],
        high_ports = %format!("{}-{}", ports[1], ports[ports.len() - 1]),
        control = %control,
        "proxy listening"
    );
    let result = proxy
        .serve(bind, Arc::new(bento_proxy::TcpBinder), shutdown_signal())
        .await;
    match result {
        Ok(()) | Err(bento_proxy::Error::Shutdown) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Whether a plain-HTTP listener on `listen` is reachable from other machines
/// (SPEC 11.1).
fn serves_publicly(listen: &str) -> bool {
    bento_config::resolve_listen_addr(listen).is_ok_and(|address| !address.ip().is_loopback())
}

fn control_proxy(base: &str) -> Result<Arc<dyn bento_proxy::ControlPlane>> {
    let base: Uri = base.parse()?;
    let authority = base
        .authority()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("control URL has no authority"))?;
    let scheme = base.scheme().cloned().unwrap_or(http::uri::Scheme::HTTP);
    // The upgrade-aware send: the web terminal is a WebSocket on the base
    // domain, and a bare request would return the 101 without joining the
    // connections (SPEC 17.6).
    Ok(Arc::new(ControlRelay {
        transport: bento_proxy::http_transport(),
        authority,
        scheme,
    }))
}

/// Relays base-domain requests to the control plane's own listener.
struct ControlRelay {
    transport: Arc<dyn bento_proxy::Transport>,
    authority: http::uri::Authority,
    scheme: http::uri::Scheme,
}

#[async_trait::async_trait]
impl bento_proxy::ControlPlane for ControlRelay {
    async fn handle(
        &self,
        request: http::Request<bento_proxy::ProxyBody>,
    ) -> Response<bento_proxy::ProxyBody> {
        let path = request
            .uri()
            .path_and_query()
            .cloned()
            .unwrap_or_else(|| http::uri::PathAndQuery::from_static("/"));
        let uri = Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(path)
            .build();
        let Ok(uri) = uri else {
            return empty_response(StatusCode::BAD_GATEWAY);
        };
        bento_proxy::send_upgradable(self.transport.as_ref(), request, |request| {
            *request.uri_mut() = uri;
        })
        .await
        .unwrap_or_else(|_| empty_response(StatusCode::BAD_GATEWAY))
    }
}

fn empty_response(status: StatusCode) -> Response<bento_proxy::ProxyBody> {
    let body = Empty::<Bytes>::new()
        .map_err(|never: Infallible| match never {})
        .boxed();
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_or_private_bind_is_public_and_loopback_is_not() {
        assert!(serves_publicly(":443"));
        assert!(serves_publicly("0.0.0.0:10443"));
        assert!(serves_publicly("10.0.0.5:10443"));
        assert!(!serves_publicly("127.0.0.1:10443"));
        assert!(!serves_publicly("[::1]:10443"));
    }

    #[test]
    fn control_proxy_builds_without_network_io() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        control_proxy("http://127.0.0.1:10080").unwrap();
        let _client = reqwest::Client::new();
    }

    /// Serves `service` on a loopback port, with upgrades, one connection
    /// per task.
    async fn serve_upgrades<S, F>(service: S) -> std::net::SocketAddr
    where
        S: Fn(http::Request<hyper::body::Incoming>) -> F + Clone + Send + Sync + 'static,
        F: std::future::Future<Output = Response<bento_proxy::ProxyBody>> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let service = service.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let response = service(request);
                        async move { Ok::<_, Infallible>(response.await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        });
        address
    }

    /// The control proxy must join the two upgraded connections of the web
    /// terminal (SPEC 17.6), not only pass the 101 back. An `echo` upgrade
    /// stands in for the WebSocket.
    #[tokio::test]
    async fn control_proxy_joins_an_upgraded_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let upstream = serve_upgrades(
            |mut request: http::Request<hyper::body::Incoming>| async move {
                let upgrade = hyper::upgrade::on(&mut request);
                tokio::spawn(async move {
                    let mut io = hyper_util::rt::TokioIo::new(upgrade.await.unwrap());
                    let mut buffer = [0_u8; 4];
                    io.read_exact(&mut buffer).await.unwrap();
                    io.write_all(&buffer).await.unwrap();
                });
                let mut response = empty_response(StatusCode::SWITCHING_PROTOCOLS);
                response
                    .headers_mut()
                    .insert(http::header::CONNECTION, "upgrade".parse().unwrap());
                response
                    .headers_mut()
                    .insert(http::header::UPGRADE, "echo".parse().unwrap());
                response
            },
        )
        .await;

        let control = control_proxy(&format!("http://{upstream}")).unwrap();
        let front = serve_upgrades(move |request: http::Request<hyper::body::Incoming>| {
            let control = control.clone();
            async move {
                let request = request.map(|body| {
                    body.map_err(|error| -> bento_proxy::BoxError { Box::new(error) })
                        .boxed()
                });
                control.handle(request).await
            }
        })
        .await;

        let mut client = tokio::net::TcpStream::connect(front).await.unwrap();
        client
            .write_all(
                b"GET /vm/uuid-web/terminal/ws HTTP/1.1\r\nHost: bento.example.org\r\n\
                  Connection: upgrade\r\nUpgrade: echo\r\n\r\n",
            )
            .await
            .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0_u8; 1];
            client.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");

        client.write_all(b"ping").await.unwrap();
        let mut echoed = [0_u8; 4];
        tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
            .await
            .expect("the upgraded connection carries bytes")
            .unwrap();
        assert_eq!(&echoed, b"ping");
    }
}
